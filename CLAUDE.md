# CLAUDE.md

## Overview

Rust 製のローカルファースト・vector 特化クエリ DB の実装リポジトリ。「正解を含むデータ群を広く返す」ことを設計思想とし、LLM のコンテキストとして渡す用途に最適化する。

- **本リポは public**。仕様・ビヘイビア定義の SSOT は private リポ [fandhe-db-spec](https://github.com/Fandhe-AI/fandhe-db-spec)（`docs/spec` submodule）。**spec 本文を public 資産へ転記しない**（[spec-confidentiality](.claude/rules/spec-confidentiality.md)）
- 接続プロトコル: PostgreSQL wire プロトコル v3 互換の自作実装（外部プロトコルライブラリ非依存）
- クレート構成: `engine`（コアロジック）＋ `wire-server`（lib+bin）の workspace（`crates/`）
- 永続化: `redb` ベース / 安全性: RLS 相当のテナント境界・fail-closed のエラー契約（`wire_code`）
- 依存は最小・`=x.y.z` 完全固定・ユーザー承認制（[dependency-policy](.claude/rules/dependency-policy.md)）
- ステータス: workspace（engine・wire-server）上に SQL 表層・pg wire v3 プロトコル層・NoSQL（HTTP）表層・HNSW（opt-in）・GPU バッチ検索を実装中。Issue 単位の実装記録は [docs/design/implementation-status.md](docs/design/implementation-status.md) に集約する（新しい記録は同ファイルへ追記し、本ファイルには書かない）。タスク・マイルストーンは spec リポの `05-tasks.md`・`06-roadmap.md` 参照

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
│   ├── ci.yml                     # lint-docs + rust-ci（fmt/clippy/test/cargo-deny）+ crash-test（Issue #2157 のバックアップ取得・復元中 SIGKILL の段を前提ターゲット crash-test-backup-restore として、Issue #2170 の変更ログ・PITR の段を前提ターゲット crash-test-pitr として、Issue #2178 のレプリケーション障害注入・追従検証の段を前提ターゲット crash-test-replication として、いずれも同ジョブ内で実行）+ crash-test-interrupt + crash-test-cross-table（Issue #2417・#2418 の 1 文の DDL の段・Issue #2416 の明示 Tx kill 位置制御の段を同ジョブ内で実行）+ crash-test-unique-index + crash-test-partitioned-dml（Issue #1131 の分割実行 DML crash 耐性）+ crash-test-temp-table（Issue #1685 の一時表の異常終了後残骸検査）+ crash-test-view-write（Issue #1674 のビュー書き込み crash 耐性・台帳再送検査）+ crash-test-sequence（Issue #1692 の採番状態・operation_id 台帳の crash 耐性。Issue #1700 の id 省略採番の段を含む。Issue #2229 の DO ブロックの段を含む。Issue #3188 の本番 invoker のトリガ発火の段を含む）+ crash-test-gin-index（Issue #2209 の GIN 相当索引の crash 耐性）+ change-log-oracle（Issue #3069 の変更ログのオラクル試験。結合テストを強制有効化で流す。target 単位の 2 shard を並列に流し、集約ジョブと各 shard が必須チェック名を持つ）+ test-bundles（engine・wire-server の束ね先の結合テストと、その clippy を rust-ci と並列に流す 3 shard。集約ジョブと各 shard が必須チェック名を持つ）+ tmp-leak-check（Issue #1303 のテスト一時領域残置検出）+ test-default-build（既定ビルド専用回帰テスト。Issue #4109 の公開パッケージのサイズ検査の段を同ジョブ内で実行）+ core-api-check + sort-determinism-check + rejection-pin-check（Issue #3165 の拒否固定テストの注記検査。origin/main からの差分）+ scripts-test（scripts/tests の Python 単体テスト）+ simd-codegen-check（Issue #467 の SIMD 生成コード検査）+ cross-check（aarch64 クロスコンパイル確認）の CI（編集は github-actions.md に従う）
│   ├── bench.yml                  # TASK-127 性能・Recall 受け入れ基準（CORE-5 は Issue #176 で usearch 接続済み・既定ゲート）+ TASK-130 バッチ高速化受け入れ基準（CORE-6/16 は GPU 搭載環境向けの Issue #178 opt-in）の回帰ベンチ（workflow_dispatch + 週次 schedule）+ TASK-83 SQL 表層 C1 p95 専有環境再測定（Conditional Go 条件7・workflow_dispatch 限定）+ Issue #2080 の RLS タイミング分布の参考実測 bench-rls-timing（verdict 非ゲート・閾値 variables 不要）+ Issue #1490 の集計行ループ参考実測 bench-aggregate-loop（verdict 非ゲート・閾値 variables 不要）
│   ├── recall.yml                 # TASK-104 ハイブリッド検索 Recall 回帰の層 B 閾値ゲート（workflow_dispatch + 週次 schedule。environment recall-gate + strict モードで閾値未評価runの誤green化を防止。閾値は environment recall-gate の variables。pull_request 非対応〔閾値を秘匿していた時期の理由。2026-12-08 以降も構成は据え置き〕。PR ゲートは層 A が担う）
│   ├── toolchain-canary.yml       # Issue #1477 beta toolchain での simd-codegen-check（x86_64・aarch64）週次先行検知（schedule + workflow_dispatch。PR ゲート外）
│   ├── ai-review.yml              # PR 自動レビュー wrapper
│   ├── main-red-notify.yml        # main の CI（ci.yml）・detect-features の push の最新の run が赤なら Issue を起票・緑で close（workflow_run。必須チェックにしない）
│   ├── detect-features.yml        # Issue #468・#570 の Apple Silicon 実機での feature 検出（情報提供専用。main への push と workflow_dispatch のみ・PR では起動しない）
│   ├── sync-issue-behavior-ids.yml # spec の issue→ビヘイビア ID 対応表から open issue 本文の ID 節（マーカー区間のみ）を同期（main の docs/spec 更新 push + workflow_dispatch〔既定 dry-run〕。pull_request 非対応・SUBMODULE_PAT 必須）
│   ├── update-external.yml        # submodule・スキルの自動追従（Fandhe-AI/actions の reusable workflow を包む薄い wrapper）
│   └── release.yml                # crates.io 公開（Fandhe-AI/actions の crates-release.yml を @latest で呼ぶ薄い呼び出し側。workflow_dispatch・auth: oidc〔crates.io の Trusted Publishing。新規クレートの初回公開は README の手順〕・environment crates-io-release 承認ゲート・既定 dry-run-only・publish は expected_sha 必須）
├── .claude/
│   ├── agents/                    # カテゴリ別 subagent 定義
│   ├── rules/                     # 運用ルール
│   ├── skills/                    # npx skills add 導入スキル
│   ├── workflows/                 # implement-issue-tree.js (相対 symlink)
│   └── settings.json              # SessionStart / PostToolUse hooks
├── scripts/                       # 補助スクリプト（crash_test.sh・crash_test_backup_restore.sh〔Issue #2157。pg wire 最小クライアント crash_test_backup_restore_client.py を併用〕・crash_test_pitr.sh〔Issue #2170。変更ログ有効時の kill と PITR 復元の一致・欠落改ざん拒否。同 client を再利用〕・crash_test_replication.sh〔Issue #2178。レプリカ kill・接続断・遅延・プライマリ再起動後の追従と全表一致。TCP 中継 crash_test_replication_proxy.py と同 client を併用〕・crash_test_interrupt.sh・crash_test_cross_table.sh・crash_test_ddl.sh・crash_test_txn_kill_points.sh・crash_test_unique_index.sh・crash_test_partitioned_dml.sh・crash_test_temp_table.sh・crash_test_view_write.sh・crash_test_sequence.sh・crash_test_gin_index.sh・check_tmp_leak.sh・check_core_api.sh・check_package_size.sh・check_sort_determinism.sh・check_simd_codegen.sh・sync_issue_behavior_ids.py 等。make 経由で実行。Makefile の複数行処理の実体〔setup.sh・lint_docs.sh・deny.sh 等〕と共有ヘルパー lib.sh、Make 非依存の一覧 help.sh を含む）
├── Cargo.toml                     # workspace 定義（members: crates/engine, crates/wire-server）
└── crates/                        # engine（lib）/ wire-server（lib+bin）workspace
```

## 委譲方針（必読）

main セッションはオーケストレーションに徹し、調査・実装・レビューは subagent へ委譲してコンテキスト消費を抑える。詳細は [delegation](.claude/rules/delegation.md)（調査）・[delegation-impl](.claude/rules/delegation-impl.md)（実装）を参照。

### パスベース切り替え表

| 対象 | 調査 | 作成・編集 |
| ---- | ---- | ---------- |
| `crates/engine/` | explorer | engine-builder |
| `crates/wire-server/` | explorer | wire-builder |
| `docs/spec/`（private） | explorer（ポインタ表記） | 変更しない（spec リポ側で管理） |
| 外部仕様（pg wire v3・redb 等） | reference-researcher | — |
| テスト・lint | test-runner / linter | — |
| ドキュメント | explorer | docs-writer |

### model 配分表

| 用途 | model |
| ---- | ----- |
| 複雑な横断判断・アーキテクチャ設計 | opus または fable（fable は特に大規模設計・横断判断の最上位 tier） |
| 調査・生成・実装・レビュー | sonnet |
| 機械的集計・lint・ドキュメント更新 | haiku |

## Sub-agents

| カテゴリ | subagent_type | model | 役割 |
| -------- | ------------- | ----- | ---- |
| research | explorer | sonnet | コードベース・spec 横断調査（spec はポインタ表記） |
| research | reference-researcher | sonnet | 外部仕様・依存候補クレートの調査 |
| implement | engine-builder | sonnet | engine クレート（検索カーネル・認証・RLS・永続化）実装 |
| implement | wire-builder | sonnet | wire-server クレート（pg wire v3 自作実装）実装 |
| testing | test-runner | sonnet | cargo test / clippy 実行と失敗解析 |
| quality | reviewer | sonnet | AGENTS.md P0/P1/P2 観点のレビュー |
| quality | security-auditor | sonnet | テナント境界・wire 入力・spec 漏えい・OWASP 監査 |
| quality | linter | haiku | rustfmt / clippy / markdownlint 等の機械的確認 |
| docs | docs-writer | haiku | README・CLAUDE.md・ドキュメント更新 |

## Rules

| ファイル | 内容 |
| -------- | ---- |
| [delegation.md](.claude/rules/delegation.md) | 調査フェーズの委譲原則・パスベース切り替え |
| [delegation-impl.md](.claude/rules/delegation-impl.md) | 実装フェーズの委譲マッピング・標準フロー |
| [coding-rust.md](.claude/rules/coding-rust.md) | Rust 規約（untrusted 入力・fail-closed・unsafe 原則禁止） |
| [security.md](.claude/rules/security.md) | OWASP Top 10・秘密情報混入防止・テナント境界 |
| [japanese-style.md](.claude/rules/japanese-style.md) | 日本語出力スタイル |
| [conventional-commits.md](.claude/rules/conventional-commits.md) | Conventional Commits 詳細規約（type/scope 一覧） |
| [code-comment-style.md](.claude/rules/code-comment-style.md) | コメント規約（役割・契約・理由を短く。経緯は書かない） |
| [out-of-scope-tracking.md](.claude/rules/out-of-scope-tracking.md) | スコープ外事項の Issue 追跡フロー・対象外の書き方・親 Issue close 前の突合（`scripts/check_issue_closeout.sh`） |
| [spec-confidentiality.md](.claude/rules/spec-confidentiality.md) | **リポ固有・P0**: private spec のポインタ表記運用 |
| [dependency-policy.md](.claude/rules/dependency-policy.md) | **リポ固有**: 依存最小・`=x.y.z` 固定・ユーザー承認制 |
| [git-hooks.md](.claude/rules/git-hooks.md) | lefthook の編集方針（時間予算・CI と重複する検査を置かない・例外の rustfmt-check） |
| [makefile.md](.claude/rules/makefile.md) | Makefile を薄い入口に保つ方針・ターゲット追加手順・scripts/ の規約（`Makefile`・`scripts/**`） |
| [github-actions.md](.claude/rules/github-actions.md) | runner 方針・必須チェック名・発火条件・ジョブ追加チェックリスト（`.github/workflows/**`） |

## Current Skills

`npx skills add`（Fandhe-AI/agent-cli-skills ほか）で導入済み。ロックは `skills-lock.json`。

- **ワークフロー系**: create-commit / create-pr / create-issue / create-issue-tree / create-plan / implement-issue / implement-issue-tree / implement-review / implement-review-pr / update-issue-tree / update-docs / comment-code
- **メンテ系**: init-claude / update-claude / contribute-skill / sync-skills-lock / setup-repo-guards
- **Makefile 系**: make（Makefile を薄い入口にし scripts/ へ処理を置く方針。詳細は [makefile.md](.claude/rules/makefile.md)）
- **リファレンス系**: rust / github-docs / commitlint / lefthook / editorconfig / nvidia-cuda / amd-rocm / apple-silicon

## Conventions

- **環境構築・検証**: `make setup`（submodule → rustup → lefthook）で構築する。clippy・test は PR ごとの CI（必須チェック）が担い、git hooks では実行しない（開発速度のため。lefthook は 1 秒未満の整形・秘密情報・コミット形式の検査のみ。編集方針は [git-hooks](.claude/rules/git-hooks.md)）。手元で確かめたい場合は任意で `make ci`（CI と同等のチェック）を実行する。cargo 系ターゲットは workspace 追加（TASK-66）により有効化済み。`make lint`／`make test` は `--all-features` で実行するため `contrast-bench` feature 経由で usearch（optional 依存）の C++ ビルドが走る。**C++17 コンパイラが必須**（GitHub ホステッド `ubuntu-latest` には同梱済み。ローカルに無い場合 `make lint`／`make test`／`make ci` が失敗する。詳細は README「回帰ベンチの Environment `bench-gate` variables」節）
- **日本語**: やりとり・報告・コミット説明文・コード内コメントは日本語（プログラム出力文字列は英語）
- **Conventional Commits**: commitlint で検証。`--no-verify` 禁止
- **セキュリティレビュー**: PR 作成前に OWASP Top 10＋AGENTS.md P0 観点（spec 漏えい・テナント境界・wire 入力検証）を確認
- **ユーザー承認フロー**: 依存の追加・更新 / Issue 起票 / 既存ファイル上書き / implement-issue の実装開始（計画承認後）は必ずユーザー承認を経る
- **spec ポインタ運用**: `docs/spec` の内容は TASK-nn・ビヘイビア ID・パスのポインタ表記でのみ参照する

## hooks（settings.json）

- **SessionStart**: 日本語・委譲・Conventional Commits・`--no-verify` 禁止・spec 漏えい注意・依存承認制のリマインダーを表示
- **PostToolUse**（Edit|Write）: `*.rs` 編集後に rustfmt で自動整形。edition は workspace の正である `Cargo.toml` から取得し（lefthook.yml の rustfmt-check と同一方針）、Cargo.toml / jq / rustfmt 未導入時は何もしない。整形失敗は隠さず hook のエラーとして報告される
