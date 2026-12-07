//! `mrlint`: 作業ツリーの未コミットの変更に linter を走らせ、変更した行への指摘だけを出す。
//!
//! 端末が無くても動く（MrConcierge などから呼べる）。対話の質問は、`trust` の確認だけで、端末が無ければ `--yes` を要求する。
//! 終了コード: 0 = 完了（指摘があっても 0）、2 = 実行できなかった（Git のリポジトリでない・設定が壊れている等）。
//! `trust --status` だけは、状態を終了コードで返す（0 = 対象なし・許可済み、1 = 未許可・変更あり、2 = 記録を読めない）。

use clap::{Parser, Subcommand};
use mrlint::fix;
use mrlint::lint::{self, LintLimits, Report};
use mrlint::trust::{self, State};
use mrlint::{diff, linters};
use serde::Serialize;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "mrlint", version, about = "作業ツリーの未コミットの変更に linter を走らせ、変更した行への指摘だけを出す")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 作業ツリーの差分（HEAD との差分・未追跡を含む）に、linter を走らせる
    Run {
        /// 対象のリポジトリ（既定: いまのディレクトリ）
        #[arg(short = 'C', long, default_value = ".")]
        repo: PathBuf,
        /// JSON で出す（MrConcierge など、他のツール向け）
        #[arg(long)]
        json: bool,
    },
    /// linter 自身の自動修正（`--fix`）を、変更したファイルに適用する（ESLint・Ruff・SwiftLint。LLM は使わない）。
    /// 書き換える前に、元の内容を退避する。`--undo` で、直近 5 回分を、新しい順に戻せる
    Fix {
        #[arg(short = 'C', long, default_value = ".")]
        repo: PathBuf,
        /// 最後の fix を元に戻す。繰り返すと、さらに前の fix を、新しい順に戻す（直近 5 回分。fix のあとに自分で編集したファイルは、上書きしない）
        #[arg(long)]
        undo: bool,
        #[arg(long)]
        json: bool,
    },
    /// コードを動かす linter（ESLint・Clippy）の許可を、確認・出す・取り消す
    Trust {
        #[arg(short = 'C', long, default_value = ".")]
        repo: PathBuf,
        /// 質問せずに、状態だけ出す（終了コード: 0 = 対象なし・許可済み、1 = 未許可・変更あり、2 = 記録を読めない）
        #[arg(long)]
        status: bool,
        /// 許可を取り消す
        #[arg(long, conflicts_with = "status")]
        revoke: bool,
        /// 確認の質問に「はい」と答える（端末が無いときは必須）
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
}

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("mrlint: {msg}");
    ExitCode::from(2)
}

#[derive(Serialize)]
struct RepoRef {
    repo: String,
}

#[derive(Serialize)]
struct RunOut<'a> {
    repo: &'a str,
    trust: &'a str,
    #[serde(flatten)]
    report: &'a Report,
}

fn print_json<T: Serialize>(v: &T) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}")));
}

/// 差分に linter を走らせて、結果にまとめる（`run` と、`fix` のあとの「残りの指摘」で共通）。
/// `cov`: 許可の対象の一覧を、すでに取ってあれば渡す（取り直さない。大きなリポジトリでは重い）。
fn lint_report(repo: &std::path::Path, dir: &std::path::Path, cov: Option<&trust::Covered>) -> Result<(String, State, Report), String> {
    let custom = linters::load(dir)?;
    let wanted = |p: &str| lint::Tool::ALL.iter().any(|t| t.handles(p)) || custom.iter().any(|c| c.handles(p));
    let snap = diff::take_worktree_filtered(repo, &wanted)?;
    let root = std::path::Path::new(&snap.repo);
    let state = match cov {
        Some(c) => trust::status_with(dir, &snap.repo, root, c),
        None => trust::status(dir, &snap.repo, root),
    };
    let mut report = lint::run_all(&snap, &LintLimits::default(), &custom, state == State::Trusted);
    if let Some(n) = linters::repo_notice(root) {
        report.notes.push(n);
    }
    match &state {
        State::Changed => report.notes.push("許可したあとで、設定ファイルの内容が変わったため、許可は取り消されています（`mrlint trust` で確認し直せます）".into()),
        State::Unreadable(e) => report.notes.push(format!("許可の記録を読めないため、許可は無いものとして扱いました: {e}")),
        _ => {}
    }
    Ok((snap.repo, state, report))
}

fn run(repo: PathBuf, json: bool) -> ExitCode {
    let dir = match mrlint::data_dir() {
        Ok(d) => d,
        Err(e) => return fail(e),
    };
    let (repo_root, state, report) = match lint_report(&repo, &dir, None) {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    let snap = RepoRef { repo: repo_root };
    if json {
        print_json(&RunOut { repo: &snap.repo, trust: state.name(), report: &report });
    } else {
        print_report(&snap.repo, &report);
    }
    // 対象はあったのに、1 つも走らなかった（未許可・未インストール・失敗）。「指摘なしで完了」と区別できるよう、エラーにする（設計書 §2）
    if !report.tools.is_empty() && report.ran() == 0 {
        return fail("対象のファイルはありますが、linter が 1 つも実行できませんでした（理由は上の一覧）");
    }
    ExitCode::SUCCESS
}

fn print_report(repo: &str, r: &Report) {
    println!("{repo}");
    for t in &r.tools {
        match &t.reason {
            Some(why) => println!("  [{}] {}: {why}", t.status, t.title),
            None => println!("  [{}] {}", t.status, t.title),
        }
    }
    if r.findings.is_empty() {
        println!("指摘: なし（変更した行への指摘）");
    } else {
        println!("指摘: {} 件", r.findings.len());
        for f in &r.findings {
            let at = f.line.map(|l| format!("{}:{l}", f.file)).unwrap_or_else(|| f.file.clone());
            println!("  {at}  [{}] {}  ({})", f.severity, f.title, f.rule.as_deref().unwrap_or("-"));
            if !f.evidence.is_empty() {
                println!("      {}", f.evidence.trim());
            }
        }
    }
    if r.excluded_untouched_lines > 0 {
        println!("除外: 変更していない行への指摘 {} 件", r.excluded_untouched_lines);
    }
    for n in &r.notes {
        println!("注: {n}");
    }
}

#[derive(Serialize)]
struct TrustOut {
    repo: String,
    state: &'static str,
    reason: Option<String>,
    covered: std::collections::BTreeMap<&'static str, Vec<String>>,
}

/// 確認の答えが「はい」か。`y`・`Y`・`yes`（前後の空白は無視）だけ。空・`n`・それ以外は、すべて「いいえ」。
fn confirmed(answer: &str) -> bool {
    matches!(answer.trim(), "y" | "Y" | "yes")
}

fn trust_cmd(repo: PathBuf, status: bool, revoke: bool, yes: bool, json: bool) -> ExitCode {
    let dir = match mrlint::data_dir() {
        Ok(d) => d,
        Err(e) => return fail(e),
    };
    // 許可は、差分ではなく、リポジトリの設定ファイルで決まる（差分は読まない）
    let top = match diff::toplevel(&repo) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let root = std::path::Path::new(&top);
    if revoke {
        return match trust::revoke(&dir, &top) {
            Ok(true) => {
                println!("許可を取り消しました: {top}");
                ExitCode::SUCCESS
            }
            Ok(false) => {
                println!("許可の記録はありません: {top}");
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        };
    }
    let cov = match trust::covered(root) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let state = trust::status_with(&dir, &top, root, &cov);
    let covered: std::collections::BTreeMap<&'static str, Vec<String>> = cov.iter().map(|(k, v)| (*k, v.iter().cloned().collect())).collect();
    if status {
        let reason = match &state {
            State::Unreadable(e) => Some(e.clone()),
            State::Changed => Some("許可したあとで、設定ファイルの内容が変わりました".into()),
            State::Untrusted => Some("許可の記録がありません".into()),
            State::NoTarget => Some("このリポジトリに、コードを動かす linter（ESLint・Clippy）の出番がありません".into()),
            State::Trusted => None,
        };
        if json {
            print_json(&TrustOut { repo: top.clone(), state: state.name(), reason, covered });
        } else {
            println!("{}: {}{}", top, state.name(), reason.map(|r| format!("（{r}）")).unwrap_or_default());
        }
        return ExitCode::from(state.exit_code() as u8);
    }
    // 許可する
    match &state {
        State::NoTarget => {
            println!("許可は要りません（このリポジトリに、コードを動かす linter の出番がありません）");
            return ExitCode::SUCCESS;
        }
        State::Trusted => {
            println!("すでに許可されています: {top}");
            return ExitCode::SUCCESS;
        }
        State::Unreadable(e) => return fail(e),
        State::Untrusted | State::Changed => {}
    }
    let fp = match trust::fingerprint_with(root, &cov) {
        Ok(Some(fp)) => fp,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => return fail(e),
    };
    eprintln!("このリポジトリで、次の linter が、リポジトリ内のコード（設定ファイルや build.rs）を実行します:\n  {top}");
    for (tool, files) in &covered {
        eprintln!("  {tool}: {}", files.join(", "));
    }
    eprintln!("許可は、上の設定ファイルの内容が変わると取り消されます。ただし、次は確かめられません（コードが安全だという保証ではありません）:\n  ・ESLint の設定が import / require する別のファイル、node_modules などの依存\n  ・Clippy の proc-macro のコード、リポジトリの外にある path 依存、リポジトリの外にある cargo の設定（親フォルダ・$CARGO_HOME）");
    if state == State::Changed {
        eprintln!("（以前に許可しましたが、設定ファイルの内容が変わっています）");
    }
    if !yes {
        if !std::io::stdin().is_terminal() {
            return fail("端末が無いため、確認できません。許可するなら `--yes` を付けてください");
        }
        eprint!("許可しますか？ [y/N] ");
        let _ = std::io::stderr().flush();
        let mut a = String::new();
        if std::io::stdin().read_line(&mut a).is_err() || !confirmed(&a) {
            eprintln!("許可しませんでした");
            return ExitCode::from(1);
        }
    }
    match trust::grant(&dir, &top, &fp) {
        Ok(()) => {
            if json {
                print_json(&TrustOut { repo: top.clone(), state: "trusted", reason: None, covered });
            } else {
                println!("許可しました: {top}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

#[derive(Serialize)]
struct FixOut<'a> {
    repo: &'a str,
    trust: &'a str,
    fix: &'a fix::FixReport,
    /// 直したあとに、もう一度走らせた結果（直せなかった指摘）。
    remaining: &'a Report,
}

fn fix_cmd(repo: PathBuf, undo: bool, json: bool) -> ExitCode {
    let dir = match mrlint::data_dir() {
        Ok(d) => d,
        Err(e) => return fail(e),
    };
    let top = match diff::toplevel(&repo) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let root = std::path::Path::new(&top);
    if undo {
        return match fix::undo(&dir, &top, root) {
            Err(e) => fail(e),
            Ok(None) => {
                println!("戻せる fix の退避がありません: {top}");
                ExitCode::SUCCESS
            }
            Ok(Some(u)) => {
                if json {
                    print_json(&u);
                } else {
                    for f in &u.restored {
                        println!("戻しました: {f}");
                    }
                    for c in &u.conflicts {
                        println!("戻していません: {}（{}）", c.file, c.reason);
                    }
                    if u.older > 0 && u.blocked {
                        println!("さらに前の fix が {} 回分ありますが、この回で戻せなかったファイルが残っている間は、前の回に進めません", u.older);
                    } else if u.older > 0 {
                        println!("さらに前の fix が {} 回分、戻せます（もう一度 mrlint fix --undo）", u.older);
                    }
                }
                // 戻せなかったファイルがあれば 1（0 = すべて戻した）
                ExitCode::from(u8::from(!u.conflicts.is_empty()))
            }
        };
    }
    let snap = match diff::take_worktree_filtered(&repo, &|p| fix::FIXABLE.iter().any(|t| t.handles(p))) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let cov = match trust::covered(root) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let state = trust::status_with(&dir, &snap.repo, root, &cov);
    let protected: std::collections::BTreeSet<String> = cov.values().flatten().cloned().collect();
    let report = match fix::run_fix(&snap, &dir, &LintLimits::default(), state == State::Trusted, &protected) {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    // 直したあとの状態で、もう一度走らせる（直せなかった指摘を出す）
    let (_, rstate, remaining) = match lint_report(&repo, &dir, Some(&cov)) {
        Ok(r) => r,
        Err(e) => return fail(format!("自動修正は終わりましたが、そのあとの検査に失敗しました: {e}")),
    };
    if json {
        print_json(&FixOut { repo: &top, trust: rstate.name(), fix: &report, remaining: &remaining });
    } else {
        println!("{top}");
        for t in &report.tools {
            match &t.reason {
                Some(why) => println!("  [{}] {}: {why}", t.status, t.title),
                None => println!("  [{}] {}", t.status, t.title),
            }
        }
        if report.changed.is_empty() {
            println!("書き換えたファイル: なし");
        } else {
            println!("書き換えたファイル: {} 件", report.changed.len());
            for f in &report.changed {
                println!("  {f}");
            }
        }
        for o in &report.outside_diff {
            let at: Vec<String> = o.lines.iter().map(|n| n.to_string()).collect();
            println!("注意: {} は、あなたが変更していない行も {} 行 書き換わりました（元の行: {}）", o.file, o.count, at.join(", "));
        }
        for n in &report.notes {
            println!("注: {n}");
        }
        if report.undo_saved {
            println!("元に戻すには: mrlint fix --undo");
        }
        println!("--- 直したあとの検査 ---");
        print_report(&top, &remaining);
    }
    // 自動修正できるファイルがあったのに、どの linter も実行できなかった
    if !report.tools.is_empty() && report.ran() == 0 {
        return fail("自動修正できるファイルはありますが、linter が 1 つも実行できませんでした（理由は上の一覧）");
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    match Cli::parse().cmd {
        Cmd::Run { repo, json } => run(repo, json),
        Cmd::Fix { repo, undo, json } => fix_cmd(repo, undo, json),
        Cmd::Trust { repo, status, revoke, yes, json } => trust_cmd(repo, status, revoke, yes, json),
    }
}

#[cfg(test)]
mod tests {
    use super::confirmed;

    #[test]
    fn only_y_and_yes_confirm_a_grant() {
        for yes in ["y", "Y", "yes", " y\n", "yes\r\n"] {
            assert!(confirmed(yes), "{yes:?}");
        }
        for no in ["", "\n", "n", "N", "no", "yes please", "ye", "Yes", "ok"] {
            assert!(!confirmed(no), "{no:?} を「はい」と読んだ");
        }
    }
}
