//! 作業ツリーの差分を取る。`HEAD` との差分（ステージ済み・未ステージ）と、未追跡のファイル（全体が追加された行）。
//!
//! linter は、**作業ツリーにあるファイル**に走る。出力の行番号は作業ツリーのものなので、差分も作業ツリー側に揃える
//! （指定コミットやステージだけの差分では、行番号が合わない。設計書 §3）。
//!
//! `git` は、リポジトリの設定から外部コマンドが動かないよう、外部 diff・textconv・fsmonitor を切って呼ぶ。

use std::path::Path;
use std::process::{Command, Stdio};

/// 1 ファイルの差分の上限（バイト）。超えたものは、リンターにかけず、`excluded` に理由を残す。
pub const MAX_FILE_BYTES: usize = 200_000;

/// 1 ファイル分の差分（`diff --git` から次の `diff --git` の手前まで）。
#[derive(Debug, Clone, PartialEq)]
pub struct FileDiff {
    pub path: String,
    pub text: String,
}

/// リンターにかけなかったファイルと、その理由。
#[derive(Debug, Clone, PartialEq)]
pub struct Excluded {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    /// リポジトリの根（絶対パス）。
    pub repo: String,
    pub files: Vec<FileDiff>,
    pub excluded: Vec<Excluded>,
    /// 変更はあるが、linter が見ない種類のため、読まずに落としたファイルの数。
    pub unhandled: usize,
}

pub(crate) fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "core.quotepath=false", "-c", "core.fsmonitor=false"])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_LITERAL_PATHSPECS", "1") // `*` や `[` を含む名前を、パターンとして読まない
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git を起動できません: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("git {} が失敗しました: {err}", args.first().copied().unwrap_or("")));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// リポジトリの根。Git のリポジトリでなければ、理由つきのエラー。
pub fn toplevel(repo: &Path) -> Result<String, String> {
    git(repo, &["rev-parse", "--show-toplevel"])
        .map(|s| s.trim().to_string())
        .map_err(|_| format!("{} は、Git のリポジトリではありません", repo.display()))
}

/// `git diff` の出力を、ファイルごとの塊に分ける。
pub fn split_diff(diff: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut cur: Option<(String, String)> = None;
    for line in diff.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            if let Some(c) = cur.take() {
                out.push(c);
            }
            cur = Some((header_path(line.trim_end()), String::new()));
        }
        // 名前の変更は、見出し行より、この行のほうが確か（`a/old b/new` の切れ目は、空白を含む名前で決められない）
        if let (Some((path, _)), Some(to)) = (cur.as_mut(), line.trim_end().strip_prefix("rename to ")) {
            *path = to.to_string();
        }
        if let Some((_, text)) = cur.as_mut() {
            text.push_str(line);
        }
    }
    if let Some(c) = cur.take() {
        out.push(c);
    }
    out
}

/// `diff --git a/X b/X` の見出し行から、新しい側のパスを取る。
/// 名前の変更が無ければ、前後で同じパス（`a/` と `b/` の後ろが同じ）なので、「前半と後半が一致する」切れ目を探す
/// （フォルダ名に ` b/` を含んでいても、取り違えない）。見つからなければ（名前の変更など）、最後の ` b/` で切る。
fn header_path(header: &str) -> String {
    let rest = header.strip_prefix("diff --git ").unwrap_or(header);
    for (i, _) in rest.match_indices(" b/") {
        let (left, right) = (&rest[..i], &rest[i + 3..]);
        if let Some(l) = left.strip_prefix("a/") {
            if l == right {
                return right.to_string();
            }
        }
    }
    rest.rsplit_once(" b/").map(|(_, p)| p.to_string()).unwrap_or_else(|| rest.to_string())
}

/// 新規ファイルの内容を、全体が追加された行の差分（`git diff` と同じ形式）にする。`git` を起動しない。
pub fn new_file_diff(rel: &str, bytes: &[u8], executable: bool) -> String {
    let mode = if executable { "100755" } else { "100644" };
    let head = format!("diff --git a/{rel} b/{rel}\nnew file mode {mode}\n");
    // git と同じく、先頭 8000 バイトに NUL があればバイナリ
    if bytes.iter().take(8000).any(|b| *b == 0) {
        return format!("{head}Binary files /dev/null and b/{rel} differ\n");
    }
    let text = String::from_utf8_lossy(bytes);
    let ends_with_newline = text.ends_with('\n');
    let mut lines: Vec<&str> = text.split('\n').collect();
    if ends_with_newline {
        lines.pop(); // 末尾の改行の後ろの、空の要素
    }
    let range = if lines.len() == 1 { "1".to_string() } else { format!("1,{}", lines.len()) };
    let mut out = format!("{head}--- /dev/null\n+++ b/{rel}\n@@ -0,0 +{range} @@\n");
    for l in &lines {
        out.push('+');
        out.push_str(l);
        out.push('\n');
    }
    if !ends_with_newline {
        out.push_str("\\ No newline at end of file\n");
    }
    out
}

/// 未追跡ファイル 1 つを、全体が追加された行の差分にする。読む前にサイズで弾く。symlink は辿らない。
fn untracked_chunk(root: &Path, rel: &str) -> Result<Option<(String, String)>, Excluded> {
    use std::os::unix::fs::PermissionsExt;
    let skip = |reason: String| Excluded { path: rel.to_string(), reason };
    if rel.contains('\n') {
        return Err(skip("ファイル名に改行を含む".into()));
    }
    let full = root.join(rel);
    let meta = std::fs::symlink_metadata(&full).map_err(|e| skip(format!("読めない（{e}）")))?;
    if meta.file_type().is_symlink() {
        return Err(skip("シンボリックリンク（辿らない）".into()));
    }
    if meta.is_dir() {
        return Ok(None); // 入れ子の git リポジトリなど。中身は追わない
    }
    if meta.len() == 0 {
        return Err(skip("空のファイル".into()));
    }
    if meta.len() as usize > MAX_FILE_BYTES {
        return Err(skip(format!("1 ファイルの上限を超えた（{} バイト > {MAX_FILE_BYTES}）", meta.len())));
    }
    let bytes = std::fs::read(&full).map_err(|e| skip(format!("読めない（{e}）")))?;
    Ok(Some((rel.to_string(), new_file_diff(rel, &bytes, meta.permissions().mode() & 0o111 != 0))))
}

/// 作業ツリーの、`HEAD` との差分を取る（絞り込みなし）。
pub fn take_worktree(repo: &Path) -> Result<Snapshot, String> {
    take_worktree_filtered(repo, &|_| true)
}

/// 作業ツリーの、`HEAD` との差分を取る。コミットがまだ無いリポジトリは、何も無い状態との差分。
/// `keep` が false のパスは、**中身を読まずに**落とす（linter が見ない画像・ビルド出力などを、数万件読まないため）。数だけ `unhandled` に残す。
pub fn take_worktree_filtered(repo: &Path, keep: &dyn Fn(&str) -> bool) -> Result<Snapshot, String> {
    let top = toplevel(repo)?;
    let root = Path::new(&top);
    let base = if git(root, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).is_ok() {
        "HEAD".to_string()
    } else {
        git(root, &["hash-object", "-t", "tree", "/dev/null"])?.trim().to_string()
    };
    // 先に、変更したファイルの名前だけ取り、linter が見るものに絞ってから、中身の差分を取る
    // （大きな生成ファイルやロックファイルの差分を、読まないため）。名前の変更は、元の名前もあわせて渡す（変更行だけの差分にするため）
    let names = git(root, &["diff", &base, "--name-status", "-z", "--no-color", "--no-ext-diff"])?;
    let mut unhandled = 0usize;
    let mut groups: Vec<Vec<String>> = Vec::new();
    let mut toks = names.split('\0').filter(|s| !s.is_empty());
    while let Some(status) = toks.next() {
        match status.chars().next() {
            Some('D') => {
                toks.next(); // 消されたファイルは、linter にかけない
            }
            Some('R') | Some('C') => {
                let (old, new) = (toks.next(), toks.next());
                if let (Some(old), Some(new)) = (old, new) {
                    if keep(new) {
                        groups.push(vec![old.to_string(), new.to_string()]);
                    } else {
                        unhandled += 1;
                    }
                }
            }
            _ => {
                if let Some(p) = toks.next() {
                    if keep(p) {
                        groups.push(vec![p.to_string()]);
                    } else {
                        unhandled += 1;
                    }
                }
            }
        }
    }
    let mut chunks: Vec<(String, String)> = Vec::new();
    let mut batch: Vec<String> = Vec::new();
    let flush = |batch: &mut Vec<String>, chunks: &mut Vec<(String, String)>| -> Result<(), String> {
        if batch.is_empty() {
            return Ok(());
        }
        let mut args: Vec<&str> = vec!["diff", &base, "--no-color", "--no-ext-diff", "--no-textconv", "-U0", "--"];
        args.extend(batch.iter().map(String::as_str));
        chunks.extend(split_diff(&git(root, &args)?));
        batch.clear();
        Ok(())
    };
    for g in groups {
        if batch.len() + g.len() > 200 {
            flush(&mut batch, &mut chunks)?; // 引数が長くなりすぎないよう、組ごとに分けて取る
        }
        batch.extend(g);
    }
    flush(&mut batch, &mut chunks)?;
    let mut excluded: Vec<Excluded> = Vec::new();
    let untracked = git(root, &["ls-files", "-z", "--others", "--exclude-standard"])?;
    for rel in untracked.split('\0').filter(|s| !s.is_empty()) {
        if !keep(rel) {
            unhandled += 1;
            continue;
        }
        match untracked_chunk(root, rel) {
            Ok(Some(c)) => chunks.push(c),
            Ok(None) => {}
            Err(e) => excluded.push(e),
        }
    }
    let mut files = Vec::new();
    for (path, text) in chunks {
        // 消されたファイルは、リンターにかけない（存在しないファイルを渡して、失敗させない）。
        // リンクなど、通常のファイルでないものや、状態を読めないものは、理由を残す（「指摘なし」に見えないように）
        match std::fs::symlink_metadata(root.join(&path)) {
            Ok(m) if m.is_file() => {}
            Ok(_) => {
                excluded.push(Excluded { path, reason: "通常のファイルではない（リンクなど）".into() });
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                excluded.push(Excluded { path, reason: format!("状態を読めない（{e}）") });
                continue;
            }
        }
        if text.len() > MAX_FILE_BYTES {
            excluded.push(Excluded { path, reason: format!("差分が 1 ファイルの上限を超えた（{} バイト > {MAX_FILE_BYTES}）", text.len()) });
            continue;
        }
        files.push(FileDiff { path, text });
    }
    Ok(Snapshot { repo: top, files, excluded, unhandled })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    /// 使い捨ての Git リポジトリ（終わりに消す）。
    pub struct Repo(pub PathBuf);
    impl Repo {
        pub fn new(tag: &str) -> Repo {
            static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let d = std::env::temp_dir().join(format!("mrlint-repo-{tag}-{n}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            let r = Repo(d.canonicalize().unwrap());
            r.git(&["init", "-q", "-b", "main"]);
            r.git(&["config", "user.email", "t@example.com"]);
            r.git(&["config", "user.name", "t"]);
            r.git(&["config", "commit.gpgsign", "false"]);
            r
        }
        pub fn git(&self, args: &[&str]) {
            let ok = Command::new("git").arg("-C").arg(&self.0).args(args).stdout(Stdio::null()).status().unwrap().success();
            assert!(ok, "git {args:?}");
        }
        pub fn write(&self, rel: &str, text: &str) {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        pub fn commit_all(&self, msg: &str) {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "-m", msg]);
        }
    }
    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn paths(s: &Snapshot) -> Vec<&str> {
        let mut v: Vec<&str> = s.files.iter().map(|f| f.path.as_str()).collect();
        v.sort();
        v
    }

    #[test]
    fn staged_unstaged_and_untracked_changes_are_all_included() {
        let r = Repo::new("all");
        r.write("a.py", "x = 1\n");
        r.write("b.py", "y = 1\n");
        r.commit_all("init");
        r.write("a.py", "x = 2\n"); // 未ステージ
        r.write("b.py", "y = 2\n");
        r.git(&["add", "b.py"]); // ステージ済み
        r.write("c.py", "z = 3\n"); // 未追跡
        let s = take_worktree(&r.0).unwrap();
        assert_eq!(paths(&s), ["a.py", "b.py", "c.py"]);
        assert_eq!(s.repo, r.0.to_string_lossy());
        let c = s.files.iter().find(|f| f.path == "c.py").unwrap();
        assert!(c.text.contains("+z = 3"), "未追跡は、全行が追加");
    }

    #[test]
    fn a_repo_without_commits_diffs_against_nothing() {
        let r = Repo::new("nocommit");
        r.write("a.py", "x = 1\n");
        r.git(&["add", "a.py"]);
        r.write("b.py", "y = 1\n");
        let s = take_worktree(&r.0).unwrap();
        assert_eq!(paths(&s), ["a.py", "b.py"]);
    }

    #[test]
    fn deleted_files_are_not_included() {
        let r = Repo::new("deleted");
        r.write("gone.py", "x = 1\n");
        r.write("stay.py", "y = 1\n");
        r.commit_all("init");
        fs::remove_file(r.0.join("gone.py")).unwrap();
        r.write("stay.py", "y = 2\n");
        let s = take_worktree(&r.0).unwrap();
        assert_eq!(paths(&s), ["stay.py"], "存在しないファイルは、リンターに渡さない");
    }

    #[test]
    fn nothing_changed_gives_no_files() {
        let r = Repo::new("clean");
        r.write("a.py", "x = 1\n");
        r.commit_all("init");
        let s = take_worktree(&r.0).unwrap();
        assert!(s.files.is_empty() && s.excluded.is_empty());
    }

    #[test]
    fn ignored_files_empty_files_and_symlinks_are_left_out_with_a_reason_when_untracked() {
        let r = Repo::new("untracked");
        r.write("a.py", "x = 1\n");
        r.write(".gitignore", "ignored.py\n");
        r.commit_all("init");
        r.write("ignored.py", "x = 1\n");
        r.write("empty.py", "");
        std::os::unix::fs::symlink("a.py", r.0.join("link.py")).unwrap();
        let s = take_worktree(&r.0).unwrap();
        assert!(s.files.is_empty(), "{:?}", paths(&s));
        let reasons: Vec<_> = s.excluded.iter().map(|e| (e.path.as_str(), e.reason.as_str())).collect();
        assert!(reasons.iter().any(|(p, why)| *p == "empty.py" && why.contains("空")));
        assert!(reasons.iter().any(|(p, why)| *p == "link.py" && why.contains("シンボリックリンク")));
        assert!(!reasons.iter().any(|(p, _)| *p == "ignored.py"), ".gitignore のファイルは、そもそも対象外");
    }

    #[test]
    fn a_huge_untracked_file_is_excluded_with_a_reason() {
        let r = Repo::new("huge");
        r.write("a.py", "x = 1\n");
        r.commit_all("init");
        r.write("big.js", &"var a = 1;\n".repeat(30_000));
        let s = take_worktree(&r.0).unwrap();
        assert!(s.files.is_empty());
        assert!(s.excluded.iter().any(|e| e.path == "big.js" && e.reason.contains("上限")));
    }

    #[test]
    fn files_no_linter_reads_are_dropped_without_being_read() {
        let r = Repo::new("filter");
        r.write("a.py", "x = 1\n");
        r.commit_all("init");
        r.write("a.py", "x = 2\n");
        r.write("new.py", "y = 1\n");
        r.write("huge.png", &"p".repeat(500_000)); // 上限を超える。読むなら、`excluded` に理由が出る
        r.write("out/data.json", "{}");
        let s = take_worktree_filtered(&r.0, &|p| p.ends_with(".py")).unwrap();
        assert_eq!(paths(&s), ["a.py", "new.py"]);
        assert_eq!(s.unhandled, 2, "png と json は、数だけ残す");
        assert!(s.excluded.is_empty(), "読んでいないので、上限の理由も出ない: {:?}", s.excluded);
    }

    #[test]
    fn a_folder_name_containing_space_b_slash_does_not_confuse_the_path() {
        let r = Repo::new("spaceb");
        r.write("docs b/x.py", "x = 1\n");
        r.write("x.py", "y = 1\n"); // 取り違えると、こちらの差分になる
        r.commit_all("init");
        r.write("docs b/x.py", "x = 2\n");
        let s = take_worktree(&r.0).unwrap();
        assert_eq!(paths(&s), ["docs b/x.py"]);
        assert!(s.files[0].text.contains("+x = 2"));
        assert_eq!(header_path("diff --git a/docs b/x.py b/docs b/x.py"), "docs b/x.py");
        assert_eq!(header_path("diff --git a/old.rs b/new.rs"), "new.rs", "名前の変更は、最後の ` b/` で切る");
    }

    #[test]
    fn a_renamed_and_edited_file_keeps_only_its_changed_lines() {
        let r = Repo::new("rename");
        r.write("old.py", "a = 1\nb = 2\nc = 3\nd = 4\ne = 5\nf = 6\n");
        r.commit_all("init");
        r.git(&["mv", "old.py", "new.py"]);
        r.write("new.py", "a = 1\nb = 2\nc = 3\nd = 4\ne = 5\nf = 9\n");
        let s = take_worktree(&r.0).unwrap();
        assert_eq!(paths(&s), ["new.py"]);
        let t = &s.files[0].text;
        assert!(t.contains("+f = 9") && !t.contains("+a = 1"), "元の名前もあわせて渡すので、変更行だけの差分になる: {t}");
    }

    #[test]
    fn a_non_file_in_the_diff_is_excluded_with_a_reason_and_a_deleted_one_is_silently_left_out() {
        let r = Repo::new("nonfile");
        r.write("a.py", "x = 1\n");
        r.write("gone.py", "x = 1\n");
        r.commit_all("init");
        fs::remove_file(r.0.join("a.py")).unwrap();
        std::os::unix::fs::symlink("gone.py", r.0.join("a.py")).unwrap(); // 通常のファイルが、リンクに変わった
        fs::remove_file(r.0.join("gone.py")).unwrap();
        let s = take_worktree(&r.0).unwrap();
        assert!(s.files.is_empty());
        assert!(s.excluded.iter().any(|e| e.path == "a.py" && e.reason.contains("通常のファイルではない")), "{:?}", s.excluded);
        assert!(!s.excluded.iter().any(|e| e.path == "gone.py"), "消されたファイルは、除外の理由にも出さない");
    }

    #[test]
    fn a_big_tracked_file_nobody_reads_is_not_diffed() {
        let r = Repo::new("bigtracked");
        r.write("a.py", "x = 1\n");
        r.write("lock.json", &"{\"k\": 1}\n".repeat(50_000));
        r.commit_all("init");
        r.write("a.py", "x = 2\n");
        r.write("lock.json", &"{\"k\": 2}\n".repeat(50_000));
        let s = take_worktree_filtered(&r.0, &|p| p.ends_with(".py")).unwrap();
        assert_eq!(paths(&s), ["a.py"]);
        assert_eq!(s.unhandled, 1);
        assert!(s.excluded.is_empty(), "差分を取っていないので、上限の理由も出ない: {:?}", s.excluded);
    }

    #[test]
    fn a_name_with_glob_characters_is_taken_literally() {
        let r = Repo::new("glob");
        r.write("a[1].py", "x = 1\n");
        r.write("a1.py", "y = 1\n");
        r.commit_all("init");
        r.write("a[1].py", "x = 2\n");
        let s = take_worktree(&r.0).unwrap();
        assert_eq!(paths(&s), ["a[1].py"]);
    }

    #[test]
    fn a_non_ascii_path_is_kept_as_is() {
        let r = Repo::new("utf8");
        r.write("ok.py", "x = 1\n");
        r.commit_all("init");
        r.write("日本語.py", "x = 1\n");
        r.write("ok.py", "x = 2\n");
        let s = take_worktree(&r.0).unwrap();
        assert_eq!(paths(&s), ["ok.py", "日本語.py"]);
    }

    #[test]
    fn a_directory_that_is_not_a_repo_is_an_error_with_a_reason() {
        let d = std::env::temp_dir().join(format!("mrlint-norepo-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let e = take_worktree(&d).unwrap_err();
        let _ = fs::remove_dir_all(&d);
        assert!(e.contains("Git のリポジトリではありません"), "{e}");
    }

    #[test]
    fn split_diff_uses_the_new_path_and_new_file_diff_has_hunks_for_every_line() {
        let d = "diff --git a/old.rs b/new name.rs\nrename from old.rs\nrename to new name.rs\n@@ -1 +1 @@\n-a\n+b\ndiff --git a/x b/x\n";
        let v = split_diff(d);
        assert_eq!(v.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(), ["new name.rs", "x"]);
        let n = new_file_diff("n.rs", b"a\nb", false);
        assert!(n.contains("@@ -0,0 +1,2 @@") && n.contains("+a\n+b\n") && n.contains("No newline"));
        assert!(new_file_diff("b.bin", &[0, 1, 2], true).contains("Binary files"));
    }

    // ── MCR のレビュー「テストの抜け ③」への対応: 200 件ごとのまとまりの境目 ─────────────

    #[test]
    fn no_file_is_lost_at_the_batch_boundary_and_deleted_files_never_appear() {
        for n in [199usize, 200, 201, 250] {
            let r = Repo::new(&format!("batch-{n}"));
            for i in 0..n {
                r.write(&format!("f{i}.py"), &format!("value_{i} = {i}\n"));
            }
            r.commit_all("init");
            for i in 0..n {
                r.write(&format!("f{i}.py"), &format!("value_{i} = {i}\nextra_{i} = 1\n"));
            }
            std::fs::remove_file(r.0.join("f1.py")).unwrap(); // 削除
            r.git(&["mv", "f0.py", "g0.py"]); // 名前変更（f0 の変更ごと）
            let s = take_worktree(&r.0).unwrap();
            let got: std::collections::BTreeSet<&str> = s.files.iter().map(|f| f.path.as_str()).collect();
            let mut want: std::collections::BTreeSet<String> = (2..n).map(|i| format!("f{i}.py")).collect();
            want.insert("g0.py".into());
            let want: std::collections::BTreeSet<&str> = want.iter().map(|s| s.as_str()).collect();
            assert_eq!(got.len(), want.len(), "n={n}: 件数が合わない");
            assert_eq!(got, want, "n={n}");
            assert!(!got.contains("f1.py") && !got.contains("f0.py"), "n={n}: 削除・名前変更前のパスが出ている");
            assert!(s.excluded.iter().all(|e| e.path != "f1.py"), "n={n}: 削除したファイルが、除外理由に出ている");
            let g0 = s.files.iter().find(|f| f.path == "g0.py").unwrap();
            assert!(g0.text.contains("+extra_0 = 1"), "n={n}: {}", g0.text);
        }
    }
}
