# Homebrew の formula。正本は MR-TABATA/homebrew-tap の Formula/mrlint.rb（このファイルは、その写し）。
#
# MrCodeReview・MrDiff の formula は、ビルド済みバイナリを入れる形だが、
# これは**ソースからビルドする**（署名・公証が要らず、配布用のビルドも置かなくて済むため）。
# Rust は、brew が、ビルドのときだけ入れる。
# 版を上げるたびに、url / sha256 の 2 行を書き換える（sha256 は、タグの tarball を `shasum -a 256` で）。
class Mrlint < Formula
  desc "Run linters on your uncommitted diff and report only the lines you changed"
  homepage "https://github.com/MR-TABATA/MrLint"
  url "https://github.com/MR-TABATA/MrLint/archive/refs/tags/v0.1.0.tar.gz"
  sha256 "163e11b8885f1b627739a8aaba388086a8504a761d4d91de32826a24dc795018"
  license "MIT"
  head "https://github.com/MR-TABATA/MrLint.git", branch: "main"

  depends_on "rust" => :build
  depends_on :macos # macOS だけ確かめている（Linux は未確認）

  def install
    # Cargo.lock は、リポジトリに入っている（--locked が使える）
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "mrlint #{version}", shell_output("#{bin}/mrlint --version")

    # 差分の無い（linter の出番が無い）リポジトリで、終了コード 0
    system "git", "init", "-q"
    (testpath/"a.txt").write "one\n"
    system "git", "add", "a.txt"
    system "git", "-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-m", "init"
    ENV["MRLINT_DATA_DIR"] = (testpath/"data").to_s
    system bin/"mrlint", "run"
  end
end
