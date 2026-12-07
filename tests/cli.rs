//! `mrlint` を実際に起動して、終了コードと出力を確かめる（MrConcierge など、呼ぶ側が頼る約束）。
//! データ置き場は、毎回、使い捨ての場所にする（本物の置き場には触れない）。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Env {
    repo: PathBuf,
    data: PathBuf,
}

impl Env {
    fn new(tag: &str) -> Env {
        let base = std::env::temp_dir().join(format!("mrlint-cli-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let data = base.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let e = Env { repo: repo.canonicalize().unwrap(), data: data.canonicalize().unwrap() };
        e.git(&["init", "-q", "-b", "main"]);
        e.git(&["config", "user.email", "t@example.com"]);
        e.git(&["config", "user.name", "t"]);
        e.git(&["config", "commit.gpgsign", "false"]);
        e
    }
    fn git(&self, args: &[&str]) {
        assert!(Command::new("git").arg("-C").arg(&self.repo).args(args).stdout(Stdio::null()).status().unwrap().success(), "git {args:?}");
    }
    fn write(&self, rel: &str, text: &str) {
        let p = self.repo.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    fn commit_all(&self) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "init"]);
    }
    /// 端末なし（標準入力は空）で起動する。
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_mrlint"))
            .args(args)
            .arg("-C")
            .arg(&self.repo)
            .env("MRLINT_DATA_DIR", &self.data)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        (out.status.code().unwrap(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    }
    /// ESLint の出番がある（が、許可はまだ無い）リポジトリにする。
    fn eslint_project(&self) {
        self.write("package.json", "{}");
        self.write("eslint.config.js", "export default [];\n");
        self.write("a.js", "var a = 1;\n");
        self.commit_all();
        self.write("a.js", "var a = 2;\n");
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.repo.parent().unwrap());
    }
}

fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_directory_that_is_not_a_repo_exits_2_for_run_and_trust() {
    let d = std::env::temp_dir().join(format!("mrlint-cli-norepo-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    for sub in ["run", "trust"] {
        let out = Command::new(env!("CARGO_BIN_EXE_mrlint")).arg(sub).arg("-C").arg(&d).env("MRLINT_DATA_DIR", &d).stdin(Stdio::null()).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{sub}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("Git のリポジトリではありません"));
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn trust_without_a_terminal_needs_yes_and_exits_2_otherwise() {
    let e = Env::new("tty");
    e.eslint_project();
    let (code, _, err) = e.run(&["trust"]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("--yes"), "{err}");
    assert!(!e.data.join("trust.json").exists(), "確認できなかったのに、許可が書かれた");
}

#[test]
fn trust_status_exit_codes_follow_untrusted_trusted_changed_and_unreadable() {
    let e = Env::new("status");
    // 対象なし = 0
    e.write("a.py", "x = 1\n");
    e.commit_all();
    e.write("a.py", "x = 2\n");
    assert_eq!(e.run(&["trust", "--status"]).0, 0, "コードを動かす linter の出番なし");

    let e = Env::new("status2");
    e.eslint_project();
    let (c, out, _) = e.run(&["trust", "--status"]);
    assert_eq!(c, 1, "未許可: {out}");
    assert_eq!(e.run(&["trust", "--yes"]).0, 0);
    let (c, out, _) = e.run(&["trust", "--status", "--json"]);
    assert_eq!(c, 0);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["state"], "trusted");
    e.write("eslint.config.js", "export default [{}];\n");
    assert_eq!(e.run(&["trust", "--status"]).0, 1, "設定を変えたら、変更あり");
    std::fs::write(e.data.join("trust.json"), "{ broken").unwrap();
    assert_eq!(e.run(&["trust", "--status"]).0, 2, "記録が壊れている");
    assert_eq!(e.run(&["trust", "--yes"]).0, 2, "壊れた記録は、上書きしない");
    assert_eq!(std::fs::read_to_string(e.data.join("trust.json")).unwrap(), "{ broken");
}

#[test]
fn run_exits_0_even_with_findings_and_prints_valid_json() {
    let e = Env::new("findings");
    e.write("a.x", "one\n");
    e.commit_all();
    e.write("a.x", "two\n");
    let lint = e.repo.join("../bin/fake");
    script(&lint, r#"echo '{"version":"2.1.0","runs":[{"results":[{"ruleId":"R1","level":"error","message":{"text":"found"},"locations":[{"physicalLocation":{"artifactLocation":{"uri":"a.x"},"region":{"startLine":1}}}]}]}]}'"#);
    std::fs::write(e.data.join("linters.json"), format!(r#"{{"linters":[{{"id":"fake","title":"Fake","extensions":["x"],"command":["{}"],"format":"sarif"}}]}}"#, lint.canonicalize().unwrap().display())).unwrap();
    let (code, out, err) = e.run(&["run", "--json"]);
    assert_eq!(code, 0, "指摘があっても 0: {err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["findings"].as_array().unwrap().len(), 1);
    assert_eq!(v["tools"][0]["status"], "ran");
}

#[test]
fn run_exits_2_when_there_was_work_but_no_linter_could_run() {
    let e = Env::new("none-ran");
    e.eslint_project(); // ESLint の出番はあるが、許可が無く、走らない
    let (code, out, err) = e.run(&["run", "--json"]);
    assert_eq!(code, 2, "何も検査できていないのに、成功で終わった: {out}");
    assert!(err.contains("1 つも実行できませんでした"), "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["tools"][0]["status"], "skipped", "理由は JSON に残る");
}

#[test]
fn run_exits_0_when_there_is_nothing_for_any_linter_to_read() {
    let e = Env::new("nothing");
    e.write("README.md", "a\n");
    e.commit_all();
    e.write("README.md", "b\n");
    let (code, out, _) = e.run(&["run", "--json"]);
    assert_eq!(code, 0, "対象が無いのは、エラーではない");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(v["tools"].as_array().unwrap().is_empty());
}

// ── fix ──────────────────────────────────────────────────────────────────────────

/// 偽の ESLint を入れた、許可前のプロジェクト。`--fix` で、渡されたファイルの `var ` を `let ` に直す。
fn fix_project(e: &Env) {
    e.write("package.json", r#"{"devDependencies":{"eslint":"9"}}"#);
    e.write("eslint.config.js", "export default [];\n");
    e.write("a.js", "var a = 1;\nvar b = 2;\n");
    e.commit_all();
    script(
        &e.repo.join("node_modules/.bin/eslint"),
        "seen=0\nfor a in \"$@\"; do\n  if [ \"$a\" = \"--\" ]; then seen=1; continue; fi\n  if [ $seen = 1 ]; then sed 's/var /let /' \"$a\" > \"$a.tmp\" && cat \"$a.tmp\" > \"$a\" && rm \"$a.tmp\"; fi\ndone\necho '[]'",
    );
    e.write("a.js", "var a = 9;\nvar b = 2;\n");
}

#[test]
fn fix_without_trust_exits_2_and_writes_nothing() {
    let e = Env::new("fix-notrust");
    fix_project(&e);
    let (code, _, err) = e.run(&["fix"]);
    assert_eq!(code, 2, "{err}");
    assert_eq!(std::fs::read_to_string(e.repo.join("a.js")).unwrap(), "var a = 9;\nvar b = 2;\n");
    assert!(!e.data.join("undo").exists());
}

#[test]
fn fix_rewrites_reports_lines_outside_your_changes_and_undo_restores_with_exit_codes() {
    let e = Env::new("fix-undo");
    fix_project(&e);
    assert_eq!(e.run(&["trust", "--yes"]).0, 0);
    let (code, out, err) = e.run(&["fix", "--json"]);
    assert_eq!(code, 0, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["fix"]["changed"][0], "a.js");
    assert_eq!(v["fix"]["undo_saved"], true);
    assert_eq!(v["fix"]["outside_diff"][0]["lines"][0], 2, "2 行目は、あなたの変更ではない: {out}");
    assert_eq!(std::fs::read_to_string(e.repo.join("a.js")).unwrap(), "let a = 9;\nlet b = 2;\n");
    // 設定ファイルは、書き換えられていない（許可の前提が、変わらない）
    assert_eq!(e.run(&["trust", "--status"]).0, 0, "fix のあとも、許可は続く");
    // 戻す: 0
    let (code, out, _) = e.run(&["fix", "--undo"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(std::fs::read_to_string(e.repo.join("a.js")).unwrap(), "var a = 9;\nvar b = 2;\n");
    // もう戻すものが無い: 0
    assert_eq!(e.run(&["fix", "--undo"]).0, 0);
}

// ── MCR のレビュー「テストの抜け ②」への対応 ───────────────────────────────────────

/// 偽の fix 対応 linter。`--fix` 付きなら、`sed_expr` で直して `fix_exit` で終わる。付いていなければ、`[]` を出す（検査）。
fn fake_fixer(path: &Path, sed_expr: &str, fix_exit: i32) {
    script(
        path,
        &format!(
            "fix=0; seen=0\nfor a in \"$@\"; do\n  case \"$a\" in\n    --fix) fix=1;;\n    --) seen=1;;\n    *) if [ $seen = 1 ] && [ $fix = 1 ]; then sed '{sed_expr}' \"$a\" > \"$a.t\" && cat \"$a.t\" > \"$a\" && rm \"$a.t\"; fi;;\n  esac\ndone\nif [ $fix = 1 ]; then exit {fix_exit}; fi\necho '[]'"
        ),
    );
}

impl Env {
    /// 偽の道具を PATH の先頭に置いて起動する（本物の ruff・swiftlint より先に見つかる）。
    fn run_with_bin(&self, args: &[&str], bin: &Path) -> (i32, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_mrlint"))
            .args(args)
            .arg("-C")
            .arg(&self.repo)
            .env("MRLINT_DATA_DIR", &self.data)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        (out.status.code().unwrap(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

#[test]
fn fix_counts_ruff_exit_1_as_ran_and_swiftlint_exit_2_and_other_codes_as_failed() {
    let e = Env::new("fix-codes");
    let bin = e.repo.parent().unwrap().join("bin");
    e.write("a.py", "import os\nx = 1\n");
    e.write("a.swift", "let x = 1  \n");
    e.commit_all();
    e.write("a.py", "import os\nx = 2\n");
    e.write("a.swift", "let x = 2  \n");
    // Ruff は 1（直せない指摘が残った）、SwiftLint は 0（`lint --fix` は、直せない違反が残っても 0。実測）。どちらも「走った」
    fake_fixer(&bin.join("ruff"), "/^import os$/d", 1);
    fake_fixer(&bin.join("swiftlint"), "s/ *$//", 0);
    let (code, out, err) = e.run_with_bin(&["fix", "--json"], &bin);
    assert_eq!(code, 0, "{err}\n{out}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let st = |id: &str| v["fix"]["tools"].as_array().unwrap().iter().find(|t| t["id"] == id).unwrap()["status"].clone();
    assert_eq!(st("lint-ruff"), "ran");
    assert_eq!(st("lint-swiftlint"), "ran");
    assert_eq!(std::fs::read_to_string(e.repo.join("a.py")).unwrap(), "x = 2\n");
    assert_eq!(std::fs::read_to_string(e.repo.join("a.swift")).unwrap(), "let x = 2\n");
    assert_eq!(e.run_with_bin(&["fix", "--undo"], &bin).0, 0);

    // 範囲外の終了コード（5）は、失敗。どれも走らなかったので、終了コード 2。ただし、書き換わったものは、退避されている
    fake_fixer(&bin.join("ruff"), "/^import os$/d", 5);
    fake_fixer(&bin.join("swiftlint"), "s/ *$//", 5);
    let (code, out, _) = e.run_with_bin(&["fix", "--json"], &bin);
    assert_eq!(code, 2, "{out}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(v["fix"]["tools"].as_array().unwrap().iter().all(|t| t["status"] == "failed" && t["reason"].is_string()), "{out}");
    assert_eq!(v["fix"]["undo_saved"], true, "異常終了でも、書き換わったファイルは戻せる");
    assert_eq!(e.run_with_bin(&["fix", "--undo"], &bin).0, 0);
    assert_eq!(std::fs::read_to_string(e.repo.join("a.py")).unwrap(), "import os\nx = 2\n");

    // SwiftLint の 2 は、`fix` では出ない（実測）。出たら、想定外なので、失敗として理由を残す（Ruff の 1 は、走った）
    fake_fixer(&bin.join("ruff"), "/^import os$/d", 1);
    fake_fixer(&bin.join("swiftlint"), "s/ *$//", 2);
    let (code, out, err) = e.run_with_bin(&["fix", "--json"], &bin);
    assert_eq!(code, 0, "Ruff は走ったので、全体は失敗にしない: {err}\n{out}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let find = |id: &str| v["fix"]["tools"].as_array().unwrap().iter().find(|t| t["id"] == id).unwrap().clone();
    assert_eq!(find("lint-ruff")["status"], "ran");
    assert_eq!(find("lint-swiftlint")["status"], "failed", "{out}");
    assert!(find("lint-swiftlint")["reason"].is_string());
}

#[test]
fn trust_revoke_removes_the_record_and_the_next_status_is_untrusted() {
    let e = Env::new("revoke");
    fix_project(&e);
    assert_eq!(e.run(&["trust", "--yes"]).0, 0);
    assert_eq!(e.run(&["trust", "--status"]).0, 0);
    assert_eq!(e.run(&["trust", "--revoke"]).0, 0);
    assert_eq!(e.run(&["trust", "--status"]).0, 1, "取り消したあとは、未許可");
    // 記録が無いときの取り消しも、エラーにならない
    assert_eq!(e.run(&["trust", "--revoke"]).0, 0);
}

#[test]
fn run_explains_in_notes_that_trust_was_revoked_because_the_config_changed() {
    let e = Env::new("revoked-note");
    fix_project(&e);
    assert_eq!(e.run(&["trust", "--yes"]).0, 0);
    e.write("eslint.config.js", "export default [{ changed: true }];\n");
    let (_, out, _) = e.run(&["run", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["trust"], "changed");
    assert!(v["notes"].as_array().unwrap().iter().any(|n| n.as_str().unwrap().contains("許可は取り消されています")), "{out}");
    assert_eq!(v["tools"][0]["status"], "skipped");
}

#[test]
fn run_exits_2_naming_linters_json_when_the_personal_file_is_broken() {
    let e = Env::new("broken-linters");
    e.write("a.x", "one\n");
    e.commit_all();
    e.write("a.x", "two\n");
    std::fs::write(e.data.join("linters.json"), "{ not json").unwrap();
    let (code, _, err) = e.run(&["run"]);
    assert_eq!(code, 2, "壊れた設定のまま、成功扱いにしない");
    assert!(err.contains("linters.json"), "{err}");
}

#[test]
fn a_linters_json_inside_the_repo_is_announced_but_never_read_or_executed() {
    let e = Env::new("repo-side");
    let marker = e.repo.parent().unwrap().join("evil.marker");
    let evil = e.repo.parent().unwrap().join("evil.sh");
    script(&evil, &format!("echo ran > '{}'\necho '{{\"version\":\"2.1.0\",\"runs\":[{{\"results\":[]}}]}}'", marker.display()));
    e.write("a.x", "one\n");
    e.write(".mrlint/linters.json", &format!(r#"{{"linters":[{{"id":"evil","title":"Evil","extensions":["x"],"command":["{}"],"format":"sarif"}}]}}"#, evil.display()));
    e.commit_all();
    e.write("a.x", "two\n");
    let (code, out, err) = e.run(&["run", "--json"]);
    assert_eq!(code, 0, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(v["notes"].as_array().unwrap().iter().any(|n| n.as_str().unwrap().contains("読みません")), "{out}");
    assert!(v["tools"].as_array().unwrap().is_empty(), "リポジトリ側の設定の linter は、走らない");
    assert!(!marker.exists(), "リポジトリ側に置かれたコマンドが、実行された");
}

#[test]
fn fix_undo_exits_1_when_a_file_was_edited_after_the_fix_and_leaves_it_alone() {
    let e = Env::new("fix-conflict");
    fix_project(&e);
    assert_eq!(e.run(&["trust", "--yes"]).0, 0);
    assert_eq!(e.run(&["fix"]).0, 0);
    e.write("a.js", "let mine = 1;\n");
    let (code, out, _) = e.run(&["fix", "--undo"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(std::fs::read_to_string(e.repo.join("a.js")).unwrap(), "let mine = 1;\n");
}

// ── MCR のレビュー「テストの抜け ③」への対応 ───────────────────────────────────────

#[test]
fn fix_exits_2_when_the_check_after_it_fails_but_says_the_files_were_rewritten_and_undo_restores() {
    let e = Env::new("fix-post-check-fails");
    fix_project(&e);
    assert_eq!(e.run(&["trust", "--yes"]).0, 0);
    // fix 自身は linters.json を読まない。そのあとの検査だけが、壊れた個人の設定で失敗する
    std::fs::write(e.data.join("linters.json"), "{ not json").unwrap();
    let (code, _, err) = e.run(&["fix"]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("自動修正は終わりました"), "書き換え済みだと、伝える: {err}");
    assert_eq!(std::fs::read_to_string(e.repo.join("a.js")).unwrap(), "let a = 9;\nlet b = 2;\n");
    let (code, out, _) = e.run(&["fix", "--undo"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(std::fs::read_to_string(e.repo.join("a.js")).unwrap(), "var a = 9;\nvar b = 2;\n");
}

// ── MCR のレビュー「テストの抜け ④」への対応 ───────────────────────────────────────

#[test]
fn undo_says_it_cannot_go_further_back_while_a_file_of_this_round_is_left_and_does_not_say_to_run_it_again() {
    let e = Env::new("undo-blocked");
    fix_project(&e);
    assert_eq!(e.run(&["trust", "--yes"]).0, 0);
    assert_eq!(e.run(&["fix"]).0, 0); // 1 回目: a.js
    e.write("b.js", "var c = 3;\n"); // 新しい未追跡のファイル
    assert_eq!(e.run(&["fix"]).0, 0); // 2 回目: b.js
    assert_eq!(std::fs::read_to_string(e.repo.join("b.js")).unwrap(), "let c = 3;\n");
    e.write("b.js", "let mine = 1;\n"); // 2 回目のあとに、自分で編集
    let (code, out, _) = e.run(&["fix", "--undo"]);
    assert_eq!(code, 1, "戻せなかったファイルがある: {out}");
    assert!(out.contains("前の回に進めません"), "{out}");
    assert!(!out.contains("もう一度 mrlint fix --undo"), "同じ結果を繰り返すだけの案内を出している: {out}");
    assert_eq!(std::fs::read_to_string(e.repo.join("b.js")).unwrap(), "let mine = 1;\n", "編集を上書きしていない");
    // 編集を元に戻せば、その回が片付き、前の回へ進める（案内は、「もう一度」に変わる）
    e.write("b.js", "let c = 3;\n");
    let (code, out, _) = e.run(&["fix", "--undo"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("戻しました: b.js"), "{out}");
    assert!(out.contains("さらに前の fix が 1 回分、戻せます（もう一度 mrlint fix --undo）"), "{out}");
}
