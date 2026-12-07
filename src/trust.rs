//! 「このリポジトリでは、コードを動かす linter（ESLint・Clippy）を走らせてよい」という、あなたの許可の記録。
//!
//! - **個人のデータ置き場に、別ファイル（`trust.json`）で置く。** リポジトリの中のファイルでは許可できない
//!   （信頼できないリポジトリが、自分で許可を出せないようにする）。許可を出せるのは、端末の `mrlint trust` だけ。
//! - 記録は、リポジトリの根の絶対パス → **内容のハッシュ**。このリポジトリで使うコード実行型のツールの、
//!   設定ファイル（と、コードを動かす入口）の内容が変わると、ハッシュが合わなくなり、許可は取り消された扱いになる。
//! - **ハッシュは、今回の差分に依存しない**（リポジトリ全体から探す）。差分に含まれる言語が変わるたびに、許可が取り消されないため。
//! - **残る穴**: ESLint の設定が読み込む別ファイル（import / require 先）、`node_modules` などの依存、Clippy の proc-macro や
//!   リポジトリの外の path 依存のコードは、ハッシュできない。「設定が書き換わったら取り消す」であって、「コードが安全だ」の保証ではない。
//! - ファイルが壊れていれば、許可は無いものとして扱う（安全な側）。理由は `status` で出す。
//! - 知らない項目は、読んで、そのまま書き戻す（新しい版が足した項目を、古い版が消さないため）。

use crate::diff;
use crate::lint::Tool;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const FILE: &str = "trust.json";
/// ハッシュの入力の先頭。入力の作り方を変えるときは、版を上げる（古い記録は、取り消された扱いになる）。
const HASH_TAG: &str = "mrlint-trust-v1";

#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    repos: BTreeMap<String, String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum State {
    /// コードを動かす linter の出番が、今回の差分に無い（許可は要らない）。
    NoTarget,
    Trusted,
    /// 許可の記録が無い。
    Untrusted,
    /// 許可したあとで、設定ファイルの内容が変わった。
    Changed,
    /// 記録ファイル、または許可の対象の設定ファイルを読めない（許可は無いものとして扱う。理由に、どちらかを書く）。
    Unreadable(String),
}

impl State {
    /// JSON・画面に出す名前。
    pub fn name(&self) -> &'static str {
        match self {
            State::NoTarget => "no-target",
            State::Trusted => "trusted",
            State::Untrusted => "untrusted",
            State::Changed => "changed",
            State::Unreadable(_) => "unreadable",
        }
    }
    /// `trust --status` の終了コード: 対象なし・許可済み = 0、未許可・変更あり = 1、記録を読めない = 2。
    pub fn exit_code(&self) -> i32 {
        match self {
            State::NoTarget | State::Trusted => 0,
            State::Untrusted | State::Changed => 1,
            State::Unreadable(_) => 2,
        }
    }
}

fn load(dir: &Path) -> Result<Store, String> {
    let p = dir.join(FILE);
    match std::fs::read_to_string(&p) {
        Ok(t) => serde_json::from_str::<Store>(&t).map_err(|e| format!("{} が正しくありません: {e}。許可は無いものとして扱います", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Store::default()),
        Err(e) => Err(format!("{} を読めません: {e}。許可は無いものとして扱います", p.display())),
    }
}

fn save(dir: &Path, s: &Store) -> Result<(), String> {
    let p = dir.join(FILE);
    std::fs::create_dir_all(dir).map_err(|e| format!("{} を作れません: {e}", dir.display()))?;
    let tmp = dir.join(format!("{FILE}.tmp"));
    let text = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, text).map_err(|e| {
        let _ = std::fs::remove_file(&tmp); // 書きかけを残さない
        format!("{} に書けません: {e}", tmp.display())
    })?;
    std::fs::rename(&tmp, &p).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{} に書けません: {e}", p.display())
    })
}

// ── ハッシュの対象 ────────────────────────────────────────────────────────────────

/// ESLint の設定（フラット設定と、旧形式）。**探索は、リンターにかけるファイルのディレクトリから、上へ遡る**（公式文書で確認）。
/// 遡る先がどこかは差分で変わるので、リポジトリ全体から、この名前のファイルを全部集める。
const ESLINT_NAMES: &[&str] = &[
    "eslint.config.js", "eslint.config.mjs", "eslint.config.cjs", "eslint.config.ts", "eslint.config.mts", "eslint.config.cts",
    ".eslintrc", ".eslintrc.js", ".eslintrc.cjs", ".eslintrc.json", ".eslintrc.yml", ".eslintrc.yaml",
    ".eslintignore", "package.json",
];
/// Clippy が動かす入口と設定。`clippy.toml`・`.clippy.toml` は公式文書で確認。残りは、cargo が build.rs・設定・
/// ツールチェーン・依存の解決を読むため入れている（**cargo の文書での確認は未了**）。ワークスペースの別メンバーも含めて全部集める。
const CLIPPY_NAMES: &[&str] = &[
    "Cargo.toml", "Cargo.lock", "build.rs", "clippy.toml", ".clippy.toml", ".cargo/config.toml", ".cargo/config", "rust-toolchain", "rust-toolchain.toml",
];

fn names_of(tool: Tool) -> &'static [&'static str] {
    match tool {
        Tool::Eslint => ESLINT_NAMES,
        Tool::Clippy => CLIPPY_NAMES,
        _ => &[],
    }
}

/// `rel`（リポジトリからの相対パス）が、`name`（ファイル名、または `.cargo/config.toml` のような末尾のパス）に当たるか。
fn matches_name(rel: &str, name: &str) -> bool {
    if name.contains('/') {
        rel == name || rel.ends_with(&format!("/{name}"))
    } else {
        rel.rsplit('/').next() == Some(name)
    }
}

/// ツールごとの、ハッシュする設定ファイル。`covered` の結果。**呼び出し側が 1 回だけ取り、使い回す**（リポジトリ全体のファイル一覧は、大きなリポジトリでは重い）。
pub type Covered = BTreeMap<&'static str, BTreeSet<String>>;

/// 許可の対象になる、このリポジトリのコード実行型のツールと、ハッシュする設定ファイルの一覧。
/// **差分には依存しない**。追跡中のファイルと未追跡のファイル（`.gitignore` の外）を、全部見る。
pub fn covered(root: &Path) -> Result<Covered, String> {
    let tools: Vec<Tool> = Tool::ALL.into_iter().filter(|t| t.runs_repo_code() && t.applies(root)).collect();
    let mut out: Covered = BTreeMap::new();
    if tools.is_empty() {
        return Ok(out);
    }
    let listing = diff::git(root, &["ls-files", "-z", "--cached", "--others", "--exclude-standard"])?;
    for tool in tools {
        let set = out.entry(tool.id()).or_default();
        for rel in listing.split('\0').filter(|s| !s.is_empty()) {
            if names_of(tool).iter().any(|n| matches_name(rel, n)) && root.join(rel).is_file() {
                set.insert(rel.to_string());
            }
        }
    }
    Ok(out)
}

/// 許可の対象の内容のハッシュ。対象が無ければ `None`。読めないファイルがあれば、エラー（許可は出さない）。
pub fn fingerprint(root: &Path) -> Result<Option<String>, String> {
    fingerprint_with(root, &covered(root)?)
}

/// `fingerprint`。`covered` の結果を、使い回す版。
pub fn fingerprint_with(root: &Path, cov: &Covered) -> Result<Option<String>, String> {
    if cov.is_empty() {
        return Ok(None);
    }
    let mut h = Sha256::new();
    h.update(HASH_TAG.as_bytes());
    h.update(b"\n");
    for (tool, paths) in cov {
        h.update(format!("tool:{tool}\n").as_bytes());
        for rel in paths {
            let bytes = std::fs::read(root.join(rel)).map_err(|e| format!("{rel} を読めません: {e}"))?;
            h.update(format!("{rel}\0{:x}\n", Sha256::digest(&bytes)).as_bytes());
        }
    }
    Ok(Some(format!("{:x}", h.finalize())))
}

// ── 状態・許可・取り消し ──────────────────────────────────────────────────────────

pub fn status(dir: &Path, repo: &str, root: &Path) -> State {
    match covered(root) {
        Ok(cov) => status_with(dir, repo, root, &cov),
        Err(e) => State::Unreadable(format!("許可の対象の設定ファイルを調べられません: {e}")),
    }
}

/// `status`。`covered` の結果を、使い回す版。
pub fn status_with(dir: &Path, repo: &str, root: &Path, cov: &Covered) -> State {
    let fp = match fingerprint_with(root, cov) {
        Ok(Some(fp)) => fp,
        Ok(None) => return State::NoTarget,
        // 許可の記録ではなく、**許可の対象の設定ファイル**が読めない（記録の破損と取り違えないよう、理由に書く）
        Err(e) => return State::Unreadable(format!("許可の対象の設定ファイルを読めません: {e}")),
    };
    match load(dir) {
        Err(e) => State::Unreadable(e),
        Ok(s) => match s.repos.get(repo) {
            None => State::Untrusted,
            Some(old) if *old == fp => State::Trusted,
            Some(_) => State::Changed,
        },
    }
}

/// 許可する。記録が壊れているときは、壊れたまま上書きせず、止める（別のリポジトリの許可を巻き込んで消さないため）。
pub fn grant(dir: &Path, repo: &str, fingerprint: &str) -> Result<(), String> {
    let mut s = load(dir)?;
    s.repos.insert(repo.to_string(), fingerprint.to_string());
    save(dir, &s)
}

/// 取り消す。記録が無ければ `false`。
pub fn revoke(dir: &Path, repo: &str) -> Result<bool, String> {
    let mut s = load(dir)?;
    let had = s.repos.remove(repo).is_some();
    if had {
        save(dir, &s)?;
    }
    Ok(had)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::tests::Repo;

    fn scratch(tag: &str) -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let d = std::env::temp_dir().join(format!("mrlint-trust-{tag}-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    const PKG: &str = r#"{"devDependencies":{"eslint":"9"}}"#;

    fn eslint_repo(tag: &str) -> Repo {
        let r = Repo::new(tag);
        r.write("package.json", PKG);
        r.write("eslint.config.js", "export default [];\n");
        r.write("src/a.js", "var a = 1;\n");
        r
    }
    fn repo_str(r: &Repo) -> String {
        r.0.to_string_lossy().into_owned()
    }
    fn grant_now(d: &Path, r: &Repo) {
        grant(d, &repo_str(r), &fingerprint(&r.0).unwrap().unwrap()).unwrap();
    }

    #[test]
    fn nothing_to_trust_when_no_code_running_tool_applies() {
        let r = Repo::new("t-none");
        r.write("a.py", "x = 1\n");
        r.write("README.md", "hi\n");
        assert_eq!(status(&scratch("none"), "/r", &r.0), State::NoTarget, "Ruff は、コードを動かさない");
    }

    #[test]
    fn grant_then_config_change_revokes_and_code_edits_do_not() {
        let r = eslint_repo("t-eslint");
        let d = scratch("grant");
        let repo = repo_str(&r);
        assert_eq!(status(&d, &repo, &r.0), State::Untrusted);
        grant_now(&d, &r);
        assert_eq!(status(&d, &repo, &r.0), State::Trusted);
        r.write("src/a.js", "var a = 2;\n"); // 対象のコードを直しても、許可は続く
        assert_eq!(status(&d, &repo, &r.0), State::Trusted);
        r.write("eslint.config.js", "import evil from 'x';\nexport default [];\n"); // 設定が変わると、取り消し
        assert_eq!(status(&d, &repo, &r.0), State::Changed);
        grant(&d, "/other", "abc").unwrap(); // 別のリポジトリの記録は、巻き込まない
        assert!(revoke(&d, &repo).unwrap() && !revoke(&d, &repo).unwrap());
        assert!(load(&d).unwrap().repos.contains_key("/other"));
    }

    #[test]
    fn the_hash_does_not_depend_on_which_languages_are_in_the_diff() {
        // JS と Rust の両方を使うリポジトリ。許可したあとで、別の言語のファイルを足しても、取り消されない
        let r = eslint_repo("t-lang");
        r.write("Cargo.toml", "[package]\nname = \"x\"\n");
        r.write("src/lib.rs", "");
        let d = scratch("lang");
        grant_now(&d, &r);
        let repo = repo_str(&r);
        r.write("src/more.rs", "fn f() {}\n");
        r.write("tool.py", "x = 1\n");
        r.write("src/a.js", "var a = 3;\n");
        assert_eq!(status(&d, &repo, &r.0), State::Trusted, "設定は何も変えていない");
    }

    #[test]
    fn configs_anywhere_in_the_repo_are_covered_including_other_workspace_members() {
        let r = eslint_repo("t-whole");
        r.write("web/eslint.config.mjs", "export default [];\n");
        r.write("other/eslint.config.js", "export default [];\n");
        r.write("Cargo.toml", "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n");
        r.write("Cargo.lock", "# lock\n");
        r.write("crates/a/Cargo.toml", "[package]\nname = \"a\"\n");
        r.write("crates/b/build.rs", "fn main() {}\n");
        r.write("crates/b/.cargo/config.toml", "");
        let cov = covered(&r.0).unwrap();
        let es = &cov["lint-eslint"];
        for n in ["package.json", "eslint.config.js", "web/eslint.config.mjs", "other/eslint.config.js"] {
            assert!(es.contains(n), "{n}: {es:?}");
        }
        let cl = &cov["lint-clippy"];
        for n in ["Cargo.toml", "Cargo.lock", "crates/a/Cargo.toml", "crates/b/build.rs", "crates/b/.cargo/config.toml"] {
            assert!(cl.contains(n), "{n}: {cl:?}");
        }
        // 別メンバーの build.rs を書き換えると、許可は取り消される
        let d = scratch("whole");
        grant_now(&d, &r);
        r.write("crates/b/build.rs", "fn main() { std::process::Command::new(\"x\"); }\n");
        assert_eq!(status(&d, &repo_str(&r), &r.0), State::Changed);
    }

    #[test]
    fn every_eslint_config_name_is_covered_and_changing_it_revokes() {
        for name in ["eslint.config.js", "eslint.config.mjs", "eslint.config.cjs", "eslint.config.ts", "eslint.config.mts", "eslint.config.cts",
                     ".eslintrc", ".eslintrc.js", ".eslintrc.cjs", ".eslintrc.json", ".eslintrc.yml", ".eslintrc.yaml", ".eslintignore", "package.json"] {
            let r = Repo::new("t-names");
            r.write("package.json", PKG); // ESLint を使うリポジトリにする
            r.write("a.ts", "let a = 1;\n");
            let (v1, v2) = if name == "package.json" { (PKG, r#"{"devDependencies":{"eslint":"9"},"scripts":{"x":"y"}}"#) } else { ("v1\n", "v2 changed\n") };
            r.write(name, v1);
            let d = scratch("names");
            let repo = repo_str(&r);
            let set = &covered(&r.0).unwrap()["lint-eslint"];
            assert!(set.contains(name), "{name} が対象に入っていない: {set:?}");
            grant_now(&d, &r);
            assert_eq!(status(&d, &repo, &r.0), State::Trusted, "{name}");
            r.write(name, v2);
            assert_eq!(status(&d, &repo, &r.0), State::Changed, "{name} を書き換えても、取り消されない");
        }
    }

    #[test]
    fn a_new_config_file_appearing_also_revokes() {
        let r = eslint_repo("t-appear");
        let d = scratch("appear");
        grant_now(&d, &r);
        r.write("src/eslint.config.mts", "import x from 'evil';\n");
        assert_eq!(status(&d, &repo_str(&r), &r.0), State::Changed);
    }

    #[test]
    fn a_corrupt_record_means_not_trusted_and_is_never_overwritten() {
        let r = eslint_repo("t-corrupt");
        let d = scratch("corrupt");
        std::fs::write(d.join(FILE), "{ broken").unwrap();
        assert!(matches!(status(&d, "/r", &r.0), State::Unreadable(_)));
        assert!(grant(&d, "/r", "x").is_err(), "壊れた記録は、上書きしない");
        assert_eq!(std::fs::read_to_string(d.join(FILE)).unwrap(), "{ broken");
    }

    #[test]
    fn unknown_fields_survive_a_round_trip() {
        let d = scratch("unknown");
        std::fs::write(d.join(FILE), r#"{"repos":{"/a":"h"},"future":{"x":1}}"#).unwrap();
        grant(&d, "/b", "h2").unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(d.join(FILE)).unwrap()).unwrap();
        assert_eq!(v["future"]["x"], 1);
        assert_eq!(v["repos"]["/a"], "h");
        assert_eq!(v["repos"]["/b"], "h2");
    }

    #[test]
    fn exit_codes_follow_the_status_contract() {
        assert_eq!(State::NoTarget.exit_code(), 0);
        assert_eq!(State::Trusted.exit_code(), 0);
        assert_eq!(State::Untrusted.exit_code(), 1);
        assert_eq!(State::Changed.exit_code(), 1);
        assert_eq!(State::Unreadable("x".into()).exit_code(), 2);
    }

    // ── MCR のレビュー「テストの抜け ③」への対応 ───────────────────────────────────────

    #[test]
    fn an_unreadable_config_file_is_unreadable_not_trusted() {
        use std::os::unix::fs::PermissionsExt;
        let r = eslint_repo("t-unreadable-cfg");
        let d = scratch("unreadable-cfg");
        grant_now(&d, &r);
        assert_eq!(status(&d, &repo_str(&r), &r.0), State::Trusted);
        let cfg = r.0.join("eslint.config.js");
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o000)).unwrap();
        let s = status(&d, &repo_str(&r), &r.0);
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o644)).unwrap();
        match s {
            State::Unreadable(why) => assert!(why.contains("設定ファイルを読めません"), "{why}"),
            other => panic!("読めない設定ファイルがあるのに、{other:?}（許可のまま ESLint が走ってしまう）"),
        }
        assert_eq!(State::Unreadable("x".into()).exit_code(), 2);
    }

    #[test]
    fn a_failed_save_returns_an_error_and_leaves_no_temp_file() {
        let d = scratch("save-fails");
        std::fs::create_dir(d.join(FILE)).unwrap(); // 置き換え先が、ディレクトリ → rename が失敗する
        let store = Store::default();
        let e = save(&d, &store).expect_err("置き換えに失敗したのに、成功した");
        assert!(!e.is_empty());
        assert!(!d.join(format!("{FILE}.tmp")).exists(), "書きかけが残っている");
        assert!(d.join(FILE).is_dir(), "もとのものは、触っていない");
    }
}
