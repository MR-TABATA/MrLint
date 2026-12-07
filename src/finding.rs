//! 指摘の型。フィールド名は、MrCodeReview の `Finding` と同じにしてある（あとで取り込みやすくするため）。
//! 基準文書（設計書）に関する欄（`spec_*`）は、LLM のレビュー専用なので持たない。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Finding {
    pub file: String,
    pub line: Option<u32>,
    /// "high" | "medium" | "low"
    pub severity: String,
    pub title: String,
    pub detail: String,
    /// 引用。**差分のその行そのもの**（ファイルを読み直さないので、差分と必ず一致する）。
    pub evidence: String,
    /// evidence が、その file の差分に実際にあるか。linter の指摘は、差分の行から作るので、常に true。
    #[serde(default)]
    pub verified: bool,
    /// linter の規則名。
    #[serde(default)]
    pub rule: Option<String>,
}
