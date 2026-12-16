# CLAUDE.md

## Overview

Rust 製のローカルファースト・vector 特化クエリ DB の実装リポジトリ。「正解を含むデータ群を広く返す」ことを設計思想とし、LLM のコンテキストとして渡す用途に最適化する。

- **本リポは public**。仕様・ビヘイビア定義の SSOT は private リポ [fandhe-db-spec](https://github.com/Fandhe-AI/fandhe-db-spec)（`docs/spec` submodule）。**spec 本文を public 資産へ転記しない**（[spec-confidentiality](.claude/rules/spec-confidentiality.md)）
- 接続プロトコル: PostgreSQL wire プロトコル v3 互換の自作実装（外部プロトコルライブラリ非依存）
- クレート構成: `engine`（コアロジック）＋ `wire-server`（lib+bin）の workspace（`crates/`）
- 永続化: `redb` ベース / 安全性: RLS 相当のテナント境界・fail-closed のエラー契約（`wire_code`）
- 依存は最小・`=x.y.z` 完全固定・ユーザー承認制（[dependency-policy](.claude/rules/dependency-policy.md)）
- ステータス: 実装中。Issue 単位の実装記録は [docs/design/implementation-status.md](docs/design/implementation-status.md) に集約する（新しい記録は同ファイルへ追記し、本ファイルには書かない）。タスク・マイルストーンは spec リポの `05-tasks.md`・`06-roadmap.md` 参照

## Repository Structure

```text
fandhe-db/
├── CLAUDE.md / AGENTS.md          # Claude 運用方針 / レビュー観点集（ai-review の基準）
├── README.md                      # 概要・実装方針（要点）・開発環境構築
├── Makefile                       # タスクランナー（薄い入口。処理は scripts/ に置く。make setup / make ci / docker-*。編集は makefile.md に従う）
├── lefthook.yml                   # git hooks（rustfmt・secrets-guard・Conventional Commits。clippy/test は CI のみ）
├── Dockerfile / compose.yaml      # 環境非依存の開発コンテナ（make docker-ci）
├── deny.toml                      # cargo-deny 設定（make deny で有効化済み）
├── rust-toolchain.toml            # stable + rustfmt/clippy（単一真実源）
├── commitlint.config.mjs          # Conventional Commits 検証設定
├── skills-lock.json               # 導入スキルのロックファイル
├── CHANGELOG.md                   # 変更履歴
├── LICENSE-MIT / LICENSE-APACHE   # デュアルライセンス本文
├── .agents/skills/                # `.claude/skills/*` のシンボリックリンク先の実体
├── docs/
│   ├── design/                    # 設計ドキュメント（ADR 形式・public）
│   └── spec/                      # fandhe-db-spec submodule（private・要アクセス権）
├── .github/workflows/
│   ├── ci.yml                     # lint-docs + rust-ci + crash-test 各種 + test-bundles ほかの CI（ジョブ構成は ci.yml、編集は github-actions.md に従う）
│   ├── bench.yml                  # 回帰ベンチ・受け入れ基準（workflow_dispatch + 週次 schedule。verdict 非ゲートの参考実測を含む）
│   ├── recall.yml                 # ハイブリッド検索 Recall 回帰の層 B 閾値ゲート（workflow_dispatch + 週次 schedule。environment recall-gate + strict。pull_request 非対応。PR ゲートは層 A が担う）
│   ├── toolchain-canary.yml       # beta toolchain での simd-codegen-check 週次先行検知（PR ゲート外）
│   ├── ai-review.yml              # PR 自動レビュー wrapper
│   ├── main-red-notify.yml        # main の CI（ci.yml）・detect-features の push の最新の run が赤なら Issue を起票・緑で close（workflow_run。必須チェックにしない）
│   ├── detect-features.yml        # Issue #468・#570 の Apple Silicon 実機での feature 検出（情報提供専用。main への push と workflow_dispatch のみ・PR では起動しない）
│   ├── sync-issue-behavior-ids.yml # spec の対応表から open issue 本文の ID 節を同期（pull_request 非対応・SUBMODULE_PAT 必須）
│   ├── update-external.yml        # submodule・スキルの自動追従（Fandhe-AI/actions の reusable workflow を包む薄い wrapper）
│   └── release.yml                # crates.io 公開（Fandhe-AI/actions の crates-release.yml を @latest で呼ぶ薄い呼び出し側。workflow_dispatch・既定 dry-run-only・publish は expected_sha 必須。新規クレートの初回公開は README の手順）
├── .claude/
│   ├── agents/                    # カテゴリ別 subagent 定義
│   ├── rules/                     # 運用ルール
│   ├── docs/                      # rules から移した参照データ（主題別。常時ロードされない）
│   ├── skills/                    # npx skills add 導入スキル
│   ├── workflows/                 # implement-issue-tree.js (相対 symlink)
│   └── settings.json              # SessionStart / PostToolUse hooks
├── scripts/                       # 補助スクリプト（make 経由で実行。規約は makefile.md。一覧は `make help`）
├── Cargo.toml                     # workspace 定義（members: crates/engine, crates/wire-server）
└── crates/                        # engine（lib）/ wire-server（lib+bin）workspace
```

## 委譲方針（必読）

main セッションはオーケストレーションに徹し、調査・実装・レビューは subagent へ委譲してコンテキスト消費を抑える。パスベースの切り替え表・model 配分は [delegation](.claude/rules/delegation.md)（調査）・[delegation-impl](.claude/rules/delegation-impl.md)（実装）を参照。

## Sub-agents

定義は `.claude/agents/<カテゴリ>/*.md` を参照。

## Rules

規約は `.claude/rules/*.md` を参照。リポ固有の P0 は [spec-confidentiality](.claude/rules/spec-confidentiality.md)（private spec のポインタ表記）。リポ固有の重要規約として [dependency-policy](.claude/rules/dependency-policy.md)（依存最小・`=x.y.z` 固定・ユーザー承認制）がある。パス限定の規約は編集時に従う: `Makefile`・`scripts/**` は [makefile.md](.claude/rules/makefile.md)、`.github/workflows/**` は [github-actions.md](.claude/rules/github-actions.md)、lefthook は [git-hooks.md](.claude/rules/git-hooks.md)。スコープ外事項の追跡と親 Issue close 前の突合は [out-of-scope-tracking.md](.claude/rules/out-of-scope-tracking.md)。

## Current Skills

`npx skills add`（Fandhe-AI/agent-cli-skills ほか）で導入済み。ロックは `skills-lock.json`。

- **ワークフロー系**: create-commit / create-pr / create-issue / create-issue-tree / create-plan / implement-issue / implement-issue-tree / implement-review / implement-review-pr / update-issue-tree / update-docs / comment-code
- **メンテ系**: init-claude / update-claude / contribute-skill / sync-skills-lock / setup-repo-guards
- **Makefile 系**: make（Makefile を薄い入口にし scripts/ へ処理を置く方針。詳細は [makefile.md](.claude/rules/makefile.md)）
- **リファレンス系**: rust / github-docs / commitlint / lefthook / editorconfig / nvidia-cuda / amd-rocm / apple-silicon

## Conventions

- **環境構築・検証**: `make setup`（submodule → rustup → lefthook）で構築する。clippy・test は PR ごとの CI（必須チェック）が担い、git hooks では実行しない（開発速度のため。編集方針は [git-hooks](.claude/rules/git-hooks.md)）。手元で確かめたい場合は任意で `make ci`。`make lint`／`make test` は `--all-features` で実行するため usearch（optional 依存）の C++ ビルドが走り、**C++17 コンパイラが必須**（無いと失敗する。詳細は README「回帰ベンチの Environment `bench-gate` variables」節）
- **日本語**: やりとり・報告・コミット説明文・コード内コメントは日本語（プログラム出力文字列は英語）
- **Conventional Commits**: commitlint で検証。`--no-verify` 禁止
- **セキュリティレビュー**: PR 作成前に OWASP Top 10＋AGENTS.md P0 観点（spec 漏えい・テナント境界・wire 入力検証）を確認
- **ユーザー承認フロー**: 依存の追加・更新 / Issue 起票 / 既存ファイル上書き / implement-issue の実装開始（計画承認後）は必ずユーザー承認を経る
- **spec ポインタ運用**: `docs/spec` の内容は TASK-nn・ビヘイビア ID・パスのポインタ表記でのみ参照する

## hooks（settings.json）

`.claude/settings.json` を参照（SessionStart のリマインダー・`*.rs` 編集後の rustfmt 自動整形）。
