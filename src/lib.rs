//! MrLint: 作業ツリーの未コミットの変更に linter を走らせ、**変更した行への指摘だけ**を出す。
//!
//! - `diff`: 作業ツリーの差分（`HEAD` との差分。ステージ済み・未ステージ・未追跡）を取る。
//! - `lint`: 組み込みの linter（ESLint・Ruff・Clippy・SwiftLint・ShellCheck）の検出・実行・出力の解析。
//! - `linters`: 利用者定義の linter（個人の `linters.json`）。
//! - `proc`: 外部コマンドの探索と、時間切れ付きの実行。

pub mod diff;
pub mod finding;
pub mod fix;
pub mod lint;
pub mod linters;
pub mod proc;
pub mod trust;

/// リポジトリ側の設定フォルダ。**ここに置かれた `linters.json` は、読まない**（コマンドを実行する設定は、個人のファイルだけ）。
pub const REPO_DIR: &str = ".mrlint";

/// 個人のデータ置き場（許可・`linters.json`）。`MRLINT_DATA_DIR` があればそれ。無ければ macOS の標準の場所。
/// 現行の MrCodeReview の置き場（`com.hitoshi.mrcodereview`）とは別。**暫定**（設計書 §7 の未決）。
pub fn data_dir() -> Result<std::path::PathBuf, String> {
    if let Some(d) = std::env::var_os("MRLINT_DATA_DIR").filter(|d| !d.is_empty()) {
        return Ok(d.into());
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).ok_or("HOME が設定されていないため、データ置き場を決められません（`MRLINT_DATA_DIR` で指定できます）")?;
    Ok(std::path::PathBuf::from(home).join("Library/Application Support/com.hitoshi.mrlint"))
}
