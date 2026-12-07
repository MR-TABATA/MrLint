//! `mrlint`: 作業ツリーの未コミットの変更に linter を走らせ、変更した行への指摘だけを出す。
//!
//! 端末が無くても動く（MrConcierge などから呼べる）。対話の質問は、`trust` の確認だけで、端末が無ければ `--yes` を要求する。
//! 終了コード: 0 = 完了（指摘があっても 0）、2 = 実行できなかった（Git のリポジトリでない・設定が壊れている等）。
//! `trust --status` だけは、状態を終了コードで返す（0 = 対象なし・許可済み、1 = 未許可・変更あり、2 = 記録を読めない）。

use clap::{Parser, Subcommand};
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
struct RunOut<'a> {
    repo: &'a str,
    trust: &'a str,
    #[serde(flatten)]
    report: &'a Report,
}

fn print_json<T: Serialize>(v: &T) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}")));
}

fn run(repo: PathBuf, json: bool) -> ExitCode {
    let dir = match mrlint::data_dir() {
        Ok(d) => d,
        Err(e) => return fail(e),
    };
    let custom = match linters::load(&dir) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let wanted = |p: &str| lint::Tool::ALL.iter().any(|t| t.handles(p)) || custom.iter().any(|c| c.handles(p));
    let snap = match diff::take_worktree_filtered(&repo, &wanted) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let root = std::path::Path::new(&snap.repo);
    let state = trust::status(&dir, &snap.repo, root);
    let mut report = lint::run_all(&snap, &LintLimits::default(), &custom, state == State::Trusted);
    if let Some(n) = linters::repo_notice(root) {
        report.notes.push(n);
    }
    match &state {
        State::Changed => report.notes.push("許可したあとで、設定ファイルの内容が変わったため、許可は取り消されています（`mrlint trust` で確認し直せます）".into()),
        State::Unreadable(e) => report.notes.push(format!("許可の記録を読めないため、許可は無いものとして扱いました: {e}")),
        _ => {}
    }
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
    let state = trust::status(&dir, &top, root);
    let covered: std::collections::BTreeMap<&'static str, Vec<String>> = match trust::covered(root) {
        Ok(c) => c.into_iter().map(|(k, v)| (k, v.into_iter().collect())).collect(),
        Err(e) => return fail(e),
    };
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
    let fp = match trust::fingerprint(root) {
        Ok(Some(fp)) => fp,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => return fail(e),
    };
    eprintln!("このリポジトリで、次の linter が、リポジトリ内のコード（設定ファイルや build.rs）を実行します:\n  {top}");
    for (tool, files) in &covered {
        eprintln!("  {tool}: {}", files.join(", "));
    }
    eprintln!("許可は、上の設定ファイルの内容が変わると取り消されます。ただし、次は確かめられません（コードが安全だという保証ではありません）:\n  ・ESLint の設定が import / require する別のファイル、node_modules などの依存\n  ・Clippy の proc-macro のコード、リポジトリの外にある path 依存");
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
        if std::io::stdin().read_line(&mut a).is_err() || !matches!(a.trim(), "y" | "Y" | "yes") {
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

fn main() -> ExitCode {
    match Cli::parse().cmd {
        Cmd::Run { repo, json } => run(repo, json),
        Cmd::Trust { repo, status, revoke, yes, json } => trust_cmd(repo, status, revoke, yes, json),
    }
}
