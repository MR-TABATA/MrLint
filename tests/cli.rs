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
