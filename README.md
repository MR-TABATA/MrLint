# MrLint

作業ツリーの未コミットの変更に、linter を走らせて、**変更した行への指摘だけ**を出す CLI。

**状態: 準備中。まだ動くものはありません。**

## 予定

- 対象: 作業ツリーの、`HEAD` との差分（ステージ済み・未ステージ・未追跡）
- 組み込みの linter: ESLint・Ruff・Clippy・SwiftLint・ShellCheck。設定で、ほかの linter も足せる（出力は SARIF か正規表現）
- コードを動かす linter（ESLint・Clippy）は、リポジトリごとの許可が要る。許可は、設定ファイルの変更で取り消される
- `--json` で出力する。端末が無くても動く（ほかのツールから呼べる）

## 出自

旧 MrCodeReview（MIT・GitHub: MR-TABATA/MrCodeReview）にあったリンター連携の、再実装です。
