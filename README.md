# MrLint

**English** | [日本語](README.ja.md)

A CLI that runs linters on the uncommitted changes in your working tree and reports **only the findings on lines you changed**. It can also apply each linter's own auto-fix (`--fix`). No LLM is involved.

**Status: 0.1.0 (first public release).** Tested on macOS.

## Scope

1. **No LLM.** Results are deterministic: the same input gives the same output.
2. **MrLint itself sends nothing anywhere.** Whether the linters it calls (for example ESLint plugins) use the network has not been checked.
3. **Findings and mechanical fixes only.** Findings are limited to the lines you changed; fixes are limited to each linter's own auto-fix (`--fix`). ESLint and Clippy execute code from the repository, so they **do not run without your permission**. Every rewrite is backed up first and can be reverted with `fix --undo`.

**Out of scope:** checking prose conventions or design documents, and LLM-based fixes. (That is the job of MrCodeReview.) Conventions that can be written mechanically can be added with `linters.json` (regular expressions).

## What it does

- It looks at the diff of your working tree against `HEAD` (staged, unstaged and untracked files). Already-committed ranges are not examined.
- Built-in linters: ESLint, Ruff, Clippy, SwiftLint and ShellCheck. **The linters themselves are not bundled.** MrLint calls the ones that are installed and, for the others, tells you why they were skipped and how to install them.
- Findings on lines you did not change are not shown (they are only counted).
- Results go to the terminal, or to JSON with `--json`. It works without a terminal, so other tools can call it. `run` stores nothing and sends no notifications.
- MrLint itself never connects to the network (it depends on no networking crate). Whether the linters it calls do is unverified.

## Requirements

- macOS (developed and tested on macOS). `git` is required.
- Building needs Rust. Both debug and release builds have been verified locally. Linux is untested.

> **Output language:** the messages MrLint prints (and `--help`) are currently in Japanese. In the JSON output (`--json`) the field names and the status values (`ran` / `skipped` / `failed`) are English; the free-text `reason` and `notes` are Japanese.

## Install

```
brew install mr-tabata/tap/mrlint     # Homebrew (builds from source; Homebrew installs Rust for the build)
cargo install --git https://github.com/MR-TABATA/MrLint   # if you already have Rust
```

The formula is also kept in `packaging/mrlint.rb` (the published one is `Formula/mrlint.rb` in `MR-TABATA/homebrew-tap`). To build locally from source:

```
cargo build --release
./target/release/mrlint --help
```

## Usage

```
mrlint run [-C <repo>] [--json]       run linters on the diff
mrlint fix [-C <repo>] [--json]       apply each linter's own auto-fix to the changed files
mrlint fix --undo [-C <repo>]         revert the latest fix
mrlint trust [-C <repo>]              grant permission to linters that execute repository code
mrlint trust --status [--json]        show the permission state (asks nothing)
mrlint trust --revoke                 revoke the permission
```

### `run`

For each linter it reports `ran`, `skipped` (not run, with a reason) or `failed` (with a reason). A linter that is missing, not permitted or failing does not stop the others.

Exit codes:

- `0`: completed (**including when there are findings**). Also `0` when the diff has no files any linter reads.
- `2`: could not run. Not a Git repository, a broken configuration, or there were target files but no linter ran at all (not permitted, not installed, or failed).

The severities (high / medium / low) are MrLint's own mapping of each linter's output. **They are never used to decide the exit code.**

### `fix`

- Supported linters: ESLint, Ruff and SwiftLint. Clippy and ShellCheck are not supported.
- Ruff applies **safe fixes only** (`--unsafe-fixes` is never passed).
- **Configuration files covered by the permission are never rewritten.**
- `--fix` rewrites whole files, so it can change lines you did not touch. Before rewriting, MrLint **backs up the original content**, and it reports edits outside your changes with the number of lines and their original line numbers.
- After fixing, it checks again and shows the **findings that could not be fixed**.
- **Lines rewritten by `fix` count as your changes from then on** (they now differ from `HEAD`). So a check after `fix` can show a problem that was already there as a new finding (for example, a naming finding on a line where trailing whitespace was removed). `fix` did not create the problem. The notices printed by `fix` tell you which lines were rewritten.
- If a backup cannot be made for some file, it stops before rewriting anything. If a linter exits abnormally, the files it rewrote are still backed up and can be restored with `--undo`.

`fix --undo` reverts the **last 5 runs** of `fix`, newest first (each invocation reverts one run and tells you how many earlier runs remain). Runs older than the last 5 are discarded. A file you edited after a `fix` is never overwritten; it is left in place with a reason (earlier runs stay available). **If you edit the same file between two `fix` runs, that file cannot be reverted past the earlier run** (doing so would erase your edit). For example: after the first `fix` you add a line to `index.js` and run `fix` again; running `--undo` twice will not take `index.js` back to its state before the first `fix` (other files are restored). Exit code of `--undo`: `0` when everything was restored (or there was nothing to restore), `1` when some file could not be restored. Exit code of `fix` itself: `0` on completion, `2` when it could not run (including when there were fixable files but no linter ran at all).

### Permission (`trust`)

ESLint executes its configuration file (JavaScript) and Clippy executes `build.rs` and macros. That is, **they run code from the repository.** For that reason these two do not run until you grant permission for that repository.

- The permission records a **content hash** of the repository's configuration files. If a configuration file changes, the permission is treated as revoked (and the reason is shown rather than silently dropped).
- The hash does not depend on the current diff. It is built from the configuration files of the whole repository, including `build.rs` of other workspace members and any files pulled in by a cargo config's `include`. `Cargo.lock` counts **only when it is tracked by Git** (an untracked one is generated by cargo itself, so it is not covered).
- Only `mrlint trust` in a terminal can grant permission; a file inside the repository cannot. Without a terminal, `--yes` is required.
- **What it cannot verify** (the permission is not a guarantee that the code is safe):
  - Files that an ESLint config `import`s / `require`s, and dependencies such as `node_modules`.
  - Clippy proc-macro code, and path dependencies outside the repository.
  - cargo configuration outside the repository (parent folders, `$CARGO_HOME`, or an `include` that points outside the repository).
- Exit codes of `trust --status`: `0` = nothing to permit or permitted, `1` = not permitted or changed, `2` = the record (or a configuration file) cannot be read.

## Adding other linters (`linters.json`)

Write them in `linters.json` in your personal data folder (output is read as SARIF or with a regular expression).

```json
{
  "linters": [
    {
      "id": "mytool",
      "title": "My Tool",
      "extensions": ["x"],
      "command": ["/usr/local/bin/mytool", "--sarif"],
      "format": "sarif"
    }
  ]
}
```

- The command is an argument array; no shell is involved. The changed file names are appended at the end.
- **`.mrlint/linters.json` inside a repository is never read** (so that a repository cannot make you run commands it wrote). If one is present, MrLint tells you it was not read.
- A mistake in the configuration is an error that names the field, with exit code 2.

## Data folder

- `MRLINT_DATA_DIR` if set, otherwise `~/Library/Application Support/com.hitoshi.mrlint/` (**provisional**).
- It holds the permission record (`trust.json`), `linters.json` and the `fix` backups (`undo/`).
- It is separate from MrCodeReview's data folder.

## Limitations

- Timing (synthetic repository of 20,000 files, Ruff only, release build, 2026-12-07): no changes 0.2 s; 5 changed files 0.3 s; 2,000 changed files with no findings 0.8 s. When findings are reported, each linter looks at only the first 200 files (a notice is shown when there are more), and it took 2.2 s; `fix` in the same situation took 4.2 s. Times with real code or other linters have not been measured.
- For SwiftLint, `fix` (`lint --fix`) treats only exit code 0 as success. It exited 0 even when unfixable violations remained (measured; the official documentation does not say). Exit code 2 is what `lint` (checking) returns when there are error-level violations, and `run` treats it as normal.
- Ruff, SwiftLint, ShellCheck and Clippy still worked with the network blocked (this shows they do not need the network, not that they never try). ESLint plugins and similar were not checked.
- Findings that have no automatic fix are not fixed (Clippy and ShellCheck, and rules a linter cannot auto-fix).
- The messages MrLint prints are in Japanese only for now.

## Origin

A reimplementation of the linter integration that was in the earlier MrCodeReview (MIT, GitHub: MR-TABATA/MrCodeReview).

## License

MIT
