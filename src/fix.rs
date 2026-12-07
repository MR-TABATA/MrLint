//! `mrlint fix`: linter 自身の自動修正（`--fix`）を、変更したファイルに適用する。LLM は使わない。
//!
//! - 対象は、ESLint・Ruff・SwiftLint だけ。Clippy・ShellCheck は、対象外（Clippy はクレート全体を書き換える。ShellCheck は自動修正が無い）。
//! - Ruff は、安全な修正だけ（`--unsafe-fixes` は付けない）。
//! - **許可の対象の設定ファイルは、書き換えない**（設定はコードとして実行されるので、直すと許可の前提が変わる）。
//! - `--fix` は、ファイル全体を直す。あなたが変更していない行も書き換わりうるので、**書き換える前に、元の内容を退避**し、
//!   変更していない行にかかった書き換えは、数えて報告する。`undo` で戻せる（直近 `MAX_UNDO` 回分を積み、新しい順に戻る）。
//! - 戻すときは、fix のあとに自分で編集したファイルは、上書きしない（理由つきで、残す）。

use crate::diff::Snapshot;
use crate::lint::{self, Invocation, LintLimits, Tool, ToolStatus};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// 自動修正を持つ linter。
pub const FIXABLE: [Tool; 3] = [Tool::Eslint, Tool::Ruff, Tool::Swiftlint];

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Outside {
    pub file: String,
    /// あなたが変更していない行のうち、書き換わった行の数（行を足しただけの書き換えは、1 か所として数える）。
    pub count: usize,
    /// その、元のファイルでの行番号（最大 10 件）。
    pub lines: Vec<u32>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct FixReport {
    pub tools: Vec<ToolStatus>,
    /// 内容が変わったファイル。
    pub changed: Vec<String>,
    pub outside_diff: Vec<Outside>,
    /// 元の内容を退避した（`mrlint fix --undo` で戻せる）。
    pub undo_saved: bool,
    pub notes: Vec<String>,
}

impl FixReport {
    pub fn ran(&self) -> usize {
        self.tools.iter().filter(|t| t.status == "ran").count()
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    repo: String,
    saved_at: u64,
    files: Vec<Entry>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct Entry {
    path: String,
    /// 修正前・修正後の内容の SHA-256。
    before: String,
    after: String,
    /// 退避したファイル名（退避の置き場の中）。
    blob: String,
}

fn hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// 戻せる fix の回数（これを超えた古い退避は、消す）。
pub const MAX_UNDO: usize = 5;

/// 退避の回ごとの置き場（`<リポジトリの置き場>/000001`, `000002`, ...。番号が大きいほど新しい）。
fn gen_dir(dir: &Path, n: u32) -> PathBuf {
    dir.join(format!("{n:06}"))
}

/// 退避の回の番号（古い順）。記録（`manifest.json`）のあるものだけ。
/// 置き場が無いのは「退避なし」。**読めない**（権限など）のは、エラー（「退避なし」と取り違えない）。
fn generations(dir: &Path) -> Result<Vec<u32>, String> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("退避の置き場を読めません（{}）: {e}", dir.display())),
    };
    let mut v: Vec<u32> = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| format!("退避の置き場を読めません（{}）: {e}", dir.display()))?;
        if let Some(n) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) {
            if gen_dir(dir, n).join("manifest.json").is_file() {
                v.push(n);
            }
        }
    }
    v.sort_unstable();
    Ok(v)
}

/// 古い回を消して、`keep` 回分にする。消した回数を返す。
fn prune(dir: &Path, keep: usize) -> usize {
    let Ok(gens) = generations(dir) else { return 0 }; // 確定の直後に、同じ置き場を読めている。読めなければ、消さないだけ
    let drop = gens.len().saturating_sub(keep);
    for n in gens.iter().take(drop) {
        let _ = std::fs::remove_dir_all(gen_dir(dir, *n));
    }
    drop
}

/// リポジトリごとの、退避の置き場。
fn undo_dir(data: &Path, repo: &str) -> PathBuf {
    data.join("undo").join(&hex(repo.as_bytes())[..16])
}

fn fix_invocation(tool: Tool, root: &Path, files: &[String]) -> Result<Invocation, String> {
    let (program, mut args): (PathBuf, Vec<String>) = match tool {
        Tool::Eslint => (root.join("node_modules/.bin/eslint"), ["--fix", "--no-error-on-unmatched-pattern", "--"].map(String::from).to_vec()),
        // 安全な修正だけ（`--unsafe-fixes` は付けない）。`--no-cache`: リポジトリに .ruff_cache を作らない
        Tool::Ruff => (lint::on_path("ruff").ok_or("ruff が見つかりません")?, ["check", "--fix", "--fix-only", "--no-cache", "--"].map(String::from).to_vec()),
        Tool::Swiftlint => (lint::on_path("swiftlint").ok_or("swiftlint が見つかりません")?, ["lint", "--fix", "--quiet", "--"].map(String::from).to_vec()),
        _ => return Err(format!("{} に自動修正はありません", tool.title())),
    };
    args.extend(files.iter().cloned());
    Ok(Invocation { program, args, cwd: root.to_path_buf() })
}

/// 異常終了ではない終了コード。ESLint・Ruff: 0（直した・問題なし）、1（直せない指摘が残った）。2 は、設定や内部のエラー。
/// SwiftLint: 0 と 2（直せない違反が残った）。**SwiftLint の終了コードの意味は、公式文書では未確認**（実物で確かめる）。
fn ok_codes(tool: Tool) -> &'static [i32] {
    match tool {
        // SwiftLint の `lint --fix` は、直せない違反が残っても 0（実測・2026-12-07）。2 は、`lint`（検査）で error の違反があるときの終了コード
        Tool::Swiftlint => &[0],
        _ => &[0, 1],
    }
}

/// `git diff --no-index` の、`@@ -a,b +c,d @@` から、元のファイル側の範囲（開始行・行数）を取る。
fn old_ranges(diff: &str) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for l in diff.lines() {
        let Some(rest) = l.strip_prefix("@@ -") else { continue };
        let old = rest.split(' ').next().unwrap_or("");
        let (a, b) = old.split_once(',').unwrap_or((old, "1"));
        if let (Ok(a), Ok(b)) = (a.parse::<u32>(), b.parse::<u32>()) {
            out.push((a, b));
        }
    }
    out
}

/// 修正前・修正後の内容の差のうち、あなたが変更した行（`mine`・修正前の行番号）にかからない書き換えの、元の行番号。
fn outside_edits(before: &Path, after: &Path, mine: &std::collections::BTreeMap<u32, String>, all_mine: bool) -> Result<Vec<u32>, String> {
    if all_mine {
        return Ok(Vec::new()); // 新規ファイル。全行が、あなたの変更
    }
    let out = Command::new("git")
        .args(["-c", "core.fsmonitor=false", "diff", "--no-index", "--unified=0", "--no-color", "--no-ext-diff", "--"])
        .arg(before)
        .arg(after)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git を起動できません: {e}"))?;
    // 差があると終了コード 1。2 以上は、失敗
    if !matches!(out.status.code(), Some(0) | Some(1)) {
        return Err(format!("修正前後の比較に失敗しました: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let diff = String::from_utf8_lossy(&out.stdout);
    let mut lines = Vec::new();
    // かたまりの中でも、行ごとに数える（隣り合う行は、1 つのかたまりにまとまるので）
    for (a, b) in old_ranges(&diff) {
        if b == 0 {
            if !(mine.contains_key(&a) || mine.contains_key(&(a + 1))) {
                lines.push(a); // 行を足しただけ。前後どちらも、あなたの変更ではない
            }
        } else {
            lines.extend((a..a + b).filter(|n| !mine.contains_key(n)));
        }
    }
    Ok(lines)
}

/// 差分のファイルに、linter 自身の自動修正を適用する。
/// - `trusted`: コードを動かす linter（ESLint）の許可があるか。
/// - `protected`: 書き換えないファイル（許可の対象の設定ファイル）。
pub fn run_fix(snap: &Snapshot, data: &Path, limits: &LintLimits, trusted: bool, protected: &BTreeSet<String>) -> Result<FixReport, String> {
    let root = Path::new(&snap.repo);
    let mut rep = FixReport::default();
    let mut jobs: Vec<(Tool, Vec<String>)> = Vec::new();
    for tool in FIXABLE {
        let mut files: Vec<String> = snap.files.iter().map(|f| f.path.clone()).filter(|p| tool.handles(p)).collect();
        let before = files.len();
        files.retain(|p| !protected.contains(p));
        if before != files.len() {
            rep.notes.push(format!("{}: 設定ファイル（許可の対象）は、書き換えません", tool.title()));
        }
        if files.is_empty() {
            continue;
        }
        let status = |rep: &mut FixReport, st: &str, reason: Option<String>| {
            rep.tools.push(ToolStatus { id: tool.id().into(), title: tool.title().into(), status: st.into(), reason });
        };
        if !tool.applies(root) {
            status(&mut rep, "skipped", Some(format!("このリポジトリで使う形になっていません。使うには: {}", tool.install_hint())));
        } else if !tool.installed(root) {
            status(&mut rep, "skipped", Some(format!("入っていません。入れ方: {}", tool.install_hint())));
        } else if tool.runs_repo_code() && !trusted {
            status(&mut rep, "skipped", Some("このリポジトリのコードを動かすので、許可が無く、実行していません（`mrlint trust` で許可）".into()));
        } else {
            if files.len() > limits.max_files {
                rep.notes.push(format!("{}: 対象が {} ファイルあるので、先頭の {} ファイルだけ直します", tool.title(), files.len(), limits.max_files));
                files.truncate(limits.max_files);
            }
            jobs.push((tool, files));
        }
    }
    if jobs.is_empty() {
        if rep.tools.is_empty() {
            rep.notes.push("自動修正できるファイル（ESLint・Ruff・SwiftLint が見るもの）が、差分にありません".into());
        }
        return Ok(rep);
    }

    // 書き換える前に、元の内容を退避する（途中で止まっても、戻せるように）
    let dir = undo_dir(data, &snap.repo);
    let staging = dir.with_extension("new");
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|e| format!("退避の置き場を作れません（{}）: {e}", staging.display()))?;
    let all: BTreeSet<&String> = jobs.iter().flat_map(|(_, f)| f.iter()).collect();
    let mut entries: Vec<Entry> = Vec::new();
    for (i, path) in all.into_iter().enumerate() {
        let bytes = std::fs::read(root.join(path)).map_err(|e| format!("{path} を読めません（退避できないので、書き換えません）: {e}"))?;
        let blob = format!("blob-{i}");
        std::fs::write(staging.join(&blob), &bytes).map_err(|e| format!("退避に失敗しました（書き換えません）: {e}"))?;
        entries.push(Entry { path: path.clone(), before: hex(&bytes), after: String::new(), blob });
    }

    for (tool, files) in &jobs {
        let res = fix_invocation(*tool, root, files).and_then(|inv| lint::exec(&inv, limits.timeout).map(|ex| (inv, ex)));
        let (st, reason) = match res {
            Ok((_, ex)) if ex.code.is_some_and(|c| ok_codes(*tool).contains(&c)) => ("ran", None),
            Ok((_, ex)) => {
                let hint = ex.stderr.lines().take(5).collect::<Vec<_>>().join(" / ");
                ("failed", Some(format!("異常終了しました（終了コード {:?}{}）", ex.code, if hint.is_empty() { String::new() } else { format!("、stderr: {hint}") })))
            }
            Err(e) => ("failed", Some(e)),
        };
        rep.tools.push(ToolStatus { id: tool.id().into(), title: tool.title().into(), status: st.into(), reason });
    }

    // 何が変わったか（失敗した linter が、途中まで書き換えていても、ここで拾う）。
    // **ここから先は、途中で失敗しても、エラーで抜けない**: ファイルはもう書き換わっているので、退避を確定して、理由を報告に残す
    // （エラーで抜けると、書き換え済みなのに、戻す手段が無い状態になる）。
    let mine = lint::changed_lines(&snap.files);
    let new_files: BTreeSet<&str> = snap.files.iter().filter(|f| f.text.contains("\nnew file mode ")).map(|f| f.path.as_str()).collect();
    let empty = std::collections::BTreeMap::new();
    let mut changed_entries: Vec<Entry> = Vec::new();
    for mut e in entries {
        match std::fs::read(root.join(&e.path)) {
            Ok(now) => e.after = hex(&now),
            Err(err) => {
                // 読めない。変わったか分からないので、退避は残し、自動では戻さない（`undo` が、理由を出す）
                rep.notes.push(format!("{}: 修正のあとで読めないため、変わったか確認できません（{err}）。元の内容は退避してあります", e.path));
                rep.changed.push(e.path.clone());
                changed_entries.push(e); // after は空のまま
                continue;
            }
        }
        if e.after == e.before {
            let _ = std::fs::remove_file(staging.join(&e.blob));
            continue;
        }
        match outside_edits(&staging.join(&e.blob), &root.join(&e.path), mine.get(&e.path).unwrap_or(&empty), new_files.contains(e.path.as_str())) {
            Ok(lines) if !lines.is_empty() => rep.outside_diff.push(Outside { file: e.path.clone(), count: lines.len(), lines: lines.into_iter().take(10).collect() }),
            Ok(_) => {}
            Err(err) => rep.notes.push(format!("{}: 変更していない行への書き換えを数えられませんでした（{err}）", e.path)),
        }
        rep.changed.push(e.path.clone());
        changed_entries.push(e);
    }
    rep.changed.sort();
    rep.outside_diff.sort_by(|a, b| a.file.cmp(&b.file));

    if changed_entries.is_empty() {
        let _ = std::fs::remove_dir_all(&staging); // 何も変わらなかった。前回の退避は、そのまま残す
        return Ok(rep);
    }
    let manifest = Manifest { repo: snap.repo.clone(), saved_at: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0), files: changed_entries };
    // 以降のエラーは、書き換えが済んでいることと、退避の場所を、メッセージに含める
    let stuck = |what: String| format!("{what}。ファイルは書き換え済みです。元の内容は {} にあります", staging.display());
    std::fs::write(staging.join("manifest.json"), serde_json::to_string_pretty(&manifest).map_err(|e| stuck(e.to_string()))?).map_err(|e| stuck(format!("退避の記録を書けません: {e}")))?;
    std::fs::create_dir_all(&dir).map_err(|e| stuck(format!("退避の置き場を作れません: {e}")))?;
    let next = generations(&dir).map_err(stuck)?.last().copied().unwrap_or(0) + 1;
    std::fs::rename(&staging, gen_dir(&dir, next)).map_err(|e| stuck(format!("退避を確定できません: {e}")))?;
    rep.undo_saved = true;
    let dropped = prune(&dir, MAX_UNDO);
    if dropped > 0 {
        rep.notes.push(format!("古い fix の退避を {dropped} 回分消しました（戻せるのは、直近 {MAX_UNDO} 回分です）"));
    }
    Ok(rep)
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Conflict {
    pub file: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct UndoReport {
    pub restored: Vec<String>,
    pub conflicts: Vec<Conflict>,
    /// さらに前の fix の回数。
    pub older: usize,
    /// この回に、戻せなかったファイルが残っている。残っている間は、前の回に進めない。
    pub blocked: bool,
}

/// 最後の fix を、元に戻す（繰り返すと、さらに前の fix を、新しい順に戻す）。退避が無ければ `None`。fix のあとに編集したファイルは、上書きせず、`conflicts` に理由を残す。
pub fn undo(data: &Path, repo: &str, root: &Path) -> Result<Option<UndoReport>, String> {
    let base = undo_dir(data, repo);
    let gens = generations(&base)?;
    let Some(latest) = gens.last().copied() else { return Ok(None) };
    let dir = gen_dir(&base, latest);
    let text = std::fs::read_to_string(dir.join("manifest.json")).map_err(|e| format!("退避の記録を読めません（{}）: {e}", dir.display()))?;
    let mut m: Manifest = serde_json::from_str(&text).map_err(|e| format!("退避の記録が正しくありません（{}）: {e}", dir.display()))?;
    if m.repo != repo {
        return Err("退避の記録が、別のリポジトリのものです".into());
    }
    let mut rep = UndoReport { older: gens.len() - 1, ..Default::default() };
    let mut left: Vec<Entry> = Vec::new();
    for e in m.files {
        let rel = Path::new(&e.path);
        if rel.is_absolute() || rel.components().any(|c| matches!(c, std::path::Component::ParentDir)) || e.blob.contains('/') {
            return Err(format!("退避の記録に、不正なパスがあります（{}）。何も戻していません", e.path));
        }
        let full = root.join(rel);
        let conflict = |reason: &str| Conflict { file: e.path.clone(), reason: reason.into() };
        match std::fs::read(&full) {
            Err(_) => rep.conflicts.push(conflict("ファイルが無くなっています（戻していません）")),
            Ok(_) if e.after.is_empty() => rep.conflicts.push(conflict(&format!("修正のあとの状態を確認できなかったため、自動では戻していません（元の内容: {}）", dir.join(&e.blob).display()))),
            Ok(now) if hex(&now) != e.after => rep.conflicts.push(conflict("fix のあとで編集されているため、戻していません")),
            Ok(_) => match std::fs::read(dir.join(&e.blob)) {
                Ok(orig) if hex(&orig) == e.before => match std::fs::write(&full, orig) {
                    Ok(()) => {
                        rep.restored.push(e.path.clone());
                        continue;
                    }
                    Err(err) => rep.conflicts.push(conflict(&format!("書き戻せません: {err}"))),
                },
                _ => rep.conflicts.push(conflict("退避したファイルが壊れているか、無くなっています（戻していません）")),
            },
        }
        left.push(e);
    }
    if left.is_empty() {
        let _ = std::fs::remove_dir_all(&dir);
        if gens.len() == 1 {
            let _ = std::fs::remove_dir(&base); // 退避が、もう無い
        }
    } else {
        rep.blocked = true;
        m.files = left; // 戻せなかったものだけ、残す
        std::fs::write(dir.join("manifest.json"), serde_json::to_string_pretty(&m).map_err(|e| e.to_string())?).map_err(|e| format!("退避の記録を更新できません: {e}"))?;
    }
    Ok(Some(rep))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{take_worktree_filtered, tests::Repo};
    use std::os::unix::fs::PermissionsExt;

    fn scratch(tag: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let d = std::env::temp_dir().join(format!("mrlint-fix-{tag}-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 偽の ESLint。`--fix` が付いたら、渡されたファイルの `var ` を `let ` に直す。
    fn fake_eslint(r: &Repo, changes_nothing: bool) {
        let p = r.0.join("node_modules/.bin/eslint");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let body = if changes_nothing {
            "exit 0".to_string()
        } else {
            "seen=0\nfor a in \"$@\"; do\n  if [ \"$a\" = \"--\" ]; then seen=1; continue; fi\n  if [ $seen = 1 ]; then sed 's/var /let /' \"$a\" > \"$a.tmp\" && cat \"$a.tmp\" > \"$a\" && rm \"$a.tmp\"; fi\ndone\nexit 0".to_string()
        };
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// a.js の 1 行目だけ、あなたが変更した状態にする（2 行目は、あなたの変更ではない）。
    fn project(tag: &str) -> Repo {
        let r = Repo::new(tag);
        r.write("package.json", r#"{"devDependencies":{"eslint":"9"}}"#);
        r.write("eslint.config.js", "var cfg = [];\nexport default cfg;\n");
        r.write("a.js", "var a = 1;\nvar b = 2;\n");
        r.commit_all("init");
        fake_eslint(&r, false);
        r.write("a.js", "var a = 9;\nvar b = 2;\n");
        r.write("eslint.config.js", "var cfg = [];\n// edited\nexport default cfg;\n"); // 設定も、差分にある
        r
    }

    fn snap(r: &Repo) -> Snapshot {
        take_worktree_filtered(&r.0, &|p| p.ends_with(".js")).unwrap()
    }
    fn protected(r: &Repo) -> BTreeSet<String> {
        crate::trust::covered(&r.0).unwrap().into_values().flatten().collect()
    }
    fn read(r: &Repo, f: &str) -> String {
        std::fs::read_to_string(r.0.join(f)).unwrap()
    }

    #[test]
    fn fix_rewrites_the_files_saves_the_original_reports_edits_outside_your_changes_and_undo_restores() {
        let r = project("basic");
        let (d, s) = (scratch("basic"), ());
        let _ = s;
        let rep = run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).unwrap();
        assert_eq!(rep.tools.iter().map(|t| t.status.as_str()).collect::<Vec<_>>(), ["ran"], "{:?}", rep.tools);
        assert_eq!(read(&r, "a.js"), "let a = 9;\nlet b = 2;\n");
        assert_eq!(rep.changed, ["a.js"]);
        assert!(rep.undo_saved);
        // 2 行目は、あなたが変更していない行。報告に出る
        assert_eq!(rep.outside_diff, [Outside { file: "a.js".into(), count: 1, lines: vec![2] }], "{:?}", rep.outside_diff);
        // 設定ファイルは、書き換えない
        assert_eq!(read(&r, "eslint.config.js"), "var cfg = [];\n// edited\nexport default cfg;\n");
        assert!(rep.notes.iter().any(|n| n.contains("設定ファイル")));
        // 戻す
        let u = undo(&d, &r.0.to_string_lossy(), &r.0).unwrap().unwrap();
        assert_eq!(u.restored, ["a.js"]);
        assert!(u.conflicts.is_empty());
        assert_eq!(read(&r, "a.js"), "var a = 9;\nvar b = 2;\n");
        assert!(undo(&d, &r.0.to_string_lossy(), &r.0).unwrap().is_none(), "戻したあとは、退避が無い");
    }

    #[test]
    fn without_trust_a_code_running_fixer_is_skipped_and_nothing_is_written() {
        let r = project("notrust");
        let d = scratch("notrust");
        let rep = run_fix(&snap(&r), &d, &LintLimits::default(), false, &protected(&r)).unwrap();
        assert_eq!(rep.tools[0].status, "skipped");
        assert!(rep.tools[0].reason.as_deref().unwrap().contains("許可"));
        assert_eq!(read(&r, "a.js"), "var a = 9;\nvar b = 2;\n");
        assert!(!rep.undo_saved && !d.join("undo").exists());
    }

    #[test]
    fn undo_never_overwrites_edits_made_after_the_fix() {
        let r = project("conflict");
        let d = scratch("conflict");
        run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).unwrap();
        r.write("a.js", "let a = 10; // あとから編集\n");
        let u = undo(&d, &r.0.to_string_lossy(), &r.0).unwrap().unwrap();
        assert!(u.restored.is_empty());
        assert_eq!(u.conflicts.len(), 1);
        assert!(u.conflicts[0].reason.contains("編集されている"));
        assert_eq!(read(&r, "a.js"), "let a = 10; // あとから編集\n", "上書きしていない");
        // 戻せなかったものは、退避に残る
        assert!(undo(&d, &r.0.to_string_lossy(), &r.0).unwrap().is_some());
    }

    #[test]
    fn a_fix_that_changes_nothing_keeps_the_previous_undo() {
        let r = project("keep");
        let d = scratch("keep");
        let first = run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).unwrap();
        assert!(first.undo_saved);
        // 2 回目: すでに直っているので、何も変わらない
        let second = run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).unwrap();
        assert!(second.changed.is_empty() && !second.undo_saved);
        let u = undo(&d, &r.0.to_string_lossy(), &r.0).unwrap().unwrap();
        assert_eq!(u.restored, ["a.js"], "最初の fix の退避が、残っている");
        assert_eq!(read(&r, "a.js"), "var a = 9;\nvar b = 2;\n");
    }

    #[test]
    fn a_tampered_manifest_with_a_path_outside_the_repo_is_refused() {
        let r = project("tamper");
        let d = scratch("tamper");
        run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).unwrap();
        let base = undo_dir(&d, &r.0.to_string_lossy());
        let dir = gen_dir(&base, generations(&base).unwrap().last().copied().unwrap());
        let m = std::fs::read_to_string(dir.join("manifest.json")).unwrap().replace("\"a.js\"", "\"../evil.js\"");
        std::fs::write(dir.join("manifest.json"), m).unwrap();
        let e = undo(&d, &r.0.to_string_lossy(), &r.0).unwrap_err();
        assert!(e.contains("不正なパス"), "{e}");
    }

    #[test]
    fn old_ranges_reads_hunk_headers_including_pure_insertions() {
        let d = "diff --git a/x b/x\n@@ -3 +3 @@\n-a\n+b\n@@ -7,0 +8,2 @@\n+x\n+y\n@@ -10,3 +12 @@\n-1\n";
        assert_eq!(old_ranges(d), [(3, 1), (7, 0), (10, 3)]);
    }

    // ── 失敗経路・境界（MCR のレビュー「テストの抜け ②」への対応）──────────────────────

    /// 偽の ESLint。渡されたファイルの `var ` を `let ` に直したあと、`after` を実行し、`exit_code` で終わる。
    fn fake_eslint_with(r: &Repo, after: &str, exit_code: i32) {
        let p = r.0.join("node_modules/.bin/eslint");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let body = format!("seen=0\nfor a in \"$@\"; do\n  if [ \"$a\" = \"--\" ]; then seen=1; continue; fi\n  if [ $seen = 1 ]; then sed 's/var /let /' \"$a\" > \"$a.tmp\" && cat \"$a.tmp\" > \"$a\" && rm \"$a.tmp\"; {after}; fi\ndone\nexit {exit_code}");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_linter_that_crashes_after_rewriting_is_failed_but_its_changes_are_still_saved_and_undoable() {
        let r = project("crash");
        fake_eslint_with(&r, ":", 5); // 書き換えたあと、異常終了（終了コード 5）
        let d = scratch("crash");
        let rep = run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).unwrap();
        assert_eq!(rep.tools[0].status, "failed");
        assert!(rep.tools[0].reason.as_deref().unwrap().contains("異常終了"), "{:?}", rep.tools);
        assert_eq!(rep.changed, ["a.js"], "失敗しても、書き換わったファイルは拾う");
        assert!(rep.undo_saved);
        assert_eq!(read(&r, "a.js"), "let a = 9;\nlet b = 2;\n");
        let u = undo(&d, &r.0.to_string_lossy(), &r.0).unwrap().unwrap();
        assert_eq!(u.restored, ["a.js"]);
        assert_eq!(read(&r, "a.js"), "var a = 9;\nvar b = 2;\n");
    }

    #[test]
    fn a_file_that_cannot_be_backed_up_stops_everything_before_any_rewrite() {
        let r = project("nobackup");
        r.write("b.js", "var c = 1;\n");
        let d = scratch("nobackup");
        let unreadable = r.0.join("b.js");
        let s = snap(&r); // 差分を取ったあとで、読めなくする（差分を取る段階で読めないと、そこで除外される）
        assert!(s.files.iter().any(|f| f.path == "b.js"));
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        let e = run_fix(&s, &d, &LintLimits::default(), true, &protected(&r));
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644)).unwrap(); // 後始末
        let e = e.unwrap_err();
        assert!(e.contains("退避できないので、書き換えません") && e.contains("b.js"), "{e}");
        assert_eq!(read(&r, "a.js"), "var a = 9;\nvar b = 2;\n", "ほかのファイルも、書き換わっていない");
        assert!(!undo_dir(&d, &r.0.to_string_lossy()).exists(), "退避の記録も、確定していない");
    }

    #[test]
    fn a_file_unreadable_after_the_fix_is_reported_and_kept_in_the_undo_instead_of_aborting() {
        let r = project("unreadable-after");
        // 直したあと、a.js を読めなくする
        fake_eslint_with(&r, "chmod 000 \"$a\"", 0);
        let d = scratch("unreadable-after");
        let rep = run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).unwrap();
        let _ = std::fs::set_permissions(r.0.join("a.js"), std::fs::Permissions::from_mode(0o644)); // 後始末
        assert!(rep.undo_saved, "読めなくても、退避は確定する: {:?}", rep.notes);
        assert!(rep.notes.iter().any(|n| n.contains("a.js") && n.contains("確認できません")), "{:?}", rep.notes);
        let u = undo(&d, &r.0.to_string_lossy(), &r.0).unwrap().unwrap();
        assert!(u.restored.is_empty(), "確認できないものは、自動では戻さない");
        assert!(u.conflicts[0].reason.contains("確認できなかった"), "{:?}", u.conflicts);
    }

    #[test]
    fn a_new_untracked_file_is_changed_without_outside_edits_reported() {
        let r = Repo::new("newfile");
        r.write("package.json", r#"{"devDependencies":{"eslint":"9"}}"#);
        r.write("eslint.config.js", "export default [];\n");
        r.commit_all("init");
        fake_eslint(&r, false);
        r.write("new.js", "var x = 1;\nvar y = 2;\n"); // 未追跡。全行が、あなたの変更
        let d = scratch("newfile");
        let rep = run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).unwrap();
        assert_eq!(rep.changed, ["new.js"]);
        assert!(rep.outside_diff.is_empty(), "新規ファイルは、全行があなたの変更: {:?}", rep.outside_diff);
        assert_eq!(read(&r, "new.js"), "let x = 1;\nlet y = 2;\n");
    }

    fn edits(before: &str, after: &str, mine: &[u32]) -> Vec<u32> {
        let d = scratch("edits");
        std::fs::write(d.join("before"), before).unwrap();
        std::fs::write(d.join("after"), after).unwrap();
        let m: std::collections::BTreeMap<u32, String> = mine.iter().map(|n| (*n, String::new())).collect();
        let out = outside_edits(&d.join("before"), &d.join("after"), &m, false).unwrap();
        let _ = std::fs::remove_dir_all(&d);
        out
    }

    #[test]
    fn an_inserted_line_counts_as_outside_only_when_neither_neighbour_is_yours() {
        let before = "a\nb\nc\nd\ne\n";
        // 3 行目（c）の直後に足す
        let after = "a\nb\nc\nNEW\nd\ne\n";
        assert!(edits(before, after, &[3]).is_empty(), "直前の行（3）があなたの変更");
        assert!(edits(before, after, &[4]).is_empty(), "直後の行（4）があなたの変更");
        assert_eq!(edits(before, after, &[1]), [3], "離れた行を変えただけなら、範囲外");
        assert_eq!(edits(before, after, &[]), [3]);
    }

    #[test]
    fn a_rewrite_of_neighbouring_lines_is_counted_line_by_line() {
        // 2〜3 行目が 1 つのかたまりで書き換わる。2 行目だけが、あなたの変更
        assert_eq!(edits("a\nb\nc\nd\n", "a\nB\nC\nd\n", &[2]), [3]);
        assert!(edits("a\nb\nc\nd\n", "a\nB\nC\nd\n", &[2, 3]).is_empty());
    }

    #[test]
    fn fix_commands_use_the_documented_flags_and_the_exit_codes_that_still_count_as_ran() {
        let root = Path::new("/repo");
        let files = vec!["a.py".to_string()];
        if lint::on_path("ruff").is_some() {
            let i = fix_invocation(Tool::Ruff, root, &files).unwrap();
            assert_eq!(i.args, ["check", "--fix", "--fix-only", "--no-cache", "--", "a.py"], "安全な修正だけ（--unsafe-fixes なし）");
        }
        let e = fix_invocation(Tool::Eslint, root, &files).unwrap();
        assert_eq!(e.args, ["--fix", "--no-error-on-unmatched-pattern", "--", "a.py"]);
        assert!(fix_invocation(Tool::Clippy, root, &files).is_err() && fix_invocation(Tool::Shellcheck, root, &files).is_err());
        assert_eq!(ok_codes(Tool::Eslint), [0, 1]);
        assert_eq!(ok_codes(Tool::Ruff), [0, 1]);
        assert_eq!(ok_codes(Tool::Swiftlint), [0], "`lint --fix` は、直せない違反が残っても 0（実測）。2 は `lint`（検査）の終了コードで、fix では出ない");
    }

    // ── 何回分かの積み（新しい順に戻る）─────────────────────────────────────────────

    /// 偽の ESLint。渡されたファイルに、sed の式を適用する。
    fn fake_eslint_expr(r: &Repo, expr: &str) {
        let p = r.0.join("node_modules/.bin/eslint");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let body = format!("seen=0\nfor a in \"$@\"; do\n  if [ \"$a\" = \"--\" ]; then seen=1; continue; fi\n  if [ $seen = 1 ]; then sed '{expr}' \"$a\" > \"$a.tmp\" && cat \"$a.tmp\" > \"$a\" && rm \"$a.tmp\"; fi\ndone\nexit 0");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn several_fixes_are_undone_newest_first_and_each_undo_says_how_many_are_left() {
        let r = project("stack");
        let d = scratch("stack");
        let repo = r.0.to_string_lossy().into_owned();
        run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).unwrap(); // var -> let
        fake_eslint_expr(&r, "s/let /const /");
        run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).unwrap(); // let -> const
        assert_eq!(read(&r, "a.js"), "const a = 9;\nconst b = 2;\n");
        let u = undo(&d, &repo, &r.0).unwrap().unwrap();
        assert_eq!((u.restored.as_slice(), u.older), (&["a.js".to_string()][..], 1));
        assert_eq!(read(&r, "a.js"), "let a = 9;\nlet b = 2;\n", "新しい fix から、戻る");
        let u = undo(&d, &repo, &r.0).unwrap().unwrap();
        assert_eq!(u.older, 0);
        assert_eq!(read(&r, "a.js"), "var a = 9;\nvar b = 2;\n");
        assert!(undo(&d, &repo, &r.0).unwrap().is_none());
        assert!(!undo_dir(&d, &repo).exists(), "退避が無くなったら、置き場も消える");
    }

    #[test]
    fn an_edit_after_the_newest_fix_blocks_it_and_keeps_the_older_ones_for_later() {
        let r = project("stack-conflict");
        let d = scratch("stack-conflict");
        let repo = r.0.to_string_lossy().into_owned();
        run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).unwrap();
        fake_eslint_expr(&r, "s/let /const /");
        run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).unwrap();
        r.write("a.js", "const mine = 1;\n"); // 最新の fix のあとに、編集
        let u = undo(&d, &repo, &r.0).unwrap().unwrap();
        assert_eq!((u.restored.len(), u.conflicts.len(), u.older), (0, 1, 1), "{u:?}");
        assert!(u.blocked, "戻せない回がある間は、前の回に進めない（画面でも、そう案内する）");
        assert_eq!(read(&r, "a.js"), "const mine = 1;\n", "上書きしていない");
        assert_eq!(generations(&undo_dir(&d, &repo)).unwrap().len(), 2, "どの回も、消えていない");
    }

    #[test]
    fn only_the_newest_max_undo_fixes_are_kept_and_dropping_is_announced() {
        let r = project("retain");
        let d = scratch("retain");
        let repo = r.0.to_string_lossy().into_owned();
        r.write("a.js", "aa\n");
        let mut last = FixReport::default();
        for i in 0..(MAX_UNDO + 2) {
            fake_eslint_expr(&r, if i % 2 == 0 { "s/aa/bb/" } else { "s/bb/aa/" }); // 毎回、内容が変わる
            last = run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).unwrap();
            assert!(last.undo_saved, "{i}: {:?}", last.notes);
        }
        assert_eq!(generations(&undo_dir(&d, &repo)).unwrap().len(), MAX_UNDO);
        assert!(last.notes.iter().any(|n| n.contains("古い fix の退避")), "{:?}", last.notes);
        let mut n = 0;
        while undo(&d, &repo, &r.0).unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, MAX_UNDO, "戻せるのは、直近の分だけ");
    }

    #[test]
    fn prune_removes_the_oldest_generations_and_ignores_unrelated_entries() {
        let d = scratch("prune");
        for n in 1..=7u32 {
            std::fs::create_dir_all(gen_dir(&d, n)).unwrap();
            std::fs::write(gen_dir(&d, n).join("manifest.json"), "{}").unwrap();
        }
        std::fs::create_dir_all(d.join("not-a-number")).unwrap();
        std::fs::create_dir_all(d.join("000099")).unwrap(); // 記録の無い回は、数えない
        assert_eq!(prune(&d, 5), 2);
        assert_eq!(generations(&d).unwrap(), [3, 4, 5, 6, 7]);
        assert!(d.join("not-a-number").exists() && d.join("000099").exists(), "関係ないものは、触らない");
    }

    // ── MCR のレビュー「テストの抜け ③」「例外処理 ③」への対応 ─────────────────────────

    #[test]
    fn an_unreadable_undo_directory_is_an_error_not_no_backups() {
        let r = project("undo-unreadable");
        let d = scratch("undo-unreadable");
        let repo = r.0.to_string_lossy().into_owned();
        run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).unwrap();
        let base = undo_dir(&d, &repo);
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o000)).unwrap();
        let got = undo(&d, &repo, &r.0);
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o755)).unwrap();
        let e = got.expect_err("読めないのに、「退避なし」で成功した");
        assert!(e.contains("退避の置き場を読めません"), "{e}");
        assert!(undo(&d, &repo, &r.0).unwrap().is_some(), "権限を戻せば、戻せる（退避は、消えていない）");
    }

    #[test]
    fn a_failure_after_rewriting_says_the_files_are_rewritten_and_where_the_originals_are() {
        let r = project("stuck");
        let d = scratch("stuck");
        let repo = r.0.to_string_lossy().into_owned();
        // 確定の置き場（undo/<hash>）が、ふつうのファイルで塞がれている → 書き換えのあとで、確定に失敗する
        std::fs::create_dir_all(d.join("undo")).unwrap();
        std::fs::write(undo_dir(&d, &repo), "x").unwrap();
        let e = run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).expect_err("確定できないのに、成功した");
        assert!(e.contains("書き換え済み"), "{e}");
        assert!(e.contains(&undo_dir(&d, &repo).with_extension("new").display().to_string()), "元の内容の場所を案内する: {e}");
        assert_eq!(read(&r, "a.js"), "let a = 9;\nlet b = 2;\n", "書き換えは、済んでいる");
        let staged = undo_dir(&d, &repo).with_extension("new");
        assert!(std::fs::read_dir(&staged).unwrap().flatten().any(|f| f.file_name() != "manifest.json"), "案内した場所に、元の内容がある");
    }

    #[test]
    fn a_corrupted_backup_is_never_written_over_the_file_and_is_reported() {
        let r = project("corrupt-blob");
        let d = scratch("corrupt-blob");
        let repo = r.0.to_string_lossy().into_owned();
        run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).unwrap();
        let base = undo_dir(&d, &repo);
        let dir = gen_dir(&base, generations(&base).unwrap()[0]);
        for f in std::fs::read_dir(&dir).unwrap().flatten() {
            if f.file_name() != "manifest.json" {
                std::fs::write(f.path(), "BROKEN").unwrap(); // 退避の中身を、壊す
            }
        }
        let u = undo(&d, &repo, &r.0).unwrap().unwrap();
        assert!(u.restored.is_empty(), "{u:?}");
        assert!(u.conflicts.iter().any(|c| c.reason.contains("壊れて")), "{u:?}");
        assert_eq!(read(&r, "a.js"), "let a = 9;\nlet b = 2;\n", "壊れた内容を、書き戻していない");
        assert_eq!(generations(&base).unwrap().len(), 1, "退避の記録は、残る");
    }

    #[test]
    fn a_restore_that_cannot_be_written_is_reported_and_kept() {
        let r = project("restore-fails");
        let d = scratch("restore-fails");
        let repo = r.0.to_string_lossy().into_owned();
        run_fix(&snap(&r), &d, &LintLimits::default(), true, &protected(&r)).unwrap();
        let file = r.0.join("a.js");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap(); // 読めるが、書けない
        let u = undo(&d, &repo, &r.0).unwrap().unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(u.restored.is_empty() && u.conflicts.iter().any(|c| c.reason.contains("書き戻せません")), "{u:?}");
        assert!(u.blocked);
        assert_eq!(generations(&undo_dir(&d, &repo)).unwrap().len(), 1, "戻せなかったので、退避は残る");
    }
}
