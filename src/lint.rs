//! 組み込みの linter（ESLint・Ruff・Clippy・SwiftLint・ShellCheck）の検出・実行・出力の解析。LLM は使わない。
//!
//! MrCodeReview の `lint.rs`（タグ `before-linter-removal`）から移植した。GUI 向けの部分（レシピ・ボタン用の一覧・LLM の記録用の型）は外した。
//!
//! - **実行するコマンドは、組み込みの固定の形だけ。** リポジトリ側の設定で、任意のコマンドは足せない。
//! - 残す指摘は、**今回の差分で追加・変更した行**にかかるものだけ。それ以外は件数だけ記録する。
//! - 引用（evidence）は、差分のその行そのもの。ファイルを読み直さないので、差分と必ず一致する。

use crate::diff::{FileDiff, Snapshot};
use crate::finding::Finding;
use crate::linters::Custom;
use crate::proc;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// linter 1 つあたりの待ち時間の上限。ふつうは数秒〜数十秒で終わる（Tauri のアプリの Clippy が、初回から 22 秒）。遅いマシンや大きなプロジェクトでも、打ち切らないよう、余裕を持たせてある。
pub const TOOL_TIMEOUT: Duration = Duration::from_secs(900);
/// 1 回に linter へ渡すファイル数の上限（コマンドラインが長すぎて失敗しないように）。
pub const MAX_FILES: usize = 200;
/// 記録に残す生の出力の上限（clippy などは大きくなる）。
pub const MAX_RAW: usize = 1_000_000;

/// 実行の上限。設定（`settings.rs`）から作る。`Default` は推奨値。
#[derive(Debug, Clone)]
pub struct LintLimits {
    pub timeout: Duration,
    pub max_files: usize,
    pub max_raw: usize,
}

impl Default for LintLimits {
    fn default() -> Self {
        LintLimits { timeout: TOOL_TIMEOUT, max_files: MAX_FILES, max_raw: MAX_RAW }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Eslint,
    Ruff,
    Clippy,
    Swiftlint,
    Shellcheck,
}

impl Tool {
    pub const ALL: [Tool; 5] = [Tool::Eslint, Tool::Ruff, Tool::Clippy, Tool::Swiftlint, Tool::Shellcheck];

    pub fn id(self) -> &'static str {
        match self {
            Tool::Eslint => "lint-eslint",
            Tool::Ruff => "lint-ruff",
            Tool::Clippy => "lint-clippy",
            Tool::Swiftlint => "lint-swiftlint",
            Tool::Shellcheck => "lint-shellcheck",
        }
    }

    pub fn from_id(id: &str) -> Option<Tool> {
        Tool::ALL.into_iter().find(|t| t.id() == id)
    }

    pub fn title(self) -> &'static str {
        match self {
            Tool::Eslint => "ESLint",
            Tool::Ruff => "Ruff",
            Tool::Clippy => "Clippy",
            Tool::Swiftlint => "SwiftLint",
            Tool::Shellcheck => "ShellCheck",
        }
    }

    fn exts(self) -> &'static [&'static str] {
        match self {
            Tool::Eslint => &["js", "jsx", "ts", "tsx", "mjs", "cjs", "mts", "cts"],
            Tool::Ruff => &["py"],
            Tool::Clippy => &["rs"],
            Tool::Swiftlint => &["swift"],
            Tool::Shellcheck => &["sh", "bash"],
        }
    }

    /// ボタンや一覧に出す、対象の言語。名前だけでは、何の linter か分からないので。
    pub fn lang(self) -> &'static str {
        match self {
            Tool::Eslint => "JavaScript / TypeScript",
            Tool::Ruff => "Python",
            Tool::Clippy => "Rust",
            Tool::Swiftlint => "Swift",
            Tool::Shellcheck => "シェルスクリプト",
        }
    }

    /// そのリポジトリのコードを動かすか（ESLint は設定ファイル（JS）、Clippy は `build.rs` とマクロ）。
    /// 動かすものは、リポジトリごとに、あなたが許可するまで走らせない（`trust.rs`）。
    pub fn runs_repo_code(self) -> bool {
        matches!(self, Tool::Eslint | Tool::Clippy)
    }

    /// この linter が見るファイルか。
    pub fn handles(self, path: &str) -> bool {
        path.rsplit_once('.').is_some_and(|(_, ext)| self.exts().contains(&ext))
    }
}

// ── 検出 ──────────────────────────────────────────────────────────────────────

/// 実行ファイルを探す。Finder から起動したアプリは PATH が短いので、よくある場所も見る（`proc.rs`）。
pub(crate) fn on_path(name: &str) -> Option<PathBuf> {
    proc::find_program(name)
}

/// リポジトリに、git が知っているファイル（追跡中と未追跡）で、`pathspecs` に合うものがあるか。
fn has_files(root: &Path, pathspecs: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z", "--cached", "--others", "--exclude-standard", "--"])
        .args(pathspecs)
        .output()
        .is_ok_and(|o| !o.stdout.is_empty())
}

fn has_marker(root: &Path, markers: &[&str]) -> bool {
    markers.iter().any(|m| root.join(m).is_file())
}

fn has_python(root: &Path) -> bool {
    has_marker(root, &["pyproject.toml", "ruff.toml", ".ruff.toml", "setup.py", "setup.cfg", "requirements.txt"]) || has_files(root, &["*.py"])
}

fn has_swift(root: &Path) -> bool {
    has_marker(root, &["Package.swift", ".swiftlint.yml"]) || has_files(root, &["*.swift"])
}

fn has_shell(root: &Path) -> bool {
    has_files(root, &["*.sh", "*.bash"])
}

/// ESLint は、プロジェクトごとに入れるもの。使う意思が見えるとき（設定ファイルがある、`package.json` に名前がある）だけ、
/// 入っていなくても「入っていない」と知らせる。`package.json` があるだけの、ESLint を使わないプロジェクトには、何も出さない。
fn eslint_intended(root: &Path) -> bool {
    const CONFIGS: [&str; 10] = [
        "eslint.config.js",
        "eslint.config.mjs",
        "eslint.config.cjs",
        "eslint.config.ts",
        ".eslintrc",
        ".eslintrc.js",
        ".eslintrc.cjs",
        ".eslintrc.json",
        ".eslintrc.yml",
        ".eslintrc.yaml",
    ];
    has_marker(root, &CONFIGS) || std::fs::read_to_string(root.join("package.json")).is_ok_and(|t| t.contains("eslint"))
}

fn clippy_installed() -> bool {
    Command::new(proc::find_program("cargo").unwrap_or_else(|| PathBuf::from("cargo")))
        .args(["clippy", "--version"])
        .env("PATH", proc::augmented_path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

impl Tool {
    /// このリポジトリで、この linter の出番があるか（入っているかは問わない）。
    pub(crate) fn applies(self, root: &Path) -> bool {
        match self {
            Tool::Eslint => root.join("package.json").is_file() && (root.join("node_modules/.bin/eslint").is_file() || eslint_intended(root)),
            Tool::Ruff => has_python(root),
            Tool::Clippy => root.join("Cargo.toml").is_file() || has_files(root, &["Cargo.toml", "*/Cargo.toml"]),
            Tool::Swiftlint => has_swift(root),
            Tool::Shellcheck => has_shell(root),
        }
    }

    pub(crate) fn installed(self, root: &Path) -> bool {
        match self {
            Tool::Eslint => root.join("node_modules/.bin/eslint").is_file(),
            Tool::Ruff => on_path("ruff").is_some(),
            Tool::Clippy => clippy_installed(),
            Tool::Swiftlint => on_path("swiftlint").is_some(),
            Tool::Shellcheck => on_path("shellcheck").is_some(),
        }
    }

    /// 入っていないときに、画面に出す入れ方。
    pub(crate) fn install_hint(self) -> &'static str {
        match self {
            Tool::Eslint => "このプロジェクトで `npm install` する（`package.json` に ESLint が無ければ、`npm install --save-dev eslint`）",
            Tool::Ruff => "`brew install ruff`",
            Tool::Clippy => "`rustup component add clippy`",
            Tool::Swiftlint => "`brew install swiftlint`",
            Tool::Shellcheck => "`brew install shellcheck`",
        }
    }
}

/// このリポジトリで使える linter。
pub fn available(root: &Path) -> Vec<Tool> {
    Tool::ALL.into_iter().filter(|t| t.applies(root) && t.installed(root)).collect()
}

/// 出番はあるのに、入っていない、設定で足した linter（`linters.rs`）。入れ方を画面に出すためのもの。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Missing {
    pub id: String,
    pub title: String,
    pub hint: String,
}

// ── 実行するコマンド ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Invocation {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

impl Invocation {
    pub fn display(&self) -> String {
        std::iter::once(self.program.to_string_lossy().into_owned())
            .chain(self.args.iter().cloned())
            .map(|a| if a.contains(' ') { format!("'{a}'") } else { a })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// `files` は、この linter が見る、差分のファイル（リポジトリの根からの相対パス）。
pub fn invocation(tool: Tool, root: &Path, files: &[String]) -> Result<Invocation, String> {
    let (program, mut args): (PathBuf, Vec<String>) = match tool {
        Tool::Eslint => (
            root.join("node_modules/.bin/eslint"),
            ["--format", "json", "--no-error-on-unmatched-pattern", "--"].map(String::from).to_vec(),
        ),
        // --no-cache: リポジトリに .ruff_cache を作らない
        Tool::Ruff => (
            on_path("ruff").ok_or("ruff が見つかりません")?,
            ["check", "--output-format", "json", "--no-cache", "--"].map(String::from).to_vec(),
        ),
        Tool::Clippy => (
            proc::find_program("cargo").unwrap_or_else(|| PathBuf::from("cargo")),
            ["clippy", "--message-format=json", "--quiet"].map(String::from).to_vec(),
        ),
        Tool::Swiftlint => (
            on_path("swiftlint").ok_or("swiftlint が見つかりません")?,
            ["lint", "--quiet", "--reporter", "json", "--"].map(String::from).to_vec(),
        ),
        Tool::Shellcheck => (
            on_path("shellcheck").ok_or("shellcheck が見つかりません")?,
            ["-f", "json", "--"].map(String::from).to_vec(),
        ),
    };
    if tool != Tool::Clippy {
        args.extend(files.iter().cloned());
    }
    Ok(Invocation { program, args, cwd: root.to_path_buf() })
}

// ── 差分の変更行 ──────────────────────────────────────────────────────────────────

/// ファイルごとの、今回の差分で追加・変更した行（新側の行番号 → 行の内容）。
pub type Changed = HashMap<String, BTreeMap<u32, String>>;

pub fn changed_lines(files: &[FileDiff]) -> Changed {
    let mut out: Changed = HashMap::new();
    for f in files {
        let map = out.entry(f.path.clone()).or_default();
        let mut new_no: Option<u32> = None; // ハンクの中にいるときだけ Some
        for line in f.text.lines() {
            if let Some(rest) = line.strip_prefix("@@ ") {
                // `-a,b +c,d @@ ...`
                new_no = rest
                    .split_whitespace()
                    .find_map(|t| t.strip_prefix('+'))
                    .and_then(|t| t.split(',').next())
                    .and_then(|t| t.parse().ok());
                continue;
            }
            let Some(n) = new_no else { continue };
            match line.chars().next() {
                Some('+') => {
                    map.insert(n, line[1..].to_string());
                    new_no = Some(n + 1);
                }
                Some(' ') => new_no = Some(n + 1),
                _ => {} // '-' と "\ No newline at end of file"
            }
        }
    }
    out
}

// ── 出力の解析 ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct Issue {
    pub file: String,
    pub line: u32,
    pub rule: String,
    /// "high" | "medium" | "low"
    pub severity: String,
    pub message: String,
}

/// 絶対パスを、リポジトリの根からの相対パスにする。
pub(crate) fn rel(root: &Path, p: &str) -> String {
    let path = Path::new(p);
    if path.is_relative() {
        return p.trim_start_matches("./").to_string();
    }
    let canon = root.canonicalize().ok();
    path.strip_prefix(root)
        .ok()
        .or_else(|| canon.as_deref().and_then(|c| path.strip_prefix(c).ok()))
        .map(|r| r.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string())
}

pub fn parse_eslint(text: &str, root: &Path) -> Result<Vec<Issue>, String> {
    let v: Value = serde_json::from_str(text.trim()).map_err(|e| format!("ESLint の出力が JSON として読めない: {e}"))?;
    let files = v.as_array().ok_or("ESLint の出力が配列ではない")?;
    let mut out = Vec::new();
    for f in files {
        let file = rel(root, f.get("filePath").and_then(Value::as_str).unwrap_or(""));
        for m in f.get("messages").and_then(Value::as_array).into_iter().flatten() {
            let Some(line) = m.get("line").and_then(Value::as_u64) else { continue };
            out.push(Issue {
                file: file.clone(),
                line: line as u32,
                rule: m.get("ruleId").and_then(Value::as_str).unwrap_or("parse-error").to_string(),
                severity: if m.get("severity").and_then(Value::as_u64) == Some(2) { "high" } else { "medium" }.into(),
                message: m.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
            });
        }
    }
    Ok(out)
}

pub fn parse_ruff(text: &str, root: &Path) -> Result<Vec<Issue>, String> {
    let v: Value = serde_json::from_str(text.trim()).map_err(|e| format!("Ruff の出力が JSON として読めない: {e}"))?;
    let items = v.as_array().ok_or("Ruff の出力が配列ではない")?;
    Ok(items
        .iter()
        .filter_map(|i| {
            let line = i.get("location")?.get("row")?.as_u64()?;
            let code = i.get("code").and_then(Value::as_str);
            Some(Issue {
                file: rel(root, i.get("filename").and_then(Value::as_str).unwrap_or("")),
                line: line as u32,
                rule: code.unwrap_or("syntax-error").to_string(),
                // Ruff に重大度は無い。構文エラーだけ high
                severity: if code.is_none() { "high" } else { "medium" }.into(),
                message: i.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
            })
        })
        .collect())
}

/// `cargo clippy --message-format=json` は、1 行 1 JSON。コンパイラのメッセージ以外の行は飛ばす。
pub fn parse_clippy(text: &str, root: &Path) -> Result<Vec<Issue>, String> {
    parse_clippy_in(text, root, root)
}

/// `base` は、出力の相対パスの基準（cargo が rustc を走らせる、ワークスペースの根）。`root` は、リポジトリの根。
/// Tauri のように、`Cargo.toml` が `src-tauri/` にあるときは、`src/lib.rs` を `src-tauri/src/lib.rs` に直す。
pub fn parse_clippy_in(text: &str, root: &Path, base: &Path) -> Result<Vec<Issue>, String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if v.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(m) = v.get("message") else { continue };
        let level = m.get("level").and_then(Value::as_str).unwrap_or("");
        if !matches!(level, "warning" | "error") {
            continue;
        }
        let Some(span) = m
            .get("spans")
            .and_then(Value::as_array)
            .and_then(|s| s.iter().find(|s| s.get("is_primary").and_then(Value::as_bool) == Some(true)))
        else {
            continue; // 「N warnings emitted」のような、場所の無いメッセージ
        };
        let (Some(file), Some(line)) = (span.get("file_name").and_then(Value::as_str), span.get("line_start").and_then(Value::as_u64)) else {
            continue;
        };
        let abs = if Path::new(file).is_absolute() { file.to_string() } else { base.join(file).to_string_lossy().into_owned() };
        out.push(Issue {
            file: rel(root, &abs),
            line: line as u32,
            rule: m.get("code").and_then(|c| c.get("code")).and_then(Value::as_str).unwrap_or("rustc").to_string(),
            severity: if level == "error" { "high" } else { "medium" }.into(),
            message: m.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
        });
    }
    Ok(out)
}

/// `swiftlint lint --reporter json`。ファイル全体への指摘は `line` が null なので、行のある指摘だけ読む。
pub fn parse_swiftlint(text: &str, root: &Path) -> Result<Vec<Issue>, String> {
    let v: Value = serde_json::from_str(text.trim()).map_err(|e| format!("SwiftLint の出力が JSON として読めない: {e}"))?;
    let items = v.as_array().ok_or("SwiftLint の出力が配列ではない")?;
    Ok(items
        .iter()
        .filter_map(|i| {
            let line = i.get("line")?.as_u64()?;
            Some(Issue {
                file: rel(root, i.get("file")?.as_str()?),
                line: line as u32,
                rule: i.get("rule_id").and_then(Value::as_str).unwrap_or("swiftlint").to_string(),
                severity: if i.get("severity").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case("error")) { "high" } else { "medium" }.into(),
                message: i.get("reason").and_then(Value::as_str).unwrap_or("").to_string(),
            })
        })
        .collect())
}

/// `shellcheck -f json`。`level` は error / warning / info / style。
pub fn parse_shellcheck(text: &str, root: &Path) -> Result<Vec<Issue>, String> {
    let v: Value = serde_json::from_str(text.trim()).map_err(|e| format!("ShellCheck の出力が JSON として読めない: {e}"))?;
    let items = v.as_array().ok_or("ShellCheck の出力が配列ではない")?;
    Ok(items
        .iter()
        .filter_map(|i| {
            let line = i.get("line")?.as_u64()?;
            Some(Issue {
                file: rel(root, i.get("file")?.as_str()?),
                line: line as u32,
                rule: i.get("code").and_then(Value::as_u64).map(|c| format!("SC{c}")).unwrap_or_else(|| "shellcheck".into()),
                severity: match i.get("level").and_then(Value::as_str) {
                    Some("error") => "high",
                    Some("warning") => "medium",
                    _ => "low",
                }
                .into(),
                message: i.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
            })
        })
        .collect())
}

pub fn parse(tool: Tool, text: &str, root: &Path) -> Result<Vec<Issue>, String> {
    match tool {
        Tool::Eslint => parse_eslint(text, root),
        Tool::Ruff => parse_ruff(text, root),
        Tool::Clippy => parse_clippy(text, root),
        Tool::Swiftlint => parse_swiftlint(text, root),
        Tool::Shellcheck => parse_shellcheck(text, root),
    }
}

/// 指摘のうち、今回の差分で追加・変更した行にかかるものだけを `Finding` にする。戻り値の数は、除外した件数。
#[cfg_attr(not(test), allow(dead_code))]
pub fn to_findings(tool: Tool, issues: Vec<Issue>, changed: &Changed) -> (Vec<Finding>, usize) {
    to_findings_titled(tool.title(), issues, changed)
}

/// `title` は、指摘の説明に添える linter の名前（組み込みでも、設定で足したものでも）。
pub fn to_findings_titled(title: &str, mut issues: Vec<Issue>, changed: &Changed) -> (Vec<Finding>, usize) {
    issues.sort_by(|a, b| (&a.file, a.line, &a.rule, &a.message).cmp(&(&b.file, b.line, &b.rule, &b.message)));
    issues.dedup();
    let mut findings = Vec::new();
    let mut dropped = 0;
    for i in issues {
        match changed.get(&i.file).and_then(|m| m.get(&i.line)) {
            Some(text) => findings.push(Finding {
                file: i.file,
                line: Some(i.line),
                severity: i.severity,
                title: i.message.lines().next().unwrap_or("").trim().to_string(),
                detail: format!("{title} {}", i.rule),
                evidence: text.trim().to_string(),
                verified: true, // 引用は差分の行そのもの（上の `changed` から取る）なので、常に差分にある
                rule: Some(i.rule),
                ..Default::default()
            }),
            None => dropped += 1,
        }
    }
    (findings, dropped)
}

// ── 実行 ──────────────────────────────────────────────────────────────────────────

pub(crate) struct Exec {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) code: Option<i32>,
}

pub(crate) fn exec(inv: &Invocation, timeout: Duration) -> Result<Exec, String> {
    let child = proc::spawn(
        Command::new(&inv.program)
            .args(&inv.args)
            .current_dir(&inv.cwd)
            .env("CARGO_TERM_PROGRESS_WHEN", "never") // cargo の進捗バーは、画面に出す標準エラーを埋めてしまう
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .map_err(|e| format!("{} を起動できません: {e}", inv.program.display()))?;
    let out = proc::wait_with_timeout(child, timeout).map_err(|e| match e {
        proc::Wait::Timeout => format!("{} 秒で終わらなかった（中断した）", timeout.as_secs()),
        proc::Wait::Io(e) => format!("実行に失敗: {e}"),
    })?;
    Ok(Exec {
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        code: out.status.code(),
    })
}

#[allow(dead_code)]
fn cap(mut s: String, max_raw: usize) -> String {
    if s.len() > max_raw {
        let mut end = max_raw;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push_str("\n…（長いので、ここで切った）");
    }
    s
}

/// 実行する linter。組み込みか、あなたの `linters.json` で足したもの。
enum Linter<'a> {
    Builtin(Tool),
    Custom(&'a Custom),
}

impl<'a> Linter<'a> {
    fn title(&self) -> String {
        match self {
            Linter::Builtin(t) => t.title().to_string(),
            Linter::Custom(c) => c.title().to_string(),
        }
    }

    fn handles(&self, path: &str) -> bool {
        match self {
            Linter::Builtin(t) => t.handles(path),
            Linter::Custom(c) => c.handles(path),
        }
    }

    fn exts(&self) -> String {
        match self {
            Linter::Builtin(t) => t.exts().join(", "),
            Linter::Custom(c) => c.exts_text(),
        }
    }

    fn invocation(&self, root: &Path, files: &[String]) -> Result<Invocation, String> {
        match self {
            Linter::Builtin(t) => invocation(*t, root, files),
            Linter::Custom(c) => c.invocation(root, files),
        }
    }

    /// 出力から、指摘と、実行メモを読む。
    fn read(&self, ex: &Exec, root: &Path) -> Result<(Vec<Issue>, Vec<String>), String> {
        match self {
            Linter::Builtin(t) => match parse(*t, &ex.stdout, root) {
                Ok(v) => Ok((v, Vec::new())),
                // 出力が読めない。終了コードや標準エラーに理由があるので、それを添える
                Err(e) => Err(read_failure(e, ex)),
            },
            Linter::Custom(c) => c.read(&ex.stdout, &ex.stderr, ex.code, root),
        }
    }
}

/// 変更したファイルに、いちばん近い `Cargo.toml` のある場所（リポジトリの根からの相対パス。根なら空）。
pub(crate) fn clippy_crate_dir(root: &Path, file: &str) -> Option<String> {
    let mut p = Path::new(file).parent();
    while let Some(d) = p {
        if root.join(d).join("Cargo.toml").is_file() {
            return Some(d.to_string_lossy().into_owned());
        }
        p = d.parent();
    }
    None
}

/// 標準エラーの、意味のある行だけ。`\r` で上書きされる進捗（`[====>   ] 3/9: …`）は、落とす。
fn stderr_lines(stderr: &str) -> Vec<&str> {
    stderr
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|l| !(l.is_empty() || l.starts_with('[') && l.contains("] ") && l.contains('/')))
        .collect()
}

/// cargo が rustc を走らせる場所（ワークスペースの根）。調べられなければ、クレートの場所。
fn workspace_root(crate_dir: &Path) -> PathBuf {
    Command::new(proc::find_program("cargo").unwrap_or_else(|| PathBuf::from("cargo")))
        .args(["locate-project", "--workspace", "--message-format", "plain"])
        .current_dir(crate_dir)
        .env("PATH", proc::augmented_path())
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()).parent().map(Path::to_path_buf))
        .unwrap_or_else(|| crate_dir.to_path_buf())
}

/// 実行して集めたもの（linter ごとに違う実行の仕方を、そろえた形）。
#[allow(dead_code)]
struct Collected {
    head: String,
    issues: Vec<Issue>,
    notes: Vec<String>,
    raw: String,
    stderr: String,
}

/// Clippy が異常終了したのに、指摘を 1 件も読めなかったとき（コンパイルできない・cargo が動かない等）は、「指摘なし」にせず失敗にする。
/// 指摘が出ていれば、異常終了は、deny の lint による通常の結果。
fn clippy_exit_check(issues: usize, ex: &Exec) -> Result<(), String> {
    if issues == 0 && ex.code != Some(0) {
        return Err(read_failure("Clippy が異常終了し、指摘を 1 件も読めませんでした（何も検査できていません）".into(), ex));
    }
    Ok(())
}

fn read_failure(e: String, ex: &Exec) -> String {
    let hint = ex.stderr.lines().take(5).collect::<Vec<_>>().join(" / ");
    format!("{e}（終了コード {:?}{}）", ex.code, if hint.is_empty() { String::new() } else { format!("、stderr: {hint}") })
}

/// Clippy は、変更した `.rs` に近い `Cargo.toml` ごとに、その場所で 1 回ずつ走らせる（Tauri のように `src-tauri/` にあっても動く）。
fn collect_clippy(root: &Path, files: &[String], limits: &LintLimits) -> Result<Collected, String> {
    let mut crates: Vec<String> = Vec::new();
    let mut orphans: Vec<&String> = Vec::new();
    for f in files {
        match clippy_crate_dir(root, f) {
            Some(d) if !crates.contains(&d) => crates.push(d),
            Some(_) => {}
            None => orphans.push(f),
        }
    }
    if crates.is_empty() {
        return Err(format!("変更した Rust のファイルを含む Cargo.toml が見つかりません（{}）", orphans.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("、")));
    }
    let program = proc::find_program("cargo").unwrap_or_else(|| PathBuf::from("cargo"));
    let mut c = Collected { head: "ツール実行型（LLM は使っていません）\n".into(), issues: Vec::new(), notes: Vec::new(), raw: String::new(), stderr: String::new() };
    if !orphans.is_empty() {
        c.notes.push(format!("Cargo.toml の下に無い Rust のファイルは、見ていません: {}", orphans.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("、")));
    }
    let many = crates.len() > 1;
    for dir in &crates {
        let cwd = if dir.is_empty() { root.to_path_buf() } else { root.join(dir) };
        let inv = Invocation { program: program.clone(), args: ["clippy", "--message-format=json", "--quiet"].map(String::from).to_vec(), cwd: cwd.clone() };
        c.head.push_str(&format!("作業ディレクトリ: {}\n実行したコマンド:\n  {}\n\n対象: プロジェクト全体（{}）\n\n", cwd.display(), inv.display(), if dir.is_empty() { "リポジトリの根" } else { dir }));
        let ex = exec(&inv, limits.timeout)?;
        let base = workspace_root(&cwd);
        let issues = parse_clippy_in(&ex.stdout, root, &base).map_err(|e| read_failure(e, &ex))?;
        clippy_exit_check(issues.len(), &ex)?;
        c.issues.extend(issues);
        if many {
            c.raw.push_str(&format!("----- {dir} -----\n"));
        }
        c.raw.push_str(&ex.stdout);
        if !ex.stderr.is_empty() {
            c.stderr.push_str(&ex.stderr);
            c.stderr.push('\n');
        }
    }
    Ok(c)
}

impl Linter<'_> {
    fn id(&self) -> String {
        match self {
            Linter::Builtin(t) => t.id().to_string(),
            Linter::Custom(c) => c.recipe_id(),
        }
    }
}

// ── 結果 ──────────────────────────────────────────────────────────────────────────

/// linter 1 つの結果。`status`: "ran"（走らせた）／"skipped"（走らせなかった。理由つき）／"failed"（走らせたが失敗した。理由つき）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolStatus {
    pub id: String,
    pub title: String,
    pub status: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Report {
    pub tools: Vec<ToolStatus>,
    pub findings: Vec<Finding>,
    /// 変更していない行への指摘で、除外した件数。
    pub excluded_untouched_lines: usize,
    pub notes: Vec<String>,
}

impl Report {
    /// 走らせた linter の数。
    pub fn ran(&self) -> usize {
        self.tools.iter().filter(|t| t.status == "ran").count()
    }
}

struct ToolRun {
    findings: Vec<Finding>,
    dropped: usize,
    notes: Vec<String>,
}

/// 差分に合う linter を、全部実行して、1 つの結果にまとめる。
/// 入っていない・許可が無い・失敗した linter があっても、ほかは実行し、**理由を結果に書く**（黙って飛ばさない）。
/// 差分に、その linter が見るファイルが無ければ、その linter は結果に出さない。
pub fn run_all(snap: &Snapshot, limits: &LintLimits, custom: &[Custom], trusted: bool) -> Report {
    let root = Path::new(&snap.repo);
    let linters: Vec<Linter> = Tool::ALL.iter().map(|t| Linter::Builtin(*t)).chain(custom.iter().map(Linter::Custom)).collect();
    let mut report = Report::default();
    // 走らせると決めた linter（結果の `tools` の位置つき）。互いに独立なので、あとでまとめて並列に走らせる
    let mut pending: Vec<(usize, &Linter)> = Vec::new();
    report.notes.extend(snap.excluded.iter().map(|e| format!("{}: 対象外です（{}）", e.path, e.reason)));
    for l in &linters {
        if !snap.files.iter().any(|f| l.handles(&f.path)) {
            continue;
        }
        let (id, title) = (l.id(), l.title());
        let push = |report: &mut Report, status: &str, reason: Option<String>| {
            report.tools.push(ToolStatus { id: id.clone(), title: title.clone(), status: status.into(), reason });
        };
        match l {
            Linter::Builtin(t) => {
                if !t.applies(root) {
                    push(&mut report, "skipped", Some(format!("このリポジトリで使う形になっていません。使うには: {}", t.install_hint())));
                    continue;
                }
                if !t.installed(root) {
                    push(&mut report, "skipped", Some(format!("入っていません。入れ方: {}", t.install_hint())));
                    continue;
                }
                if t.runs_repo_code() && !trusted {
                    push(&mut report, "skipped", Some("このリポジトリのコードを動かすので、許可が無く、実行していません（`mrlint trust` で許可）".to_string()));
                    continue;
                }
            }
            Linter::Custom(c) => {
                if !c.available(root) {
                    let hint = c.missing(root).map(|m| format!("入っていません。入れ方: {}", m.hint)).unwrap_or_else(|| "このリポジトリでは使えません（実行ファイルが無い、または `detect` の目印が無い）".to_string());
                    push(&mut report, "skipped", Some(hint));
                    continue;
                }
            }
        }
        push(&mut report, "ran", None); // 仮。失敗したら、下で書き換える
        pending.push((report.tools.len() - 1, l));
    }
    let results: Vec<Result<ToolRun, String>> = std::thread::scope(|s| {
        let handles: Vec<_> = pending.iter().map(|(_, l)| { let l = *l; s.spawn(move || run_linter(l, snap, limits)) }).collect();
        handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("実行中に異常終了しました（パニック）".to_string()))).collect()
    });
    for ((i, _), res) in pending.iter().zip(results) {
        match res {
            Ok(run) => {
                let title = report.tools[*i].title.clone();
                report.findings.extend(run.findings);
                report.excluded_untouched_lines += run.dropped;
                report.notes.extend(run.notes.into_iter().map(|n| format!("{title}: {n}")));
            }
            Err(e) => {
                report.tools[*i].status = "failed".into();
                report.tools[*i].reason = Some(e);
            }
        }
    }
    report.findings.sort_by(|a, b| (&a.file, a.line, &a.rule).cmp(&(&b.file, b.line, &b.rule)));
    if report.tools.is_empty() {
        if snap.files.is_empty() && snap.unhandled == 0 {
            report.notes.push("変更したファイルがありません（作業ツリーが、HEAD と同じです）".into());
        } else {
            let exts: Vec<String> = Tool::ALL.iter().map(|t| format!("{}（{}）", t.title(), t.lang())).collect();
            report.notes.push(format!("差分に、linter が見るファイルがありません（見るのは: {}。`linters.json` で足した linter も含む）", exts.join("、")));
        }
    }
    report
}

/// 1 つの linter を走らせて、変更した行への指摘だけを返す。
fn run_linter(linter: &Linter, snap: &Snapshot, limits: &LintLimits) -> Result<ToolRun, String> {
    let root = Path::new(&snap.repo);
    let mut files: Vec<String> = snap.files.iter().map(|f| f.path.clone()).filter(|p| linter.handles(p)).collect();
    if files.is_empty() {
        return Err(format!("差分に {} の対象ファイルがありません（{}）", linter.title(), linter.exts()));
    }
    let mut notes = Vec::new();
    if files.len() > limits.max_files {
        notes.push(format!("対象が {} ファイルあるので、先頭の {} ファイルだけ実行しました", files.len(), limits.max_files));
        files.truncate(limits.max_files);
    }
    let Collected { issues, notes: read_notes, stderr, .. } = if matches!(linter, Linter::Builtin(Tool::Clippy)) {
        collect_clippy(root, &files, limits)?
    } else {
        let inv = linter.invocation(root, &files)?;
        let ex = exec(&inv, limits.timeout)?;
        let (issues, read_notes) = linter.read(&ex, root)?;
        Collected { head: String::new(), issues, notes: read_notes, raw: ex.stdout, stderr: ex.stderr }
    };
    notes.extend(read_notes);
    let changed = changed_lines(&snap.files);
    let (findings, dropped) = to_findings_titled(&linter.title(), issues, &changed);
    if dropped > 0 {
        notes.push(format!("変更していない行への指摘 {dropped} 件は除外しました（今回の差分で追加・変更した行だけを対象にしています）"));
    }
    let err_lines = stderr_lines(&stderr);
    if !err_lines.is_empty() {
        notes.push(format!("標準エラー: {}", err_lines.into_iter().take(3).collect::<Vec<_>>().join(" / ")));
    }
    Ok(ToolRun { findings, dropped, notes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::FileDiff;

    fn fd(path: &str, text: &str) -> FileDiff {
        FileDiff { path: path.into(), text: text.into() }
    }

    const PY_DIFF: &str = "diff --git a/app.py b/app.py\n--- a/app.py\n+++ b/app.py\n@@ -1,3 +1,5 @@\n import sys\n+import os\n+import json\n def f():\n-    return 1\n+    return sys.argv\n";

    #[test]
    fn ids_roundtrip_and_extension_filter() {
        for t in Tool::ALL {
            assert_eq!(Tool::from_id(t.id()), Some(t));
        }
        assert_eq!(Tool::from_id("security"), None);
        assert!(Tool::Eslint.handles("src/a.tsx") && !Tool::Eslint.handles("a.py"));
        assert!(Tool::Ruff.handles("pkg/x.py") && !Tool::Ruff.handles("x.pyc"));
        assert!(Tool::Clippy.handles("src/lib.rs") && !Tool::Clippy.handles("Cargo.toml"));
        assert!(!Tool::Ruff.handles("Makefile"));
    }

    #[test]
    fn changed_lines_uses_new_side_numbers_and_ignores_removed_and_headers() {
        let c = changed_lines(&[fd("app.py", PY_DIFF)]);
        let m = &c["app.py"];
        assert_eq!(m.get(&2).map(String::as_str), Some("import os"));
        assert_eq!(m.get(&3).map(String::as_str), Some("import json"));
        assert_eq!(m.get(&5).map(String::as_str), Some("    return sys.argv"));
        assert_eq!(m.len(), 3, "変更の無い行（import sys・def f）と、消した行は含めない");
    }

    #[test]
    fn changed_lines_handles_multiple_hunks_new_files_and_plusplus_content() {
        let two = "diff --git a/a.js b/a.js\n--- a/a.js\n+++ b/a.js\n@@ -1,2 +1,2 @@\n a\n-b\n+B\n@@ -50,2 +50,3 @@\n x\n+++counter;\n y\n";
        let m = &changed_lines(&[fd("a.js", two)])["a.js"];
        assert_eq!(m.keys().copied().collect::<Vec<_>>(), vec![2, 51]);
        assert_eq!(m[&51], "++counter;", "'+' で始まる内容の行も、追加行として読む");
        let new = "diff --git a/n.rs b/n.rs\nnew file mode 100644\n--- /dev/null\n+++ b/n.rs\n@@ -0,0 +1,2 @@\n+fn a() {}\n+fn b() {}\n\\ No newline at end of file\n";
        assert_eq!(changed_lines(&[fd("n.rs", new)])["n.rs"].len(), 2);
    }

    #[test]
    fn parses_eslint_with_absolute_paths_and_null_rule() {
        let root = Path::new("/repo");
        let out = r#"[{"filePath":"/repo/src/a.js","messages":[
            {"ruleId":"no-var","severity":2,"message":"Unexpected var.","line":3,"column":1},
            {"ruleId":"semi","severity":1,"message":"Missing semicolon.","line":4,"column":9},
            {"ruleId":null,"severity":2,"message":"Parsing error: Unexpected token","line":9,"column":2},
            {"ruleId":"x","severity":1,"message":"no line"}]},
          {"filePath":"/repo/b.js","messages":[]}]"#;
        let v = parse_eslint(out, root).unwrap();
        assert_eq!(v.len(), 3, "行の無いメッセージは飛ばす");
        assert_eq!((v[0].file.as_str(), v[0].line, v[0].rule.as_str(), v[0].severity.as_str()), ("src/a.js", 3, "no-var", "high"));
        assert_eq!((v[1].rule.as_str(), v[1].severity.as_str()), ("semi", "medium"));
        assert_eq!(v[2].rule, "parse-error");
        assert!(parse_eslint("not json", root).is_err());
        assert!(parse_eslint("{}", root).is_err());
    }

    /// 実物（SwiftLint 0.65.1・ShellCheck 0.11.0）の JSON 出力を、そのまま貼ったもの（ShellCheck の `fix` は省いた）。
    #[test]
    fn parses_real_swiftlint_and_shellcheck_json() {
        let root = Path::new("/Users/me/repo");
        let sw = r#"[
  { "character" : 16, "file" : "/Users/me/repo/a.swift", "line" : 4, "reason" : "Force tries should be avoided", "rule_id" : "force_try", "severity" : "Error", "type" : "Force Try" },
  { "character" : 1, "file" : "/Users/me/repo/b.swift", "line" : 9, "reason" : "Line should be 120 characters or less", "rule_id" : "line_length", "severity" : "Warning", "type" : "Line Length" },
  { "character" : null, "file" : "/Users/me/repo/b.swift", "line" : null, "reason" : "File should contain 400 lines or less", "rule_id" : "file_length", "severity" : "Warning", "type" : "File Length" }
]"#;
        let v = parse_swiftlint(sw, root).unwrap();
        let got: Vec<_> = v.iter().map(|i| (i.file.as_str(), i.line, i.rule.as_str(), i.severity.as_str())).collect();
        assert_eq!(got, [("a.swift", 4, "force_try", "high"), ("b.swift", 9, "line_length", "medium")], "行の無い指摘は読まない");
        assert_eq!(v[0].message, "Force tries should be avoided");
        assert!(parse_swiftlint("[\n\n]", root).unwrap().is_empty(), "指摘なしは空の配列");
        assert!(parse_swiftlint("Error: nope", root).unwrap_err().contains("JSON として読めない"));

        let sc = r#"[{"file":"run.sh","line":4,"endLine":4,"column":1,"endColumn":8,"level":"warning","code":2164,"message":"Use 'cd ... || exit' or 'cd ... || return' in case cd fails.","fix":null},
{"file":"run.sh","line":4,"endLine":4,"column":4,"endColumn":8,"level":"info","code":2086,"message":"Double quote to prevent globbing and word splitting.","fix":null},
{"file":"run.sh","line":5,"endLine":5,"column":10,"endColumn":21,"level":"error","code":2045,"message":"Iterating over ls output is fragile. Use globs.","fix":null},
{"file":"run.sh","line":6,"column":1,"level":"style","code":2250,"message":"Prefer putting braces around variable references.","fix":null}]"#;
        let v = parse_shellcheck(sc, root).unwrap();
        let got: Vec<_> = v.iter().map(|i| (i.line, i.rule.as_str(), i.severity.as_str())).collect();
        assert_eq!(got, [(4, "SC2164", "medium"), (4, "SC2086", "low"), (5, "SC2045", "high"), (6, "SC2250", "low")]);
        assert_eq!(v[0].file, "run.sh");
        assert!(parse_shellcheck("[]", root).unwrap().is_empty());
        assert!(parse_shellcheck("", root).is_err(), "出力が空なら、読めないと言う（指摘なしにしない）");
    }

    #[test]
    fn new_tools_have_ids_titles_extensions_and_install_hints() {
        assert_eq!(Tool::from_id("lint-swiftlint"), Some(Tool::Swiftlint));
        assert_eq!(Tool::from_id("lint-shellcheck"), Some(Tool::Shellcheck));
        assert!(Tool::Swiftlint.handles("Sources/App.swift") && !Tool::Swiftlint.handles("a.swiftdoc"));
        assert!(Tool::Shellcheck.handles("run.sh") && Tool::Shellcheck.handles("x/y.bash") && !Tool::Shellcheck.handles("run.zsh"));
        for t in Tool::ALL {
            assert!(t.install_hint().contains('`'), "{:?} の入れ方が書かれていない", t);
        }
        assert!(Tool::Swiftlint.install_hint().contains("brew install swiftlint"));
        assert!(Tool::Shellcheck.install_hint().contains("brew install shellcheck"));
    }

    #[test]
    fn only_eslint_and_clippy_run_the_repos_code() {
        let code: Vec<_> = Tool::ALL.into_iter().filter(|t| t.runs_repo_code()).collect();
        assert_eq!(code, [Tool::Eslint, Tool::Clippy]);
        for t in Tool::ALL {
            assert!(!t.lang().is_empty());
        }
    }

    #[test]
    fn clippy_paths_are_made_relative_to_the_repo_even_when_cargo_toml_is_in_a_subdirectory() {
        let line = |file: &str| format!(r#"{{"reason":"compiler-message","message":{{"level":"warning","code":{{"code":"clippy::x"}},"message":"m","spans":[{{"file_name":"{file}","line_start":3,"is_primary":true}}]}}}}"#);
        let root = Path::new("/r");
        // Tauri: Cargo.toml は /r/src-tauri にある。cargo は、そこを基準にしたパスを出す
        let v = parse_clippy_in(&line("src/lib.rs"), root, Path::new("/r/src-tauri")).unwrap();
        assert_eq!(v[0].file, "src-tauri/src/lib.rs");
        // ワークスペースの根が、リポジトリの根のとき: メンバーのパスが、根から始まる
        let v = parse_clippy_in(&line("crates/a/src/lib.rs"), root, Path::new("/r")).unwrap();
        assert_eq!(v[0].file, "crates/a/src/lib.rs");
        // 絶対パスは、そのまま（リポジトリの外なら、リポジトリのパスにならない＝差分に無いので落ちる）
        assert_eq!(parse_clippy_in(&line("/r/src-tauri/src/lib.rs"), root, Path::new("/x")).unwrap()[0].file, "src-tauri/src/lib.rs");
        assert_eq!(parse_clippy_in(&line("/other/dep/src/lib.rs"), root, Path::new("/x")).unwrap()[0].file, "/other/dep/src/lib.rs");
        // 従来の呼び方（基準＝リポジトリの根）は、そのまま
        assert_eq!(parse_clippy(&line("src/main.rs"), root).unwrap()[0].file, "src/main.rs");
    }

    #[test]
    fn the_nearest_cargo_toml_decides_where_clippy_runs() {
        let dir = std::env::temp_dir().join(format!("mrcr-lint-crates-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src-tauri/src")).unwrap();
        std::fs::create_dir_all(dir.join("tools/gen/src")).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("src-tauri/Cargo.toml"), "").unwrap();
        std::fs::write(dir.join("tools/gen/Cargo.toml"), "").unwrap();
        assert_eq!(clippy_crate_dir(&dir, "src-tauri/src/lib.rs").as_deref(), Some("src-tauri"));
        assert_eq!(clippy_crate_dir(&dir, "tools/gen/src/a/b.rs").as_deref(), Some("tools/gen"), "深い場所のファイルも、近い Cargo.toml を見つける");
        assert_eq!(clippy_crate_dir(&dir, "docs/x.rs"), None, "Cargo.toml の下に無い");
        assert_eq!(clippy_crate_dir(&dir, "main.rs"), None);
        std::fs::write(dir.join("Cargo.toml"), "").unwrap();
        assert_eq!(clippy_crate_dir(&dir, "main.rs").as_deref(), Some(""), "根に Cargo.toml があれば、根");
        assert_eq!(clippy_crate_dir(&dir, "docs/x.rs").as_deref(), Some(""));
        assert_eq!(clippy_crate_dir(&dir, "src-tauri/src/lib.rs").as_deref(), Some("src-tauri"), "近いほうが勝つ");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clippy_applies_to_a_repo_whose_cargo_toml_is_only_in_a_subdirectory() {
        let dir = std::env::temp_dir().join(format!("mrcr-lint-tauri-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src-tauri")).unwrap();
        let git = |args: &[&str]| assert!(Command::new("git").arg("-C").arg(&dir).args(args).status().unwrap().success());
        git(&["init", "-q", "-b", "main"]);
        assert!(!Tool::Clippy.applies(&dir), "Cargo.toml が無い");
        std::fs::write(dir.join("src-tauri/Cargo.toml"), "").unwrap();
        assert!(Tool::Clippy.applies(&dir), "Tauri のように、src-tauri/ にだけあっても、出番がある");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_ruff_json() {
        let root = Path::new("/repo");
        let out = r#"[{"code":"F401","message":"`os` imported but unused","location":{"column":8,"row":2},"end_location":{"column":10,"row":2},"filename":"/repo/app.py","fix":null,"noqa_row":2,"url":"x"},
                      {"code":null,"message":"SyntaxError: bad","location":{"column":1,"row":7},"filename":"/repo/app.py"}]"#;
        let v = parse_ruff(out, root).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].file.as_str(), v[0].line, v[0].rule.as_str(), v[0].severity.as_str()), ("app.py", 2, "F401", "medium"));
        assert_eq!((v[1].rule.as_str(), v[1].severity.as_str()), ("syntax-error", "high"));
        assert!(parse_ruff("[]", root).unwrap().is_empty());
    }

    #[test]
    fn parses_clippy_lines_and_skips_noise() {
        let root = Path::new("/repo");
        let out = [
            r#"{"reason":"compiler-artifact","package_id":"x"}"#,
            "warning: not json at all",
            r#"{"reason":"compiler-message","message":{"level":"warning","message":"needless `return`\nmore","code":{"code":"clippy::needless_return"},"spans":[{"file_name":"src/lib.rs","line_start":3,"is_primary":false},{"file_name":"src/lib.rs","line_start":4,"is_primary":true}]}}"#,
            r#"{"reason":"compiler-message","message":{"level":"error","message":"mismatched types","code":null,"spans":[{"file_name":"src/main.rs","line_start":9,"is_primary":true}]}}"#,
            r#"{"reason":"compiler-message","message":{"level":"warning","message":"1 warning emitted","code":null,"spans":[]}}"#,
            r#"{"reason":"compiler-message","message":{"level":"note","message":"n","spans":[{"file_name":"a.rs","line_start":1,"is_primary":true}]}}"#,
            r#"{"reason":"build-finished","success":false}"#,
        ]
        .join("\n");
        let v = parse_clippy(&out, root).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].file.as_str(), v[0].line, v[0].rule.as_str(), v[0].severity.as_str()), ("src/lib.rs", 4, "clippy::needless_return", "medium"));
        assert_eq!((v[1].rule.as_str(), v[1].severity.as_str()), ("rustc", "high"));
    }

    #[test]
    fn keeps_only_issues_on_changed_lines_and_counts_the_rest() {
        let changed = changed_lines(&[fd("app.py", PY_DIFF)]);
        let issue = |line: u32, rule: &str| Issue { file: "app.py".into(), line, rule: rule.into(), severity: "medium".into(), message: format!("{rule} msg\ndetail") };
        let issues = vec![
            issue(2, "F401"),
            issue(2, "F401"), // 完全な重複は 1 件にする
            issue(2, "E401"), // 同じ行の別の規則は別の指摘
            issue(1, "F401"), // 変更していない行
            issue(40, "E501"), // 差分の外
            Issue { file: "other.py".into(), line: 1, rule: "X".into(), severity: "low".into(), message: "m".into() },
        ];
        let (f, dropped) = to_findings(Tool::Ruff, issues, &changed);
        assert_eq!(f.len(), 2);
        assert_eq!(dropped, 3);
        assert_eq!(f[0].rule.as_deref(), Some("E401"), "規則名の順に並ぶ");
        assert_eq!(f[1].rule.as_deref(), Some("F401"));
        assert_eq!(f[1].evidence, "import os", "引用は差分のその行（前後の空白は除く）");
        assert_eq!(f[1].title, "F401 msg", "見出しはメッセージの 1 行目");
        assert_eq!(f[1].detail, "Ruff F401");
        assert_eq!(f[1].line, Some(2));
    }

    #[test]
    fn availability_follows_the_repo_files() {
        let dir = std::env::temp_dir().join(format!("mrcr-lint-avail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("node_modules/.bin")).unwrap();
        assert!(!available(&dir).contains(&Tool::Eslint), "package.json が無い");
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        assert!(!available(&dir).contains(&Tool::Eslint), "eslint が入っていない");
        std::fs::write(dir.join("node_modules/.bin/eslint"), "#!/bin/sh\n").unwrap();
        assert!(available(&dir).contains(&Tool::Eslint));
        assert!(!available(&dir).contains(&Tool::Clippy), "Cargo.toml が無い");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_clippy_crash_with_no_issues_is_a_failure_not_a_clean_result() {
        let ex = |code| Exec { stdout: String::new(), stderr: "error: could not compile `x`".into(), code };
        let e = clippy_exit_check(0, &ex(Some(101))).unwrap_err();
        assert!(e.contains("何も検査できていません") && e.contains("could not compile") && e.contains("101"), "{e}");
        assert!(clippy_exit_check(0, &ex(None)).is_err(), "シグナルで終わった");
        assert!(clippy_exit_check(0, &ex(Some(0))).is_ok(), "正常終了・指摘なし");
        assert!(clippy_exit_check(2, &ex(Some(101))).is_ok(), "指摘があるなら、異常終了は deny の lint による通常の結果");
    }

    #[test]
    fn stderr_lines_drops_cargo_progress_but_keeps_real_messages() {
        let e = "[====>      ] 499/514: a, b\r[=====>     ] 500/514: c \nwarning: unused\n\n[=========>] 513/514: mrcodereview(bin)";
        assert_eq!(stderr_lines(e), vec!["warning: unused"]);
    }

    #[test]
    fn exec_times_out_and_reports_missing_programs() {
        let dir = std::env::temp_dir();
        let slow = Invocation { program: PathBuf::from("sh"), args: vec!["-c".into(), "sleep 30".into()], cwd: dir.clone() };
        let err = exec(&slow, Duration::from_millis(300)).err().unwrap();
        assert!(err.contains("中断した"), "{err}");
        let missing = Invocation { program: PathBuf::from("/nonexistent/linter"), args: vec![], cwd: dir };
        assert!(exec(&missing, Duration::from_secs(5)).err().unwrap().contains("起動できません"));
    }


    // ── run_all（偽の linter で、許可・失敗の分離・0 件を確かめる）──────────────────────

    use crate::diff::tests::Repo;
    use std::os::unix::fs::PermissionsExt;

    fn script(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// 偽の ESLint を入れたリポジトリ。走ると、`ran.marker` を作る。
    fn eslint_repo(tag: &str) -> Repo {
        let r = Repo::new(tag);
        r.write("package.json", "{}");
        r.write("eslint.config.js", "export default [];\n");
        r.write("a.js", "var a = 1;\n");
        r.commit_all("init");
        script(&r.0.join("node_modules/.bin/eslint"), &format!("echo ran > '{}'\necho '[]'", r.0.join("ran.marker").display()));
        r.write("a.js", "var a = 2;\n");
        r
    }

    #[test]
    fn a_code_running_linter_without_trust_is_skipped_with_a_reason_and_never_executed() {
        let r = eslint_repo("gate");
        let snap = crate::diff::take_worktree(&r.0).unwrap();
        let rep = run_all(&snap, &LintLimits::default(), &[], false);
        let t = rep.tools.iter().find(|t| t.id == "lint-eslint").unwrap();
        assert_eq!(t.status, "skipped");
        assert!(t.reason.as_deref().unwrap().contains("許可"), "{t:?}");
        assert!(!r.0.join("ran.marker").exists(), "許可が無いのに、実行された");
        assert_eq!(rep.ran(), 0);
        // 許可があれば、走る
        let rep = run_all(&snap, &LintLimits::default(), &[], true);
        assert_eq!(rep.tools.iter().find(|t| t.id == "lint-eslint").unwrap().status, "ran");
        assert!(r.0.join("ran.marker").exists());
    }

    fn customs(tag: &str, linters: &str) -> Vec<Custom> {
        let d = std::env::temp_dir().join(format!("mrlint-customs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(crate::linters::FILE), format!(r#"{{"linters":[{linters}]}}"#)).unwrap();
        let c = crate::linters::load(&d).unwrap();
        let _ = std::fs::remove_dir_all(&d);
        c
    }

    #[test]
    fn one_failing_linter_does_not_stop_the_others_and_its_reason_is_kept() {
        let r = Repo::new("isolate");
        r.write("a.x", "one\n");
        r.commit_all("init");
        r.write("a.x", "two\n");
        let bad = r.0.join("bin/bad");
        let good = r.0.join("bin/good");
        script(&bad, "echo boom >&2; exit 1");
        script(&good, r#"echo '{"version":"2.1.0","runs":[{"results":[{"ruleId":"R1","level":"error","message":{"text":"found it"},"locations":[{"physicalLocation":{"artifactLocation":{"uri":"a.x"},"region":{"startLine":1}}}]}]}]}'"#);
        let c = customs("isolate", &format!(
            r#"{{"id":"bad","title":"Bad","extensions":["x"],"command":["{}"],"format":"sarif"}},{{"id":"good","title":"Good","extensions":["x"],"command":["{}"],"format":"sarif"}}"#,
            bad.display(), good.display()));
        let snap = crate::diff::take_worktree_filtered(&r.0, &|p| p.ends_with(".x")).unwrap();
        let rep = run_all(&snap, &LintLimits::default(), &c, false);
        let get = |id: &str| rep.tools.iter().find(|t| t.id == id).unwrap_or_else(|| panic!("{id} が無い: {:?}", rep.tools));
        assert_eq!(get("lint-bad").status, "failed");
        assert!(get("lint-bad").reason.is_some(), "失敗の理由が残る");
        assert_eq!(get("lint-good").status, "ran");
        assert_eq!(rep.findings.len(), 1, "{:?}", rep.findings);
        assert_eq!((rep.findings[0].file.as_str(), rep.findings[0].line), ("a.x", Some(1)));
        assert!(rep.findings[0].verified && rep.findings[0].evidence == "two");
        assert_eq!(rep.ran(), 1);
    }

    #[test]
    fn a_linter_on_an_unchanged_line_is_dropped_and_counted() {
        let r = Repo::new("untouched");
        r.write("a.x", "one\nkeep\n");
        r.commit_all("init");
        r.write("a.x", "one\nchanged\n"); // 2 行目だけ変えた
        let good = r.0.join("bin/good");
        script(&good, r#"echo '{"version":"2.1.0","runs":[{"results":[{"ruleId":"R1","level":"warning","message":{"text":"m"},"locations":[{"physicalLocation":{"artifactLocation":{"uri":"a.x"},"region":{"startLine":1}}}]}]}]}'"#);
        let c = customs("untouched", &format!(r#"{{"id":"g","title":"G","extensions":["x"],"command":["{}"],"format":"sarif"}}"#, good.display()));
        let snap = crate::diff::take_worktree_filtered(&r.0, &|p| p.ends_with(".x")).unwrap();
        let rep = run_all(&snap, &LintLimits::default(), &c, false);
        assert!(rep.findings.is_empty());
        assert_eq!(rep.excluded_untouched_lines, 1);
    }

    #[test]
    fn linters_run_concurrently_so_the_total_is_the_slowest_not_the_sum() {
        let r = Repo::new("parallel");
        r.write("a.x", "one\n");
        r.commit_all("init");
        r.write("a.x", "two\n");
        let slow = |n: &str| { let p = r.0.join(format!("bin/{n}")); script(&p, "sleep 1\necho '{\"version\":\"2.1.0\",\"runs\":[{\"results\":[]}]}'"); p };
        let (a, b, c3) = (slow("a"), slow("b"), slow("c"));
        let c = customs("parallel", &format!(
            r#"{{"id":"a","title":"A","extensions":["x"],"command":["{}"],"format":"sarif"}},{{"id":"b","title":"B","extensions":["x"],"command":["{}"],"format":"sarif"}},{{"id":"c","title":"C","extensions":["x"],"command":["{}"],"format":"sarif"}}"#,
            a.display(), b.display(), c3.display()));
        let snap = crate::diff::take_worktree_filtered(&r.0, &|p| p.ends_with(".x")).unwrap();
        let t0 = std::time::Instant::now();
        let rep = run_all(&snap, &LintLimits::default(), &c, false);
        assert_eq!(rep.ran(), 3, "{:?}", rep.tools);
        assert!(t0.elapsed() < Duration::from_millis(2500), "直列なら 3 秒以上かかる: {:?}", t0.elapsed());
    }

    #[test]
    fn nothing_changed_or_nothing_to_read_is_explained_in_notes() {
        let r = Repo::new("notes");
        r.write("a.py", "x = 1\n");
        r.commit_all("init");
        let snap = crate::diff::take_worktree_filtered(&r.0, &|p| Tool::ALL.iter().any(|t| t.handles(p))).unwrap();
        let rep = run_all(&snap, &LintLimits::default(), &[], false);
        assert!(rep.tools.is_empty() && rep.notes.iter().any(|n| n.contains("変更したファイルがありません")), "{:?}", rep.notes);
        r.write("README.md", "hi\n"); // 変更はあるが、linter が見ない
        let snap = crate::diff::take_worktree_filtered(&r.0, &|p| Tool::ALL.iter().any(|t| t.handles(p))).unwrap();
        let rep = run_all(&snap, &LintLimits::default(), &[], false);
        assert!(rep.notes.iter().any(|n| n.contains("linter が見るファイルがありません")), "{:?}", rep.notes);
    }
}
