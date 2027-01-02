# fandhe-db

Rust 製のローカルファースト・vector 特化クエリ DB の実装リポジトリです。「正解を含むデータ群を広く返す」広域検索（`recall` モード・既定）を設計思想の中心（差別化ポイント）とし、LLM のコンテキストとして渡す用途に最適化します。「正確なデータ 1 件のピンポイント抽出」（`precision` モード）への切り替えも提供します。

## 位置づけ

- **本リポジトリは public** です（rust-ai-library と同一方針）
- **仕様・ビヘイビア定義**: [fandhe-db-spec](https://github.com/Fandhe-AI/fandhe-db-spec)（`docs/spec` に submodule 参照。**private リポジトリとして意図的に非公開を維持**する方針であり、アクセス権のない環境からは submodule を解決できません）
- Web API・MCP サーバーはいずれも別プロダクトとして本リポジトリのスコープ外です

## ステータス

実装は未着手です（ロードマップの着手判定待ち）。タスク定義は spec リポの [`05-tasks.md`](https://github.com/Fandhe-AI/fandhe-db-spec/blob/main/05-tasks.md)（TASK-66〜165・100 件）、マイルストーンは [`06-roadmap.md`](https://github.com/Fandhe-AI/fandhe-db-spec/blob/main/06-roadmap.md)（MS-1〜6）を参照してください。

## 実装方針（要点）

- **接続プロトコル**: PostgreSQL wire プロトコル v3 互換の**自作実装**（`pgwire` 等の外部ライブラリへ可能な限り依存しない）。psql・psycopg・node pg が無改造で接続可能なことを PoC-8 で実測済み
- **クエリ表層**: 標準クエリカタログ C1〜C5 を MVP とする vector 特化 SQL（C6 集計・C7 結合は拡張扱い）。LLM クエリプランニングは専用構文 `USING PLAN(...)` で SQL に露出
- **検索モード**: `recall`（広域・既定）／`precision`（ピンポイント抽出）の切り替えを提供。切替手段・実行契約の詳細は spec のビヘイビア定義（SQL-12・SEARCH-9/10・PLAN-11・TASK-161〜165）を参照。利用者向けの説明は [docs/design/search-mode-and-reproducibility.md](docs/design/search-mode-and-reproducibility.md)
- **照合順序（`COLLATE`）**: 既定は `C`（バイト列順）。`C`／`POSIX` に加え、ICU4X（`icu_collator`）による `und-x-icu`・`ja-x-icu`（deterministic。等しい値はバイト列順で二次比較）を列定義・式の `COLLATE` で指定できる。`ORDER BY`・`GROUP BY`・`DISTINCT`・`MIN`／`MAX`・`WHERE` の比較が照合に従い、照合を運べない経路は `0A000` で拒否する（fail-closed）。スカラー二次索引の辞書は列の実効照合順で並び（起動時 opt-in では `CREATE INDEX ... (col COLLATE "x")` の照合）、照合が異なる比較・ICU 列の前方一致は索引を使わず全走査へ縮退し `EXPLAIN` の `scalar_plan:` 行に `reason=collation_mismatch` が付く（#2191）。対応状況の詳細は [`docs/design/implementation-status.md`](docs/design/implementation-status.md) の Issue #2190
- **広域取得（ソートなしのフィルタ取得）**: `ORDER BY`／`USING PLAN` を伴わない `SELECT ... [WHERE ...] LIMIT n` を SQL 表層へ追加（`Statement::Scan`。Issue #454）。ランキング段・取得モードを持たず、可視かつ `WHERE` を満たす行を先頭から `LIMIT` 件返す（順序保証なし・早期終了）。契約の詳細（spec 側では SQL-15・TASK-170 として付与済み〔fandhe-db-spec#12〕。受け入れ確認・確定化は TASK-170 が担う。閾値等は実装既定値）は [`docs/design/wide-retrieval-scan.md`](docs/design/wide-retrieval-scan.md) を参照
- **クレート構成**: `engine`（コアロジック: データロード・検索カーネル・認証・RLS）＋ `wire-server`（バイナリ）の workspace 構成（TASK-66 で雛形を構築済み。各機能の実装は後続タスク）
- **永続化**: `redb` ベース（単一ライタ・スナップショット読み取り。並行書き込み検証は MS-1 の TASK-144）
- **安全性**: RLS 相当のテナント境界・fail-closed のエラー契約（SQLSTATE 風 `wire_code`）
- **検索結果順序**: 距離順 `ORDER BY <列> <距離演算子> <ベクトル>`（`<=>`・`<#>` 等）は距離の昇順・同点は行の順序キー（id）昇順で、`DESC` は遠い順（コサインのゼロノルムは距離 NaN で、NaN を最大値として扱うため昇順では末尾・`DESC` では先頭）。RRF 融合結果と Rust API の `search`（内積スコア）はスコア降順・同点は id 昇順で決定的（判断根拠は [`docs/design/rrf-tie-break-determinism.md`](docs/design/rrf-tie-break-determinism.md)）。ただし複数テナントを 1 バッチで扱うバッチ検索経路（`batch_search.rs`）では、同点タイブレークは常駐行列の行スロット昇順であり、行を `(tenant_id, id)` キー順（`Storage` の行キー順）で常駐行列へ渡すという事前条件のもとで `(tenant_id, id)` 昇順になる（単一テナント内では従来どおり id 昇順。CPU 経路・GPU 経路とも同一）
- **距離演算子（pgvector 互換）**: `<=>` はコサイン距離 `1 - cos` の昇順、`<#>` は負の内積の昇順。旧 `<=>`（内積の降順）からの移行は [`docs/design/cosine-operator-migration.md`](docs/design/cosine-operator-migration.md) の「移行ガイド（#1995）」節を参照（互換スイッチは無い）
- **依存最小方針**: 依存の追加・更新は必ずユーザー承認を経て行い、`=x.y.z` 完全固定で管理する
- **通信路暗号化（TLS 1.3・opt-in）**: 外部クレートを追加しない自作 TLS 1.3（X25519・`TLS_AES_128_GCM_SHA256`・Ed25519 証明書。TASK-228・WIRE-9・HTTP-10 ポインタ。実装リスクはセキュリティ監査〔Issue #971〕の実施を条件にオーナー判断で受容済み）。`--tls-cert <PEM> --tls-key <Ed25519 PKCS#8 PEM>` で有効化し、未指定時は従来どおり平文・loopback 限定のまま。`--tls-mode`（既定 `require`）で非ループバック bind の可否を制御し、`--surface nosql` では HTTPS 終端として同じ設定を共有する。クライアント側は loopback 限定の開発時は `sslmode=require` で接続できるが、`sslmode=require` は通信路の暗号化のみでサーバー証明書検証を行わないため中間者を正規サーバーと誤認しうる。**非ループバック運用では信頼する CA 証明書を `sslrootcert` に設定した `sslmode=verify-full` を使用する**こと。SCRAM-SHA-256-PLUS の提示は既定無効。詳細は下記「wire-server の起動（TASK-73）」節・[`docs/design/tls-wire-connection.md`](docs/design/tls-wire-connection.md)・[`docs/design/tls-scram-design.md`](docs/design/tls-scram-design.md) を参照
- **バッチ検索の GPU 経路**: 一括インデクシング専用のバッチ検索（TASK-128〜130）は `wgpu`（=30.0.1・依存追加はオーナー承認済み〔2026-08-26〕）による実 GPU バックエンドを持ち、初期化失敗・実行時エラー時は CPU-SIMD 経路へ fail-closed に縮退する（詳細: [`docs/design/gpu-batch-wgpu-enablement.md`](docs/design/gpu-batch-wgpu-enablement.md)）。単発クエリ経路は引き続き CPU-SIMD のみ。GPU 側 workgroup 内部分 Top-k（共有メモリ上の bitonic ソート網＋CPU 側 `TopKSelector` 最終マージ）は [`docs/design/gpu-batch-topk.md`](docs/design/gpu-batch-topk.md)（Issue #535 で設計・#536 で実装済み・#537 で前後比較実測済み。readback バイト数は
12.66〜12.79x 削減を確定的カウンタで確認し、ADR ステータスは Accepted）
- **hybrid 検索の疎索引**: BM25 疎索引（`SparseIndex`）は転置索引（posting list）＋可視ビットマップ 1 パス走査方式で、RLS 可視集合へ統計（df・N・avgdl）自体を縮約する fail-closed 設計（posting へのスコアリング走査のみがコーパス文書数への線形走査から脱却し、可視集合走査 `O(|visible_ids|)`・スコアアキュムレータ初期化 `O(N)` は残る。詳細: [`docs/design/sparse-inverted-index.md`](docs/design/sparse-inverted-index.md)）
- **ANN 索引（opt-in）**: 既定の検索エンジンは厳密最近傍（brute-force）のまま不変。`SearchEngineKind::Hnsw`（自作 HNSW・依存追加なし）を明示的に選択したときのみ opt-in で有効化される（ADR: [`docs/design/ann-index-adoption.md`](docs/design/ann-index-adoption.md) B 案）。適用状況は `EXPLAIN` の `engine:`／`ann_plan:` 行で確認できる。前後比較・opt-in 手順の詳細は下記「ANN（HNSW）opt-in 手順と前後比較（Issue #413）」節を参照。索引ノードの f16 常駐（`ResidentPrecision::F16`。既定 f32・opt-in）と F16C／NEON fp16 デコード付き dot カーネルは [`docs/design/hnsw-f16-resident.md`](docs/design/hnsw-f16-resident.md)（Issue #514）を参照。索引ノードの対称 SQ8（i8）常駐（`ResidentPrecision::I8`。既定 f32・opt-in。次元ごと min/max 由来のスケールで凍結時に 1 回量子化し、索引ヒットの最終スコアは常に f32 アリーナ再計算のまま不変）は [`docs/design/hnsw-sq8-resident.md`](docs/design/hnsw-sq8-resident.md)（Issue #521）を参照。同索引ノードの整数 i8×i8 dot カーネル（VNNI 512bit／256bit・i16 widen フォールバック。ISA 間ビット一致）は同 doc「Issue #522」節を、aarch64 NEON dotprod（`vdotq_s32`）版は同 doc「Issue #525」節を参照
- **他実装比較・チップ別カーネル設計指針**: 他実装のホットパス手法・採否候補・ライセンス帰属は [`docs/design/hotpath-implementation-survey.md`](docs/design/hotpath-implementation-survey.md)、チップ別設計指針と Rust stable での intrinsics 可用性は [`docs/design/chip-kernel-guidelines.md`](docs/design/chip-kernel-guidelines.md)（いずれも調査記録・採用決定は各 Phase Issue）。コサイン距離の実装方式の比較（正規化帰着か、ノルム併用か）は [`docs/design/cosine-distance-method.md`](docs/design/cosine-distance-method.md)（Issue #1986・ステータス Proposed・オーナー確認待ち。`make bench-cosine-method`）。intrinsics 導入方針 ADR（unsafe 境界・set 構築ロード・ディスパッチ設計・toolchain 1.98・適用経路）は [`docs/design/simd-intrinsics-adoption.md`](docs/design/simd-intrinsics-adoption.md)（Issue #508・ステータス Proposed・オーナー承認待ち）。`isa.rs::dot_lanes` の零埋め固定長バッファによる分岐なし tail（AVX2／AVX-512／NEON。順序保存・既定経路は現行のスカラー tail のまま不変）は [`docs/design/dot-kernel-branchless-tail.md`](docs/design/dot-kernel-branchless-tail.md)（Issue #528。既定切替の採否は Issue #529 で dim 100／129／768 の前後比較実測により Rejected・現状維持確定。`BENCH_DOT_KERNEL_TAIL_AB=1 make bench-dot-kernel` で opt-in の tail A/B 実測を再現可能）。`search_range` の 4 行ブロック（AVX2+FMA／AVX-512F／NEON）カーネルの設計・生成コード検査で判明した SLP 再パック問題と対処は [`docs/design/dot-kernel-row-block.md`](docs/design/dot-kernel-row-block.md)（Issue #510・#511 実装済み。前後比較・採否記録は Issue #512（`BENCH_DOT_KERNEL_BLOCK_AB=1 make bench-dot-kernel`。「参考値・現状維持」。詳細は [`docs/design/dot-kernel-multi-accumulator.md`](docs/design/dot-kernel-multi-accumulator.md)「行間再利用（Issue #512）」節）実施済み。dim 閾値ディスパッチ（Issue #517・#518。既定閾値 768）の前後比較・閾値候補実測は
`scripts/bench_dot_kernel_ab.sh`（`dot_kernel_bench` の before/after 交互 min-of-N 実行ドライバ）で Issue #519 が本環境（共有 QEMU）の参考値を実測済み（詳細:
`docs/design/dot-kernel-multi-accumulator.md`「Issue #519 追記」節）。Phase 4（チップ最適カーネル群 #459）通しの着手前 SHA/適用後 SHA 前後比較・チップ別最速判定は [`docs/design/phase4-chip-before-after.md`](docs/design/phase4-chip-before-after.md)（Issue #530。`scripts/bench_chip_ab.sh`・`make bench-chip-ab` で本開発環境〔共有 QEMU〕参考値を実測済み。Apple M／AMD Zen／Intel 実機での実測はオーナー申し送り）

詳細なビヘイビア（106 件・12 領域）は spec リポの [`04-behavior/`](https://github.com/Fandhe-AI/fandhe-db-spec/tree/main/04-behavior) を唯一の正（SSOT）とします。

## 開発環境構築

```bash
git clone git@github.com:Fandhe-AI/fandhe-db.git
cd fandhe-db
make setup   # サブモジュール → rustup → lefthook（git hooks）を一括構築
```

`docs/spec`（`fandhe-db-spec`）は private リポジトリのため、アクセス権のない環境では submodule 取得が失敗します（`make setup` は警告のみで継続します）。実装コードのビルド・テストは `docs/spec` 抜きでも成立するよう維持します。

ビルド成果物（`target/`）は数十 GB に膨らみやすいため、ルート `Cargo.toml` の `[profile.dev.package."*"]` で依存クレート（workspace 外）のデバッグ情報を行番号のみにしています（`cargo build` 等の `dev` では `engine`・`wire-server` は full debuginfo のままで、`cargo test` が使う `[profile.test]` は依存を行番号のみ・`engine`・`wire-server` をデバッグ情報なしにしてテストビルドを短縮しています。panic 位置の行番号は残り、デバッガで依存の変数・型を見られなくなるのと、テスト時の `engine`・`wire-server` のバックトレースに行番号が出なくなるだけです。必要なら `CARGO_PROFILE_TEST_DEBUG=line-tables-only` で一時的に戻せます）。溜まった古い成果物は `cargo install cargo-sweep` のうえ `cargo sweep --time 14`（14 日以上使われていない成果物を削除）や `cargo sweep --installed`（rustup に現存しないツールチェーンでビルドした成果物を削除）で消せます。

### engine の結合テストの束ね方と個別実行

`crates/engine/tests/` の結合テストは、ファイルごとにテストバイナリを作るとリンク・共通モジュールの重複コンパイルでテストビルドが長くなるため、サブディレクトリ単位で少数のテストバイナリへ束ねています（`tests/<束ね先>/main.rs` が `mod <ファイル名>;` を並べる。束ね先は `sql_named`・`sql_t01_39`・`sql_t40_up`・`table_rls`・`core_misc`）。

```bash
# 束ね先の 1 ファイルだけ実行する（モジュール名＝元のファイル名で絞る）
cargo test -p fandhe-db-engine --test table_rls table24_sequence_nextval::
# 束ね先の全体を実行する
cargo test -p fandhe-db-engine --test sql_named
```

- 新しい結合テストは、これまでどおり `tests/<name>.rs` を置けば単独バイナリとして動く。束ねたい場合は適当な束ね先へ `git mv` して `main.rs` に `mod <name>;` を足す
- 束ね先は `Cargo.toml` の `[[test]]` で `test = false` にしてあり、`cargo test --workspace` の既定の選択には入らない（CI では rust-ci の `cargo test` と並列に `test-bundles` ジョブが流す。`.claude/rules/github-actions.md`「rust-ci の cargo test から外す結合テスト（束ね先）」）。全体は `make test`、束ね先だけは `--test <束ね先>` か `scripts/test_bundles.sh <engine|wire-server|all>` で流す。束ね先を新しく作ったら同じ形の `[[test]]` を足す（足し忘れは `scripts/test_bundles.sh` が CI で止める）
- 共通ヘルパー（`src/test_util/`）は束ね先の `main.rs` で 1 回だけ取り込み、各モジュールは `use crate::temp_db;` のように参照する
- 次のいずれかに当たるテストは別プロセスであることを前提にするため束ねず、`tests/` 直下に単独バイナリのまま置く: ①`feature` ゲート付き・`test-sync-points` 利用 ②プロセス全体で共有する状態（`OnceLock`・`static` 等）・環境変数・カレントディレクトリ・子プロセス・異常終了に依存 ③時間・スレッド数・メモリなどを計測 ④`bench` 共通 harness・fixture モジュール（`recall_engine`・`nl_qa` 等）を取り込む ⑤ `Makefile`・`scripts/`・CI から `--test <name>` で名指しされる（`--ignored` の層 B ゲート等）。判断に迷うものは束ねない側に倒す

### 変更ログのオラクル試験（強制有効化での結合テスト）

変更ログ（`--change-log`。RECOVER-14 ポインタ）の完全性は、各 commit のレコードを `table_image::capture` の
実差分と突き合わせるオラクルで検証します。lib の単体テストでは、変更ログを有効にした commit で常に走ります。
結合テスト（`tests/`）は、テスト専用の feature `change-log-oracle` と環境変数で、永続 `Storage` の open
時に変更ログを強制的に有効にして流せます（feature だけでは挙動は変わらず、`--all-features` の CI を壊しません）。

```bash
# 強制有効化 + 各 commit の突き合わせ（O(DB サイズ) / commit のため、遅延を測るテストは落ちる）
FANDHE_CHANGE_LOG_ORACLE=1 cargo test -p fandhe-db-engine --features change-log-oracle --no-fail-fast --test '*'
# 強制有効化だけ（検証なし）。遅延・件数を比べるテストはこちら
FANDHE_CHANGE_LOG_ORACLE=force cargo test -p fandhe-db-engine --features change-log-oracle --test catalog_latency
```

上の 2 段（除外するテストと理由つき）をまとめて流すのは `make change-log-oracle`（`scripts/change_log_oracle.sh`）です。CI はこれを結合テストの target 単位で 2 つに分けて並列に流し（`make change-log-oracle-shard SHARD=1|2`。2 つの和は `make change-log-oracle` と同じ）、集約ジョブ `change-log-oracle` が両方の成功を確かめます。

有効化そのものが差になるテスト（`persistence` の「redb の表一覧」の固定など）は、この実行では落ちます
（無効のときの期待値を固定しているため。落ちた内訳は `docs/design/change-log-pitr.md` の D11）。
SIGKILL での原子性は `cargo test -p fandhe-db-engine --test change_log_crash_atomicity`、有効時・無効時の
コストは `cargo bench -p fandhe-db-engine --bench change_log_bench -- <single|bulk|tables|limits>` で見られます。

### wire-server の結合テストの束ね方と個別実行

`crates/wire-server/tests/` も engine と同じ方式で、サブディレクトリ単位で少数のテストバイナリへ束ねています（`tests/<束ね先>/main.rs` が `mod <ファイル名>;` を並べる。束ね先は `http_nosql`・`wire_proto`・`wire_sql`・`wire_cli`・`tls_auth`）。

```bash
# 束ね先の 1 ファイルだけ実行する（モジュール名＝元のファイル名で絞る）
cargo test -p fandhe-db-wire-server --test wire_sql wire_cte::
# 束ね先の全体を実行する
cargo test -p fandhe-db-wire-server --test wire_cli
# 複数ファイルはフィルターごとに分けて実行する（名前フィルターは 1 つしか書けない）
cargo test -p fandhe-db-wire-server --test wire_sql wire_scan::
cargo test -p fandhe-db-wire-server --test wire_sql wire_aggregate::
# 単独のまま残したテストは従来どおり --test <ファイル名>
cargo test -p fandhe-db-wire-server --test wire_framing
```

- 新しい結合テストは、これまでどおり `tests/<name>.rs` を置けば単独バイナリとして動く。束ねたい場合は適当な束ね先へ `git mv` して `main.rs` に `mod <name>;` を足す
- 束ね先の扱い（`test = false`・`test-bundles` ジョブ・`make test`）は engine と同じ（上の「engine の結合テストの束ね方と個別実行」）
- 共通ヘルパー（`tests/common/`・`tests/http_common/`・`engine/src/test_util/`）は束ね先の `main.rs` で 1 回だけ `#[path]` 宣言し、各モジュールは `use crate::common;` のように参照する
- 束ねると同じプロセス内でテストが並行実行されるため、サーバーの起動・接続先は OS 割り当てポート（`127.0.0.1:0`）とテストごとに一意な一時ディレクトリ（pid・時刻・連番）で独立させている。固定ポート・固定パスを使うテストは束ねない
- 次のいずれかに当たるテストは束ねず、`tests/` 直下に単独バイナリのまま置く: ①`feature` ゲート付き・fault-injection（`fault_inject`・`failpoint` 等）②環境変数・`current_exe` による自己再起動（テスト名を子プロセスへ渡すもの）・`/proc`・`lsof`・異常終了（abort）に依存 ③時間・遅延の計測や経過時間のアサーション（`Instant`・`elapsed`・バックオフ・タイムアウト境界）④`bench` 共通 harness を取り込む ⑤ `Makefile`・`scripts/`・CI（`make tmp-leak-check` を含む）から `--test <name>` で名指しされる（`--ignored` の層 B・3 クライアント E2E 等）。判断に迷うものは束ねない側に倒す

### タスクランナー（Makefile）

`Makefile` は薄い入口で、複数行・条件分岐を伴う処理の実体は `scripts/` 配下の bash スクリプトにあります（Make を使わない場合の直接コマンド一覧は `scripts/help.sh`、`make help` でターゲット一覧を表示）。編集方針は [`.claude/rules/makefile.md`](.claude/rules/makefile.md)（make skill: `.claude/skills/make`）を参照してください。

| コマンド | 内容 |
| -------- | ---- |
| `make setup` | 開発環境の一括構築（submodule → rustup → lefthook） |
| `make ci` | CI（`.github/workflows/ci.yml`）と同等のチェックをローカル一括実行 |
| `make lint-docs` | ドキュメント／設定ファイル系 lint（markdownlint・yamllint・editorconfig-checker・commitlint） |
| `make fmt` / `make fmt-check` / `make lint` / `make test` / `make deny` | Rust 系チェック（workspace 追加により有効化済み） |
| `make test-default-build` | 既定ビルド（feature `fault-injection`・`wasm-udf` 無効）専用の回帰テスト（`ci` に含む）。`make test` は `--all-features` のため対象外のテストをピンポイント実行 |
| `make crash-test` / `make crash-test-interrupt` / `make crash-test-cross-table` / `make crash-test-ddl` / `make crash-test-txn-kill-points` / `make crash-test-unique-index` / `make crash-test-partitioned-dml` / `make tmp-leak-check` / `make core-api-check` / `make sort-determinism-check` / `make rejection-pin-check` / `make simd-codegen-check` | `ci` に含まれるガード系（クラッシュ耐性・テスト一時領域の残置検出・コア API 差分・ソート非決定性・拒否固定テストの注記検査・SIMD 生成コード検査）。個別実行や詳細は `make help` を参照 |
| `make check-cross` / `make simd-codegen-check-cross` | aarch64 クロスコンパイル確認（`ci.yml` の cross-check ジョブから実行。`ci` には含めない）。beta toolchain での週次先行検知は `toolchain-canary.yml` |
| `make scripts-test` | `scripts/tests` 配下の Python 補助スクリプトの単体テスト（要 `python3`・標準ライブラリのみ。`ci` に含む） |
| `make test-eval` | `scripts/eval` のユニットテスト（要 `python3`。CI には未配線） |
| `make docker-build` / `make docker-shell` / `make docker-ci` | Docker による環境非依存の開発・検証（`compose.yaml` 参照） |
| `make bench-simd` / `make bench-c1` / `make recall-regression` / `make precision-regression` | 時間依存・spec 閾値依存の回帰チェック（`ci` には含めない。`.github/workflows/bench.yml`・`recall.yml` から実行。`precision-regression` は目標値未確定のため `recall.yml` へ未接続。詳細は下記「`precision` 評価ハーネス」参照） |
| `make precision-report` | TASK-163 の判断材料レポート・パラメータ感度スイープ（実測値を標準出力へ出すため**ローカル専用**。CI・GitHub Actions からは実行しない） |
| `make e2e-three-client` | TASK-73（WIRE-1）／TASK-165（SQL-12・SEARCH-9）／TASK-168（SQL-13・SQL-14）／TASK-153（ERR-5。commit 後 panic 緊急応答の 3 クライアント detail 到達検証）／Issue #1177（WIRE-17・WIRE-18・SQL-16。SCRAM／psql `\copy` 往復／複数行 INSERT と NoSQL `rows[]` パリティ）／Issue #1176（WIRE-11・WIRE-13・WIRE-14・SQL-10。拡張クエリ・型復元・バイナリ受信）／Issue #2445（WIRE-14・WIRE-26。numeric のバイナリ結果・バイナリパラメータ）／Issue #2412（SQL-31・SQL-19・ERR-7。明示トランザクション内の述語形書き込みと 40001 の再試行）実 `psql`／`psycopg`／`pg` クライアント統合テスト（`ci` には含めない opt-in。要 `psql`・`python3`+`psycopg`・`node`+`pg`。`PSQL_BIN`/`PYTHON_BIN`/`NODE_BIN` で上書き可） |
| `make e2e-three-client-tls` | TASK-228（WIRE-9・WIRE-1）Issue #969: TLS 1.3 越しの実 `psql`／`psycopg`／`pg` クライアント統合テスト（`ci` には含めない opt-in。要 `psql`・`python3`+`psycopg`・`node`+`pg`。`PSQL_BIN`/`PYTHON_BIN`/`NODE_BIN` で上書き可。証明書・鍵は実行時に生成しリポジトリへは置かない） |
| `make e2e-three-client-http` | TASK-183（HTTP-13）NoSQL 表層（`--surface nosql`）の無改造 HTTP クライアント（curl／urllib／fetch）統合テスト（`ci` には含めない opt-in。要 `curl`・`python3`・`node`（≥18）。`CURL_BIN`／`PYTHON_BIN`／`NODE_BIN` で上書き可）。実行記録（`[e2e-record]`）を stderr へ出力する。PR 記録様式は `docs/design/three-client-e2e-harness.md` 参照 |

ターゲット一覧は `make help` で確認できます。

### wire-server の起動（TASK-73）

```bash
cargo run -p fandhe-db-wire-server -- --users <ユーザーストアのパス> --db <redb ファイルのパス> \
  [--bind 127.0.0.1:5432] [--surface sql|nosql] \
  [--search-engine default|hnsw|hnsw_f16|hnsw_i8] \
  [--hnsw-full-scan-ratio <num>/<den>] \
  [--hnsw-acorn-max-visible-ratio <num>/<den>] \
  [--hnsw-sparse-visited-max <N>] \
  [--hnsw-scope all|declared] \
  [--durability immediate|none] \
  [--require-operation-id] \
  [--change-log] [--change-log-archive-dir <dir>] [--change-log-retain-records <n>] \
  [--change-log-archive-interval-secs <1-86400>] \
  [--change-log-max-unarchived-bytes <n>] [--change-log-max-unarchived-records <n>] \
  [--replication-bind <addr>] [--replication-tls-cert <pem> --replication-tls-key <pem>] \
  [--replication-roles <file>] [--replication-allow <ip|cidr>]... \
  [--replication-max-connections <1-256>] [--replication-max-unacked-bytes <1024-4294967296>] \
  [--replication-ack-timeout-secs <1-3600>] [--replication-max-lag-records <1-1000000000>] \
  [--replication-sync-standby <role>]... [--replication-sync-commit remote_write|on|remote_apply] \
  [--replication-sync-timeout-secs <1-86400>] [--replication-sync-on-timeout degrade|reject] \
  [--require-where-for-dml] \
  [--max-dml-affected-rows <1-1000000>] [--max-insert-rows <1-1000000>] \
  [--batch-max-files <1-1000000>] \
  [--max-table-columns <1-256>] [--max-array-elements <1-1024>] [--max-enum-labels <1-256>] \
  [--max-catalog-objects-per-tenant <1-10000>] [--max-public-catalog-objects <1-10000>] \
  [--max-scanned-rows <1-1000000>] \
  [--max-group-by-columns <1-8>] [--max-groups <1-10000>] \
  [--max-temp-tables <1-64>] [--max-temp-bytes <1-67108864>] \
  [--max-functions <1-64>] \
  [--wasm-max-memory-bytes <65536-8388608>] [--wasm-max-call-duration-ms <100-5000>] \
  [--wasm-max-fuel <1-100000000>] \
  [--max-jsonpath-steps <1-4000000>] [--max-jsonpath-depth <1-1024>] \
  [--max-regex-pattern-len <1-4096>] [--max-regex-input-len <1-4194304>] \
  [--max-regex-compiled-size <1-10485760>] \
  [--max-text-query-terms <1-1024>] [--max-text-query-prefix-expansions <1-1024>] \
  [--max-sparsevec-nnz <1-16000>] \
  [--max-ts-headline-bytes <1-4194304>] [--max-ts-headline-fragments <1-1024>] \
  [--max-subquery-depth <1-4>] [--max-subquery-executions <1-16>] \
  [--max-cte-definitions <1-16>] [--max-cte-nesting-depth <1-4>] [--max-window-keys <1-8>] \
  [--max-join-relations <2-8>] [--max-join-input-rows <1-100000>] [--max-join-output-rows <1-100000>] \
  [--max-correlated-reevaluations <1-100000>] \
  [--max-recursive-cte-iterations <1-1000>] [--max-recursive-cte-rows <1-100000>] \
  [--max-plpgsql-statements <1-100000>] [--max-plpgsql-loop-iterations <1-1000000>] \
  [--max-plpgsql-nesting-depth <1-32>] [--max-plpgsql-body-bytes <1-65536>] \
  [--max-function-call-depth <1-32>] [--max-trigger-depth <1-16>] \
  [--max-result-rows <1-100000>] \
  [--write-lock-wait-ms <100-60000>] [--statement-timeout-ms <0-2147483647>] \
  [--read-timeout-secs <1-600>] [--max-connections <1-256>] [--max-prepared-statements <1-1024>] \
  [--max-transaction-duration-ms <100-60000>] [--max-transaction-statements <1-10000>] \
  [--partitioned-dml-chunk-rows <1-1000000>] [--partitioned-dml-scan-budget <1-1000000>] \
  [--partitioned-dml-max-hold-ms <100-5000>] \
  [--partitioned-dml-max-jobs-per-tenant <1-64>] [--partitioned-dml-max-jobs <1-64>] \
  [--partitioned-dml-max-interrupted-records <1-1000000>] \
  [--partitioned-dml-chunk-interval-ms <0-60000>] [--partitioned-dml-max-run-ms <0-86400000>] \
  [--ddl-allowed-users <user1>[,<user2>...]] \
  [--auth-method cleartext|scram-sha-256] \
  [--scram-mock-key-file <path>] \
  [--tls-cert <pem> --tls-key <pem> [--tls-mode require|allow] \
   [--tls-scram-channel-binding enable|disable]]
```

`--users`・`--db` はいずれも必須です（省略時は匿名ログイン・匿名 DB を暗黙生成せず
fail-closed で起動を拒否します）。

`--users` ファイルは**初期ブートストラップ専用**です（Issue #2238・SQL-39 (3)(5)）。起動時に、
ロールが 1 件も無いテナントでだけ、ファイルの各行から初期ロール（`LOGIN`・`CREATEROLE`・そのテナントの
オブジェクトへの全権限）を作ります。マーカー（テナント単位）が立った後の認証・権限は**カタログが正**で、
2 回目以降の起動ではファイルの資格情報（PHC・SCRAM 検証子）を読みません（ファイルが担うのは、素の
ユーザー名からテナントへの振り分けだけです）。

- ユーザーの追加は `CREATE ROLE`、パスワードの変更は `ALTER ROLE ... PASSWORD` で行います。ファイルを
  編集しても反映されず、食い違いは起動ログに行番号つきの警告として出ます（権限は広がりません）。
  削除したロールは、ファイルに行が残っていても再作成されません。
- `--ddl-allowed-users` は、初回の投入時の「DDL 権限を持つ初期ロール」の指定として写され、以後は
  永続の DDL 権限との**積**で判定されます（後から列挙に足しても DDL は広がらず、外せば狭まります）。
  列挙に無い初期ロールも、テナントの既存オブジェクトには全権限を持ちます（DDL を除く）。
- 既存の運用からの切り替え: アップグレード後の最初の起動で、ロール表が無い新規 DB のテナントは投入します。
  ロール表がある既存 DB（#1971 の運用）では、ロールが 0 件のテナントは投入を**見送り**、マーカーだけを
  書きます（以後そのテナントはファイル経由でログインできません。必要なら先に `CREATE ROLE` で
  ロールを作成してください）。ファイルに現れない既存テナントにも同じマーカーを書き、後からファイルへ
  古い行が戻っても再投入されません。ロールが既にあるテナントは、マーカーだけを補う「採用」になります（資格情報が空の同名ロールに
  限りファイルの値を取り込み、`--ddl-allowed-users` に列挙したロールへ DDL 権限を付けます。全権限は
  付けません）。SCRAM 方式へ切り替える場合は、採用したロールの検証子が空なら `ALTER ROLE ... PASSWORD` で
  設定してください。`--bind` 省略時は `127.0.0.1:5432`。psql・
psycopg・node pg から無改造で cleartext password 認証つき接続できます
（詳細: `docs/design/three-client-e2e-harness.md`）。

`--surface`（Issue #734・#735・TASK-171／HTTP-1・HTTP-9）はクエリ
インターフェースを SQL 表層（現行の PostgreSQL wire プロトコル）／NoSQL
表層（HTTP/1.1 最小サブセット。TASK-172 以降）の 2 択で排他選択する opt-in
CLI 引数です。未指定（または `sql`）は現行どおり SQL wire のまま不変です。
`sql`／`nosql` 以外の値・値欠落・2 回目以降の重複指定はいずれも fail-closed
で起動エラーとなり、既定へ黙って読み替わることはありません。両表層とも
bind アドレスの通信路保護要件検証（TLS 未構成時は loopback 限定。WIRE-7）を
共有した後にリスナーだけが分岐するため、`nosql` 選択時も非ループバック
bind は同じ理由で起動拒否されます。`nosql` を選択すると、選ばれていない
表層（SQL wire）のリスナーは一切 bind されず、代わりに HTTP/1.1 の
リスナーが 1 本だけ bind されます。読み取り 30 秒タイムアウト・同時接続数 64
（超過時は HTTP 503／`wire_code` `53300`）は SQL wire と同一契約で適用済み
です（Issue #743）。要求行・ヘッダ・本文の読み取りと解析、応答の書き込み・
不正フレーム時の有界な読み捨てクローズ、接続ハンドラ本体の `catch_unwind`
による panic 隔離は接続ハンドラ本体（Issue #747）として実装済みです。
`POST /v1/session`（Argon2id 照合・SQL wire と同一の固定遅延・ダミー KDF
対称性・セッション発行。Issue #752・TASK-174・HTTP-4・HTTP-6）・
`POST /v1/session/close`（`Authorization: Bearer` の受信データ経路検証・
ワンタイム失効。Issue #753・TASK-174・HTTP-8）は実装済みです。
`Authorization: Bearer` の欠落・重複・スキーム不一致・トークン不正・
失効済み・二重 close はいずれも `wire_code` `28000`（HTTP 401・
`WWW-Authenticate: Bearer` 付き）へ集約され、区別可能な情報は一切
返しません。`POST /v1/query` は `Authorization: Bearer` 検証（同じ `28000`
集約）を通過した要求のみを受け付け、クライアント自己申告の `tenant_id`
相当（JSON の未知キー・ヘッダ・パス位置のいずれも）は `wire_code` `42601`
で拒否します（テナント文脈はセッションに束縛された `PolicyContext` からの
み導出。Issue #754・TASK-174・HTTP-5・HTTP-6・HTTP-7）。検証を通過した
要求は、`op` フィールドを閉じた語彙 6 値（`search`／`scan`／`aggregate`／
`insert`／`update`／`delete`）の許可リストへ照らし、語彙外（DDL・UDF 呼び出し・
トランザクション制御を含む）は `wire_code` `0A000`（HTTP 501）で
拒否します（Issue #759・TASK-179・NOSQL-1・NOSQL-9。`update`／`delete` の
追加は Issue #875・NOSQL-12。語彙・スキーマ検証のみ実装済みで、束縛・
実行結線は Issue #876 の担当のため現時点では常に `0A000`（HTTP 501）に
留まります）。語彙内の要求は
本文スキーマ検証を経て、`scan` は束縛済み実行計画（`BoundScan`）へ写像し
`EngineCore` で実行して `{"columns":...,"rows":...,"row_count":...}` を
返します（`vector`／`plan`／`mode`／`hybrid` の付与・`explain: true` は
いずれも `wire_code` `42601` で拒否。Issue #766・TASK-176・NOSQL-3）。
`op: aggregate`（`explain: true` を除く単一行集計・`GROUP BY`／`HAVING`
集計の双方）は SQL テキストを組み立てずに `engine::sql::parser::BoundAggregate`
へ直接束縛・実行し、SQL 表層と同一の結果（NULL・オーバーフロー `22003`・
`VECTOR` 列拒否を含む）を返します（Issue #768・TASK-177・NOSQL-4）。
`group_by`（1〜8 列の列名配列。SQL-25 (d) の複数列 `GROUP BY` へ写像。
Issue #949・NOSQL-16 (b)）・`having`（`=`／`<`／`<=`／`>`／`>=` の 5 演算子）は
SQL-14／SQL-25 (d) の `GROUP BY` 実行計画（`engine::sql::group_by::
execute_grouped_aggregate`）へ写像し、列数上限（`MAX_GROUP_BY_COLUMNS`＝8）・
グループ数上限（`MAX_GROUPS`＝10,000）・グループキー累計バイト・`HAVING`
述語数上限の超過はいずれも `wire_code` `54000` で拒否します
（Issue #769・#949・TASK-177・NOSQL-5）。`op: search`（`vector`／`plan` 排他・
`hybrid`／`mode`／`columns`）は SQL 表層の検索 `SELECT` と同一形の
`engine::sql::parser::BoundStatement` へ束縛・実行し、`vector` 指定は
`EngineCore::execute_bound_search_in_session`、`plan` 指定は
`EngineCore::execute_bound_plan_search_in_session`（`USING PLAN` と同一の
fail-closed 判定順序・LLM 展開・`precision` 確信度ゲート〔SEARCH-9〕）へ
それぞれ委譲します。`explain: true` は `vector` 指定なら `wire_code`
`42601`、`plan` 指定なら `0A000`（正式な `explain` op 写像は NOSQL-10・
Issue #765 の担当）で拒否します（Issue #764・TASK-186・NOSQL-2）。
それ以外の op（`insert`）は現時点では暫定の `wire_code` `0A000`
（HTTP 501）を返します（束縛・実行計画への写像は Issue #771 の担当）。
`/v1/session`・
`/v1/session/close`・`/v1/query` の 3 エンドポイントは
バイト厳密一致でのみ受理し、それ以外のパス（完全未知パス・クエリ文字列
付き・末尾スラッシュ／余剰セグメント・大文字小文字違い等）はすべて
`08P01`（`unknown request target`。ルータでの判定）で拒否します。
`POST` 以外のメソッドは要求行パーサ（HTTP-2）の段階で先に `08P01`
（`invalid message frame`）として拒否されるため、ルータへは到達しません
（Issue #758・TASK-179・NOSQL-1。`/v1/query` 配下の tenant マーカー判定
〔`42601`。Issue #754〕は本 08P01 判定より優先します）。この `catch_unwind` は
`wire-server` を lib として使う
経路・テストでの防御であり、production バイナリでは起動時に導入する
panic hook（RECOVER-8）が unwind 前に `abort()` するため
`catch_unwind` へは実際には到達せず、1 接続の panic でも他接続を含め
プロセス全体が終了します（詳細: `crates/wire-server/src/http/conn.rs`
モジュール doc「panic 非伝播と RECOVER-8（fail-fast）との関係」節）。

NoSQL 表層の 3 エンドポイント・`op` 6 値それぞれの JSON スキーマ・応答形・
SQL 構文との対応表は `crates/wire-server/docs/nosql-api.md`（Issue #780）に
まとめています（上記段落は Issue #772 以降の `insert` 実装結線を未反映の
まま残しており、最新の契約は同ドキュメントを参照してください）。

`--search-engine`（Issue #656）は検索エンジン選択の opt-in CLI 引数です。
`--planner-endpoint`／`--planner-model`／`--embedder-hashing-dim`
（TASK-117）と同型の「プロセス起動時にのみ明示指定する注入点」で、未指定
（または `default`）は現行どおり brute-force のまま不変です。`hnsw`／
`hnsw_f16`／`hnsw_i8` を指定すると ANN（HNSW。下記「ANN（HNSW）opt-in 手順」
節参照）を索引ノード常駐精度 f32／f16／I8（SQ8）で有効化します。不正な値・
値欠落・2 回目以降の重複指定はいずれも fail-closed で起動エラーとなり、
既定へ黙って読み替わることはありません。選択結果は `EXPLAIN` の
`engine:`／`hnsw_params:` 行（Issue #411）で確認できます。ANN opt-in の性能
評価ベンチ（`RecallEngine`）が使う `brute_force` トークンは本 CLI では受理し
ません（本 CLI の語彙は `default`／`hnsw`／`hnsw_f16`／`hnsw_i8` の 4 値に限定）。
`--search-engine` は `CREATE INDEX`（索引宣言）の効果に対する上位スイッチでも
あります（Issue #1065）。`hnsw`／`hnsw_f16`／`hnsw_i8` を指定した場合に限り、
スカラー索引の宣言がそのテーブルの索引構築対象の列を絞り込みます（宣言なしの
テーブルは現行の自動挙動のまま）。HNSW 索引の宣言（`USING hnsw`）の効果は
`--hnsw-scope` で選びます（下記）。`default`（未指定）では宣言の有無・
`--hnsw-scope` の値によらず全テーブル厳密（brute-force）のまま挙動は変わり
ません。詳細は `docs/design/index-declaration-effects.md` 参照。

`--hnsw-scope`（Issue #1065）は HNSW opt-in（`--search-engine hnsw`／
`hnsw_f16`／`hnsw_i8`）時に HNSW を使うテーブルの範囲を選ぶ CLI 引数です。

| 値 | HNSW を使うテーブル | `USING hnsw` 宣言の効果 |
| --- | --- | --- |
| `all`（既定） | 全テーブル | カタログへ記録するのみ（経路・結果を変えない） |
| `declared` | `CREATE INDEX ... USING hnsw` を宣言したテーブルのみ | 宣言テーブルを HNSW（近似）へ、`DROP INDEX` で厳密へ戻す |

`USING hnsw (col)` は `vector_cosine_ops` の別名で、`vector_cosine_ops`／
`vector_l2_ops`／`vector_ip_ops`／`vector_l1_ops` を列の後ろに書けます（Issue #2239）。
`all` で宣言の無いテーブルに使う暗黙の HNSW の距離種別は cosine です。
HALFVEC 列には `halfvec_cosine_ops`／`halfvec_l2_ops`／`halfvec_ip_ops`／`halfvec_l1_ops` を使い（Issue #2016）、
`<=>` の kNN が HNSW を使います。HALFVEC 表は `all` でも宣言が無ければ厳密全走査です（暗黙の HNSW を作りません）。

未指定（`all`）は宣言導入前の opt-in 挙動とビット同一です。いずれの値でも
判定はテーブル単位で、あるテーブルへの宣言が他テーブルの経路・検索結果を
変えることはありません（`declared` では宣言したテーブル自身の探索方式だけが
近似／厳密の間で切り替わります）。索引カタログを読み取れない場合は索引を
使わない側（厳密）へ倒します。HNSW opt-in が無効な構成では値は参照されず
（組合せエラーにもしません）、`all`／`declared` 以外の値・値欠落・2 回目
以降の重複指定はいずれも fail-closed で起動エラーとなります。

`--hnsw-full-scan-ratio`／`--hnsw-acorn-max-visible-ratio`／
`--hnsw-sparse-visited-max`（Issue #657）はフィルタ付き ANN の探索パラメータ
opt-in CLI 引数です。`--search-engine` が `hnsw`／`hnsw_f16`／`hnsw_i8` の
いずれかのときのみ指定できます（`default`／未指定との組合せ・値欠落・形状
不正（`<num>/<den>` 以外／非負整数以外）・意味不正（分母 0・`num > den`・
`acorn_max_visible_ratio < full_scan_ratio`）・重複指定はいずれも fail-closed
で起動エラー）。未指定時の既定値は下表のとおりで、これまでの実装既定値の
まま不変です（`m`／`ef_*` の CLI 露出は引き続き対象外）。

| CLI フラグ | 意味 | 既定値 | 対応するベンチ env |
| ---------- | ---- | ------ | ------------------ |
| `--hnsw-full-scan-ratio` | 可視カーディナリティ切替の閾値比（Issue #409）。可視候補数 ÷ 索引ノード数がこの比未満なら plain scan | `1/10` | `BENCH_KNN_PROFILE_FULL_SCAN_RATIO` |
| `--hnsw-acorn-max-visible-ratio` | ACORN-1 の 2-hop 展開を有効化する可視比率の上限（Issue #501） | none（無効） | — |
| `--hnsw-sparse-visited-max` | visited 集合の実装切替閾値（Issue #497） | `0`（常に dense） | `BENCH_KNN_PROFILE_SPARSE_VISITED_MAX` |

`full_scan_ratio`／`acorn_max_visible_ratio` はテナント存在情報に繋がるため
`EXPLAIN` の `hnsw_params:` 行へは出しません（Issue #411 の非露出方針を維持。
`sparse_visited_max=` は Issue #497 で既に露出済みのため現状どおり出力され
ます。行末の `metric=` は Issue #1978 で追加した HNSW 宣言の距離種別です）。閾値の既定値の見直し・実測は Issue #659 の担当です。

`--durability`（Issue #850）は書き込みトランザクションの durability
（`engine::storage::WriteDurability`。Issue #849 が公開した構築時オプション）
を選ぶ opt-in CLI 引数です。`--search-engine` と同型の「プロセス起動時にのみ
明示指定する注入点」で、未指定（または `immediate`）は現行どおり
`WriteDurability::Immediate`（`redb` 自身の既定と同一。commit 完了までに
fsync 相当の同期を伴う）のまま不変です。不正な値・値欠落・2 回目以降の
重複指定はいずれも fail-closed で起動エラーとなり、既定へ黙って読み替わる
ことはありません。`none` を明示選択すると、commit 成功応答はディスクへの
永続を保証しなくなります（`recovery::fail_fast`（RECOVER-8）の
`abort()`・プロセス強制終了・電源断が発生すると、直前の `Immediate` commit
以降の commit が失われ得る損失ウィンドウの詳細は
`docs/design/ingest-write-path.md`「Issue #849 追記」節参照）。この安全上の
含意を運用者が見落とさないよう、`none` を選んだ場合に限り起動ログへ英語の
`WARNING` 行を 1 行出します（`immediate`・未指定では出力されません）。
`EXPLAIN` への durability 設定の露出は対象外です。

`--require-operation-id`（Issue #1703）は値を取らないスイッチで、指定すると
書き込み文の `USING OPERATION_ID` 省略を `23502` で拒否します（現行の必須
契約）。プロセス起動時にのみ指定でき、セッション・SQL からは変更できません。
重複指定・`=` 連結形・後続の値は fail-closed で起動エラーとなり、指定時に
限り起動ログへ英語の 1 行を出します。未指定時（既定）は省略を受理し、省略した
書き込みは台帳に記録しない通常の書き込みとして実行します（再送の検出はしません。
指定した場合の記録・重複拒否・内容照合は不変）。冪等な再送保護が必要な運用では
本スイッチで必須化してください。NoSQL（HTTP）の `insert`／`update`／`delete` も同じ契約です
（`operation_id` の欠落・`null`・空文字を既定で受理し、成功応答は `operation_id` キーを含みません。
Issue #2203）。分割実行 DML（`PARTITIONED`）は既定でも省略を
`23502` で拒否します（Issue #1704）。

`--require-where-for-dml`（Issue #2210）は値を取らないスイッチで、指定すると `WHERE` 句を書いていない
SQL の `UPDATE`／`DELETE` を、変更開始前に `42601` で拒否します（全行更新・全行削除への安全弁。
MySQL の `sql_safe_updates` 相当）。明示した述語（`WHERE TRUE` を含む）は拒否しません。未指定（既定）では
PostgreSQL と同じく `WHERE` 省略を受理します。プロセス起動時にのみ指定でき、セッション・SQL からは変更できません。
重複指定・`=` 連結形・後続の値は fail-closed で起動エラーとなり、指定時に限り起動ログへ英語の 1 行を出します。
NoSQL（HTTP）の `update`／`delete` は従来どおり filter 必須で、本スイッチの影響を受けません
（`docs/design/require-where-for-dml-cli.md`）。

`--stopwords-file`／`--synonyms-file`（Issue #2130）は、疎検索（BM25）のストップワード一覧・同義語辞書を
プロセス起動時にだけ読み込む opt-in の CLI 引数です。形式・上限・処理の順序は
`docs/design/stopword-synonym-files.md` を参照してください。不正・上限超過のファイル、値欠落、重複指定は
fail-closed で起動エラーとなり、エラー文にファイルの中身を出しません。セッション・SQL・HTTP からは
変更できず、未指定（既定）では従来どおりのトークン化です。

`--reranker <off|lexical|mmr|cross_encoder>`／`--rerank-window <N>`／`--rerank-mmr-lambda <0..1>`（Issue #2142・#2143）は、ハイブリッド検索の後段のリランカーと
リランク対象の窓幅 `W`（`1..=10000`、既定 200）を、プロセス起動時にだけ指定する opt-in の CLI 引数です。
既定は `off` で、結果もレイテンシも従来と変わりません。`precision` モードにはリランクを適用せず、密のみの検索には
埋め込みを読む `mmr` だけを適用します（`lexical` は適用外で素通し）。`mmr` は関連度と、既に選んだ結果との類似度を
λ（`--rerank-mmr-lambda`、`0..=1`、既定 0.5。`1` で元の順位、`0` で多様性が最大）で釣り合わせて選び直します。
λ は `mmr` 以外での指定、範囲外、不正な書式（符号・指数・`nan` など）を起動エラーにします。計算量は
`W × min(LIMIT+OFFSET, W) ≤ 1,000,000` に抑え、超える文はリランクせず従来どおりの結果で応答します。
リランカーの契約違反やテキスト長の上限超過は検索を拒否せず、リランキング前の順位で応答し、縮退は
実行ログ（固定の英語 1 行）とカウンタに残ります。語彙外・範囲外・重複指定・`off` のままの
`--rerank-window` は起動エラーになります（`docs/design/rerank-wiring-policy.md`）。

`--reranker cross_encoder`（Issue #2144）は、`--rerank-model <onnx>`・`--rerank-tokenizer <tokenizer.json>`
（どちらも必須）と `--rerank-timeout-ms <N>`（`1..=60000`、既定 1000）を伴います。engine の `cross-encoder`
feature 付きビルド（例: `cargo build --release -p fandhe-db-wire-server --features engine/cross-encoder`）
と、実行時の環境変数 `ORT_DYLIB_PATH`（ONNX Runtime の動的ライブラリ）が必要です。feature 無効のビルドでは
`cross_encoder` を起動エラーにします。モデルのパスは `..` を含められず、通常ファイルで、モデル 2 GiB・
トークナイザ 64 MiB 以下に限ります（読み込み時のみ一時的にモデルの約 2 倍のメモリを使います）。
読み込みに失敗すれば起動エラーで、エラー文にパスを出しません。推論が期限を超えた場合は検索を拒否せず、
リランキング前の順位で応答します（縮退はログとカウンタ `degraded_timeout` に残ります）。モデルファイルは
リポジトリにコミットしないでください。

`--change-log`（Issue #3067・#3069。RECOVER-14 ポインタ）は永続変更ログ（増分バックアップ・PITR の土台。
`docs/design/change-log-pitr.md`）を有効にする値なしスイッチです（既定は無効で、無効の DB の挙動・性能・
redb の内容は従来と変わりません）。指定すると、各 commit の変更（評価済みの値の after-image）が、データと同じ
redb トランザクションで DB 内の `change_log` 表へ追記されます。運用上の注意:

- **`--change-log` だけでは記録だけです。** アーカイブ先を指定しない限り、`change_log` 表は DB ファイルの中で
  増え続けます（行データを表とログに二重に持つため、書き込み量の多い DB ではファイルが無効時の約 3 倍、
  一括 ingest のスループットが約 0.6 倍になりました。実測は設計書の D11 を参照）。増分バックアップと
  PITR は下記のとおり使えます。
- **一度有効にした DB は、フラグなしでは起動できません。** 無効のまま書くとログに欠落（LSN の欠落）が
  生じるため、起動を固定文言で拒否します（`backup` サブコマンドの読み取りは影響を受けません）。`backup` で
  取った複製も変更ログを含むため有効扱いで、起動には `--change-log` が要ります。有効化を戻すには、
  サーバーを止めて `wire-server change-log-disable --db <path>` を実行します（下記）。
- 有効にしたことのない既存の DB に後からフラグを付けることはできますが、**それ以前の変更はログに
  ありません**（有効化前のベースからの PITR はできません）。
- 有効時は 1 回の commit に載せる変更に上限があり（キー 4M 個・128 MiB、レコード 256 MiB など）、
  超えた書き込みは `54000` で拒否されます（書き込みは何も反映されません。dim 128 の行で 1 commit 約 45 万行、
  無効時に通る大きな一括書き込みは `--max-insert-rows` を下げるか分割してください）。原因の区別は stderr の固定文言の
  1 行（`engine: change log: commit refused: ...`）で行えます。
- `--change-log` の重複指定・値つきは起動エラーです。

**無効化**（Issue #3093。RECOVER-14 ポインタ。判断は設計書の D13）:

- `wire-server change-log-disable --db <path> [--discard-unarchived]`: 停止中の DB の変更ログ（`change_log` 表と
  メタ表）を 1 回の commit で削除し、一度も有効にしていない DB へ戻します。稼働中のサーバーが開いている DB は
  拒否します（終了コード 1）。表のデータとアーカイブ先のファイルには触れません。
- **アーカイブしていないレコードがあると既定では拒否します**（何も書き換えません）。手順は、
  `--change-log-archive-dir` 付きで起動してアーカイブが追いつくまで待つ → サーバーを止める →
  （任意）`change-log-verify --archive-dir <dir> --db <path>` → `change-log-disable`。アーカイブを使わない運用や
  諦める場合だけ `--discard-unarchived` で破棄します（失うのはそのレコードが覆う区間への PITR・増分の能力で、
  表のデータは失われません）。
- 無効化後は、増分バックアップ・PITR・`change-log-verify --db` は「変更ログが有効でない」として終了コード 1 で
  拒否されます（無効化前のベースとアーカイブで無効化前の時点へ戻す PITR は引き続きできます）。
  `wire-server verify` は通ります。
- 再び `--change-log` を付けると DB 識別子が作り直され、以前のフルバックアップ・増分・アーカイブとは連鎖しません。
  新しいフルバックアップを取り、新しいアーカイブ先を使ってください。レプリカの DB には実行しないでください。

**アーカイブと保持**（Issue #2167。RECOVER-14 ポインタ。形式と判断は設計書の D6）:

- `--change-log-archive-dir <dir>`: 既存のディレクトリを指定すると、常駐スレッドが `change_log` 表のレコードを
  チェックサム付きのセグメントファイル（`fandhe-cl-*.seg`、権限 0600）へ周期的に書き出します
  （`--change-log-archive-interval-secs`、既定 10 秒）。既存のファイルは上書きも削除もしません。同名で内容が違う
  ファイルがあるときは書き出しを止め、stderr に固定文言を出します（水位は進まず、DB のログは消えません）。
  アーカイブ先は DB と別の媒体に置くことを推奨します。グループ・その他が書き込めるディレクトリ（スティッキー
  ビットの有無に依らず）は起動時に拒否されます（umask 002 で作ったものは `chmod 755` が要ります）。
  `--change-log` が前提です。
- `--change-log-max-unarchived-bytes <n>`・`--change-log-max-unarchived-records <n>`（Issue #3091。RECOVER-14 (2)
  ポインタ）: 未アーカイブの変更ログ量（バイト・件数。1 以上）の上限です。上限以上の間、書き込みは `54000` で
  拒否され（commit 前なので何も確定しません）、アーカイブが進めば再起動なしで再開します。`--change-log-archive-dir` が
  前提です（なければ起動エラー）。アーカイブ先を指定した起動ではバイト上限に 4 GiB を適用します（実装既定値）。
  到達・解消は stderr の固定文言で分かり、数値は埋め込み利用の運用者向け API だけで参照できます（SQL からは見えません）。
- `--change-log-retain-records <n>`: アーカイブ済みのレコードのうち新しい `n` 件を DB に残して、より古いものを
  DB から刈り込みます（`0` はアーカイブ済みのすべて）。**指定しなければ刈り込みません。** アーカイブされていない
  レコードは決して刈り込まれません。`--change-log-archive-dir` が前提です（なければ起動エラー）。
  刈り込みは世代を進めず、再起動後の `--change-log` の連続性検査にも影響しません。
- セグメントファイルは自動では消えません。保持しているフルバックアップから PITR するのに要らないものだけを、
  運用者が `wire-server change-log-cleanup --archive-dir <dir> --backup <フルバックアップ>...`（Issue #3092。
  `--backup` は繰り返し指定。既定は dry-run で、`--execute` を付けたときだけ消す）で消せます。消すのは
  最も古いバックアップの終点以前の、先頭からの連続区間だけです。任意で `--db <停止中の DB>`（DB 側の先頭行より
  前までに限る）・`--keep-secs <n>`（最後のレコードが新しいセグメントを残す）・`--keep-segments <n>`（末尾から
  n 個を残す）を足せますが、削除を減らす方向にしか働きません。増分バックアップは `--backup` に使えません。
  消した後の検査は `change-log-verify --archive-dir <dir> --db <db> --base <バックアップ>...` で行います
  （`--base` なしの検査は先頭の欠落として失敗します）。
- 検証: `wire-server change-log-verify --archive-dir <dir> [--db <path>]`。チェックサムの不一致、LSN の飛び、
  別 DB／別 timeline のセグメント、途中切れを非 0（終了コード 1）で報告します。`--db`（停止中の DB）を付けると
  先頭と末尾のセグメントの紛失も検出します（DB は読み取り専用で開き、書き込みません。書き込みを要する状態の DB は
  拒否するので、コピーを検査してください）。引数の不備は終了コード 2 です。
- 重複指定・不正値・前提の欠落は、DB を開く前に固定文言で起動エラーになります。

**増分バックアップ**（Issue #2168。RECOVER-13・RECOVER-14 ポインタ。形式と判断は設計書の D7）:

- `wire-server backup-incremental --db <停止中の DB> --base <直前のベース> --out <新規パス>`: ベース（フルバックアップの
  DB ファイル、または前回の増分）の次から最新までのログ区間を、チェックサム付きの 1 ファイルとして書き出します。
  DB は読み取り専用で開きます。既存の `--out` は上書きせず、他者が書き込めるディレクトリには書きません。連鎖が
  切れている（別 DB・別 timeline・区間が空・ログが刈り込み済み）ときは何も出力せず終了コード 1 で拒否します。
  保持設定で刈り込まれた区間は、`--change-log-archive-dir <アーカイブ先>` を付けるとアーカイブのセグメントから補えます
  （アーカイブに無い・壊れている場合は拒否）。
- **稼働中**のサーバーからは `wire-server backup-incremental --socket <バックアップ用ソケット> --base <直前のベース> --out <新規パス>`（`--db` と排他。Issue #3098。サーバーは `--change-log` と `--backup-socket` 付きで起動）で取れます。CLI がベースの終点を読み、終点と出力先をソケットへ依頼します（サーバーは運用者指定のファイルを開きません）。書き出しはサーバー内の読み取りトランザクション 1 本で書き込みを止めず、取得時点（増分の末尾）の状態になります。同時に実行できる書き出しはフル・増分を通じて 1 本で、実行中の依頼は終了コード 1 で返ります。
- `wire-server restore --from <ベース> --db <新規パス> --incremental <増分>...`: 増分を古い順に指定すると、ベースの
  複製へ適用してから検査・公開します。欠落・順序違反・別 DB・形式不正・チェックサム不一致(破損)は何も公開せず終了コード 1 で終わります。
  チェックサムは鍵なしの SHA-256 で、破損・不整合の検出であり認証ではありません(細工してチェックサムを
  計算し直したファイルは通ります)。増分とベースは信頼できる経路で受け渡してください(ベースの DB ファイルと
  同じ信頼境界)。復元した DB は元と同じ DB 識別子・timeline を持つため、別系統の増分を誤って適用しても検出
  できません(#2446 の timeline が前提)。
  稼働中のサーバーからの取得は未対応です。

**指定 LSN／時刻までの復元（PITR）**（Issue #2169。RECOVER-14 ポインタ。判断は設計書の D12、手順は [backup-restore-operations.md](docs/design/backup-restore-operations.md) の 4.5）:

- `wire-server restore --from <ベース> --db <新規パス> [--incremental <増分>...] [--change-log-archive-dir <dir>]
  (--until-lsn <n> | --until-time <RFC 3339>)`: ベースの複製へ増分・アーカイブのログを指定点まで適用してから検査・公開します。
  停止は commit 境界だけで、`--until-time` はゾーン必須です（この時刻を超える最初の commit の直前で止まります）。
- 指定できるのはベースの終点より後、入力したログ全体（増分とアーカイブ）の最大 LSN 以下です。範囲外・欠落・破損・
  別 DB・別 timeline は何も公開せず終了コード 1、引数の不備は DB を開く前に終了コード 2 です。
- 復元した DB は元と同じ DB 識別子・timeline のまま LSN が巻き戻るため、元のアーカイブ先とは別のアーカイブ先で
  運用してください（timeline の分岐は #2446 が前提）。

**レプリケーション受信側**（Issue #2174。RECOVER-15 ポインタ。判断は [docs/design/replication-streaming.md](docs/design/replication-streaming.md) の「実装判断（Issue #2174）」）:

- `wire-server replica --db <path> --primary <ip:port> --credentials <file>` で、`backup` で取ったベースのコピーを
  プライマリの `--replication-bind` に追従させます。受け取った変更を commit 番号順に原子的に適用して適用位置を永続化し、
  再接続・再起動では適用位置から再開します。順序違反・分岐・識別子や版数の不一致は何も適用せず終了コード 10 で停止し、
  プライマリの拒否は終了コード 11 で報告します。接続先は、`--primary-tls-cert <pem>`（プライマリの `--replication-tls-cert` と同じ
  証明書。ピン留めで検証し、一致を確かめてから資格情報を送る。Issue #2177）なしでは**ループバックのみ**で、非ループバックはピンがなければ
  起動拒否です。資格情報は `role:password` の 1 行のファイル（group／other から読めない権限）で渡します。

**再同期**（Issue #2176。RECOVER-15・RECOVER-13 ポインタ。判断は [docs/design/replication-streaming.md](docs/design/replication-streaming.md) の「実装判断（Issue #2176）」）:

- プライマリの保持範囲を外れたレプリカ（遅れが上限超過・開始位置が刈り込み済み）は、欠けた変更を飛ばさず、適用を止めて終了コード 11 と
  `resync required` の文言を標準エラーへ出します。作り直しは
  `wire-server replica-resync --socket <プライマリの --backup-socket> --out <新しいレプリカ DB> --primary <ip:port> --credentials <file>`
  です。稼働中のプライマリからフルバックアップを取り、整合検査・変更ログの連続性・プライマリへの確認を通ったものだけを `--out`
  （新規パスに限る。古い DB は上書きしない）へ公開し、`replica-resync written: base_lsn=<N>` を出します。続けて
  `replica --db <--out>` を**すぐに**起動してください（保持位置は起動まで登録されません）。確認接続も `--primary-tls-cert` で TLS にでき、
  ピン不一致なら何も公開しません。
- 終了コード: 0 成功、1 実行時の失敗、2 引数・パスの拒否、3 公開済みだが後始末を確かめられない、4・5 整合検査の矛盾・検査不能、
  10 ベースの変更ログが連続しない、11 プライマリの拒否（別系統・保持範囲の外・認証失敗）。失敗時は最終名に何も残りません。
- 復元の世代番号（`SHOW restore_generation`）は進めません（プライマリの値のまま）。出力先にはデータベースと同程度の空きが要ります。

**昇格**（Issue #3132。RECOVER-15 (4)(5) ポインタ。判断は [docs/design/replication-streaming.md](docs/design/replication-streaming.md) の「実装判断（Issue #3132）」、手順は [docs/design/replication-operations.md](docs/design/replication-operations.md) の 5）:

- 運用者の明示操作でレプリカをプライマリへ昇格します（自動フェイルオーバーではありません）。レプリカのプロセスを止めてから
  `wire-server replica-promote --db <レプリカ DB>` を実行すると、整合検査の後に変更ログの timeline を分岐させ、
  `replica-promote done: applied_lsn=<N>` と、旧プライマリで受け取っていない commit（`<N>` より後）が失われる旨を標準出力へ出します。
  昇格した DB は `--change-log`（新しい `--change-log-archive-dir`）付きの通常起動でプライマリになります。
- 終了コード: 0 成功、1 実行時の失敗（使用中など）、2 引数の拒否、4・5 整合検査の矛盾・検査不能、6 昇格は確定したが報告を標準出力へ書けなかった（再実行しない）、
  10 レプリカのベースでない・変更ログが連続しない。6 以外の失敗では DB を変えません。旧系統のレプリカ・旧プライマリは別の timeline として拒否され、新しいプライマリからの再同期が要ります。
- 復元（バックアップ・増分・PITR）と昇格の後は、復元元が払い出した OID を知らないため、OID を払い出す DDL は `55000` で拒否されます（読み取りは変わりません）。停止中の DB で `wire-server oid-floor --db <DB> --show` を実行すると
  `oid-floor status: suspended=<true|false> floor=<N> minimum=<M>` を出します。止めた復元元（昇格では止めた旧プライマリ）の `minimum` 以上を `wire-server oid-floor --db <DB> --floor <N>` で与えると再開します
  （終了コード: 0 成功、1 失敗、2 引数の拒否、7 下限が範囲外または `minimum` 未満で DB は変わらない、8 確定したが報告を書けなかった）。停止中の DB でサーバーまたは `replica` を起動すると、標準エラーへ固定文言の警告が 1 行出ます。稼働中の値やバックアップの値はその後の払い出しを含まないため使えません。下限の値は変更ログで運ばれ、昇格・復元をした DB の `minimum` は適用済みの範囲で旧プライマリの下限を引き継ぎますが、未適用の末尾は分からないため、再開には引き続き復元元の `minimum` 以上が要ります。復元元が失われた場合は、変更ログのアーカイブを末尾まで適用した DB の `minimum` を、アーカイブされていない末尾が無いと確かめられたときだけ使います。確かめられなければ下限を与えず、停止を維持します（固定の余裕を足しても再利用は防げません）。論理の `dump-restore` は対象外です。

**読み取りレプリカモード**（Issue #2175。RECOVER-15 ポインタ。判断は [docs/design/replication-streaming.md](docs/design/replication-streaming.md) の「実装判断（Issue #2175）」）:

- `wire-server --users <file> --db <base> --replica-primary <ip:port> --replica-credentials <file>` で、適用ループと通常の
  テナント向けリスナー（SQL・NoSQL）を同じプロセスで動かします。読み取りは適用済みの commit 境界の状態を返し、
  書き込み・DDL・`COPY FROM`・明示 `READ WRITE` は `25006` で拒否します（行・カタログ・採番は変わりません）。
- 適用の遅延は標準エラーだけで観測できます（テナントのセッションからは参照できません）。適用が停止したらプロセスを終了します
  （終了コード 10・11）。`--change-log`・`--replication-*`・`--backup-socket` とは併用できず、ベースでない DB は起動拒否です。
  プライマリが TLS なら `--replica-primary-tls-cert <pem>` でピンを渡します。

**レプリケーション送信側**（Issue #2173。RECOVER-15・WIRE-9 ポインタ。判断は [docs/design/replication-streaming.md](docs/design/replication-streaming.md) の「実装判断（Issue #2173）」）:

- `--replication-bind <addr>` で、テナント向けの `--bind` とは別のポートに専用のリスナーを作り、承認済みのレプリカへ変更ログの
  レコードを commit 番号順に送ります（非同期。レプリカの切断・遅延・停止はプライマリの書き込みを止めません）。TLS を構成しない場合は
  **ループバックだけ**を受け付け、非ループバックは起動エラーです（平文を外へ晒しません）。`--change-log` が前提です。
- **TLS（Issue #2177）**: `--replication-tls-cert <pem>`・`--replication-tls-key <pem>`（両方指定か両方なし。Ed25519 の証明書・鍵。
  テナント向けの `--tls-*` とは別）を構成すると、**全接続が TLS 1.3 必須**になり、非ループバックの bind が使えます。平文の接続は何も返さず
  閉じます。受信側は同じ証明書を `--primary-tls-cert` でピン留めし、提示された証明書が一致して初めて資格情報を送ります（CA チェーン・
  ホスト名の検証はしません）。手順は [docs/design/replication-operations.md](docs/design/replication-operations.md) の 2.3.1 にあります。
- 認証は専用のロール（`--replication-roles <file>`。`name:phc` の行。PHC は `wire-server hash-password` で作る）で行い、
  `--users` のテナントのロールでは接続できません。送信元は `--replication-allow <ip|cidr>`（繰り返し可・1 件以上が必須）で
  許可したものだけで、許可外には何も返さず閉じます。
- 受信側の確認応答（ack）で送信位置を管理し、確認応答前の区間は `--change-log-retain-records` による刈り込みから守ります。
  刈り込み済みの位置からの開始は拒否します（再同期は `replica-resync`。#2176）。
- 上限: `--replication-max-connections`（既定 8）、`--replication-max-unacked-bytes`（既定 64 MiB。送信済みで未確認の量）、
  `--replication-ack-timeout-secs`（既定 30。最も古い未確認レコードが送信から ack されないまま経過したレプリカだけを切る。
  読み取りが遅く書き込みが塞がるレプリカも同じ期限で切る）、`--replication-max-lag-records`（既定 100000。確認応答済みの位置から
  プライマリの最新までの遅れ。超えたレプリカは切断され保持位置が外れる）。不正値は DB を開く前に起動エラーです。
- 切断されたレプリカが再接続したとき、開始位置が刈り込み済み、または遅れの上限を超える位置なら `RESYNC_REQUIRED` で拒否されます
  （期待どおりの挙動。再同期は `replica-resync`。#2176）。認証に失敗し続ける送信元は、バックオフの間（最大 60 秒）何も返されずに閉じられます。
- **注意**: TLS を構成しないリスナーはループバック限定ですが、port-forward やプロキシで外へ出すと資格情報とレコードが平文で流れます。
  外へ出す構成は TLS を構成してください。`--replication-roles` は `--users` とは別のファイルを使ってください（形式が異なり、
  互いのファイルでは起動できません）。
- **同期レプリケーション（オプション。Issue #2245）**: `--replication-sync-standby <role>`（繰り返し可。`--replication-roles` に存在するロール）を
  指定すると、commit の成功応答を返す前に、指定した全ロールのレプリカの確認を待ちます（既定は非同期）。待つ段階は
  `--replication-sync-commit`（`remote_write`＝受信、`on`＝永続化〔既定〕、`remote_apply`＝適用。受信側の実装上 `on` と `remote_apply` は同じ）。
  `--replication-sync-timeout-secs` を指定すると上限を超えたときの扱いを `--replication-sync-on-timeout` で選びます
  （`reject`＝`state=may_be_committed` のエラー。データはプライマリに残る／`degrade`＝成功を返し、縮退中は待たずに、
  レプリカが追いついたら自動で解除）。上限を指定しない既定では無期限に待つため、**レプリカを失うと書き込みの応答が返らず接続が溜まります**
  （運用では上限と扱いの指定を推奨）。同期の水準はこの CLI だけで決まり、テナントのセッションからは変えられません。同期ロールの接続は 1 本までです。
  レプリカは版数 2 のプロトコルで接続するため、混在させるときはプライマリを先に更新してください。
- 運用手順（構成・監視・再同期・昇格）は [docs/design/replication-operations.md](docs/design/replication-operations.md) にまとめています。

**論理ダンプ**（Issue #2162。RECOVER-16 ポインタ。形式と判断は [docs/design/logical-dump.md](docs/design/logical-dump.md) の §12、手順は [backup-restore-operations.md](docs/design/backup-restore-operations.md) の 4.6）:

- `wire-server dump --db <停止中の DB> --out <新規ファイル> (--tenant <id> | --shared-only) [--schema-only | --data-only] [--format copy|insert]`:
  スキーマとデータを SQL スクリプト形式（版つきヘッダ・長さ付きの枠）で書き出します。`--tenant` は共有の定義に指定テナントの
  固有分と行を足した範囲、`--shared-only` は共有の定義だけです（どちらかが必須。全テナントを 1 回で書き出す指定はありません）。
  出力は 0600 の一時名に書いて成功したときだけ公開し、既存の `--out` は上書きしません。他テナントの行・名前は出力に現れません。
- `wire-server dump-restore --from <ダンプ> --db <新規パス> [--expect-tenant <id>]`: 一時名の新規 DB へ流し込み、整合検査に通ったときだけ新規パスへ
  公開します。復元先は新規パスだけを受け付け（既存は終了コード 2）、途中で失敗したら何も公開しません。ダンプファイルは
  untrusted として扱い、ヘッダ・枠・文の種別を検証しますが、書き込み SQL を運ぶ経路なので信頼できる出典のものだけを復元してください。
  `--data-only` のダンプは新規 DB へ復元できません（終了コード 4）。ヘッダのテナントは信用されるので、取り違えを防ぐには `--expect-tenant` を使います。
- 終了コード: 0=成功、1=実行時の失敗、2=引数／パスの拒否、3=公開済みだが後始末を確かめられなかった、4=ダンプファイルの拒否、
  5=復元結果の整合検査の失敗、6=公開済みだが中身なしで戻したマテリアライズドビューがある（名前と直し方は標準エラー。4〜6 は `dump-restore` のみ）。`--users` から起動したサーバーが
  作った DB も、ロール・権限・認証情報を含めて往復します（ダンプには旧形式のパスワードハッシュも入ります）。

変更ログを有効にした構成での結合テストの流し方（オラクル試験）は、設計書 `docs/design/change-log-pitr.md`
の D10・D11 を参照してください。
変更ログの有効化・アーカイブ・検証の運用手順は [`docs/design/backup-restore-operations.md`](docs/design/backup-restore-operations.md) の「5. 変更ログ」節を参照してください（Issue #2158）。

`--english-stemmer`（Issue #2129・#3050）は値を取らないスイッチで、疎検索の英語トークンを語幹にそろえる
（索引とクエリの両方。起動時固定）。engine の `english-stemmer` feature 付き（`--features engine/english-stemmer`）の
ビルドでのみ受理し、既定ビルドでは固定文言で起動エラーになる（重複指定も起動エラー）。CJK には適用しない。
現状 `ts_headline` の強調には反映されない（`docs/design/stemming-crate-adoption.md`）。

`--max-dml-affected-rows`・`--max-insert-rows`（Issue #997。オーナー判断の
改訂・2026-09-27）は、それぞれ述語形 `UPDATE`／`DELETE`（`WHERE` 句付き）の
1 文あたり影響行数上限・複数行 `VALUES` の 1 文あたり行数上限を、プロセス
全体に対して設定する opt-in CLI 引数です。`--search-engine`／`--durability`
と同型の「プロセス起動時にのみ明示指定する注入点」で、セッション・テナント
単位では設定できません。**汎用 RDB（PostgreSQL 等）の挙動に合わせ、いずれも
未指定時は既定で上限なし**です（BREAKING CHANGE: 以前の実装既定値
〔1,000〕を超える行数でも、本フラグを指定しない限り成功します）。指定可能
範囲は `1`〜`1,000,000`（総走査行数上限と同値）で、範囲外の値・非数値・
値欠落・2 回目以降の重複指定はいずれも fail-closed で起動エラーとなり、
既定へ黙って読み替わることはありません。上限を明示指定して超過した場合の
応答（`wire_code` `54000`・副作用ゼロ）自体の契約は変わりません。上限を
指定しない場合でも、既存の SQL 文長上限・1 文あたり総走査行数上限
（`MAX_SCANNED_ROWS`）は変更されないため、計算量 DoS に対する資源上限は
引き続き機能します。行の形の一括投入（複数行 `VALUES`・UPSERT・NoSQL `rows[]`・
`COPY FROM`）の行数は、本フラグ（指定時）に加えて一括投入の別上限
`batch_limits.max_batch_chunks`（1 行 = 1 チャンク。既定 4096。環境変数
`FANDHE_DB_BATCH_MAX_CHUNKS`）も通ります。`--batch-max-files`／
`FANDHE_DB_BATCH_MAX_FILES`（`max_files_per_batch`。既定 64）は行の形に効かない
（Issue #3308・#3309）ため、実効行数上限は本フラグ（指定時）と
`max_batch_chunks` の小さい方です。SQL テキストでは、これより先に 1 メッセージ
1 MiB（`54000`）・SQL のトークン数と文長の上限（`42601`。列数が多いと数千行で
届きます）が効く場合があります。`--max-insert-rows` を明示指定し、その値が
`max_batch_chunks` を超える場合、起動ログへ `WARNING` 行が 1 行出ます（引き上げ手段は
`FANDHE_DB_BATCH_MAX_CHUNKS` のみ案内します。`--max-insert-rows` 未指定〔既定〕では
出ません。詳細: `docs/design/predicate-dml-exec.md` §6）。

分割実行 DML（Issue #1129。設計: `docs/design/partitioned-dml.md`）は、述語形
`UPDATE`／`DELETE` の末尾に `USING OPERATION_ID '<id>' PARTITIONED [CHUNK <n>]` を付けると、
対象をキー順のチャンクに区切って**チャンクごとに commit** する非原子の実行です。要点は次のとおりです。

- 途中状態は他のセッションから見えます（全体を 1 回で commit する原子実行ではありません）。
  実行開始後にカーソルより前へ入った行は対象外です。
- 完了すると `UPDATE n`／`DELETE n`（再開をまたいだ累計）を返します。1 チャンク以上 commit した後に
  止まると SQLSTATE `VD001`（`PARTIAL_COMPLETION`）、取り消された場合は `VD002`
  （`PARTITIONED_DML_CANCELLED`）を返し、HTTP では 409 に射影します。1 件も commit していない
  失敗は原因のコードのまま返ります。
- **同じ文を同じ `operation_id` で再送すると、保存したカーソルから再開します**（内容が違えば
  `22023`、完了済みなら `23505`、実行中なら `55P03`）。
- 明示トランザクション・複数文メッセージの中では `25001` で拒否します（黙って原子実行へ
  切り替えません）。単一行形・`RETURNING`・`INSERT`・`TRUNCATE` との併用は `42601` です。
- `CHUNK <n>` はサーバー設定のチャンク幅より小さい方向にだけ変えられます（超過は `22000`）。
- 進捗照会は `SHOW PARTITIONED DML '<id>' ON <table>`、取り消しは
  `CANCEL PARTITIONED DML '<id>' ON <table>`（次のチャンク境界で止め、commit 済みのチャンクは戻りません）、
  実行せずに内容を見るには `EXPLAIN UPDATE|DELETE ... PARTITIONED` を使います。
  照会・取り消しは自テナントのジョブだけを対象にし、該当なし・他テナント・存在しないテーブルは
  同じ応答（`status`・`rows` の 2 列で 0 行）になります。
- NoSQL（HTTP）表層では、述語形 `update`／`delete` に `"mode": "partitioned"`（任意で `"chunk"`）を付けると同じ実行器・同じ内容照合ハッシュで実行され（SQL との間でも再送で再開できます）、進捗照会・取り消しは `show_partitioned_dml`／`cancel_partitioned_dml` op を使います。部分完了（`VD001`）・取り消し（`VD002`）は 409 で、本文の `error.data` に `committed`・`operation_id` が入ります（`crates/wire-server/docs/nosql-api.md`）。

`--partitioned-dml-chunk-rows`（既定 1,000）・`--partitioned-dml-scan-budget`（既定 100,000）・
`--partitioned-dml-max-hold-ms`（既定 1,000）・`--partitioned-dml-max-jobs-per-tenant`（既定 1）・
`--partitioned-dml-max-jobs`（既定 4）・`--partitioned-dml-max-interrupted-records`（既定 1,000）は、
分割実行の資源上限をプロセス全体に対して起動時に設定します（環境変数なし。範囲外・非数値・値欠落・
重複指定・組合せ違反〔テナント単位 > 全体〕は起動エラー）。

`--partitioned-dml-chunk-interval-ms`（既定 0＝待たない・範囲 `0..=60000`）はチャンク commit 後の
待機時間で、待機中は writer を保持せず、取り消しと文の期限は待機中も効きます。
`--partitioned-dml-max-run-ms`（既定 0＝無効・範囲 `0..=86400000`）は 1 回の実行の経過時間の上限で、
超えるとチャンク境界で止めて `VD001` を返します（ジョブ全体ではなく 1 回の実行にかかり、同じ
`operation_id` での再送は保存済みカーソルから再開して経過時間を 0 から数え直します）。いずれも
未指定なら従来どおりの動作です（環境変数なし。範囲外・非数値・値欠落・重複指定は起動エラー）。

`--batch-max-files <N>`（Issue #1166）は `batch_limits.max_files_per_batch`
（ファイル形バッチだけに効く 1 バッチ件数上限。既定 64。複数行 `VALUES`・UPSERT・
NoSQL `insert` の `rows[]`・`COPY FROM STDIN` には効きません。Issue #3308・#3309）を
プロセス全体に対して起動時に設定します。優先順位は **CLI 明示 > 環境変数 `FANDHE_DB_BATCH_MAX_FILES`
> 既定 64** です。指定可能範囲は `1`〜`1,000,000`。範囲外・非数値・値欠落・
2 回目以降の重複指定は fail-closed で起動エラーです。環境変数側も同じ範囲
検証を通り、範囲外（上限超過を含む）は既定 64 へ倒れます（従来は 0・非数値のみ
既定へ倒れ、上限はありませんでした）。

`--max-table-columns <N>`（既定 256・範囲 `1`〜`256`）・`--max-array-elements <N>`（既定 1,024・
範囲 `1`〜`1,024`）・`--max-enum-labels <N>`（既定 256・範囲 `1`〜`256`）（Issue #1548・SQL-46）は、
1 テーブルの列数・配列列 1 個の要素数・ENUM 型 1 個のラベル数の上限を、プロセス全体に対して起動時に
**下げる方向だけ**設定します（未指定は現行のハード上限と同じ値で、挙動は変わりません）。設定値は
`CREATE TABLE`・`ALTER TABLE ... ADD COLUMN`・`ALTER COLUMN ... TYPE`・`CREATE TYPE ... AS ENUM` の
新しい定義にだけ効き、すでに作成済みのテーブル・型の読み出しや書き込みには影響しません（上限を
下げて再起動しても既存データは読めます）。超過時の SQLSTATE は従来と同じで、列数・ラベル数は `54000`、
配列の `[N]` 宣言は `42601` です。`<型>[]`（要素数省略）は設定値を要素数上限にします。範囲外・非数値・
値欠落・2 回目以降の重複指定は fail-closed で起動エラーです。上限を引き上げることはできません
（詳細: [docs/design/schema-limits-cli.md](docs/design/schema-limits-cli.md)）。

`--max-catalog-objects-per-tenant <N>`・`--max-public-catalog-objects <N>`（既定 10,000・範囲 `1`〜`10,000`）
（Issue #4551・SQL-46）は、ENUM 型・ビュー・索引・SEQUENCE・matview の数の上限を、テナントの全 SCHEMA の
合計と共有の `public` のそれぞれについて**下げる方向だけ**設定します。値は 5 種別それぞれに適用し、超過する
作成は `54000` です。既存のオブジェクトは上限を超えていても読めて使え、削除できます。`dump-restore` は
単位の上限を適用しません（既定値で復元します）。復元後に下げた構成で起動すると、復元済みのオブジェクトは
使えて削除でき、上限に達している単位・種別の新規作成だけが `54000` になります。全体のハード上限
（種別ごとに 10,000）は残り、`public` の件数も含むため、既定のままでは 1 テナントや `public` が使い切れます。
テナントを分離するには両方のフラグを指定し、「テナント単位の上限 × テナント数 ＋ `public` の上限」が
全体の上限以下になる値にしてください。

`--max-scanned-rows <N>`（既定・ハード上限 1,000,000・範囲 `1`〜`1,000,000`）（Issue #1549・SQL-46）は、
1 文あたりの総走査行数上限を、プロセス全体に対して起動時に**下げる方向だけ**設定します（未指定は
現行のハード上限と同じ値で、挙動は変わりません）。述語形 `UPDATE`／`DELETE` の候補列挙・辞書
スナップショット構築・ファイル形 `INSERT` の置換前走査に効き、超過時は従来と同じ `54000` で拒否して
副作用を残しません。分割実行 DML の `--partitioned-dml-scan-budget` とは連動しません（組合せでも起動は
拒否しません）。範囲外・非数値・値欠落・2 回目以降の重複指定は fail-closed で起動エラーです。上限を
引き上げることはできません（詳細: [docs/design/scan-limits-cli.md](docs/design/scan-limits-cli.md)）。

`--max-group-by-columns <N>`（既定 8・範囲 `1`〜`8`）・`--max-groups <N>`（既定 10,000・範囲 `1`〜`10,000`）
（Issue #1550・SQL-46）は、`GROUP BY` のキー列数と 1 クエリが生成できるグループ数の上限を、プロセス全体に
対して起動時に**下げる方向だけ**設定します（未指定は現行のハード上限と同じ値で、挙動は変わりません）。
設定値は集計の実行段（単一表・`SELECT DISTINCT`・集合演算の集計枝・ビュー・JOIN の集計・`DECLARE CURSOR` の
内側）に効き、超過時の SQLSTATE は従来と同じ `54000` です。集計の `LIMIT` の範囲とウィンドウ関数の
パーティション上限はハード上限のままです。範囲外・非数値・値欠落・2 回目以降の重複指定は fail-closed で
起動エラーです。上限を引き上げることはできません
（詳細: [docs/design/group-by-limits-cli.md](docs/design/group-by-limits-cli.md)）。

`--max-temp-tables <N>`（既定 64・範囲 `1`〜`64`）・`--max-temp-bytes <N>`（既定 67,108,864・範囲
`1`〜`67,108,864`）（Issue #1683・TABLE-44）は、一時表（`CREATE TEMP TABLE`）の 1 セッション（接続）あたりの
件数と総バイト数（確保済みページ総量）の上限を、プロセス全体に対して起動時に**下げる方向だけ**設定します（未指定は
既定のハード上限と同じ値で、挙動は変わりません。メモリの最悪値は「最大接続数 × バイト上限」です）。
超過時の SQLSTATE は `54000` です。範囲外・非数値・値欠落・2 回目以降の重複指定は fail-closed で
起動エラーです。上限を引き上げることはできません（詳細: [docs/design/temp-table.md](docs/design/temp-table.md)）。
一時表には永続表と同じ `INSERT`／`UPDATE`／`DELETE`／`TRUNCATE`／`SELECT`／`COPY`・制約・索引（`CREATE [UNIQUE] INDEX`）
が使えます（Issue #1684）。書き込みは `operation_id` 台帳の対象外（`USING OPERATION_ID` は `0A000`）で、
一時表と永続表を 1 文で参照する文・`ALTER TABLE`・カーソル・`VECTOR` 列は `0A000` です。

`--wasm-max-memory-bytes <N>`（既定・上限 8388608、範囲 `65536`〜`8388608`）・
`--wasm-max-call-duration-ms <N>`（既定・上限 5000、範囲 `100`〜`5000`。100 ms 刻みへ切り捨て）・
`--wasm-max-fuel <N>`（既定・上限 100000000、範囲 `1`〜`100000000`）（Issue #1927・EXT-6／EXT-9）は、
WASM UDF サンドボックスの線形メモリ・呼び出し 1 回の実行時間・燃料（命令数予算）の上限を、
プロセス全体に対して起動時に**下げる方向だけ**設定します（未指定はハード上限と同じ）。
上限を超えた呼び出しは文全体が `54000` で拒否され、プロセスとセッションは生存します。
範囲外・非数値・値欠落・重複指定は起動エラーです。実際に効くのは engine の `wasm-udf` feature を
有効にしたビルドだけです（既定ビルドではフラグは検証されるだけで、WASM UDF は実行できません）。

`--max-functions <N>`（既定 64・範囲 `1`〜`64`）（Issue #1922・SQL-66 (5)）は、`CREATE FUNCTION` の件数上限を、
プロセス全体に対して起動時に**下げる方向だけ**設定します（未指定は従来のハード上限 64 と同じで、挙動は変わりません）。
DDL 権限のあるセッションのテナントごとのカタログ件数（型付き引数・RETURNS 付きを含む）に効き、
超過時の SQLSTATE は `54000` です。
DDL 権限の無いセッションの `CREATE FUNCTION`・`DROP FUNCTION` は `42501` で拒否されます。上限を下げて再起動しても、既存の関数は読み込まれて呼べます
（新規の作成だけが拒否されます）。範囲外・非数値・値欠落・2 回目以降の重複指定は fail-closed で起動エラーです。
上限を引き上げることはできません（詳細: [docs/design/udf-catalog.md](docs/design/udf-catalog.md)）。

`--max-jsonpath-steps <N>`（既定 4,000,000・範囲 `1`〜`4,000,000`）・`--max-jsonpath-depth <N>`（既定 1,024・
範囲 `1`〜`1,024`）（Issue #2184・TABLE-25）は、jsonpath 評価器の評価ステップ数と再帰深さの上限を、
プロセス全体に対して起動時に**下げる方向だけ**設定します（未指定は評価器のハード上限と同じ値です）。
超過時の SQLSTATE は `54000` で、`silent` でも抑止されません。設定値は SQL の `jsonb_path_*`
（Issue #2185）・`@?`／`@@`（Issue #2186）・`JSON_EXISTS`・`JSON_VALUE`・`JSON_QUERY`（Issue #2187）の評価に適用されます。範囲外・非数値・値欠落・2 回目以降の重複指定は
fail-closed で起動エラーです。上限を引き上げることはできません
（詳細: [docs/design/jsonpath-limits-cli.md](docs/design/jsonpath-limits-cli.md)）。

`--max-regex-pattern-len <N>`（既定 4,096・範囲 `1`〜`4,096`）・`--max-regex-input-len <N>`（既定 4,194,304・範囲 `1`〜`4,194,304`）・`--max-regex-compiled-size <N>`（既定 10,485,760・範囲 `1`〜`10,485,760`）（Issue #1786・SQL-55）は、正規表現マッチャ（`engine::regex_match`）のパターン長（バイト）・入力長（バイト）・コンパイル後サイズの上限を、プロセス全体に対して起動時に**下げる方向だけ**設定します（未指定はハード上限と同じ値です）。超過時の SQLSTATE は `54000` です。マッチャは線形時間の `regex` クレートで実装し、後方参照・先読み等は `0A000`、構文誤りは `2201B` で拒否します。SQL 表層（`~`／`~*`・`SIMILAR TO`）への配線は後続 Issue（#1787・#1788）で、現時点でこれらの上限が効く SQL 構文はありません。範囲外・非数値・値欠落・2 回目以降の重複指定は fail-closed で起動エラーです（詳細: [docs/design/regex-limits-cli.md](docs/design/regex-limits-cli.md)・[docs/design/regex-matcher.md](docs/design/regex-matcher.md)）。

`--max-text-query-terms <N>`（既定 1,024・範囲 `1`〜`1,024`）・`--max-text-query-prefix-expansions <N>`（既定 1,024・範囲 `1`〜`1,024`）（Issue #2115・SEARCH-12）は、全文検索クエリの項数（`or` のグループごとの一意な語の総和）と前方一致（`語*`）の展開語数（可視集合で出現する語のみ）の上限を、プロセス全体に対して起動時に**下げる方向だけ**設定します（未指定はハード上限と同じ値です）。超過時の SQLSTATE は `54000` で、一部の語だけで黙って検索することはありません。`HYBRID` の検索語（SQL）と NoSQL の `hybrid.text` は、フレーズ（`"語 語"`）・`or`・除外（`-語`）・前方一致（`語*`）のクエリ構文として解釈され（Issue #2116。演算子を含まない検索語は従来と同じ結果。`USING PLAN` の検索語は構文を解釈しません）、これらの上限が効きます。範囲外・非数値・値欠落・2 回目以降の重複指定は fail-closed で起動エラーです（詳細: [docs/design/text-query-limits-cli.md](docs/design/text-query-limits-cli.md)）。

`--max-sparsevec-nnz <N>`（既定 16,000・範囲 `1`〜`16,000`）（Issue #2027・TABLE-47 (2)）は、`SPARSEVEC(N)` 列へ書き込む値の非ゼロ要素数の上限を、プロセス全体に対して起動時に**下げる方向だけ**設定します（未指定はハード上限と同じ値です）。超過時の SQLSTATE は `54000` です。上限を下げて再起動しても既存の行は読め、下げた値は新しく書き込む値にだけ効きます。範囲外・非数値・値欠落・2 回目以降の重複指定は fail-closed で起動エラーです（詳細: [docs/design/sparsevec-limits-cli.md](docs/design/sparsevec-limits-cli.md)）。

`--max-ts-headline-bytes <N>`（既定 4,194,304・範囲 `1`〜`4,194,304`）と `--max-ts-headline-fragments <N>`（既定 1,024・範囲 `1`〜`1,024`）（Issue #2125・SEARCH-14）は、SQL 関数 `ts_headline` の出力のバイト長と `MaxFragments` オプションの値の上限を、プロセス全体に対して起動時に**下げる方向だけ**設定します（未指定はハード上限と同じ値です）。超過時は結果を切り詰めずに SQLSTATE `54000` で拒否します。`ts_headline` は HTML などをエスケープしないため、結果を HTML として表示する場合は表示する側でエスケープしてください。範囲外・非数値・値欠落・2 回目以降の重複指定は fail-closed で起動エラーです（詳細: [docs/design/ts-headline-limits-cli.md](docs/design/ts-headline-limits-cli.md)）。

`--max-window-keys <N>`（既定 8・範囲 `1`〜`8`）（Issue #1900・SQL-46・SQL-64）は、ウィンドウ項目の `PARTITION BY`／`ORDER BY` の
キー数上限（両句で 1 つの値を共有）を、プロセス全体に対して起動時に**下げる方向だけ**設定します（未指定は現行の
ハード上限 8 と同じ値で、挙動は変わりません）。設定値は構文解析段で判定し、超過時の SQLSTATE は従来と同じ `54000`
です。範囲外・非数値・値欠落・2 回目以降の重複指定は fail-closed で起動エラーです
（詳細: [docs/design/window-limits-cli.md](docs/design/window-limits-cli.md)）。

`--max-subquery-depth <N>`（既定 4・範囲 `1`〜`4`）・`--max-subquery-executions <N>`（既定 16・範囲 `1`〜`16`）・
`--max-cte-definitions <N>`（既定 16・範囲 `1`〜`16`）・`--max-cte-nesting-depth <N>`（既定 4・範囲 `1`〜`4`）
（Issue #1552・SQL-46）は、サブクエリの入れ子深さ・1 文あたりの内側サブクエリ実行回数・CTE 定義数・
CTE 連鎖の深さの上限を、プロセス全体に対して起動時に**下げる方向だけ**設定します（未指定は現行のハード上限と
同じ値で、挙動は変わりません）。設定値は構文解析段とサブクエリ解決段に効き、超過時の SQLSTATE は従来と
同じ `54000` です。保存済みビュー本文の再検証はハード上限のままなので、上限を下げて再起動しても既存ビューは
参照できます。範囲外・非数値・値欠落・2 回目以降の重複指定は fail-closed で起動エラーです。上限を引き上げる
ことはできません（詳細: [docs/design/nesting-limits-cli.md](docs/design/nesting-limits-cli.md)）。

`--max-join-relations <N>`（既定 8・範囲 `2`〜`8`）・`--max-join-input-rows <N>`（既定 100,000・範囲 `1`〜`100,000`）・
`--max-join-output-rows <N>`（既定 100,000・範囲 `1`〜`100,000`）（Issue #1551・SQL-46）は、JOIN のリレーション数・
1 辺の可視入力行数・結合の出力行数の上限を、プロセス全体に対して起動時に**下げる方向だけ**設定します
（未指定は現行のハード上限と同じ値で、挙動は変わりません）。設定値は JOIN の実行段にだけ効き、超過時の SQLSTATE は
従来と同じ `54000` です（拡張プロトコルでは Describe は成功し Execute で拒否されます）。範囲外・非数値・値欠落・
2 回目以降の重複指定は fail-closed で起動エラーです。上限を引き上げることはできません
（詳細: [docs/design/join-limits-cli.md](docs/design/join-limits-cli.md)）。

`--max-correlated-reevaluations <N>`（既定 100,000・範囲 `1`〜`100,000`）（Issue #1847・SQL-61）は、相関サブクエリの
再評価回数（残余述語を評価する外側の行 1 行ぶん。非集計形の相関スカラーの行ごとの引き当てを含む）の 1 文あたりの
上限を、プロセス全体に対して起動時に**下げる方向だけ**設定します（未指定は現行のハード上限と同じ値で、挙動は
変わりません）。超過時の SQLSTATE は `54000` です。範囲外・非数値・値欠落・2 回目以降の重複指定は fail-closed で
起動エラーです。上限を引き上げることはできません（詳細: [docs/design/sql-subquery.md](docs/design/sql-subquery.md)
の「Issue #1847 追記」節）。

`--max-recursive-cte-iterations <N>`（既定 1,000・範囲 `1`〜`1,000`）と `--max-recursive-cte-rows <N>`（既定 100,000・
範囲 `1`〜`100,000`）（Issue #1871・SQL-35・SQL-46）は、`WITH RECURSIVE` の反復回数（再帰項の実行回数）と累積行数
（アンカー行を含む）の上限を、プロセス全体に対して起動時に**下げる方向だけ**設定します（未指定は現行のハード上限と
同じ値で、挙動は変わりません）。累積行数は `--max-result-rows` との小さい方が実効上限です。超過時の SQLSTATE は
`54000` です。範囲外・非数値・値欠落・2 回目以降の重複指定は fail-closed で起動エラーです（詳細:
[docs/design/recursive-cte.md](docs/design/recursive-cte.md)）。

`--max-plpgsql-statements <N>`（既定 100,000）・`--max-plpgsql-loop-iterations <N>`（既定 1,000,000）・
`--max-plpgsql-nesting-depth <N>`（既定 32）・`--max-plpgsql-body-bytes <N>`（既定 65,536）・
`--max-function-call-depth <N>`（既定 32）（Issue #2225・SQL-68）は、PL/pgSQL 関数の 1 回の起動あたりの実行文数・
ループ反復数（入れ子の呼び出しを合算）、ブロックの入れ子の深さ、本体のバイト数、関数呼び出しの深さの上限を、
プロセス全体に対して起動時に**下げる方向だけ**設定します（未指定は現行のハード上限と同じ値で、挙動は変わりません）。
超過時の SQLSTATE は文数・反復・本体長が `54000`、入れ子・呼び出し深さが `54001` で、部分結果は返しません。
文数と呼び出し深さの上限は `LANGUAGE sql` 関数の本体の実行（Issue #2218）にも同じ値が効き、入れ子の呼び出しを跨いで
合算します（新しいフラグはありません）。
範囲外・非数値・値欠落・2 回目以降の重複指定は fail-closed で起動エラーです（詳細:
[docs/design/plpgsql-subset.md](docs/design/plpgsql-subset.md) の「Issue #2225 追記」節）。

`--max-trigger-depth <N>`（既定 16）（Issue #1727・TABLE-45）は、トリガの入れ子（再帰）の深さの上限を、
プロセス全体に対して起動時に**下げる方向だけ**設定します（外側の文が直接発火したトリガ呼び出しが深さ 1。
未指定は既定のハード上限 16）。超過時は SQLSTATE `54001` で文全体を拒否し、部分結果は残しません。
範囲外・非数値・値欠落・2 回目以降の重複指定は fail-closed で起動エラーです（詳細:
[docs/design/trigger-depth-limit-cli.md](docs/design/trigger-depth-limit-cli.md)）。

`--max-result-rows <N>`（既定 10,000・範囲 `1`〜`100,000`）（Issue #1555・SQL-34／SQL-46）は、明示 `LIMIT` の
範囲上限（従来のコンパイル時定数 10,000）を、プロセス全体に対して起動時に**上げ下げ両方向**へ設定します
（未指定は従来の 10,000 と同じ値で、挙動は変わりません）。設定値は走査・kNN の `LIMIT k`・`FETCH n`・集合演算全体と
JOIN 文の `LIMIT`・NoSQL の `limit` の範囲判定にだけ効き、超過時の SQLSTATE は従来と同じ `22000` です。
`OFFSET` の範囲や集合演算の枝行数・サブクエリ内側行数などの他の上限とは連動しません。範囲外・非数値・値欠落・
2 回目以降の重複指定は fail-closed で起動エラーです。同じ設定値は、`LIMIT` 省略・`LIMIT ALL`・`OFFSET` 単独の
SELECT の結果行数上限にも使われます（Issue #1796・#2211）。この場合は全件を実体化して実行し、可視の結果行が設定値を
超えたら黙って切り詰めず `54000` で文全体を拒否します（DataRow は 1 件も送りません。他テナントの不可視行は数えません）。
集合演算（`MAX_SET_OP_ROWS`＝10,000 固定）・`GROUP BY` のグループ数・JOIN の出力行数は別軸の上限で、本フラグを
上げても連動しないため、先にそちらで `54000` になることがあります。サブクエリ内側・書き込み系入力の
`LIMIT` 省略は別 Issue（#1853・#2212）で対応します。距離 `ORDER BY` の `LIMIT` 省略（`LIMIT ALL`・`OFFSET` 単独を含む）は
索引を使わない厳密全走査で返し、上限超過は `54000`、`USING MODE 'precision'` との併用は `0A000` です（Issue #2242）
（詳細: [docs/design/result-limits-cli.md](docs/design/result-limits-cli.md)・
[docs/design/limit-omitted-result-cap.md](docs/design/limit-omitted-result-cap.md)）。

`--write-lock-wait-ms <N>`（既定 30,000・範囲 `100`〜`60,000` ミリ秒）（Issue #1554・SQL-46）は、書き込みロック
（単一ライタ）の待機上限を、プロセス全体に対して起動時に設定します（未指定は現行の 30 秒で、挙動は変わりません）。
超過時の SQLSTATE は従来と同じ `55P03` です。autocommit の書き込み・明示トランザクションの最初の書き込み文（DML・`LOCK TABLE`。`BEGIN` と読み取りでは待たない）・分割実行 DML の
チャンクに効き、SQL 表層と NoSQL（HTTP）表層の両方が対象です。明示トランザクションの待ちは、トランザクションの残り時間
（`--max-transaction-duration-ms`。既定 20 秒）が先に尽きたところでも `55P03` で終わります（DDL だけは `54000`）。そのときは
トランザクションの最初からやり直してください（Issue #4661）。範囲外・非数値・値欠落・2 回目以降の重複指定は
fail-closed で起動エラーです。環境変数は設けません（詳細: [docs/design/write-lock-wait-cli.md](docs/design/write-lock-wait-cli.md)）。

`--statement-timeout-ms <N>`（既定 0＝無効・範囲 `0`〜`2,147,483,647` ミリ秒）（Issue #1954・SQL-71）は、全セッションの
`statement_timeout` の既定値を起動時に設定します。各セッションは `SET statement_timeout = '5s'` で上書きでき（単位 `ms`・`s`・`min`・`h`・`d`）、
`RESET statement_timeout` はこの既定値へ戻ります。`SHOW statement_timeout` で現在値を確認できます。文の実行開始から設定値を超えると
`57014` を返し、明示トランザクションは失敗状態（`25P02`）になります（`SAVEPOINT` 後なら `ROLLBACK TO` で復帰）。範囲外・非数値・値欠落・
2 回目以降の重複指定は fail-closed で起動エラーです。`SET LOCAL`・小数・`us` 単位は未対応で、NoSQL（HTTP）表層には適用されません
（詳細: [docs/design/statement-interrupt.md](docs/design/statement-interrupt.md)）。

HNSW（opt-in）の探索幅は、各セッションが `SET hnsw.ef_search = 200`（範囲 `1`〜`1000`、未設定時はエンジン構築時の値で既定 64）で変更でき（Issue #2030・SQL-73）、
`RESET hnsw.ef_search` で戻り、`SHOW hnsw.ef_search` で確認できます。値は HNSW 探索にだけ効き、厳密走査・ハイブリッド検索の結果と `USING MODE` は変わりません。

選択率の低い `WHERE` で DISTANCE 先行（`HINT ORDER(DISTANCE, ...)`）の kNN が `LIMIT` に届かない取りこぼしは、
`SET hnsw.iterative_scan = strict_order`（`off`／`relaxed_order`／`strict_order`。既定 `strict_order`）と
`SET hnsw.max_scan_tuples = 20000`（範囲 `1`〜`2147483647`。既定 20000）で制御できます（Issue #2033・SQL-73）。
`strict_order`／`relaxed_order` は事後フィルタ後の件数が目標に届くまで取得件数を倍々に増やして再探索し、
`max_scan_tuples`（SQL-46 の走査行数上限と `MAX_SEARCH_K`＝10,000 も超えない）に達するとエラーにせずそれまでの結果を返します。
`off` は反復せず `ef_search` 件で打ち切ります。`relaxed_order` は現状 `strict_order` と同じ動作です。
範囲外・不正値は `22023`、`SET LOCAL` は明示トランザクション内で適用され COMMIT 時に復元されます（`hnsw.ef_search` の `SET LOCAL` は未対応で `0A000`）。反復して再探索するのは HNSW を使える kNN の DISTANCE 先行で WHERE があるときだけです。
一方 `off` の `ef_search` 打ち切りは、HINT なしの通常 kNN や WHERE なしを含め、HNSW を使える kNN 全般に効きます
（例: `hnsw.ef_search = 5` かつ `off` なら `LIMIT 20` も最大 5 件）。
厳密走査・ハイブリッドの結果と `USING MODE` は変わらず、NoSQL（HTTP）表層は既定値で動きます。
範囲外・不正値は `22023`、`SET LOCAL` は明示トランザクション内で適用され COMMIT 時に復元されます（`hnsw.ef_search` の `SET LOCAL` は未対応で `0A000`）。NoSQL（HTTP）表層には SET の手段がなく既定値で動きます。

`--read-timeout-secs <N>`（既定 30・範囲 `1`〜`600` 秒）・`--max-connections <N>`（既定 64・範囲 `1`〜`256`）・
`--max-prepared-statements <N>`（既定 64・範囲 `1`〜`1,024`。名前付きのみ数え、無名は数えない）（Issue #2454・WIRE-25）は、
読み取りタイムアウト・同時接続数上限・接続あたりの prepared statement 保持件数上限を、プロセス全体に対して起動時に設定します
（未指定は現行値で、挙動は変わりません）。SQL 表層と NoSQL（HTTP）表層で同じ値を共有し、超過時の応答（`53300`・`54000`）は
従来と同じです。範囲外・非数値・値欠落・2 回目以降の重複指定は fail-closed で起動エラーです。書き込みロック待機
（`--write-lock-wait-ms`）とは連動しません。サーバー側からの keepalive は送りません。範囲は CLI 設計メモ（#2453）の確定値です。

SQL の接続では、これとは別に、接続の受付から認証の完了までの受信の合計が 60 秒を過ぎると応答なしで切断します
（Issue #4710。固定値。読み取りタイムアウトが先に来ればそちらで切れます）。

`--max-transaction-duration-ms <N>`（既定 20000・範囲 `100`〜`60000` ミリ秒）・`--max-transaction-statements <N>`
（既定 1,000・範囲 `1`〜`10,000`）（Issue #1553・SQL-46）は、トランザクションの最大持続時間と最大文数を、
プロセス全体に対して起動時に設定します（未指定は現行の既定値で、挙動は変わりません。兄弟フラグと違い既定の
上下どちらへも設定できますが、ハード上限〔60 秒・10,000 文〕は超えられません）。設定値は明示トランザクションと
暗黙トランザクション（`BEGIN` を含まない複数文メッセージ）の両方に効き、超過時の SQLSTATE は従来と同じ
`54000` です。持続時間・文数は `BEGIN` から数えます（writer 取得前の読み取り文と書き込みロックの待ち時間を含む）。
書き込みロックを持つトランザクションでは、持続時間は文の実行中にも効き、過ぎた文は `54000` で終わってロックを放します。
持続時間を 30 秒より長く明示指定すると、書き込みロック待ち上限（30 秒）を超えるため、長い
トランザクションが書き手を握っている間にほかのセッションの書き込みが `55P03` を受け得る旨の `WARNING` 行を
起動ログに出します。範囲外・非数値・値欠落・2 回目以降の重複指定は fail-closed で起動エラーです
（詳細: [docs/design/transaction-limits-cli.md](docs/design/transaction-limits-cli.md)）。

`--auth-method`（Issue #940・WIRE-18・TASK-222）は SQL 表層の SASL 認証方式を
選ぶ opt-in CLI 引数です。`--search-engine`／`--durability` と同型の「プロセス
起動時にのみ明示指定する注入点」で、未指定（または `cleartext`）は現行どおり
cleartext password 認証のまま不変です。`scram-sha-256` を指定すると
[RFC 7677](https://www.rfc-editor.org/rfc/rfc7677)（`SCRAM-SHA-256`）による
チャレンジ・レスポンス認証へ切り替わり、平文パスワードが wire 上を流れなく
なります。不正な値・値欠落・2 回目以降の重複指定はいずれも fail-closed で
起動エラーとなり、既定へ黙って読み替わることはありません。認証方式は
サーバー全体で 1 つに固定され、ユーザーごとには切り替えられません。

`scram-sha-256` を選択する場合の制約:

- **全ユーザーが SCRAM 検証子を持っている必要があります**（起動時に
  fail-closed で検証。検証子を欠くレコードが 1 件でもあると起動を拒否します）。
  ユーザーストアへ登録する SCRAM 検証子は `wire-server hash-password
  --with-scram-sha-256` で生成します（stdin からパスワードを 1 行読み、
  `<PHC 文字列>:<SCRAM 検証子文字列>` を標準出力へ出します。既定
  `--with-scram-sha-256` 省略時は従来どおり PHC 文字列のみを出力します）。
- **パスワードは印字可能 ASCII（0x20〜0x7e）に限定されます**。SASLprep
  （[RFC 4013](https://www.rfc-editor.org/rfc/rfc4013)。NFKC 正規化を含む）は
  自作せず、印字可能 ASCII の範囲では SASLprep が恒等変換になることを
  利用してこの制約に置き換えています。範囲外の文字を含むパスワードは
  `hash-password --with-scram-sha-256` の時点で拒否されます（libpq・
  node-postgres 等の一般的なクライアント実装と結果が一致することを保証する
  ための設計判断です）。
- **カタログのロール**（`CREATE ROLE ... LOGIN PASSWORD`。Issue #2233）でも SCRAM 接続できます。
  接続の user には、`wire-server login-identifier --tenant <tenant_id> --role <ロール名>`
  （DB を開かない）で得たログイン識別子を渡します。接続のテナントはロールの所属で決まります。
  ロール不在・`VALID UNTIL` 超過・誤パスワードは同じ `28P01`、`NOLOGIN` は検証後の `28000`、
  `CONNECTION LIMIT` 超過は認証成功後の `53300` です。
- **users ファイルのユーザーとロールの対応づけ**（Issue #1971・#2238）: カタログが正のテナント
  （ブートストラップ済み、またはロールが 1 件以上）では、users ファイルのユーザーは同名の `LOGIN`
  ロールへ対応づけられ、セッションへ束縛されます。同名ロールが無いユーザーは誤パスワードと同じ
  `28P01` で拒否されます。ブートストラップ済みのテナントでは、パスワードの照合もカタログのロールの
  検証子で行います（ファイルの検証子は初回の取り込みだけに使います。上記の `--users` の節を参照）。
  `POST /v1/session`（NoSQL 表層）も同じ対応づけ・照合になります。
- **NoSQL 表層（`--surface nosql`）とは併用できません**（起動時 fail-closed で
  拒否）。`POST /v1/session` は Argon2id 照合を直接呼ぶ別経路であり SASL の
  ような往復を持たないためです（HTTP-10）。
- TLS 自体は `--tls-cert`／`--tls-key`（下記参照）で opt-in できます。SCRAM
  channel binding（`SCRAM-SHA-256-PLUS`・`p=` フラグ）は結線済みですが、
  機構リストへの提示は `--tls-scram-channel-binding enable`（下記参照。
  既定 `disable`）を明示指定した場合のみです（Issue #941・#970）。`enable`
  かつ葉証明書の署名アルゴリズムに RFC 5929 が定義するハッシュが無い
  （Ed25519 など）場合は、SQL 表層（`--surface sql`。既定）に限り起動時に
  拒否されます（Issue #1088）。NoSQL 表層（`--surface nosql`）は本項冒頭の
  とおり SCRAM 自体を併用しないため、この判定は適用されず `enable` は
  無条件で no-op として受理されます（Issue #968）。
- **`--scram-mock-key-file <path>` が必須です**（`scram-sha-256` 選択時のみ。
  未指定・`cleartext` との組合せ・32 バイト未満のファイルはいずれも
  fail-closed で起動拒否）。未知ユーザー向けモック検証子（列挙攻撃対策）の
  salt を導出する秘密で、**ユーザーストアの内容から独立**させる必要が
  あります（P0 review 是正・Issue #940 PR #1006）。運用者は
  `head -c 32 /dev/urandom > <path>` 等で 1 度だけ生成し、以後の再起動・
  ユーザーストア更新をまたいで同じファイルを使い続けてください（毎回
  生成し直す・ユーザーストアと同じ内容から導出する、といった運用は
  未知ユーザーの存在を推測させる情報漏えいに繋がるため避けてください）。

`--ddl-allowed-users`（SQL-23・TASK-202・TASK-203、Issue #899・#902・#909・#908）は
DDL 実行権限を持つ username をカンマ区切りで列挙する opt-in CLI 引数です。
対象は `CREATE`／`DROP`／`ALTER` 系の DDL 文全般（TABLE・VIEW・MATERIALIZED VIEW・INDEX・TYPE・
SEQUENCE・SCHEMA・TRIGGER・FUNCTION など。一時表の作成・削除など意図的な例外あり）で、
対象文種・判定点・判定順序の一覧は `docs/design/privilege-check-paths.md`（Issue #1973）を参照してください。
`--search-engine`／`--durability` と同型の「プロセス起動時にのみ明示指定する
注入点」で、未指定は DDL 実行権限を持つユーザーが 0 人のまま（**全ユーザーの
対象 DDL が `42501`（permission denied）で拒否されます**。fail-closed。
DDL は全テナント共有のカタログを変更するため既定で無効化されています）。列挙した username は
`--users` で読み込んだユーザーストアへ実在する必要があり、未知の
username・空要素・重複要素・フラグの重複指定はいずれも fail-closed で
起動エラーになります。認証成功後の接続に対してのみ、対応する username が
一覧に含まれる場合に限り DDL 実行権限が付与されます（テナント境界とは別軸の
権限で、`RLS` の判定は変更しません。詳細な構文・権限判定順序は
`docs/design/sql-create-table.md`・`docs/design/drop-table.md`・
`docs/design/create-view.md`・`docs/design/index-ddl-declaration.md` 参照）。

**ここには、サーバー全体を任せられる人だけを列挙してください。** 表は全テナントで共有するため、制約と索引の
作成・型の変更などの DDL は、別のテナントの行を含む既存の全行を検査します。応答に行の値やテナント名は
含みませんが、成功するか失敗するかは別のテナントのデータによって変わります。特定のテナントの担当者に DDL を
任せる用途には向きません（設計の理由は `docs/design/alter-table-check-constraint.md` の D6 と
「セキュリティ考慮事項」）。

ここに列挙したユーザーが `SET ROLE` で別のロールに切り替えている間は、DDL 権限も表・列・SCHEMA・
シーケンス・ビューの権限も切り替え先のロールで判定します（PostgreSQL 17 と同じ。Issue #4676）。
`RESET ROLE`・`SET ROLE NONE` で元の権限に戻ります。DDL は `RESET ROLE` してから実行してください。

オブジェクト所有者（Issue #2236）は、この運用者権限とは別に、表・ビュー・matview・SCHEMA・関数の作成者
（現在ロールが束縛されたセッション）として記録されます。所有者は運用者権限なしで GRANT／REVOKE・
`ALTER ... OWNER TO`・SCHEMA と関数の削除ができますが、運用者権限が縮むことはありません
（詳細は `docs/design/role-privilege-model.md` §14）。
`ALTER DEFAULT PRIVILEGES`（Issue #2237）は、実行より後に作る表・ビュー・SEQUENCE・関数・SCHEMA の初期 ACL
へ既定の付与を適用します（既存のオブジェクトには作用しません。詳細は同 §19）。

`--tls-cert`／`--tls-key`／`--tls-mode`（Issue #967・親 #941・TASK-228。
WIRE-7, WIRE-9 ポインタ）は SQL 表層（pg wire）の TLS を有効化する opt-in
CLI 引数です。`--tls-cert`（サーバー証明書チェーン PEM）・`--tls-key`
（Ed25519 PKCS#8 秘密鍵 PEM）は両方揃って初めて意味を持ち、片方のみの
指定は fail-closed で起動エラーになります（`--search-engine`／
`--durability` と同型の「プロセス起動時にのみ明示指定する注入点」）。
証明書・鍵の読み込み・検証（鍵と証明書の公開鍵一致・有効期限）に失敗した
場合も起動を拒否し、鍵・証明書の内容はエラーメッセージへ一切出力されません。

`--tls-mode`（`require`／`allow`。`--tls-cert`／`--tls-key` を指定した
ときのみ意味を持ち、単独指定は fail-closed。未指定時の既定は安全側の
`require`）は `SSLRequest` を経ない平文 StartupMessage の受理ポリシーです。

- `require`（既定）: 平文 StartupMessage を startup パラメータを解釈する
  前に `08P01` で拒否します。TLS を構成済みであれば非ループバックアドレス
  への bind も許可されます（WIRE-9 を満たすため）。
- `allow`: 平文接続も受理します。平文パスワードが漏えいしうるため、
  TLS 未構成時（`Cleartext`）と同じくループバック限定のままです
  （非ループバック bind は起動時に fail-closed で拒否され、`require` へ
  切り替えるよう案内するヒントを表示します）。

TLS 有効時は起動ログへ `TLS enabled (mode=require|allow)` の 1 行のみを
出します（未指定時はこの行を一切出さず、既存の起動ログはビット同一の
まま不変です）。`--surface nosql`（HTTP リスナー）も同じ意味で TLS を
受理し、HTTPS として終端します（Issue #968）。NoSQL 表層は HTTP に
`SSLRequest` のような明示ネゴシエーションが無いため、接続受理直後の
先頭バイトで TLS レコード（`0x16`）か平文 HTTP かを判定します。`require`
の下では平文 HTTP 接続へ要求を解釈せず応答なしで切断し、`allow` の下では
平文・TLS の双方を受理します。TLS 構成時に同時接続数上限を超えた接続は、
`allow` では平文と判定した接続に限り既存の平文 503 応答を維持し、TLS
レコードと判定した接続はハンドシェイクをせず無応答で切断します。`require`
では平文・TLS いずれの接続も要求を解釈せず無応答で切断します。実
クライアント（psql・openssl s_client・curl 等）での接続試験は
Issue #969・#968 の担当です。詳細は
`docs/design/tls-wire-connection.md` を参照してください。

`--tls-scram-channel-binding`（`enable`／`disable`。Issue #970・#1088・
WIRE-9・WIRE-18 ポインタ）は SCRAM-SHA-256-PLUS
（`p=tls-server-end-point`。RFC 5929 §4）を機構リストへ提示するかを選ぶ
opt-in CLI 引数です。`--tls-mode` と同じく `--tls-cert`／`--tls-key` を
指定したときのみ意味を持ち、単独指定は fail-closed で起動エラーに
なります。**未指定時の既定は `disable`**（非提示）です。

`enable` を選び、かつ葉証明書の署名アルゴリズムに RFC 5929 が定義する
ハッシュが無い場合（本サーバーが受理する唯一の葉鍵種別である Ed25519 鍵を、
Ed25519 で自己署名した証明書を含む）は、**SQL 表層（`--surface sql`。既定）
に限り起動時に非 0 終了で拒否されます**（Issue #1088）。NoSQL 表層
（`--surface nosql`）は SASL 往復自体を持たないためこの判定を適用せず、
同じ Ed25519 葉証明書のままでも `enable` は無条件で no-op として起動を
継続します（Issue #968・上記「NoSQL 表層とは併用できません」項参照）。
libpq（psql 18.6・OpenSSL 3.5.5 で実測）の既定設定
`channel_binding=prefer`・`channel_binding=require` はそのような葉証明書に
対し TLS 確立後の SCRAM 交換で失敗する（`could not find digest for NID
UNDEF`。TLS ハンドシェイク自体は成立します）ため、黙って PLUS を非提示へ
縮退させるのではなく起動時に構成ミスとして拒否する判断です。`enable` を
使うには、RSA／ECDSA（署名ハッシュが MD5／SHA-1／SHA-256／SHA-512。
SHA-384 は本サーバーの自作実装が対応していないため同じく拒否されます）の
CA が署名した葉証明書を用意してください（サーバー鍵自体は引き続き
Ed25519 のみです）。受理される構成で `enable` を選んだ場合は起動ログへ
運用上の注意を 1 行追加で出します。実測結果・判断根拠の詳細は
`docs/design/tls-channel-binding.md`（ADR）を参照してください。

### 持ち越したカーソル（WITH HOLD）とコネクションプーラーの利用条件（Issue #4412）

`DECLARE ... WITH HOLD` のカーソルは COMMIT の後もセッション（接続）に残り、`ROLLBACK` では消えません。
接続あたりのカーソルは 16 本・合計 16 MiB までで、超える `DECLARE` は `54000` になります。16 MiB は値の長さに
行とセルの構造体を加えて数えるため、値が小さく列の多い行（`NULL` が多い行など）は少ない行数で上限に達します。
不要なカーソルを `CLOSE` するか、`LIMIT` で行数を絞るか、列を絞ってください。

プーラーが接続を別の利用者へ渡すときに前の利用者のカーソルが残っていると、同じロールの次の利用者から
その行が返りえます。これは DB 側では防がない運用の前提です。次の手順で渡してください。

`CLOSE ALL` は Tx の内外のカーソルをロールに関わらず全部閉じ、完了タグは `CLOSE CURSOR` です。
消えるのはカーソルだけで、ロールの設定・セッション変数・準備済み文・一時表・アドバイザリロックなどは残ります。
**`CLOSE ALL` をリセット文（セッションの初期化）の代わりにせず、プーラーの既存の初期化に足してください。**

1. Tx の中なら `ROLLBACK` を先に完了する（失敗済みの Tx の中の `CLOSE ALL` は `25P02` で拒否されます）
2. プーラーが既に行っているセッションの初期化（本 DB が受理するもの。例: `RESET ROLE`・`RESET search_path`）を行う
3. `CLOSE ALL` を送り、`CLOSE CURSOR` の完了応答を確かめる
4. `SELECT pg_advisory_unlock_all()` を送り、完了応答を確かめる。アドバイザリロックは接続に残り、`ROLLBACK`・
   `RESET ALL`・`CLOSE ALL` では解放されません。解放せずに渡すと、次の利用者がロックを引き継ぎ、同じテナントの
   他のセッションが待たされます（[advisory-lock.md](docs/design/advisory-lock.md)）

- どれかが失敗した接続、または初期化を保証できない状態（初期化の手段が無い状態・成否を確かめられない状態）が
  残りうる接続は、再利用せず破棄してください
- 上の手順の代わりに、`DISCARD ALL` 1 文をリセット文にできます（下記）
- `RESET ALL` は `SET` した設定だけを起動時の値へ戻し、ロール・一時表・カーソル・準備済み文は残します。
  `DEALLOCATE ALL` は名前付きの準備済み文だけを消します（`ROLLBACK` しても戻りません）。どちらもアドバイザリロックを
  解放しません。
  **どちらもリセット文の代わりにはなりません**。名前を指定する `DEALLOCATE <名前>` は `0A000` で拒否します

#### `DISCARD ALL` をリセット文にする条件（Issue #3545）

`DISCARD ALL` は、持ち越したカーソル・名前付きの準備済み文・`SET ROLE` で切り替えたロール・`SET` した設定
（`search_path`・TimeZone・`row_security`・`statement_timeout`・`hnsw.*`・`search_mode`・`SET SESSION CHARACTERISTICS`・
`application_name`・`client_min_messages`・`extra_float_digits`）・
一時表・`currval`／`lastval`・セッション内で作った UDF・保持中のアドバイザリロックをまとめて初期化し、完了タグは `DISCARD ALL` です。

- Tx の外の単一文として送ってください（Tx の中・失敗済みの Tx・複数文の簡易クエリ・同じ Sync サイクルで先行する
  Execute がある拡張クエリは拒否されます。プーラーは先に `ROLLBACK` を完了してください）
- 完了タグ `DISCARD ALL` を確かめてから再利用し、失敗した接続は破棄してください
- 初期化しないもの: 認証時に束縛した値（ロール・テナント・DDL 権限・各設定の起動時の値）、無名の準備済み文
  （実行時に再検査されます）、カタログに保存された関数（永続オブジェクト）、ホストが登録した WASM UDF
- `DISCARD PLANS`／`SEQUENCES`／`TEMP` の個別形は `0A000` で拒否します

範囲・PG17 との差は `docs/design/discard-all.md`、試験は `crates/engine/tests/sql_named/sql_discard_all.rs` と
`crates/wire-server/tests/wire_proto/wire27_discard_all.rs` を参照してください。

手順の後に同じロールで接続し直した利用者から前のカーソルが見えないこと、および `CLOSE ALL` を欠くと見えることは
`crates/wire-server/tests/wire_proto/wire27_with_hold_pooler_reset.rs` で固定しています。
決定の詳細は `docs/design/sql-cursor-with-hold.md` の D3（WIRE-27）を参照してください。

### 回帰ベンチの Environment `bench-gate` variables（TASK-127）

variable ↔ spec ポインタの対応表・設定手順は `docs/design/ci-gate-variables.md`
に集約しています（`PRECISION_EVAL_*`〔TASK-163〕は目標値未確定のため未設定のままです）。

閾値は Environment **`bench-gate`** の **variables**（`vars.*`）から注入します。
Issue #286 で一度 secrets へ移しましたが（`env:` ブロックが値付きでログへ出るため）、
数値基準は公開可とするオーナー判断（2026-08-29、`.claude/rules/spec-confidentiality.md`）
を受けて、2026-12-08 のオーナー判断で variables へ戻しました。閾値は `env:` ブロック
として Actions ログに表示されます（`docs/design/ci-gate-variables.md` 参照）。

**repo レベルではなく main 限定 Environment に置く理由**:
`workflow_dispatch` は任意の ref を選んで起動でき、選択した ref の workflow
YAML・`run` ステップがそのまま実行されます。閾値を secrets で秘匿していた時期に、
別ブランチで書き換えた `run` ステップへ閾値を渡さないため（PR #299 codex-review
P0 指摘）、閾値は Environment `bench-gate`（deployment branch policy で `main`
のみに制限）に置き、`.github/workflows/bench.yml` の閾値を使う全 job
（`bench-simd`・`bench-contrast`・`bench-batch`・`bench-c1`）に
`environment: bench-gate` を指定しました。main 以外の ref から
`workflow_dispatch` した run は Environment `bench-gate` にアクセスできない
ため、閾値を取得できません。2026-12-08 以降は秘匿の理由は
当たりませんが、この構成は据え置いています（`.github/workflows/recall.yml` が
`recall-gate` で採用済みの実行境界と同一方針。各 job の `if:
github.ref == 'refs/heads/main'`・`checkout ref: main` は defense-in-depth
として維持しています）。opt-in フラグ（`BENCH_CORE6`・`BENCH_CORE16`・
`BENCH_DEDICATED_ENV`。値は 0/1 や専有環境宣言で非機密）は引き続き repo
variables のままです。

`bench-rls-timing`（Issue #2080。RLS-9・RLS-10 のレイテンシ非観測性の参考実測。判定基準と実測は
`docs/design/rls-timing-bench.md`）は例外で、判定基準が本リポで決めた公開値のため閾値の variables を
使わず、Environment `bench-gate` も付けません（`if: github.ref == 'refs/heads/main'`・
`checkout ref: main` は維持）。判定結果は終了コードに反映せず既定ゲートに含めません
（事前検査の失敗・2 arm の応答不一致・計測中の期待外応答だけがジョブを red にします）。
`bench-aggregate-loop`（Issue #1490。集計の行ループ計測。`docs/design/aggregate-loop-bench.md`）も
同様に閾値の variables・Environment を使わない非ゲートの参考実測ジョブです。

> [!WARNING]
> **workflow を一度でも実行する前に、必ず deployment branch policy（`main` のみ）付きで Environment `bench-gate` を作成してください。** 未作成のまま `environment: bench-gate` を指定した job が走ると、GitHub は branch policy なしの environment を自動作成してしまい、`main` 以外の ref からもアクセスできる状態になります（`recall-gate` と同じ注意点）。**本リポジトリでは Environment `bench-gate` は作成済みです**（branch policy `main` 付き）。

`.github/workflows/bench.yml`（`workflow_dispatch` + 週次 `schedule`。毎週月曜 03:00 UTC）は `BENCH_MAX_P95_MS`（p95 レイテンシ上限・ミリ秒）・`BENCH_MIN_RECALL`（Recall@k 下限）・`BENCH_BATCH_MAX_DEGRADATION_PCT`（バッチ経路の劣化率上限・TASK-130）・`BENCH_MAX_CONTRAST_RATIO`（対照エンジンに対する p95 レイテンシ比率〔被検/対照〕の上限・TASK-127 CORE-5）を Environment `bench-gate` の variables（`vars.*`）から注入します。値の正は Environment の variables で、本リポジトリには重複記載しません（`gh variable list --env bench-gate` で確認できます）。設定・変更はリポジトリ管理者が以下で行います。

```bash
gh variable set BENCH_MAX_P95_MS --env bench-gate --body "<値>"
gh variable set BENCH_MIN_RECALL --env bench-gate --body "<値>"
gh variable set BENCH_BATCH_MAX_DEGRADATION_PCT --env bench-gate --body "<値>"
gh variable set BENCH_MAX_CONTRAST_RATIO --env bench-gate --body "<値>"
```

形式は以下のとおりです。

| variable | 形式 |
| -------- | ---- |
| `BENCH_MAX_P95_MS` | 正の整数（単位: ms） |
| `BENCH_MIN_RECALL` | `(0.0, 1.0]` の浮動小数点 |
| `BENCH_BATCH_MAX_DEGRADATION_PCT` | 0 以上の有限浮動小数点 |
| `BENCH_MAX_CONTRAST_RATIO` | 0 より大きい有限浮動小数点 |

未設定のまま実行すると `crates/engine/benches/simd_bench.rs`／`batch_bench.rs`／`contrast_bench.rs` が fail-closed で判定不能として非ゼロ終了します（デフォルト値は持ちません）。

`simd_bench.rs` の標準出力は各判定（p95_latency・topk_consistency・diagnostic_ab）の pass/fail と非数値の状態のみで、median・p95・recall_min・診断 A/B の a_median/b_median/median_ratio 等の実測値は出力しません（導入時は AGENTS.md P0 を理由とした。`contrast_bench.rs`〔CORE-5〕と同方針。Issue #277。2026-08-29 の公開方針変更後も挙動は据え置き）。実測値がローカルで必要な場合は `cargo bench --bench simd_bench -p fandhe-db-engine -- --verbose` で出力できますが、`GITHUB_ACTIONS` が設定された環境（CI）では `--verbose` は fail-closed で拒否されます（導入時の理由は public ログへの実測値混入防止。公開方針変更後も挙動は据え置き）。得られた実測値そのものは public な docs・Issue・PR へ記録できます（オーナー判断 2026-08-29・[spec-confidentiality](.claude/rules/spec-confidentiality.md)。spec 本文の転記は引き続き禁止）。

CORE-5（対照エンジンとの p95 レイテンシ比較。ポインタ: `docs/spec/04-behavior/core-engine.md` CORE-5）は usearch の総当たり `exact_search`（`contrast-bench` feature 限定の optional 依存。`crates/engine/Cargo.toml`）を対照エンジンとして接続済みです（TASK-127・Issue #176。クレート採用と公開境界はオーナー承認済み〔2026-08-26〕）。`contrast_bench.rs` が被検（`ParallelSearchProvider`）と対照エンジンを同一データ・同一クエリで interleaved A/B 実行し、両者の p95 レイテンシ比率（被検/対照）が `BENCH_MAX_CONTRAST_RATIO` 以下であることを判定します。CORE-3/CORE-4（`simd_bench.rs`）とは独立した bench-contrast ジョブとして既定ゲート実行され、`BENCH_MAX_CONTRAST_RATIO` 未設定・不正値は fail-closed で非ゼロ終了します（旧 `BENCH_CORE5` repo variable による opt-in 方式は撤去済み）。閾値の具体値は spec が SSOT のため本リポジトリには記載せず（正は Environment `bench-gate` の variables）、bench の標準出力にも出しません。`contrast-bench` feature は `make lint`／`make test`・CI が `--all-features` で実行するため、`make bench-contrast` に限らずこれらのローカル実行・CI でも usearch の C++ ビルドが走ります。C++17 コンパイラが必要です（GitHub ホステッド `ubuntu-latest` には同梱済み。ローカルに C++17 コンパイラがない環境では `make lint`／`make test`／`make ci` が失敗します）。

CORE-7（動的窓集約を経由する単発クエリ経路の p95 劣化上限）は Issue #302 で測定方式を再整合しました。`batch_bench.rs::run_core7_gate` が CORE-6/CORE-16 と同じ合成データセットを使い、対照・被検とも同一カーネル（`BatchEngine::batch_search`）を経由させたうえで、複数試行の劣化率（%）の中央値を `BENCH_BATCH_MAX_DEGRADATION_PCT` と比較します（設計判断の詳細・原因調査は `docs/design/core7-dynamic-window-gate.md` 参照。数値は書きません）。旧来の「集約器の push/drain 単体を比較するだけ」の測定は、合否に数えない診断（`diagnostic_dynamic_window_push_drain`）として引き続き標準出力に残ります。

同様に CORE-6（GPU vs CPU-SIMD）・CORE-16（f16 常駐 vs f32 常駐）は実 GPU バックエンド（`gpu_batch.rs`）へ接続済みです（Issue #178・#234）。`benches/batch_bench.rs` の A/B 実測ゲートへどちらも配線済みで、CORE-6 は GPU 経路 vs CPU-SIMD 経路、CORE-16 は GPU 側の f16 パック常駐 vs f32 常駐対照経路（`GpuF32ContrastBackend`）を比較します。GitHub ホステッド runner に GPU が無いこと・閾値が spec SSOT であることから `BENCH_CORE6`/`BENCH_CORE16` repo variable による opt-in 方式を維持します（未設定＝既定で対象外。opt-in 時は短縮率下限の Environment `bench-gate` variables `BENCH_CORE6_MIN_IMPROVEMENT_PCT`/`BENCH_CORE16_MIN_IMPROVEMENT_PCT` も必要で、未設定なら fail-closed）。GPU が初期化できない環境で opt-in された場合はそれぞれ理由とともに `pass=false` を報告します。`schedule` トリガ（週次）は #168 で再追加済みです。閾値の variables 未設定のまま週次 run が実行された場合は fail-closed で red になります（false green にはなりません）。GitHub ホステッド runner には GPU が無いため、CORE-6/16 の実測には GPU 搭載ホストでの手動実行が必要です。

`batch_bench.rs` の標準出力は既定で pass/fail と非数値状態のみを書き、実測値・注入した閾値のどちらも出しません（`contrast_bench.rs` の CORE-5 で採用済みの方針を横展開したもの。Issue #279）。実測値（p95・median）が必要な場合は、ローカルまたは承認済み計測環境で `BENCH_VERBOSE=1 make bench-batch` を実行してください。`BENCH_VERBOSE` は `.github/workflows/bench.yml` の `bench-batch` ジョブへは注入しておらず、`GITHUB_ACTIONS` が設定された実行環境では opt-in 自体を bench 側が fail-closed で拒否します（導入時は public な Actions ログへ実測値が漏れないための二重化を理由とした。2026-08-29 の公開方針変更後も挙動は据え置き）。

Apple GPU（Metal）環境での CORE-16 fail 報告（Issue #313）を切り分けるための規模点診断は `BENCH_CORE16_DIAG=1 BENCH_CORE16_DIAG_SCALE_INDEX=<0..5> BENCH_VERBOSE=1 make bench-batch` で実行できます（`BENCH_CORE16_DIAG` 単独では `BENCH_VERBOSE` の設定を促す 1 行のみ出力し、合否には数えません。`BENCH_CORE16_DIAG` opt-in 時は `main` が CORE-7/CORE-6/CORE-16 ゲートを一切測定せず選択規模点の診断のみを直ちに実行するため（PR #326 codex-review 指摘対応: 先行ゲートの GPU バックエンド構築・破棄が同一プロセス内で診断計測へ持ち越されるのを防ぐ）、CORE-7 用の `BENCH_BATCH_MAX_DEGRADATION_PCT` はこの経路では不要です。複数規模点を同一プロセス内で連続測定すると比較不能なノイズが乗ることを ADR で確認済みのため、`BENCH_CORE16_DIAG_SCALE_INDEX` で 1 回の実行につき 1 規模点のみを選び、規模点間の比較はプロセスを分けて複数回実行してください）。切り分け結果・環境別 pass/fail は `docs/design/core16-f16-resident-gate.md` を参照してください。

### C1 p95 専有環境再測定（TASK-83）

`make bench-c1`（`crates/engine/benches/sql_c1_bench.rs`）は SQL 表層（`EngineCore::execute_sql`）経由の C1（純粋 Top-k）p95 を測定します。閾値は SQL-1 専用の `BENCH_SQL_C1_MAX_P95_MS`（正の整数・ms）・`BENCH_SQL_C1_MIN_RECALL`（`(0.0, 1.0]` の浮動小数点）を Environment `bench-gate` の variables から注入します。上記 TASK-127 の `BENCH_MAX_P95_MS`／`BENCH_MIN_RECALL` は `SearchProvider` 単体（CORE-3・SEARCH-4・CORE-4）の基準であり SQL-1 とは spec 上の出所が異なるため、流用せず別 variable として分離しています（流用すると緩い側で false green・厳しい側で false red になります）。値の正は Environment の variables です。

```bash
gh variable set BENCH_SQL_C1_MAX_P95_MS --env bench-gate --body "<値>"
gh variable set BENCH_SQL_C1_MIN_RECALL --env bench-gate --body "<値>"
```

未設定のまま実行すると `sql_c1_bench.rs` が fail-closed で判定不能として非ゼロ終了します（デフォルト値は持ちません）。`.github/workflows/bench.yml` の `bench-c1` ジョブは `workflow_dispatch` 限定で、`bench-simd`／`bench-batch` と異なり週次 `schedule` には含めません（GitHub ホステッド runner が専有環境ではないため。詳細は `docs/design/c1-p95-dedicated-env-reverification.md` 参照）。

`BENCH_DEDICATED_ENV=1` は Conditional Go 条件7（専有環境での p95 再測定）の判定を有効化する opt-in フラグです。他プロセスと CPU/IO を共有しない専有環境で実行する場合にのみ設定してください（自動検出はできないため運用者の明示宣言に限ります）。未設定（既定）の場合、p95・Recall の pass/fail 自体は出力されますが、条件7 の判定対象からは明示的に除外されます。

```bash
BENCH_SQL_C1_MAX_P95_MS=<spec 値> BENCH_SQL_C1_MIN_RECALL=<spec 値> BENCH_DEDICATED_ENV=1 make bench-c1
```

`sql_c1_bench.rs` の既定の標準出力は、公開済み定数（`rows`/`dim`/`k`/`queries`）と各判定の pass/fail・非数値状態（A/B 診断の可否・条件7 の評価有無）のみです。p95・中央値・Recall・A/B 比率の実測値は出力しません（`contrast_bench.rs`・CORE-5 対応（PR #224）と同一方針。導入時は pass/fail と実測値を並べて公開すると spec 由来閾値が逆算可能になるためとした理由で、2026-08-29 の公開方針変更後は当たらないが出力の挙動は据え置き）。

実測値が必要な場合（ADR の再実行・切り分け）は `BENCH_SQL_C1_VERBOSE=1` を付けて **GitHub Actions 外の環境で** 実行してください。GitHub Actions 下（`GITHUB_ACTIONS` 環境変数が設定されている場合）では verbose 要求を fail-closed で拒否し、データ投入前に非ゼロ終了します。

```bash
BENCH_SQL_C1_MAX_P95_MS=<spec 値> BENCH_SQL_C1_MIN_RECALL=<spec 値> BENCH_DEDICATED_ENV=1 BENCH_SQL_C1_VERBOSE=1 make bench-c1
```

出力された実測値は ADR（`docs/design/c1-p95-dedicated-env-reverification.md` 等）・PR・Issue へ記録できます（オーナー判断 2026-08-29・[spec-confidentiality](.claude/rules/spec-confidentiality.md)）。spec 本文の転記は引き続き禁止です。

### 性能判定の計測規約（Issue #462）

perf 系 ADR・Issue が個別に定めてきた計測規約（交互実行・統計量・ノイズ帯の
定義）を `docs/design/benchmark-judgement-policy.md` に集約しています。要点:

- before/after を**交互に N ≥ 5 ペア**実行し、per-run 生データを必ず残す
- 統計量は **min-of-N と median の両方**を併記する
- ノイズ帯は固定相対帯（±5%）と参照区間の実測帯の**両方**を超えることを判定に
  効かせる条件とする
- 共有 QEMU 本環境の絶対値は production 変更の採否・絶対閾値ゲートの確定根拠に
  はできない（`BENCH_DEDICATED_ENV=1` は自己申告のみで自動検出はしない）
- 後続 perf Issue がそのまま使える受け入れ条件テンプレート（crossdb フェーズ名の
  固定語彙を含む）を同 doc に収録

### ティア別レイテンシ受け入れ基準の実測手順（TASK-116）

`make bench-tier`（`crates/engine/benches/tier_latency_bench.rs`）は TASK-116（対象ビヘイビア: `docs/spec/04-behavior/query-planning.md` PLAN-4・PLAN-6・PLAN-7。判定内容・測定段階・数値基準は spec 側が SSOT であり本リポジトリには記載しません）の受け入れ基準を実測します。常駐 Ollama への実接続が前提です。

> [!IMPORTANT]
> `.github/workflows/bench.yml` に `bench-tier` ジョブは**置きません**。GitHub ホステッド runner には常駐 Ollama が無く、self-hosted runner の使用は組織承認済みの例外（ai-review の review ジョブの provider 専用 runner と、AGENTS.md「CI・ワークフローの改変（P1）」の別枠に列挙した軽い job の `gha-light-public`）に限られ、bench はその範囲外（AGENTS.md「CI・ワークフローの改変（P1）」。self-hosted 経路は過去の指摘により撤去済み）のため、CI 上のどの設定（opt-in の有無）でも実測を成功させる経路が存在しません（PR #269 Codex 指摘）。実測は本節の手順により GitHub Actions 外の承認済み計測環境で運用者が直接実行してください。これが TASK-116 受け入れ基準実測の正式な入口です。

常駐 Ollama を持つ環境で `make bench-tier` を実行してください。必要な opt-in・接続・閾値 env の一覧（変数名と用途のみ。値は含みません）は `cargo bench --bench tier_latency_bench -p fandhe-db-engine -- --help` で表示されます。未設定・不正値のまま opt-in（`BENCH_TIER` 設定）した場合は fail-closed で不足している env 名を含む明示エラーとして表示されます。値そのもの・p95 上限は spec 由来のため本リポジトリには記載しません。

常駐 Ollama の応答形式は非決定的で、`PlanError::InvalidResponse`（LLM 不正応答）が試行中に発生することがあります（Issue #316）。本ベンチはこれを除外対象として扱い、規定の有効サンプル数に達するまで追加試行で埋め合わせます（`Timeout`／`Unavailable` 等は従来どおり致命エラーとして即座に非ゼロ終了します）。段ごとの除外数上限は任意 env `BENCH_TIER_MAX_INVALID_RESPONSE_TRIALS`（未設定時は本リポ既定値、固定上限値 1000 を超える値は fail-closed で拒否）で調整でき、上限を超えた場合は該当段名を含む非ゼロ終了メッセージとともに判定未到達のまま終了します。標準出力には各段の試行回数・除外回数（`attempts=… invalid_responses=…`）を記録します（p95 上限は引き続き非出力）。詳細は `docs/design/tier-latency-acceptance.md`「不正応答試行の扱い」節を参照してください。

実測値（p95 の数値）そのものは `docs/design/tier-latency-acceptance.md` の「実測状態」節へ記録できます（オーナー判断 2026-08-29・[spec-confidentiality](.claude/rules/spec-confidentiality.md)）。あわせて各判定の「実施済み/未実施」「pass/fail」「routing 一致/不一致」も更新してください。公開可否に迷う情報は転記しません。判定ロジック層（時間非依存の純関数）のみ `crates/engine/tests/tier_latency_accept.rs` として `make ci` 対象です。設計判断の記録は `docs/design/tier-latency-acceptance.md` を参照してください。

### `USING PLAN` wire 経由受け入れ基準の実測準備（TASK-117）

`wire-server` バイナリは `--planner-endpoint <host:port> --planner-model <name>`（両方セットで `engine::query_planner::OllamaClient` を注入）・`--embedder-hashing-dim <N>`（`engine::embedding::HashingEmbedder` を注入。決定的・ネットワーク不要な**検証用参照実装**であり意味的埋め込みではありません）を受け付けます。いずれも未指定が既定で、その場合 `USING PLAN` は従来どおり fail-closed に拒否されます（`XX000`・固定の一般化メッセージ）。

wire v3 経由（生バイトクライアント）での `USING PLAN` 実行契約（成功系・fail-closed 系・RLS 不変）は `crates/wire-server/tests/wire_using_plan.rs`（`make ci` 対象）が決定的スタブで検証します。実 Ollama・実クライアント 3 種（psql／psycopg／pg）を使った PLAN-9 数値基準の実測ハーネスは本リポジトリでは未整備です（TASK-116 の `make bench-tier` と同様の運用者実行手順が必要になる見込み。整備は別タスクとして追跡してください）。

**0 行時の切り分け**: `USING PLAN` が SQL エラーなしで 0 行を返す場合、まず `EXPLAIN SELECT ... USING PLAN(...)` の `mode`/`mode_source` を確認してください。`mode: precision` / `mode_source: planner_estimate` であれば確信度ゲート（SEARCH-9）による既知の空集合応答です（`USING MODE 'recall'` 等で明示上書きできます）。詳細な調査結果・再現手順は `docs/design/using-plan-precision-empty-result.md`（Issue #315）を参照してください。`EXPLAIN` は `engine`/`ann_plan`（ANN opt-in 時のみ `hnsw_params` も）行で使用エンジン・索引経路への適用有無（静的判定）も報告します（Issue #411・`docs/design/explain-search-engine-exposure.md` 参照）。`WHERE` の等価・前方一致・`id` 単純比較がスカラー列二次索引の候補削減へ結線されているかどうかは末尾の `scalar_plan` 行（`plain_scan`/`index_equality`/`index_prefix`/`index_id_range`/`index_conjunction`）で確認できます（Issue #474・`docs/design/scalar-index-prune.md` 参照）。

### 境界同点グループ再取得ループのレイテンシ計測（Issue #324）

`make bench-hybrid`（`crates/engine/benches/hybrid_latency_bench.rs`）は、PR #320
が追加した境界同点グループ再取得ループ（`hybrid.rs::hybrid_search_boosted`）の
単発クエリレイテンシへの寄与を、単一ビルド内の A/B（通常コーパス vs 同点誘発
コーパス）で計測します。spec 由来の pass/fail 閾値を持たない情報提供専用のベンチ
のため `.github/workflows/*` へは配線せず、手動実行専用です。`GITHUB_ACTIONS` が
設定された実行環境では起動直後に fail-closed で拒否します。実測結果・設計は
`docs/design/hybrid-refetch-latency.md` を参照してください。

**SQL 表層（hnsw opt-in）計測モード（Issue #506）**: 既定モード（env 未設定）は
`hybrid::hybrid_search` を直接呼ぶため、Issue #505 の実 seam
（`sql::hnsw_hybrid::HnswDenseProvider`）を通りません。`BENCH_HYBRID_LATENCY_ENGINE=
brute_force|hnsw|hnsw_f16` を設定すると、`EngineCore::from_storage_with_engine`
＋ `ORDER BY HYBRID(...)`（SQL 表層。ANN opt-in の唯一の到達経路）を計測する
モードへ切り替わります（既定モードの出力は本追加の前後で不変）。
`BENCH_HYBRID_LATENCY_SCALE=small|large|all`（既定 all）・
`BENCH_HYBRID_LATENCY_CORPUS=no_refetch|tie_refetch|all`（既定 all）・
`BENCH_HYBRID_LATENCY_NUM_DOCS`／`_DIM`／`_VOCAB_SIZE`／`_QUANTIZE_LEVELS`
（既定はスケール別定数を上書き）・`BENCH_HYBRID_LATENCY_EXPECT_RESUMED=1`
（`tie_refetch` の after 側計測にのみ指定。`hybrid_resumed_rounds` が 0 のまま
なら非 0 終了）を指定できます。

前後比較は `scripts/bench_hybrid_latency_ab.sh`（`make bench-hybrid-ab`）で
行います。`BEFORE_BIN`／`AFTER_BIN` に退避済みバイナリの絶対パス、
`BEFORE_COMMIT`／`AFTER_COMMIT` にビルド元コミットの hash を指定し
（`docs/design/benchmark-judgement-policy.md` §3 が要求する追跡可能性のため
必須）、`AB_PAIRS`（既定 5・5 未満は拒否）で交互ペア数を指定して
`ref_bf_large_tie5`・`hnsw_large_uniform`・`hnsw_large_tie5`・
`hnsw_410shape_tie2`（Issue #410 形状）の 4 条件を before→after の順で交互
実行します。`--summarize <dir>` で `hybrid_latency: stage=` 行・環境行を
条件・ペア・before/after の実行順で列挙できます（判定・平均化は行わず、
生ログをそのまま出力）。before バイナリの再現手順（`838c53e` = Issue #505
直前）:

```bash
git archive 838c53e | tar -x -C <scratch>/before
# 本ベンチの差分のみを overlay（production・Cargo.lock は 838c53e のまま）
cp crates/engine/benches/hybrid_latency_bench.rs <scratch>/before/crates/engine/benches/
cp crates/engine/benches/harness/hybrid_latency.rs <scratch>/before/crates/engine/benches/harness/
CARGO_TARGET_DIR=<scratch>/target-before cargo build --release \
  --manifest-path <scratch>/before/crates/engine/Cargo.toml --bench hybrid_latency_bench
```

実測結果・判断は `docs/design/hnsw-hybrid-iterative-scan.md`「前後比較実測
（Issue #506）」節を参照してください。

### hybrid_rrf 段別内訳プロファイルと転置索引化の前後比較（Issue #356・#387・#394）

`make bench-hybrid-profile`（`crates/engine/benches/hybrid_profile_bench.rs`・
`--features bench-internals`）は、hybrid 検索（`sql/exec.rs` の
`Ranking::Hybrid` 分岐）を SQL 実行・`SparseIndex::build`・
`hybrid_search_boosted`（cached index）・疎側再取得ループ・`search_within` の
段別に分解して実測します。spec 由来の pass/fail 閾値を持たない情報提供専用の
ベンチのため `.github/workflows/*` へは配線せず、手動実行専用です。
`GITHUB_ACTIONS` が設定された実行環境では起動直後に fail-closed で拒否します。
`BENCH_HYBRID_PROFILE_ROUNDS`（既定 5・5〜50）で Issue #465 の最新基線ラウンド
計測（SQL 表層・投影・密・疎・残差の帰属表）の交互実行回数、
`BENCH_DEDICATED_ENV=1` で専有環境自己申告を指定できます（`docs/design/
hybrid-rrf-latency-breakdown.md`「最新基線」節参照）。`make
bench-hybrid-wire-profile`（`crates/wire-server/benches/
hybrid_wire_profile_bench.rs`）は同 Issue で `hybrid_rrf` の engine 内 hybrid
経路／SQL 表層／wire の 3 区分を切り分けます。`BENCH_HYBRID_WIRE_ROUNDS`
（既定 5・5〜50）でラウンド数を指定できます。

Issue #547 で行数・可視率を opt-in 可変化しました。
`BENCH_HYBRID_PROFILE_ROWS`（既定 25,000・`1..=100000`）でコーパス行数、
`BENCH_HYBRID_PROFILE_VISIBLE_RATIO`（既定 `1/1`・`1/<1..=1000>` 形式のみ）で
可視率を指定できます。可視率の意味は経路で異なります: SQL 段
（`sql_hybrid`／`sql_dense_knn`／`collect_body_strings`）は RLS の正規経路
（可視率に満たない行を `Visibility::Private` として投入）で索引の文書数
そのものが縮小し、直接 API 段（`hybrid_search_cached_index`・
`sparse_refetch_loop`・`search_within_fetch_k=<k>` 等）は常に全件から
構築した索引へ可視部分集合だけを渡します（「索引 N ≫ 可視集合」条件を
直接検証する経路）。#546（`SparseIndex::score_by_postings` のスコア
アキュムレータ再利用）の前後比較は `scripts/bench_hybrid_profile_ab.sh`
（`make bench-hybrid-profile-ab`）で行います。`BEFORE_BIN`／`AFTER_BIN` に
退避済みバイナリの絶対パス、`BEFORE_COMMIT`／`AFTER_COMMIT` にビルド元コミット
の hash を指定し（`docs/design/benchmark-judgement-policy.md` §3 が要求する
前後比較の追跡可能性のため必須）、`AB_PAIRS`（既定 5・5 未満は拒否）・
`AB_ROUNDS`（既定 5・hybrid_profile_bench 自身の受理範囲 5..=50 の外は拒否）で
交互ペア数・ラウンド数を指定し、N=25,000／100,000 × 可視率 1/1・1/10 の
4 条件を before→after の順で交互実行します。`--summarize <dir>` で
`baseline_round_raw`／`baseline_summary`／`reference_band` 行を条件・ペア・
before/after の実行順に沿ってファイル名付きで一覧表示できます。
前後比較の実測結果は `docs/design/hybrid-rrf-latency-breakdown.md`「Issue #547」
節を参照してください。

`cargo run --release -p fandhe-db-engine --example feature_bench` は SQL 表層・ベクトル
検索・RLS を含む 13 フェーズ（`ingest`・`hybrid_rrf`・`vector_knn` 等）を
横断的に計測し JSON を stdout へ出力します（依存追加なし・std のみ。
`BENCH_FEATURE_ENGINE`／`BENCH_FEATURE_SCALE` による ANN opt-in・規模上書きは
下記「ANN（HNSW）opt-in 手順と前後比較（Issue #413）」節を参照）。

hybrid 疎索引の転置索引化（Issue #386 Phase 1・#388〜#392）の設計判断・
データ構造・維持契約・外部実装参照（tantivy・qdrant）、および上記 2 つの
計測ツールによる Phase 1 導入前後の通し比較は
[`docs/design/sparse-inverted-index.md`](docs/design/sparse-inverted-index.md)
を参照してください。

### ingest 段別内訳プロファイル（Issue #396）

`make bench-ingest-profile`（`crates/engine/benches/ingest_profile_bench.rs`）は、
書き込み経路（`engine::tenant::insert_rows` → `insert_rows_unchecked`）を所有権
検査・`begin_write`・encode（1 回。台帳の内容照合ハッシュと redb 書き込みで共有。
Issue #397）・content_hash・台帳記録・redb insert・世代更新・commit の段別に
分解して実測します。spec 由来の pass/fail 閾値を持たない情報提供
専用のベンチのため `.github/workflows/*` へは配線せず、手動実行専用です。
`GITHUB_ACTIONS` が設定された実行環境では起動直後に fail-closed で拒否します。
`BENCH_INGEST_PROFILE_ROWS`／`BENCH_INGEST_PROFILE_DIM` でバッチ行数・次元を
上書きできます（許容範囲外・非数値は fail-closed に拒否）。`BENCH_INGEST_PROFILE_
INSERT_MODE`（`insert`〔既定〕／`reserve`）で I6 段の redb `insert_reserve` A/B
計測モードを切替できます（Issue #400。`insert`／`reserve` 以外は fail-closed に
拒否）。実測結果・設計は `docs/design/ingest-stage-profile.md`・
`docs/design/redb-insert-reserve-zero-copy.md` を参照してください。
Phase 2（親 Issue #395）を通した前後比較・棄却判断（RECOVER-5／RECOVER-6／
RECOVER-8 ポインタ）・バッチ上限の申し送りは `docs/design/ingest-write-path.md`
（Issue #401）を参照してください。

`BENCH_INGEST_PROFILE_MODE`（`batch`〔既定〕／`single`。Issue #484）で、
上記のバッチ経路とは別に crossdb ベンチが実際に通る**単文** `INSERT` 経路
（wire 簡易クエリ → SQL 表層 → `tenant::insert_typed_row_unchecked`〔1 文 1
write txn〕）の段別内訳（`parse_bind`／`typed_row_api`／`sql_surface` の
3 tier ＋ I1〜I8）を計測できます。`single` モードでは
`BENCH_INGEST_PROFILE_STATEMENTS`（既定 25,000・2,000〜100,000）で単文数を
上書きでき、`BENCH_INGEST_PROFILE_ROWS` は無視されます（`BENCH_INGEST_
PROFILE_INSERT_MODE=reserve` は `batch` 専用機能のため `single` では
fail-closed に拒否）。`make bench-ingest-wire-profile`
（`crates/wire-server/benches/ingest_wire_profile_bench.rs`）は同じ単文
`INSERT` 経路を wire プロトコル経由（in-process ループバック）で計測し、
engine 側 `sql_surface` tier との差分から wire 往復自体の寄与を切り分けます
（`BENCH_INGEST_WIRE_ROWS`〔既定 25,000・5,000〜100,000。`BENCH_INGEST_WIRE_
ROUNDS` で割り切れる値のみ〕・`BENCH_INGEST_WIRE_ROUNDS`〔既定 5・5〜50〕・
`BENCH_DEDICATED_ENV=1` で専有環境自己申告を指定可能）。実測結果は
`docs/design/ingest-stage-profile.md`「Issue #484 追記」節を参照してください。

`single` モードでは `BENCH_INGEST_PROFILE_DURABILITY`（`immediate`〔既定〕／
`none`。Issue #851）で書き込みトランザクションの durability を切り替えられ、
`immediate` 以外は `batch` モードでは fail-closed に拒否されます。
`make bench-ingest-durability-ab`（`scripts/bench_ingest_durability_ab.sh`。
`AB_PAIRS`〔既定 5〕・`STATEMENTS`〔既定 5,000・2,000〜100,000〕）は既定
`immediate` と opt-in `none` を交互 N ペアで実測し、`scripts/fsync_probe.py`
（macOS `F_FULLFSYNC`／`F_BARRIERFSYNC`・`fsync(2)` の原始操作プローブ）も
同時に採取します。`python3 scripts/bench_ingest_durability_ab_summarize.py
<出力ディレクトリ>` で TSV 集約できます。実測結果・比較条件は
`docs/design/crossdb-bench.md`「Issue #851: durability 別実測と比較条件」
節・`docs/design/ingest-write-path.md`「10. Issue #851 追記」節を参照して
ください。

### クロスエンコーダリランカーの実測手順（Issue #333）

`make rerank-cross-encoder-eval`（`crates/engine/tests/rerank_cross_encoder_recall.rs`。
`cross-encoder` feature 限定）は、実 ONNX 推論バックエンド
`OnnxCrossEncoderBackend`（`crates/engine/src/rerank/cross_encoder_onnx.rs`）
による自然言語 fixture（`tests/fixtures/nl_qa.rs`）上の Recall@20 実測を行います。
`bench-tier` と同様に CI には配線せず、運用者が手動実行します。

以下の環境変数が必要です（値そのものは含みません。未設定の場合は明確な
エラーメッセージとともに fail します）:

- `ORT_DYLIB_PATH`: onnxruntime 共有ライブラリ（`libonnxruntime.so` 等）へのパス
- `CROSS_ENCODER_MODEL_PATH`: ONNX 形式のクロスエンコーダモデルファイルへのパス
- `CROSS_ENCODER_TOKENIZER_PATH`: 対応する `tokenizer.json` へのパス

```bash
export ORT_DYLIB_PATH=/path/to/libonnxruntime.so
export CROSS_ENCODER_MODEL_PATH=/path/to/model.onnx
export CROSS_ENCODER_TOKENIZER_PATH=/path/to/tokenizer.json
make rerank-cross-encoder-eval
```

モデル・トークナイザ・onnxruntime 共有ライブラリはいずれもリポジトリへ
コミットしません。運用者が別途取得してください（実測で使用したモデル・
ライセンス・実測値・原因分析は `docs/design/rerank-recall-regression.md`
「Issue #333 追記」節を参照してください）。`GITHUB_ACTIONS` が設定された
実行環境では起動直後に fail-closed で拒否します。

### 他 DB との機能別横断ベンチ（`make bench-crossdb`）

`scripts/crossdb_bench/`（Python ハーネス・Cargo 依存追加なし）を使い、自作 DB（wire-server 経由）と pgvector・sqlite-vec・Qdrant・LanceDB・MySQL の機能別（KNN・フィルタ付き KNN・集計・GROUP BY・hybrid・Recall@10 等）レイテンシを既定 dim 128・25,000 行のデータセット上で比較します（`CROSSDB_DIM` で dim=768 等へ切替可。Issue #466）。計測ツールの Python 依存は `requirements.txt` で `==` 固定し、Cargo 依存は増やしていません。

**前提環境**:

- Docker
- Python venv: `pip install -r scripts/crossdb_bench/requirements.txt`
- `cargo build --release -p fandhe-db-wire-server`
- fixture 生成: `cargo run --release -p fandhe-db-engine --example seed_docs -- seed <out.redb> 25000 128` → `export <db> <docs.jsonl>` → `queries 128 200 <queries.jsonl>`（dim=768 は `docs25k-d768.redb` のように `-d<dim>` 付きファイル名で生成し `seed`／`queries` の第 2 引数〔dim〕を 768 にする。下記「実行」参照）

**実行**:

```bash
export CROSSDB_DIR=<fixture ディレクトリ>
export CROSSDB_PYTHON=<venv の python へのパス>
make bench-crossdb
```

`scripts/crossdb_bench/run_all.sh` を呼び出し、対象外のコンテナは自動停止、結果は `$CROSSDB_DIR/results/<db>_<config>.json` に保存されます。`CROSSDB_DIM=768` を指定すると既定ファイル名を `docs25k-d768.{redb,jsonl}`／`queries200-d768.jsonl`、出力先を `$CROSSDB_DIR/results/d768`／`$CROSSDB_DIR/logs/d768` へ切り替え、`run.py --expect-dim 768` で docs／queries の埋め込み次元が一致することを fail-closed に検証します（`CROSSDB_REDB`／`CROSSDB_DOCS`／`CROSSDB_QUERIES` を明示すればこの既定より優先されます）。

```bash
# dim=768 の fixture を生成してから計測する例（Issue #466）
S=$CROSSDB_DIR
cargo run --release -p fandhe-db-engine --example seed_docs -- seed "$S/docs25k-d768.redb" 25000 768
cargo run --release -p fandhe-db-engine --example seed_docs -- export "$S/docs25k-d768.redb" "$S/docs25k-d768.jsonl"
cargo run --release -p fandhe-db-engine --example seed_docs -- queries 768 200 "$S/queries200-d768.jsonl"
CROSSDB_DIM=768 make bench-crossdb
```

同一ホストで他セッションの対照 DB コンテナ（既定名 `bench-pgvector`／`bench-qdrant`／`bench-mysql`）と並行計測したい場合は `CROSSDB_PG_CONTAINER`／`CROSSDB_QDRANT_CONTAINER`／`CROSSDB_MYSQL_CONTAINER`（Docker コンテナ名文字集合のみ許可・fail-closed）で別名を指定できます（ポートも `CROSSDB_*_PORT` で別値にしないと衝突するため両方指定してください。Issue #466。詳細は `scripts/crossdb_bench/README.md` 参照）。

GPU 対照（FAISS・Qdrant GPU）の詳細は `scripts/crossdb_bench/gpu/README.md` を参照してください。spec 由来の閾値なし、情報提供専用・手動実行・CI 非配線です。計測結果・所見は `docs/design/crossdb-bench.md` を参照してください（dim=768 基線は同ドキュメント参照）。後続 Issue が self との前後比較を行う際の受け入れ条件テンプレート（統計量・ノイズ帯・記入例）は `docs/design/benchmark-judgement-policy.md` を参照してください。

`make hnsw-crossdb-selectivity CROSSDB_DIR=<dir>`（`crates/engine/tests/hnsw_crossdb_selectivity.rs`。層 A は `make ci` 対象、層 B は `#[ignore]`・release 専用）は crossdb fixture（`docs25k.redb`・`lang='ja'` 選択率 33.1%）を対象に、HNSW opt-in の `full_scan_ratio`／`acorn_max_visible_ratio` 別 arm・k（10・200）での `ann_masked`／`mask_splits_graph`／plain scan 到達分類と既定エンジン対照 Recall@k（LIMIT=k に対応する実質 Recall@k。k=10 と k=200 の双方を記録）を記録します（Issue #659。実測結果は `docs/design/hnsw-rls-cardinality-switch.md`「Issue #659」節参照）。

### `vector_knn` の wire／SQL／カーネル内訳プロファイル（Issue #463）

`make bench-knn-wire-profile`（`crates/wire-server/benches/knn_wire_profile_bench.rs`）は、`docs/design/crossdb-bench.md` の `vector_knn` 786µs を wire／SQL 表層／距離カーネル・Top-k の 4 区分へ切り分けます。`BENCH_KNN_WIRE_ROUNDS`（既定 5・5〜50）でラウンド数、`BENCH_DEDICATED_ENV=1` で専有環境自己申告を指定できます。spec 由来の閾値なし・情報提供専用・手動実行・CI 非配線（`GITHUB_ACTIONS` 環境下では起動直後に拒否します）。判定ロジック自体（rounds パース・帰属計算・ノイズ帯判定）は `crates/wire-server/tests/knn_wire_profile_accept.rs` で `make ci` から回帰検証します。実測結果・計測設計の詳細は `docs/design/knn-wire-stage-profile.md` を参照してください。

### 集計の行ループ計測（Issue #1490）

`make bench-aggregate-loop`（`crates/engine/benches/aggregate_loop_bench.rs`）は、25,000 行 fixture で
`COUNT(*)`・`COUNT/SUM/AVG/MIN/MAX`・`COUNT(DISTINCT)` の p95 とセルあたり ns を参考値として出力します
（`relational_p95_bench` と同じ計測プロトコル・出力形式）。env は `BENCH_AGGREGATE_LOOP_ROUNDS`（5〜50・既定 5）と
`BENCH_AGGREGATE_LOOP_ROWS`（1000〜25000・縮小は `scale=reduced`）。性能は終了コードに反映せず、
`.github/workflows/bench.yml` の `bench-aggregate-loop`（workflow_dispatch・週次 schedule）で見られます。`make ci` には含めません。
詳細・退行の検知力の確認結果は `docs/design/aggregate-loop-bench.md` を参照してください。

### 全行走査経路の段別プロファイル（Issue #464）

`make bench-scan-stage-profile`（`crates/engine/benches/scan_stage_profile_bench.rs`）は、`docs/design/crossdb-bench.md` で self が最劣後する `agg_count`／`rls_isolation`／`vector_knn_where` の redb 全行走査・ヘッダデコード・RLS 判定（`PolicyContext::is_visible`＋TABLE-12 キー/ヘッダ整合検査）・dim/metadata デコード・`WHERE` 述語評価・arena 複製の段別内訳を切り分けます。`BENCH_SCAN_PROFILE_ROUNDS`（既定 5・5〜50）でラウンド数、`BENCH_SCAN_PROFILE_SCALE`（既定 1＝25,000 行・4＝100,000 行。1 プロセス = 1 規模点）で規模、`BENCH_SCAN_PROFILE_SELECTIVITY`（既定 `1/5`。`1/<N>`・`N` は 2〜100）で `lang = 'ja'` の選択率、`BENCH_DEDICATED_ENV=1` で専有環境自己申告を指定できます。spec 由来の閾値なし・情報提供専用・手動実行・CI 非配線（`GITHUB_ACTIONS` 環境下では起動直後に拒否します）。判定ロジック自体（rounds/scale/selectivity パース・段間差分・ノイズ帯判定・整合性検証）は `crates/engine/tests/scan_stage_profile_accept.rs` で `make ci` から回帰検証します。実測結果・計測設計・後続 Issue（#477・#471）への帰属分析の詳細は `docs/design/scan-stage-profile.md` を参照してください。`BENCH_SCAN_PROFILE_SELECTIVITY=1/3`（crossdb fixture 相当の選択率 33%）指定時の現行索引経路（Issue #474）内訳・非 vacuous 確認・実測結果は `docs/design/filtered-distance-stage-profile.md`（Issue #653）を参照してください。`BENCH_SCAN_PROFILE_ENGINE=hnsw|hnsw_f16|hnsw_i8`（既定 `brute_force`。未設定時は出力・処理が導入前とビット同一のまま不変）・`BENCH_SCAN_PROFILE_FULL_SCAN_RATIO=<n>/<d>`（`hnsw` 系エンジン限定の opt-in override）で HNSW opt-in 時の `Subset` 形状 plain scan 縮退時委譲（Issue #676）の到達経路（`plain_scan_ratio`／`plain_scan_mask_split`／`plain_scan_masked_short`／`ann_masked`）とレイテンシを追加計測できます（Issue #677。実測結果は `docs/design/hnsw-rls-cardinality-switch.md`「Issue #677」節を参照してください）。

### 候補 id マスク経路の前後比較（Issue #655）

Issue #654（PR #664）は SCALAR 事前フィルタ付き DISTANCE の候補行探索を「新規 `VectorArena` へ複製してから探索する」経路から「候補 id マスクを `SearchProvider::search_subset` へ直接渡す（複製なし）」経路へ置き換えました。この前後比較は 2 トラックで行います。

- **段別プロファイル（Track A）**: `make bench-filtered-distance-ab BEFORE_DIR=<path> AFTER_DIR=<path> BEFORE_COMMIT=8225baa AFTER_COMMIT=db9bd94`（`git archive <commit> | tar -x -C <dir>` で用意した独立ソースツリーを指定。after 側は選択率 opt-in・I 系列・`index_mask_scans_delta` を持つ #663 merge `db9bd94` を指定する。`2488128`（#654 適用直後）は #663 未適用のため after-only 段〔I1〜I3・`index_mask_scans_delta`〕が構造的に出力できない）。`scan_stage_profile_bench`（Issue #464・#653）を before（#654 未適用）/after（適用後）2 コミットで交互 N≥5 ペア実行し、`e2e(vector_knn_where/W0-hot|W0-cold)` の改善幅と参照区間（`e2e(vector_knn/W0-nowhere)`・`R_dot_kernel_distance_only`・`agg_count`・`rls_isolation`）の非退行を確認します。`AB_AFTER_ONLY_SELECTIVITY=1/3`（既定）で crossdb fixture 相当の選択率 33% での after 側単独計測（I1〜I3 内訳・`index_mask_scans_delta`）も併せて行います（before バイナリは選択率 opt-in・I2b/I3 出力を持たないため 1/3 でのペア比較は構造的に不能）。ログは `docs/design/bench-data/filtered-distance-mask-ab/` 配下、`scripts/bench_filtered_distance_ab.sh --summarize <dir> [session_ts]` で TSV 集約します。
- **crossdb（Track B）**: `make bench-scalar-index-crossdb-ab BEFORE_COMMIT=8225baa AFTER_COMMIT=2488128 REF_COMMIT="" CROSSDB_DIR=<dir> CROSSDB_PYTHON=<python>`（`vector_knn_where`・`bulk_knn_where_k200` を含む crossdb self 5 フェーズと参照区間 `vector_knn`・`agg_count`・`mode_recall` を計測。手順・env は既存の「他 DB との機能別横断ベンチ」節を参照）。

実測結果・Qdrant との差の縮小幅は `docs/design/scalar-index-mask-search.md`「前後比較実測（Issue #655）」節を参照してください。

### チップ別カーネルの実測手順（Issue #469）

`make bench-chip`（`crates/engine/benches/chip_bench.rs`）は、`bench-dot-kernel`・`bench-knn-profile`・`feature_bench`（`BENCH_FEATURE_DIM=128`／`768`）の 4 ワークロードを 1 ワークロード = 1 子プロセスとしてラウンドロビン交互計測し、CPU 情報・実行時検出 ISA・per-run 生データ・min/median・参照区間帯を `summary.json` へ出力します。

> [!IMPORTANT]
> `.github/workflows/*` には配線しません。`bench-tier`（TASK-116）と同じ理由（AGENTS.md「CI・ワークフローの改変（P1）」）で、Phase 4（チップ最適カーネル）の採否判定に必要な AVX-512／NEON／実キャッシュ階層は本開発環境（QEMU 仮想 CPU）では実測できず、オーナー実機（Apple M／AMD Zen 4・5／Intel）での手動実行が正式な入口です。Apple M 実機での i8／f16／f32 経路の前後比較専用の手順・記録テンプレートは `docs/design/chip-kernel-guidelines.md` §7.7（Issue #526）を参照してください。

前提: Linux／aarch64 Linux は `/proc/cpuinfo`（追加ツール不要）、macOS は Xcode Command Line Tools（`cargo`）と `sysctl`（標準搭載）のみで動作します。`contrast-bench` feature は使わないため C++17 コンパイラは不要です。

実行例:

- `make bench-chip`（既定 5 ラウンド・全 4 ワークロード）
- `BENCH_CHIP_ROUNDS=1 BENCH_CHIP_WORKLOADS=dot_kernel make bench-chip`（スモーク実行。`BENCH_CHIP_ROUNDS` が `docs/design/benchmark-judgement-policy.md` の最小ペア数〔5〕未満の場合、`summary.json` の `meets_policy_min_rounds` が `false` になり参考値であることを自己ラベルします）
- `BENCH_DEDICATED_ENV=1 make bench-chip`（専有環境自己申告。他の `bench-*` ターゲットと同じ自己申告のみで自動検出はしません）

env 変数（すべて fail-closed パース。不正値は非ゼロ終了）:

| 変数 | 既定 | 内容 |
| ---- | ---- | ---- |
| `BENCH_CHIP_ROUNDS` | 5 | ラウンド数（1〜50） |
| `BENCH_CHIP_WORKLOADS` | 全 4 種 | `dot_kernel,knn_profile,feature_128,feature_768` のカンマ区切り部分集合 |
| `BENCH_CHIP_OUT_DIR` | `target/bench-chip/<unix-ts>` | 出力先（既存の `summary.json` があれば上書き拒否） |
| `BENCH_DEDICATED_ENV` | 未設定 | `1` で専有環境自己申告 |

`BENCH_FEATURE_ENGINE`・`BENCH_KNN_PROFILE_ENGINE` 等、上記以外の `BENCH_*` env は親プロセスの環境をそのまま子プロセスへ継承します（`BENCH_FEATURE_DIM` のみ `feature_128`／`feature_768` ワークロードが上書きします）。

出力は `<BENCH_CHIP_OUT_DIR>/summary.json`（CPU モデル名・関心 ISA フラグ・キャッシュ容量・実行時検出フラグ・build 情報・ラウンドごとの per-run ログパス・メトリクスごとの `values`／`min`／`median`／`max`／`reference_band_pct`）と、各 (round, workload) ごとの `round<N>_<workload>.{stdout,stderr}.log` です。すべて `<BENCH_CHIP_OUT_DIR>` からの相対パスで記録し、絶対パス・ホスト名・ユーザー名は含みません。本開発環境（QEMU・12 vCPU）での既定 5 ラウンド完走は数分程度でした（実測は環境依存）。

**before/after の交互比較手順**（Issue #530。Phase 4 通しの前後比較で追加した専用ドライバ）: `scripts/bench_chip_ab.sh`（`make bench-chip-ab`）が上記の手作業を自動化します。

```sh
# 1. 変更前後のコミットをそれぞれ git archive で独立ディレクトリへ展開し、
#    各ディレクトリで cargo bench --bench {dot_kernel_bench,knn_profile_bench,chip_bench} --manifest-path crates/engine/Cargo.toml --no-run
#    と cargo build --release --manifest-path crates/engine/Cargo.toml --example feature_bench を事前ビルドしておく
BEFORE_DIR=<before のディレクトリ> AFTER_DIR=<after のディレクトリ> AB_PAIRS=5 \
  make bench-chip-ab
# 2. TSV へ集約（env ブロック・workload×metric ごとの before/after min・median・ratio・判定クラス）
scripts/bench_chip_ab.sh --summarize _/bench/chip-ab/<UTC ts>
```

`AB_PAIRS`（既定 5・5 未満は拒否）・`BENCH_CHIP_WORKLOADS`（対象ワークロードの絞り込み）を指定できます。出力は `<OUT_DIR>/pair<N>-{before,after}/summary.json`（`.gitignore` 対象。記録を残す場合は `docs/design/bench-data/phase4-chip-ab/<UTC ts>-*.tsv` へ明示的にコピーしてください）。`GITHUB_ACTIONS` 下・出力先の再利用は fail-closed に拒否します。集約結果は `docs/design/chip-kernel-guidelines.md` §7 のテンプレート・`docs/design/phase4-chip-before-after.md`（本開発環境の実測記録済み）へ転記します。

結果の記録先・公開境界: 実測値そのものは public な docs・Issue へ記録可能です（オーナー判断 2026-08-29・[spec-confidentiality](.claude/rules/spec-confidentiality.md)）。spec 由来の閾値は本リポジトリには記載しません。結果記録テンプレート・チップ別空テンプレート・`summary.json` キー一覧は `docs/design/chip-kernel-guidelines.md` §7 を参照してください。

### macOS 上の feature 検出の実機検証（Issue #468）

`make detect-features`（`crates/engine/examples/detect_features.rs`）は `is_aarch64_feature_detected!`／`is_x86_feature_detected!` マクロの実効性（コンパイル時 `cfg!(target_feature)` 定数化・マクロ実行結果・macOS では `sysctl` 相互検証）を表として出力します。依存追加なし・検出結果の上書き機構なし（`isa.rs` の CORE-12 節と同じ fail-closed 方針）。Apple Silicon 実機での実測は `.github/workflows/detect-features.yml`（main への push と `workflow_dispatch` で `detect-apple` を GitHub ホステッド `macos-latest` runner 上で実行。PR では起動しません〔2026-12-08 から。PR の CI は ubuntu だけ〕。情報提供専用で、必須チェックには登録しません。main の失敗は `main-red-notify.yml` が Issue で知らせます）で行い、出力を `docs/design/chip-kernel-guidelines.md`「8. macOS 上の `is_aarch64_feature_detected!` 実効性」節へ転記します。GitHub ホステッド runner（macOS 26.5.2・仮想化）での実機確認は完了済みです（同節参照）。オーナー所有実機（M4 等）での追記も同ツールで行えます。

### GPU バッチ検索の規模スイープ（`make bench-gpu-scaling`）

`engine::gpu_batch`（f16 常駐）と CPU-SIMD バッチ経路の規模 × バッチサイズ別比較を行います。`BENCH_GPU_SCALING_ROWS`／`DIMS`／`BATCH`／`TOPK`／`ITERS` で計測条件を上書きできます。GPU 実機必須・手動実行専用ベンチで CI 非配線です。実測結果は `docs/design/crossdb-bench.md`「GPU」節を参照してください。`gpu_scaling:` 結果行に続けて出力される `gpu_scaling_stats:` 行（Issue #537）は f16／f32 各経路の読み戻し統計（`partial_topk_dispatches`・`full_readback_dispatches`・1 呼び出しあたり readback バイト数、Issue #539 追加分の `f16_arith_dispatches`・`f16_arith_guard_fallbacks`）を表示し、`scripts/bench_gpu_scaling_ab.sh` の結果行 grep（`^gpu_scaling: rows=`）とは接頭辞を分離しているため既存 A/B 集計には混入しません。`Features::SHADER_F16` 対応アダプタ（本開発環境の RTX 3060 を含む）でも、f16 経路（読み出し直後に f32 へ拡張してから積和するため算術自体は f32）が自動的に選ばれるのは選択条件（アダプタが `SHADER_F16` に対応し、かつクエリの全成分が f16 として厳密往復可能・オーバーフロー／非正規化アンダーフローも生じないこと。`select_dot_shader`／`docs/design/gpu-batch-f16-arith.md` 参照）を満たす場合に限られ、満たさない場合は unpack 版へ fail-closed に縮退します。CORE-16 ゲート（`crates/engine/benches/batch_bench.rs::build_scaled_gate_dataset`）が生成するクエリは `rng.next_vector` による任意精度の f32 値で f16 丸めを行わないため、往復可能性ガードにより実際には unpack 版へ縮退することがあり、被検側（f16 常駐）が新シェーダを経由するとは限りません。実際にどちらの経路を通ったかは `GpuBatchStats`（`f16_arith_dispatches`／`f16_arith_guard_fallbacks`。`make bench-gpu-scaling` の `gpu_scaling_stats:` 行で確認可能）で確認する必要があります。CORE-16 ゲート本体・規模点診断は `BENCH_VERBOSE=1` 指定時に `verbose(...): f16_arith_available=.. f16_arith_dispatches=.. f16_arith_guard_fallbacks=..` 行（Issue #540。合否には数えない情報提供専用）を追加出力するようになり、本開発環境の実測では常に `dispatches=0 guard_fallbacks=40`（構造的に unpack 版のまま）でした。`gpu_scaling_bench` へは opt-in `BENCH_GPU_SCALING_QUERY_F16_EXACT=1`（クエリを f16 厳密往復可能な値へ丸める。`harness/gpu_scaling.rs::round_to_f16_exact`）を追加し、`scripts/bench_gpu_scaling_ab.sh` へも `QUERY_F16_EXACT=1` としてパススルーできます（summary.tsv 末尾へ `f16_arith_dispatches`／`f16_arith_guard_fallbacks` 列を追加）。前後比較の詳細・実測値は Issue #540・`docs/design/gpu-batch-f16-arith.md`「8. 前後比較実測」節を参照してください。

i8 パック常駐経路（`engine::gpu_batch::packed_i8::GpuI8BatchBackend`。Issue #542。opt-in・候補生成専用）の計測行 `gpu_scaling_i8:`／`gpu_scaling_i8_stats:`（Issue #543）が A/B/C 3 経路の後段に追加で出力されます。`gpu_scaling_i8:` は CPU-SIMD 厳密対照に対する同点許容つき不一致件数（`i8_mismatch`）・平均 Recall@k（`i8_recall_at_k`。確定的指標）・速度比（`speedup_i8_vs_cpu_p95`／`speedup_i8_vs_f16_p95`）を出力し、`gpu_scaling_i8_stats:` は読み戻し・再スコア候補数・GPU backend・`build_ms` を出力します。`GpuI8Options::oversample` は構築時固定のため 1 プロセス = 1 oversample しか計測できません（`BENCH_GPU_SCALING_I8_OVERSAMPLE`。未設定時は既定 `packed_i8::DEFAULT_I8_OVERSAMPLE`＝4）。oversample のスイープは `scripts/bench_gpu_scaling_ab.sh` を `I8_OVERSAMPLE=<値>` 付きで複数回起動して行います（設定時のみ両バイナリへパススルー。before バイナリ〔i8 経路実装前〕は未知の env を読まないため無害）。実測結果・oversample 推奨値は `docs/design/gpu-batch-i8-packed.md`「前後比較実測（Issue #543）」節を参照してください。

metric 別の計測（Issue #2005）: `BENCH_GPU_SCALING_METRIC`（`inner_product`〔既定〕・`l2`・`cosine`。`l1` など allowlist 外は起動拒否。1 プロセス = 1 metric）で A/B/C/D 全経路を同じ metric で構築し直します。既存行の書式は変えず、起動時に `gpu_scaling_metric:` 行、規模点ごとに f16・f32 経路の CPU-SIMD 基準 Recall@k を示す `gpu_scaling_recall:` 行が追加されます。`batch_bench`（CORE-6／CORE-16）も `BENCH_BATCH_METRIC` で同様に切り替えられ（内積以外のときだけゲート行末に `metric=<name>` が追記される）、`bench.yml` へは repo variable として注入します。実測は `docs/design/gpu-batch-metric.md`「metric 別実測（Issue #2005）」節を参照してください。

Phase 5（#532・#536・#539・#542）の通し前後比較・FAISS GPU 対照・Qdrant GPU 構築対照の更新・Apple UMA ゼロコピー静的確認は `docs/design/gpu-batch-phase5-before-after.md`（Issue #544）を参照してください。

### Recall 回帰ハーネスの Environment `recall-gate` variables（TASK-104）

variable ↔ spec ポインタの対応表・設定手順は `docs/design/ci-gate-variables.md`
に集約しています。

`hybrid_recall.rs` の大規模段層 B（`HYBRID_RECALL_MIN_R20_LARGE`/
`HYBRID_RECALL_MIN_R100_LARGE`）は、TASK-110〜113 の決定的スタブ `LlmClient` に
よるクエリ展開ありの経路で測定します（Issue #306。SEARCH-2 の測定前提に整合。
詳細は `docs/design/hybrid-recall-regression.md`「クエリ展開の結線
（Issue #306）」参照）。variable 名・注入手順の説明は変わりません。

`hybrid_recall.rs`・`rerank_recall.rs`・`query_planning_recall.rs`・
`precision_eval.rs` の層 B 閾値ゲートは既定で対象名と pass/fail のみを標準出力へ
書き、実測値・注入した閾値のどちらも出しません（`batch_bench.rs` の `BENCH_VERBOSE`
方針を横展開したもの。Issue #303）。実測値が必要な場合は、ローカルで
`RECALL_VERBOSE=1 make recall-regression` のように実行してください。
`RECALL_VERBOSE` は `.github/workflows/recall.yml` へは注入しておらず、
`GITHUB_ACTIONS` が設定された実行環境では opt-in 自体をテスト側が fail-closed で
拒否します（導入時は public な Actions ログへ実測値が漏れないための二重化を理由とした。
2026-08-29 の公開方針変更後も挙動は据え置き）。取得した実測値は Issue・PR・docs 等へ
記録できます（オーナー判断 2026-08-29・[spec-confidentiality](.claude/rules/spec-confidentiality.md)）。

閾値は Environment `recall-gate` の **variables**（`vars.*`）から注入します
（2026-12-08 に secrets から戻した経緯は上記「回帰ベンチの Environment `bench-gate`
variables」と同じ。`docs/design/ci-gate-variables.md` 参照）。閾値は `env:` ブロック
として Actions ログに表示されます。

`.github/workflows/recall.yml`（`workflow_dispatch` + 週次 `schedule`。毎週月曜 04:00 UTC。`pull_request` トリガは意図的に持たせていません）は `crates/engine/tests/hybrid_recall.rs` の層 B（`#[ignore]` 付き閾値ゲート）を `make recall-regression` 経由で実行し、`HYBRID_RECALL_MIN_R20_SMALL`（小規模段 Recall@20 下限）・`HYBRID_RECALL_MIN_R20_LARGE`（大規模段 Recall@20 下限）・`HYBRID_RECALL_MIN_R100_LARGE`（大規模段 Recall@100 下限）を GitHub Environment `recall-gate` の variables（`vars.*`）から注入します。値の正は Environment の variables で、本リポジトリには重複記載しません。各下限値は `hits@k / Σmin(k,正解集合サイズ)`（正解集合が k 件を超えるクエリがあっても頭打ちにならない、達成可能な理論上限に対する到達率）というスケールで設定してください。マージ後、リポジトリ管理者が以下を実行して設定してください（`gh api` または Settings > Environments）。`recall-regression` job 内の 3 つの gate step（hybrid・rerank・query-planning）は互いに独立に実行され、job の合否は末尾の `Evaluate recall gates` step による 3 step の AND 判定で決まります（Issue #311・`docs/design/recall-gate-independent-evaluation.md`）。

> [!WARNING]
> **workflow を一度でも実行する前に、必ず deployment branch policy（`main` のみ）付きで Environment `recall-gate` を作成してください。** 未作成のまま `recall-regression` job（`environment: recall-gate` を指定）が走ると、GitHub は branch policy なしの environment を自動作成してしまい、`main` 以外の ref からもアクセスできる状態になります。これは本 workflow が `environment` 指定でブランチ保護（実行境界）を作っている前提を崩します。**本リポジトリでは Environment `recall-gate` は作成済みです**（下記手順どおり branch policy `main` 付き）。

1. Environment `recall-gate` を作成し、deployment branch policy で `main` のみに制限する（上記警告参照。**workflow の初回実行より前に行うこと**）
2. その environment に閾値 variables を設定する:

   ```bash
   gh variable set HYBRID_RECALL_MIN_R20_SMALL --env recall-gate --body "<値>"
   gh variable set HYBRID_RECALL_MIN_R20_LARGE --env recall-gate --body "<値>"
   gh variable set HYBRID_RECALL_MIN_R100_LARGE --env recall-gate --body "<値>"
   ```

3. `RERANK_RECALL_MIN_R20_LARGE`（下記 TASK-108 参照）・`QUERY_PLANNING_RECALL_MIN_INTENT_IMPROVEMENT`／`QUERY_PLANNING_RECALL_MIN_R20_DIRECT`／`QUERY_PLANNING_RECALL_MIN_INTENT_IMPROVEMENT_DEGRADED`／`QUERY_PLANNING_RECALL_MIN_R20_DIRECT_LARGE`（下記 TASK-112 参照）も同じ Environment `recall-gate` に設定する（strict モードは 8 変数すべてを必須とするため）
4. `gh workflow run recall.yml --ref main` で **main を ref に指定して** 本 workflow を手動実行し、`gh run watch` で `recall-regression` job が **skip ではなく実際に実行され**、strict モード（下記）のもとで 8 変数すべてが正しく評価されて green になることを確認する（main 以外の ref を指定すると job が skip されて green に見えるため注意）。閾値は `env:` ブロックとしてログに表示される
5. 疎通確認が済めば、`schedule` トリガ（週次・#168 で再追加済み）により以降は自動実行されます

**variables を設定するとゲートが有効化されます。** ローカルの `make recall-regression`（`HYBRID_RECALL_REQUIRE_THRESHOLDS` を注入しない）で未設定（GitHub Actions では空文字列に解決される未設定の variable も含む）のまま実行すると、`crates/engine/tests/hybrid_recall.rs` は「ゲート未設定＝明示的に対象外」を出力して成功終了します（fail-closed で塞ぐのは、設定済みの値が非数値・範囲外だった場合のみ）。

**`recall.yml` は strict モードで実行されます**: `recall.yml` は Run step で `HYBRID_RECALL_REQUIRE_THRESHOLDS=1` を常に注入します。この strict モードでは `HYBRID_RECALL_MIN_*` の未設定（environment 作成漏れ・variable 名の誤り・variable の誤削除を含む）も非数値・範囲外と同様に fail-closed でテスト失敗とします。strict モードなしだと「一度も評価していない run」が「基準を満たした run」と同じ green になってしまうため（`crates/engine/tests/hybrid_recall.rs::resolve_gate_threshold` 参照。PR #147 codex-review P1 継続指摘対応）。**`schedule`（週次・#168 で再追加済み）が無人実行で正しく評価されるよう、マージ後は必ず `workflow_dispatch` で strict モードのもとで疎通確認してください**（手順 4 参照）。

**`pull_request` トリガを持たせない理由（spec 機密保持が優先）**: `pull_request` で起動する job は PR 側の untrusted なコード（Makefile・テストコード含む）を checkout して実行するため、もし層 B を PR トリガにすると、PR がコードを書き換えて `HYBRID_RECALL_MIN_*`（spec 由来の非公開閾値）を標準出力へ書き出すだけで public な Actions ログから spec の数値基準を取得できてしまいます（`.claude/rules/spec-confidentiality.md` の P0 違反。閾値を secrets で秘匿していた時期の理由で、2026-12-08 以降は当たりませんが、トリガ構成は据え置いています）。そのため層 B は既定ブランチの trusted なコードのみが走る `workflow_dispatch`・`schedule`（週次。#168 で再追加済み）に限定し、**PR のマージ判定は層 A（spec 数値を含まない public な固定値回帰。`.github/workflows/ci.yml` の `cargo test` で PR ごとに常時実行）が担う**、という役割分担にしています（`docs/design/hybrid-recall-regression.md` 参照）。決定的コーパスでの回帰トラッキング自体（層 A・固定値アサーション）は `make ci`（`cargo test`）に含まれており、こちらは閾値の variables 不要です。

**閾値は repo レベルではなく Environment `recall-gate` に置きます**: `workflow_dispatch` は本来任意の ref を選んで起動でき、選択した ref の workflow YAML がそのまま実行されます。そのため `if: github.ref == 'refs/heads/main'`・`checkout ref: main` のような YAML 内の条件だけでは実行境界になりません——write 権限者が別ブランチでこのガードを外した `recall.yml` を push して `workflow_dispatch` すれば、そのブランチの YAML が実行されてしまうためです。加えて repo レベルの secrets・variables はどのブランチのどの workflow からも参照できるため、YAML 内の条件式では閾値の参照そのものを防げません。そこで閾値は repo レベルではなく Environment `recall-gate`（deployment branch policy で `main` のみに制限）の variables として設定し、`recall-regression` job に `environment: recall-gate` を指定します。main 以外の ref から起動した run は environment `recall-gate` にアクセスできないため、別ブランチの改変 YAML から `if`／`checkout ref` を外して `workflow_dispatch` したとしても閾値を取得できません。`if: github.ref == 'refs/heads/main'`・`checkout ref: main` は environment 保護に対する defense-in-depth として維持しています。

### リランキング効果測定 Recall 閾値ゲートの Environment `recall-gate` variables（TASK-108）

`.github/workflows/recall.yml` の同一 `recall-regression` job は、上記に続けて `crates/engine/tests/rerank_recall.rs` の層 B（`#[ignore]` 付き閾値ゲート）も `make rerank-regression` 経由で実行します。この rerank step は hybrid step とは独立に評価され（Issue #311）、hybrid が fail していても実行されます。`RERANK_RECALL_MIN_R20_LARGE`（リランキング後の最終 Recall@20 の絶対下限）を同じ Environment `recall-gate` の variables（`vars.*`）から注入します。baseline＝リランキングなしからの改善幅（旧 `RERANK_RECALL_MIN_R20_IMPROVEMENT`）は SEARCH-7 改訂（2026-08-31）で informational へ降格しており、ゲートとしては注入しません（廃止）。設計・実測経緯は `docs/design/rerank-recall-regression.md` を参照してください。Environment `recall-gate` は上記手順ですでに作成済みのため、追加で行うのは variables の設定のみです。`recall.yml` は `workflow_dispatch` / `schedule` の両方で strict モード（`RERANK_RECALL_REQUIRE_THRESHOLDS=1`）で実行されるため、上記 8 変数がすべて揃っていない場合は fail-closed でテスト失敗になります。

```bash
gh variable set RERANK_RECALL_MIN_R20_LARGE --env recall-gate --body "<値>"
```

挙動（opt-in・strict モード・`pull_request` 非対応の理由）は上記「Recall 回帰ハーネスの Environment `recall-gate` variables」と同一です。ローカルの `make rerank-regression`（`RERANK_RECALL_REQUIRE_THRESHOLDS` を注入しない）で未設定のまま実行すると「ゲート未設定＝明示的に対象外」を出力して成功終了し、`recall.yml` からの実行（`RERANK_RECALL_REQUIRE_THRESHOLDS=1` を常時注入）では未設定も fail-closed でテスト失敗とします。出力は対象名と pass/fail のみで、実測値は上記と同じ `RECALL_VERBOSE=1` opt-in でのみ確認できます。

### クエリ展開の受け入れ基準 Recall 閾値ゲートの Environment `recall-gate` variables（TASK-112）

`.github/workflows/recall.yml` の同一 `recall-regression` job は、上記に続けて `crates/engine/tests/query_planning_recall.rs` の層 B（`#[ignore]` 付き閾値ゲート）も `make query-planning-regression` 経由で実行します。この query-planning step も hybrid・rerank の各 step とは独立に評価され（Issue #311）、上流の step が fail していても実行されます。`QUERY_PLANNING_RECALL_MIN_INTENT_IMPROVEMENT`（`intent` カテゴリ＝コーパス語彙と重ならない言い換えクエリの、展開なしからの Recall@20 改善幅の下限）・`QUERY_PLANNING_RECALL_MIN_R20_DIRECT`（`direct` カテゴリ＝コーパス語彙と一致するクエリの、展開ありの Recall@20 絶対下限）・`QUERY_PLANNING_RECALL_MIN_INTENT_IMPROVEMENT_DEGRADED`（`NoisyLlmClient`〔非 oracle・劣化展開品質〕による `intent` カテゴリの Recall@20 改善幅下限。既存 2 変数を非 oracle スタブへ流用すると誤検知することが実測で確認されたため独立に追加した変数。`docs/design/query-planning-recall-regression.md` 参照）・`QUERY_PLANNING_RECALL_MIN_R20_DIRECT_LARGE`（TASK-113・PLAN-3。数万チャンク規模の大規模段における `direct` カテゴリの Recall@20 絶対下限。小規模段の `QUERY_PLANNING_RECALL_MIN_R20_DIRECT` とは別コーパス規模・別変数として独立に評価する）を同じ Environment `recall-gate` の variables（`vars.*`）から注入します。値の正は Environment の variables です。設計・実測経緯は `docs/design/query-planning-recall-regression.md` を参照してください。Environment `recall-gate` は上記手順ですでに作成済みのため、追加で行うのは variables の設定のみです。`recall.yml` は `workflow_dispatch` / `schedule` の両方で strict モード（`QUERY_PLANNING_RECALL_REQUIRE_THRESHOLDS=1`）で実行されるため、上記 8 変数がすべて揃っていない場合は fail-closed でテスト失敗になります。

```bash
gh variable set QUERY_PLANNING_RECALL_MIN_INTENT_IMPROVEMENT --env recall-gate --body "<値>"
gh variable set QUERY_PLANNING_RECALL_MIN_R20_DIRECT --env recall-gate --body "<値>"
gh variable set QUERY_PLANNING_RECALL_MIN_INTENT_IMPROVEMENT_DEGRADED --env recall-gate --body "<値>"
gh variable set QUERY_PLANNING_RECALL_MIN_R20_DIRECT_LARGE --env recall-gate --body "<値>"
```

挙動（opt-in・strict モード・`pull_request` 非対応の理由）は上記「Recall 回帰ハーネスの Environment `recall-gate` variables」と同一です。ローカルの `make query-planning-regression`（`QUERY_PLANNING_RECALL_REQUIRE_THRESHOLDS` を注入しない）で未設定のまま実行すると「ゲート未設定＝明示的に対象外」を出力して成功終了し、`recall.yml` からの実行（`QUERY_PLANNING_RECALL_REQUIRE_THRESHOLDS=1` を常時注入）では未設定も fail-closed でテスト失敗とします。出力は対象名と pass/fail のみで、実測値は上記と同じ `RECALL_VERBOSE=1` opt-in でのみ確認できます。

### ANN opt-in 時の Recall ゲート実測（Issue #412）

3 つの Recall 閾値ゲート（hybrid・rerank・query-planning）は `RECALL_ENGINE` 環境変数（非機密の opt-in フラグ。値そのものは閾値ではないため secrets ではなく repo variables 相当の扱い）で測定対象の検索エンジンを選べます。`brute_force` は従来どおり `engine::hybrid::hybrid_search` を in-memory 配列に対して直接呼ぶ既存経路で、実測値・固定値アサーションに一切影響しません。`hnsw` を指定すると、SQL 表層（`EngineCore::from_storage_with_engine` ＋ `ORDER BY HYBRID(...)`）経由の ANN opt-in 経路（ADR `docs/design/ann-index-adoption.md` B 案）で同一の閾値を判定します——ANN の実装 seam（`sql::hnsw_cache`／`sql::hnsw_hybrid`）は結合テストから直接は触れない `pub(crate)` のため、SQL 表層を通すのが production API 経由で ANN 経路へ到達する唯一の方法です（`crates/engine/tests/fixtures/recall_engine.rs` 参照）。`hnsw_f16`（Issue #515）を指定すると、同じ ANN opt-in 経路を HNSW 索引ノードの f16 常駐表現（`hnsw::ResidentPrecision::F16`。Issue #514・`docs/design/hnsw-f16-resident.md`）付きで測定します。`hnsw_i8`（Issue #523）を指定すると、同じ経路を I8（SQ8）常駐表現（`hnsw::ResidentPrecision::I8`。Issue #521・#522・`docs/design/hnsw-sq8-resident.md`）付きで測定します。`.github/workflows/recall.yml` は `strategy.matrix.recall_engine: [brute_force, hnsw, hnsw_f16, hnsw_i8]` で 4 エンジンを常に独立 job としてゲートします（`workflow_dispatch`・週次 `schedule` いずれのトリガでも同じ。以前の選択式 `workflow_dispatch` 入力は `schedule` 実行で `hnsw` が測定されない抜け穴になっていたため撤去しました。Issue #412）。

```bash
RECALL_ENGINE=hnsw RECALL_VERBOSE=1 make recall-regression
RECALL_ENGINE=hnsw RECALL_VERBOSE=1 make rerank-regression
RECALL_ENGINE=hnsw RECALL_VERBOSE=1 make query-planning-regression
# f16 常駐 opt-in（Issue #515）を測定する場合は hnsw_f16 を指定します
RECALL_ENGINE=hnsw_f16 RECALL_VERBOSE=1 make recall-regression
# I8（SQ8）常駐 opt-in（Issue #523）を測定する場合は hnsw_i8 を指定します
RECALL_ENGINE=hnsw_i8 RECALL_VERBOSE=1 make recall-regression
# CI から手動実行する場合（brute_force/hnsw/hnsw_f16/hnsw_i8 の 4 matrix job が起動します）
gh workflow run recall.yml --ref main
```

各ゲートのコーパス規模が `MIN_INDEXED_ROWS`（ANN 索引の下限行数。`sql::hnsw_cache.rs` の非公開定数）を下回る段（hybrid の小規模段のみ・400 件）は、`RECALL_ENGINE=hnsw`／`hnsw_f16`／`hnsw_i8` を指定しても構造的に brute-force のまま索引を構築しません（そのようにゲート側が非 vacuous 検証で固定しています）。それ以外の段（hybrid・query-planning の各小規模段は 4,000 件以上、大規模段は 20,000〜40,000 件）は実際に HNSW 索引を構築して測定します。検証設計・実測結果は `docs/design/ann-recall-gate-verification.md` を参照してください（`hnsw_f16` の実測は同 doc「Issue #515 追記」節・`hnsw_i8` の実測は同 doc「Issue #523 追記」節）。

### ANN（HNSW）opt-in 手順と前後比較（Issue #413）

ANN opt-in は Rust API に加え、`wire-server --search-engine`（Issue #656。上記
「wire-server の起動」節参照）でも有効化できます。テーブルカタログ属性による
opt-in 露出は引き続き未実装です。

```rust
let kind = engine::search_engine::hnsw_kind(engine::hnsw::HnswParams::default())?;
let core = engine::core::EngineCore::from_storage_with_engine(storage, kind);
```

`crates/engine/examples/feature_bench.rs`（13 フェーズ通し計測）・`crates/engine/benches/knn_profile_bench.rs`（`make bench-knn-profile`）は、いずれも ANN opt-in・規模スケールを env 変数で切り替えられます。

- `BENCH_FEATURE_ENGINE` / `BENCH_KNN_PROFILE_ENGINE`: 未設定・空・`brute_force`（既定）／`hnsw`（`HnswParams::default()` で opt-in）／`hnsw_f16`（Issue #516。索引ノード f16 常駐 opt-in・`ValidatedHnswParams::with_resident_precision(F16)`。詳細は `docs/design/hnsw-f16-resident.md`）／`hnsw_i8`（Issue #523。索引ノード I8（SQ8）常駐 opt-in・`ValidatedHnswParams::with_resident_precision(I8)`。詳細は `docs/design/hnsw-sq8-resident.md`）。未知値は fail-closed で拒否
- `BENCH_FEATURE_SCALE`（`feature_bench` のみ）: 正整数倍率。既定 1（25,000 行）。`hnsw::MAX_HNSW_NODES` を超えない範囲で bound
- `BENCH_FEATURE_DIM` / `BENCH_KNN_PROFILE_DIM`（Issue #466）: 正整数・既定 128・上限 4,096。dim=768／1536 が Issue #365 で採否の判別変数と判明したため、横断 SQL ベンチ側にも dim を可変にする規模点を用意したもの。未知値・0・上限超過は fail-closed で拒否

```bash
BENCH_FEATURE_ENGINE=hnsw cargo run --release -p fandhe-db-engine --example feature_bench
BENCH_FEATURE_ENGINE=hnsw BENCH_FEATURE_SCALE=4 cargo run --release -p fandhe-db-engine --example feature_bench  # 100,000 行
BENCH_KNN_PROFILE_ENGINE=hnsw make bench-knn-profile
BENCH_FEATURE_DIM=768 cargo run --release -p fandhe-db-engine --example feature_bench
BENCH_KNN_PROFILE_DIM=768 make bench-knn-profile
```

既定エンジン（brute-force）との前後比較・25k/100k の規模スケーリング実測・参照した外部実装（qdrant・pgvector・usearch）の既定値・損益分岐点についての所見は `docs/design/hnsw-index.md` を参照してください。

`knn_profile_bench` にはさらに、可視比率 × 行数の損益分岐点スイープ（Issue #487。`hnsw_subset`〔SCALAR 事前フィルタ付き DISTANCE〕vs plain scan）専用の env があります（設定時は S1〜S5' を伴わない専用モードへ切り替わります）。

- `BENCH_KNN_PROFILE_VISIBLE_RATIO`: `1/<N>`（`N` は正整数・上限 1,000）。未設定（既定）はスイープ無効
- `BENCH_KNN_PROFILE_FULL_SCAN_RATIO`（`BENCH_KNN_PROFILE_ENGINE=hnsw` 限定）: `<num>/<den>`（`den>=1`・`num<=den`）で `ValidatedHnswParams::full_scan_ratio`（既定 1/10）を上書き
- `BENCH_KNN_PROFILE_SCALE`: 正整数倍率。既定 1（25,000 行）。`BENCH_FEATURE_SCALE` と同じ上限方針

```bash
BENCH_KNN_PROFILE_VISIBLE_RATIO=1/4 BENCH_KNN_PROFILE_ENGINE=hnsw make bench-knn-profile
BENCH_KNN_PROFILE_VISIBLE_RATIO=1/20 BENCH_KNN_PROFILE_ENGINE=hnsw BENCH_KNN_PROFILE_SCALE=4 make bench-knn-profile  # 100,000 行
make bench-knn-visible-ratio  # 全比率 × 全行数 × 4 arm を交互 N ペアで実行（SWEEP_PAIRS で回数を上書き）
```

実測結果・判断は `docs/design/hnsw-rls-cardinality-switch.md`「可視比率 × 行数の損益分岐点実測（Issue #487）」を参照してください。

`knn_profile_bench` にはさらに、f16 常駐（`hnsw_f16`）／I8 常駐（`hnsw_i8`）と f32 常駐（`hnsw`）の前後比較・常駐メモリ実測専用の 2 モードがあります（Issue #516・#523。互いに排他、`BENCH_KNN_PROFILE_VISIBLE_RATIO` とも排他）。

- `BENCH_KNN_PROFILE_HOT_ONLY=1`: S0-cold（毎サンプル新規 `EngineCore` 構築）を省き、索引 1 回構築＋ SQL 表層 e2e ホットパス（S0-hot 相当）と参照区間（`COUNT(*)`）のみを測ります。`BENCH_KNN_PROFILE_SCALE`（最大 40 = 1,000,000 行）まで許容するため、500k 行規模のような S0-cold が非現実的な所要時間になる規模点向けです
- `BENCH_KNN_PROFILE_INDEX_MEMORY=1`（`BENCH_KNN_PROFILE_ENGINE=hnsw|hnsw_f16|hnsw_i8` 限定）: redb・SQL 表層（`VectorArena` の 1 GiB 上限）を経由せず、メモリ上のコーパスから `HnswIndex` を 1 回構築して常駐バイト数（`approx_heap_bytes`・VmRSS 前後差・VmHWM）を子プロセス隔離で計測します。500k×768 のように SQL 表層では構造的に到達不能な規模点でも、索引単体としては計測できます

```bash
BENCH_KNN_PROFILE_HOT_ONLY=1 BENCH_KNN_PROFILE_ENGINE=hnsw_f16 BENCH_KNN_PROFILE_SCALE=20 make bench-knn-profile  # 500,000 行・f16 常駐
BENCH_KNN_PROFILE_INDEX_MEMORY=1 BENCH_KNN_PROFILE_ENGINE=hnsw_f16 BENCH_KNN_PROFILE_SCALE=20 BENCH_KNN_PROFILE_DIM=768 make bench-knn-profile
make bench-knn-f16-resident  # 全規模点 × f32/f16 を交互 N≥5 ペア＋索引単体メモリで一括実行（AB_PAIRS・AB_POINTS・AB_MEMORY_POINTS で上書き可）
make bench-knn-i8-resident  # 同じスクリプトの AB_CANDIDATE_ENGINE=hnsw_i8 opt-in（Issue #523。f32/I8 常駐の前後比較）
make bench-knn-precision-resident  # 同じスクリプトの AB_CANDIDATE_ENGINES="hnsw_f16 hnsw_i8" opt-in（Issue #526。f32/f16/i8 の 3 精度を同一セッションで一括計測。Apple M 実機向け手順・記録テンプレートは docs/design/chip-kernel-guidelines.md §7.7 参照）
```

実測結果・判断は `docs/design/hnsw-f16-resident.md`「Issue #516 追記」節を参照してください。

HNSW 構築の並列化（Issue #406）については `make bench-hnsw-parallel-build`（スレッド数ラダーでの構築時間・8→12 スレッド頭打ちの段別内訳・`repair_reachability` 修復統計〔Issue #447〕）・`make bench-hnsw-compare`（usearch との構築時間・Recall@10・探索レイテンシ比較。L2 正規化コーパス方式を維持）で実測できます。いずれも手動専用ベンチで CI 非配線です。`repair_reachability` の発生抑制（Issue #448）・逐次段の並列化（Issue #449）・100k 点フルラダーでの前後比較実測と Recall 非劣化検証（Issue #450）で `repair` 段が threads=12 で約 12.5 倍短縮したことを確認済みです。詳細・実測値は `docs/design/hnsw-parallel-build.md`・`docs/design/ann-recall-gate-verification.md` を参照してください。

ANN opt-in 経路に積み上がった探索メモリ局所性・構築並列化・フィルタ付き探索の各施策（#486〜#507）を通しで前後比較した実測は `docs/design/hnsw-phase3-before-after.md` を参照してください（Issue #507。before/after を `bench-hnsw-compare`〔N=5 ペア・rows=20,000 縮小構成〕、`bench-knn-profile`〔共有環境のリソース逼迫により N=1 ペア〕、`feature_bench`〔hnsw opt-in の 1 arm のみ N=3 ペア〕、Recall 3 ゲート層 B〔決定的コーパスのためペア測定対象外〕という対象別に異なる実施条件で計測。共有 QEMU 環境の参考値・採否根拠にしない。再現手順は同 doc §9）。

受理判定後 prefetch（Issue #490）の前後比較実測は `make bench-hnsw-search`（`BENCH_HNSW_SEARCH_ROWS`／`BENCH_HNSW_SEARCH_DIM`／`BENCH_HNSW_SEARCH_MASK`〔RLS 事前フィルタ統合の `Subset` 形状を模す可視率〕で 1 規模点を計測し、before/after バイナリを交互起動して比較する手動専用ベンチ）で実施できます。`git archive` で取り出した作業ツリーから before/after バイナリをビルドする再現手順では、ビルド時に `BENCH_HNSW_SEARCH_COMMIT=<sha>` を指定して計測対象コミットをバイナリへ焼き込んでください（未指定時の実行時フォールバックはカレントディレクトリの HEAD を返すため、同一ディレクトリから交互起動する両バイナリに同じ値が記録されます）。CI 非配線・詳細・実測値・採否は `docs/design/hnsw-search.md`「Issue #491」節を参照してください。

visited 集合切替閾値（`sparse_visited_max`。Issue #497）の可視比率別 dense/sparse 前後比較（Issue #498）は、`hnsw_search_bench.rs` へ `--features bench-internals` で `BENCH_HNSW_SEARCH_SPARSE_VISITED_MAX`（`0`＝dense固定 または `18446744073709551615`＝sparse固定の 2 arm のみ。中間値は非 vacuous 検証を単純化できないため拒否）を追加し、`make bench-hnsw-search-visited`（`scripts/bench_hnsw_search_visited_ab.sh`。`AB_PAIRS`／`AB_ROWS`／`AB_MASKS` で規模点・可視率を上書き可）から dense/sparse を交互 N ペアで計測できます。SQL 表層経由の確認は `SWEEP_CANDIDATES=visited SWEEP_SCALES=<n> SWEEP_RATIOS="<n>/<d> ..."  make bench-knn-visible-ratio` で行えます。実測では全測定点で sparse が dense を上回る改善は観測されず、閾値既定値は `0`（既存動作。常に dense）のまま現状維持と判断しました。CI 非配線・詳細・実測値・判断根拠は `docs/design/hnsw-search.md`「Issue #498」節を参照してください。

### `precision` 評価ハーネス（TASK-163）

`crates/engine/tests/precision_eval.rs` は `precision` モード（TASK-162）の
SEARCH-10 の評価指標を、決定的合成コーパス（正解不在クエリを含む）上で実測する
評価ハーネスです。設計判断の記録は `docs/design/precision-eval-regression.md`
を参照してください（指標の定義・実測値・パラメータ感度は spec 側で管理します）。

- 層 A（`cargo test -p fandhe-db-engine --test precision_eval`。`make ci` 対象）: 決定的コーパス
  上で評価を通しで実行し、構造不変条件と測定の決定性のみを検査します（指標の実測値は
  アサートも出力もしません。品質の回帰判定は層 B が担います）。
- 層 B（`make precision-regression`）: 閾値ゲートのみを実行し、指標名と pass/fail
  だけを出力します（閾値の数値も実測値も出力しません。`RECALL_VERBOSE=1`
  〔`GITHUB_ACTIONS` 下では拒否〕opt-in 時のみローカル診断用に実測値を追加出力
  します。Issue #303）。`PRECISION_EVAL_MIN_TOP1_ACC`・
  `PRECISION_EVAL_MIN_MRR10`・`PRECISION_EVAL_MAX_FALSE_RETURN` 環境変数
  と比較して判定します。未設定なら評価は実行しつつ判定をスキップし「ゲート未設定＝
  明示的に対象外」として成功終了、`PRECISION_EVAL_REQUIRE_THRESHOLDS=1`（strict
  モード）では未設定も fail-closed でテスト失敗とします。非数値・範囲外は常に
  fail-closed です。
- 判断材料レポート・感度スイープ（`make precision-report`。**ローカル専用**）:
  hybrid・dense 双方の指標（`precision_eval_report`）と `PrecisionPolicy` の閾値を
  差し替えたパラメータ感度スイープ（`precision_eval_policy_sweep`。hybrid 系列・
  dense 系列）を出力します。実測値を標準出力へ出すため、public runner で動く CI・
  `recall.yml` からは実行しません（`.claude/rules/spec-confidentiality.md`）。
  `GITHUB_ACTIONS` が設定された環境での実行はテスト側が測定前に fail-closed で
  拒否します（Makefile 運用のみに依存しない二重化。Issue #303）。
- **`.github/workflows/recall.yml` への接続は行っていません**: TASK-163 のスコープは
  実測・判断材料の提示までであり目標値の確定は含まないため、上記の
  `PRECISION_EVAL_*` 環境変数は Environment `recall-gate` にまだ設定していません。
  目標値が確定したのち、`RERANK_RECALL_MIN_*` 等と同様に `recall-gate` の Actions
  variables として設定し、`recall.yml` の `recall-regression` job に
  `PRECISION_EVAL_REQUIRE_THRESHOLDS=1` 付きの step を追加してください。

### crates.io への公開（`.github/workflows/release.yml`）

公開名は `fandhe-db-engine`（`crates/engine`）・`fandhe-db-wire-server`
（`crates/wire-server`）。ライブラリ名 `engine`・バイナリ名 `wire-server` は据え置きのため、
ソース内の `use engine::...`・`target/release/wire-server` は不変で、`cargo` の
`-p`/`--package` に渡す名前だけが公開名になる（例: `cargo test -p fandhe-db-engine`）。

公開は `release` workflow の `workflow_dispatch` からのみ行う（タグ push 起点は不採用）。
処理の本体は Fandhe-AI/actions の再利用ワークフロー `crates-release.yml`（`@latest` で参照。
設計は同リポジトリの `docs/crates-release.md`、使い方は `crates-release/README.md`）で、
`release.yml` は入力・権限・直列化・リポジトリ固有の値だけを持つ。

| 入力 | 値 |
| ---- | -- |
| `crate` | `fandhe-db-engine` / `fandhe-db-wire-server` / `all`（workspace の公開可能なメンバー全部を engine → wire-server の依存順に 1 件ずつ公開。新しい版の公開はこれを使う） |
| `version` | 公開するバージョン。対象クレートの `Cargo.toml` と完全一致が必須（1 行の semver） |
| `mode` | `dry-run-only`（既定。検査・検証ビルド・`cargo publish --dry-run` のみ） / `publish`（実公開） |
| `expected_sha` | 承認したコミットの 40 桁 SHA（小文字）。`publish` では必須で、実行コミットと一致しなければ止まる。`dry-run-only` でも指定すれば照合する |

手順:

1. `main` の最新のコミットの SHA を確かめる: `gh api repos/Fandhe-AI/fandhe-db/commits/main --jq .sha`
2. `mode: dry-run-only` で実行し、成功を確かめる:
   `gh workflow run release.yml -R Fandhe-AI/fandhe-db --ref main -f crate=<crate> -f version=<version> -f mode=dry-run-only -f expected_sha=<SHA>`
3. 同じ SHA を `expected_sha` に入れ、`--ref main` のまま `-f mode=publish` で実行する。publish ジョブは
   GitHub Environment `crates-io-release` の承認を待ってから公開する
4. 失敗したら Actions の「Re-run failed jobs」で再開する（公開済みで内容が一致するクレートは飛ばされる）

既に公開済みの版を指定すると、verify ジョブが `all targets are already published at this version` で止まる。
`all` で一部だけ公開済みのときは、残りだけを検査・公開し、公開済みのものは index の `cksum` がこの実行の
パッケージと一致する場合に限り飛ばす（一致しなければ公開せずに止まる）。

publish ジョブは Environment `crates-io-release` の承認ゲート（required reviewers と、`main` だけを許す
deployment branch policy）を通る。認証は crates.io の Trusted Publishing（`auth: oidc`）で、publish ジョブが
GitHub の OIDC トークンを crates.io の短期トークンに交換して公開する。長期の API トークン
（`CARGO_REGISTRY_TOKEN`）は使わず、`release.yml` は `secrets:` を渡さない。crates.io 側には 2 クレートとも
Repository `Fandhe-AI/fandhe-db`・Workflow `release.yml`・Environment `crates-io-release` で登録してあり
（Fandhe-AI/actions#420）、ファイル名か environment 名を変えると照合に失敗する。Environment の保護ルールと
crates.io の登録はオーナー作業。`wire-server` 単体の公開・dry-run は engine の同じ版が crates.io に
無い間は依存解決で失敗するため、新しい版の公開は `all` を使う。

切り替えの後に残る長期トークンの経路はオーナー作業で閉じる（どちらも本リポジトリの変更では閉じられない）。

- Organization secret の `CARGO_REGISTRY_TOKEN` は、`release.yml` が使わなくなった後も本リポジトリの workflow から
  読める。environment の保護を通らない公開の経路になるため、他のリポジトリの移行と合わせて secret の削除と
  トークンの失効を行う（Fandhe-AI/actions#422）
- 最初の OIDC での公開が通ったら、2 クレートとも crates.io の Settings で「Require trusted publishing for all new
  versions」を有効にし、API トークンでの公開を拒否させる（新しいクレートの初回公開には影響しない）

#### 公開パッケージの範囲とサイズ

`fandhe-db-engine` の `.crate` に入るのは `src/` と `Cargo.toml`、および `src/` の単体テストが参照する support・fixture 2 ファイルだけ（`crates/engine/Cargo.toml` の `include`）。
それ以外の `tests/`・`benches/`・`examples/`・`api/`・`docs/` は入らない。crates.io の既定の上限（10 MiB）は
`cargo publish --dry-run` では検査されないため、`make package-size-check` が `cargo package` の圧縮後サイズを
8 MiB（上限の 80%）と比べる。CI では `test-default-build` ジョブの step で流れる。閾値を超えたら、`include` の見直し、
`src/` 内のテスト専用ファイルの扱いの再検討、crates.io への上限引き上げの申請・クレートの分割（後ろ 2 つはオーナー判断）で対処する。

#### 新しいクレートの初回公開

Trusted Publishing は crates.io に既にあるクレートにしか登録できない。workspace に公開対象のクレートを
足したときは、その最初の版だけを所有者が手元から API トークンで公開し、その後に登録する。`release.yml` には
トークンの経路を残さない（未登録のクレートは `mode: publish` の公開が拒否される。`all` では依存順で先の
クレートだけが公開された状態で止まりうるので、登録が済むまで `mode: publish` を使わない）。

1. クレートを足す PR で `release.yml` の `crate` の choice に足し、main にマージする
2. `main` から、`expected_sha` に main の SHA を入れて `mode: dry-run-only` で実行し、成功を確かめる
   （dry-run-only は OIDC を使わないので、未公開のクレートでも通る）
3. 所有者が、手順 2 の run の SHA を新しい作業ツリー（`git worktree add --detach <dir> <SHA>`。既存の作業ツリーは
   使わない）に checkout し、所有者本人の API トークンで手元から公開する。具体的な手順と確認項目は
   Fandhe-AI/fandhe-frontend の `docs/ci/version-bump-publish-order-gap.md` §11 C に倣う
   - トークンはスコープ `publish-new`（crate scope を使えるならそのクレート名だけ）・有効期限は選べる最短にし、
     公開の直後に crates.io の API Tokens 画面で revoke する
   - トークンはコマンドラインに書かず（シェル履歴・`ps` に残るため）、`export` せずに公開の 1 回のコマンドにだけ渡す
   - 公開の前に、手元で作った `.crate` の sha256 が手順 2 の package ジョブのログの `crates-release-sha256` の値と
     一致すること、作業ツリーの親や `~/.cargo` の Cargo 設定・`CARGO_*` / `RUSTC_WRAPPER` 等の環境変数が公開に
     作用しないことを確かめる
   - 公開の後に、sparse index（`https://index.crates.io/<2 文字>/<2 文字>/<crate>`）の当該版の `cksum` が
     同じ sha256 と一致することを確かめる。一致しなければ取り消せないので、yank するかを所有者が判断する
4. crates.io のそのクレートの Settings → Trusted Publishing に、Repository owner `Fandhe-AI`・Repository name
   `fandhe-db`・Workflow filename `release.yml`・Environment name `crates-io-release` を登録する（手順と確かめ方は
   Fandhe-AI/actions の `docs/crates-release.md` §12.3・§12.4）
5. 2 回目以降の版は `release.yml` で公開する

### issue 本文のビヘイビア ID 節の同期（`.github/workflows/sync-issue-behavior-ids.yml`）

spec 側の issue→ビヘイビア ID 対応表（`docs/spec/04-behavior/records/pg-parity-issue-behavior-ids.json`）を
`scripts/sync_issue_behavior_ids.py` が読み、open issue 本文のマーカー
`<!-- behavior-ids:start -->` 〜 `<!-- behavior-ids:end -->` の節だけを ID のポインタで上書きする
（マーカー外は変更しない・内容が同じなら更新しない）。main への `docs/spec` 更新 push で自動実行され、
`workflow_dispatch` は既定 `dry_run: true`（差分件数のみ出力）。secret `SUBMODULE_PAT` が必須。
1 回の実行の書き込みは 300 件までのため、ログに `write cap reached` が出たら 1 時間以上空けて
`dry_run: false` で再実行する。ローカル確認は
`GH_TOKEN=$(gh auth token) python3 scripts/sync_issue_behavior_ids.py --map <JSON> --repo Fandhe-AI/fandhe-db --dry-run`。

## バックアップの取得（`wire-server backup`）

```bash
# 停止中の DB を CLI が直接開く
wire-server backup --db <redb ファイルのパス> --out <出力先のパス>
# 稼働中のサーバーに依頼する（--db と排他。どちらか必須）
wire-server backup --socket <バックアップ用ソケットのパス> --out <出力先のパス>
```

- `--db` は**停止中**の DB を CLI が開いて一貫スナップショットを `--out` の新規ファイルへ書き出します（Issue #2152・RECOVER-13 ポインタ。方式は [`docs/design/backup-snapshot.md`](docs/design/backup-snapshot.md)）。稼働中のサーバーが同じ `--db` を開いている間は「in use」で非 0 終了し、稼働中のプロセスとデータには影響しません
- **稼働中**の取得は、サーバーを `--backup-socket <path>`（opt-in。既定はソケットを作りません。unix 限定）で起動し、`backup --socket <path>` で依頼します（増分は `backup-incremental --socket <path>`。Issue #3098）。書き出しはサーバー内の読み取りトランザクションで行い、書き込みを止めません。同時に実行できる書き出しは 1 本で、実行中の依頼は失敗（終了コード 1）で返ります
  - 認可はファイルシステムの権限だけです。ソケットの親ディレクトリが起動ユーザーの所有で group/other の権限が無い（0700 相当）ことを起動時に確認し、満たさなければ起動を拒否します。ソケットは 0600 で、テナント向けの TCP リスナーとは分離されています
  - 既存のパスは、接続を拒否される古いソケットの場合だけ置き換えます。通常ファイル・ディレクトリ・シンボリックリンク・稼働中のソケットは起動を拒否します。停止時にソケットを削除しますが、残っても次回起動で置き換えます
  - CLI はソケットが自分の所有の 0600 相当でなければ接続せず終了コード 2 で拒否し、応答の文字列は表示せず結果コードから固定文言を出します。応答の待ち時間に上限は無く、大きな DB では完了まで長くかかります。要求は出力先の絶対パスの 1 行（増分は `incremental <db_id の 32 桁 hex> <timeline> <end_lsn> <出力先の絶対パス>`。4096 バイト以内。全体で 5 秒の期限）、応答は `<結果コード> <メッセージ>` の 1 行です。結果コードは下表の終了コードと同じで、サーバー側でも出力先を同じ規則で検証します
- `--db` は既存のファイルに限ります（存在しないパスに空の DB を作りません）。ただし開く際に、旧形式の `id` の一方向移行（上の節）が必要なファイルは通常の起動と同様に移行されます
- `--out` は**まだ存在しない**パスに限ります。空・`..` 成分・ファイル名なし・親ディレクトリの不在・既存のファイル／ディレクトリ／シンボリックリンク（壊れたリンクを含む）は、DB を開く前に拒否します。既存のバックアップや DB を上書きしません。出力は同じディレクトリに 0600 の一時名で作り、完成後に最終名へ公開するため、最終名に不完全なファイルは現れません。hard link 非対応のファイルシステムでは使えません
- `--users` ファイル（ロールと検証子の初期ブートストラップ用）は**バックアップの対象外**です。カタログのロールは DB に含まれ、ファイルは別途保管してください。セッション専用の一時表など redb の外にある状態も含まれません
- 成功時は標準出力に `backup written: tables=<N> entries=<M>` を出力します（行の値は含みません）。出力は単独でサーバーの `--db` に指定して開けます

| 終了コード | 意味 |
| ---------- | ---- |
| 0 | 成功 |
| 1 | 実行時の失敗（DB を開けない・稼働中のサーバーが使用中・書き出し中の失敗） |
| 2 | 引数または出力先パスの拒否（DB は開いていない） |
| 3 | 出力は公開済みで中身は完全だが、一時名の削除または親ディレクトリの fsync を確かめられなかった |

終了コード 3 のときは `--out` に完成したファイルがあります。再実行すると出力先の重複で拒否されるため、出力を `--db` に指定して開けること（必要なら整合を確認すること）を確かめてから使うか、`--out` を消して取り直してください。

## 整合検査と復元（`wire-server verify` / `wire-server restore`）

```bash
# 停止中の DB を（書き込まずに）整合検査する
wire-server verify --db <redb ファイルのパス> [--memory-budget-bytes <n>]
# バックアップを新しい DB のパスへ、検査してから配置する
wire-server restore --from <バックアップのパス> --db <新しい DB のパス>
```

Issue #2156・RECOVER-13 (6)(7) ポインタ（親 #2154）。検査の中身（項目・重大度）は `engine::storage::Storage::verify_integrity`（Issue #2155）です。

**verify**

- **停止中**の DB を、**元ファイルへ一切書き込まずに**検査します（Issue #3074・RECOVER-13 ポインタ）。まず engine の読み取り専用 open（`ReadOnlyStorage`。redb の `ReadOnlyDatabase`）で元ファイルを**書き込み権限なしで**開いて共有ロックを取り、全表を単一スナップショットで直接検査します。コピーも一時ファイルも作らず、**空き容量は要りません**。ヘッダ・アロケータ状態・世代・移行は書かないため、検査の前後でファイルのバイト列は同一です（`Storage::open` は閉じるときにも書くので、保管中のバックアップのチェックサムを保てます）。旧形式の `id` の表は、移行せずそのまま検査します（検査結果は移行の有無で変わりません）
- 読み取り専用では開けない理由が**書き込みを要する状態**（異常終了後の修復が要る・redb のファイル形式の更新が要る）のときだけ、従来のコピー方式へ切り替えます。元ファイルを読み取りで開いて排他のアドバイザリロック（redb が使うロックと同じ仕組み）を取り、保持したまま、同じディレクトリの 0700 の作業ディレクトリ内の 0600 の一時ファイルへコピーし（親が共有なら終了コード 2 で拒否）、コピーを開いて検査して、一時ファイルを消します（修復はコピーにだけ入ります）。この経路だけ**DB と同程度の空き容量**と、DB と同じディレクトリへの書き込み権限が要ります。強制終了や電源断で `.fandhe-verify-*.d` が残りうるので手動で削除してください
- 稼働中のサーバーが開いている DB（排他ロック保持）はどちらの経路でもロックが取れず「in use」で終了コード 1 になります（`backup` と同じ。フォールバックしません。稼働中のプロセスとデータには影響しません）。読み取り専用の経路は共有ロックのため、`verify` 同士は並行できます。実行中に別のサーバーを起動すると、そのサーバーの起動が拒否されます
- どちらの経路で検査したかは、標準出力の最後の行 `verify_mode=read_only|copy` で分かります。終了コードの意味は変わりません
- `--db` は既存の**空でない**通常ファイルに限ります（存在しないパスや長さ 0 のファイルを空の DB として初期化しません）。
- `--memory-budget-bytes` は重複検査の集合に使うメモリの目安の上限（既定 64 MiB）。大きくすると検査中のメモリ使用量がその分増えます。小さくすると走査を分割し、分割の上限を超えると検査できなかった項目として報告します
- 標準出力に `key=value` 形式の行を出します。先頭が `status=consistent|inconsistent|incomplete`、続いて `storage_tables_scanned`・`catalog_tables_checked`・`rows_scanned`・`error_total`・`warning_total`・`incomplete_total`・`findings_truncated`、(種類, 表) ごとに `finding code=<安定した識別子> severity=<error|warning|incomplete> table=<表の識別または -> count=<件数>` の行です。行の値・キー・テナント名・パスは出しません。`findings_truncated=true` のとき一覧は上限で打ち切られていますが、重大度別の総件数は打ち切られません。機械可読の別形式（JSON 等）は設けず、この行形式を安定した契約とします

**restore**

- `--from` のバックアップ（`backup` の出力。変更しません）を、`--db` と同じディレクトリの 0600 の一時名へコピーして fsync し、そのコピーを開いて整合検査を実行します。**Error も検査できなかった項目も無い**ときだけ、`hard_link` で `--db` へ公開し、公開先が検査したファイルそのものであることを確かめてから、一時名を消して親ディレクトリを fsync します。パスの同一性は fsync の後、`hard_link` の直前にも確認します。公開直後に別のファイルだと分かった場合は、公開先を削除して取り消し、終了コード 1 で終了します（削除にも失敗したら、検査していない内容が公開先にあるので手動で削除するよう、パスを標準エラーに出します。終了コードは 3 にしません）。検査に通らなければ何も公開せず一時ファイルを消します
- `--db` は**まだ存在しない**パスに限ります（既存のファイル／ディレクトリ／シンボリックリンクは書かずに拒否。公開は `hard_link` なので確認後の競合でも上書きしません）。**既存 DB を上書きするフラグは設けません**。置き換えるときは運用者が旧ファイルを明示的に退避してから実行してください。hard link 非対応のファイルシステムでは使えません
- `--from` は既存の空でない通常ファイルに限り、他のプロセスが開いている（共有ロックが取れない）ファイルは拒否します（稼働中の DB を誤って復元元にしない）。`backup` の出力は完成後に公開されるため、取得中のファイルを指すことはありません
- 出力先のディレクトリは運用者専用にしてください。一時ファイル・復元後の DB は全テナントのデータを含みます（0600 ですが、ディレクトリの権限も絞ること）
- `restore` が公開しない経路で一時コピーを消せなかったときは、終了コードは失敗の種別のまま、残ったパスを標準エラーへ通知します。一時コピーは 0700 の作業ディレクトリ `.fandhe-restore-*.d` の中に置き、保持した fd 経由で開いて公開の直前に inode を照合します（差し替えは公開しません。#3102）。復元先（`verify` のコピー経路では DB）の親ディレクトリがグループ・その他から書き込める、または他ユーザー所有なら、何も作らず終了コード 2 で拒否します。強制終了や電源断で作業ディレクトリ（全テナントのデータのコピー。0700）が残りうるので、次の `restore` の実行が自動で掃除します（親ディレクトリが他者に書き込める場合は見送るので、見つけたら手動で削除してください。`verify` の一時名は従来どおり手動です。`backup`・`replica-resync` も同じ方式で、出力先の親が共有・他人所有なら終了コード 2 で拒否し、次の実行が残った作業ディレクトリ `.fandhe-snapshot-*.d`・`.fandhe-replica-resync-*.d` を自動で掃除します。#3135）（最終名には不完全なファイルは現れません）
- `restore` の失敗時の報告（標準エラー）には表の識別（DDL 上のテーブル名。テナント名ではない）が出うるため、ログの送り先を運用者に限ってください
- 成功時は標準出力に `restore written: rows_scanned=<N> warnings=<M>` を出します。検査に通らなかったときの報告（`verify` と同じ行形式）は標準エラーに出します
- 復元の世代番号は、物理の復元（増分・PITR を含む）の完了時に進みます（RECOVER-17・Issue #2448。`SHOW restore_generation` で参照）。同じ復元元から繰り返し復元しても単調に増やすには、`--generation-state <path>` に高水位を持つ状態ファイルを指定し、**同じ DB 系列の復元では毎回同じファイルを指定**します（Issue #3105。自分所有の 0600 の通常ファイルで、親ディレクトリはグループ・その他が書き込めないこと。無ければ作成します。別の復元が握っている間・壊れている・保持できないときは何も公開せず終了コード 1。復元元には書き込みません）。指定しなければ従来どおり時計の下限だけで進めます。状態ファイルを消す・古い内容に戻すと保証は失われます。形式と判断は [restore-generation.md](docs/design/restore-generation.md)
- チェックサム・取得時点の commit 番号・増分の連鎖の検査は、現在のバックアップ形式がそれらを記録していないため対象外です（redb 内部のページチェックサムは全行の読み取りでは検証されません）。後続課題として追跡します

| 終了コード | 意味 |
| ---------- | ---- |
| 0 | 成功。`verify` では整合（Warning だけを含む場合も 0。Warning は正しさに影響しない衛生指標・遅延再構築待ちで、非 0 にすると定期検査が常時失敗するため。件数は報告に出ます） |
| 1 | 実行時の失敗（DB を開けない・稼働中のサーバーが使用中・コピー中の失敗・復元元が DB として開けない） |
| 2 | 引数またはパスの拒否（復元先が既存を含む。DB は開いていない） |
| 3 | 後始末を確かめられなかった。`backup`／`restore`: 最終名へ公開済みで中身は完全だが一時名の削除等を確かめられなかった（`backup` の節と同じ意味）。`verify`: 検査は完了したが、検査用の一時コピー（全テナントのデータを含む）を消せなかった。検査が完了したときだけ検査結果より優先し（結果の行は標準出力に出る）、検査自体が失敗したときは本来の終了コード（1・2）と文言のまま残置も併せて通知する。残ったパスが標準エラーに出るので手動で削除してください |
| 4 | 矛盾あり（Error が 1 件以上。検査できなかった項目が同時にあっても 4）。`restore` では公開していません |
| 5 | 検査できなかった項目（未対応の表・読み取り失敗・予算超過）だけがある。整合とは報告しません。`restore` では公開していません |

0〜3 の意味は `backup` と共通で、検査結果にだけ 4・5 を割り当て、`backup` の 3 と重ならないようにしています。
取得・検査・復元の運用手順（順序・一時名の掃除・未対応の範囲）は [`docs/design/backup-restore-operations.md`](docs/design/backup-restore-operations.md) を参照してください（Issue #2158）。

## 既存データディレクトリの `id` 移行とバックアップ

新しいバイナリで既存のデータディレクトリを最初に開いた時点で、従来方式の表（予約の疑似列 `id` を持つ表）が
`id` を通常の PRIMARY KEY 列として扱う形へ**一方向に移行**されます（Issue #2200。設計記録は
[`docs/design/rowid-primary-key-separation.md`](docs/design/rowid-primary-key-separation.md) の §12）。
移行はカタログの書き換えだけで、行・索引・台帳は変更しません。既存のクエリ（`WHERE id = n`・`ON CONFLICT (id)` など）の結果は変わりません。

- **バックアップ（移行前に必須）**: アップグレード前にサーバーを停止し、redb の単一ファイル（データディレクトリ内の DB ファイル）をコピーして保管してください
- **戻せません**: 移行済みのファイルは旧バイナリでは開けません（fail-closed）。戻す場合はバックアップから復元してください
- **中断しても安全**: 移行は表ごとに原子的で、途中で停止しても次回の起動で残りが移行されます。移行済みの表だけのファイルを開く場合は何も書き込みません

## 旧名からの移行

本プロジェクトは 2026-10-08 に vector-db から fandhe-db へ改名しました（経緯と新旧対応は [`docs/design/rename-to-fandhe-db.md`](docs/design/rename-to-fandhe-db.md)）。

- **crate 名**: 旧 `fandhe-vector-db-engine` / `fandhe-vector-db-wire-server` は新名 `fandhe-db-engine` / `fandhe-db-wire-server` に変わりました。旧名の 0.1.0 は crates.io に残りますが更新しません（yank もしません）。0.2.0 以降は新名で公開します
- **GitHub リポジトリ**: `Fandhe-AI/vector-db` は `Fandhe-AI/fandhe-db` へ改名しました。旧 URL はリダイレクトされますが、既存の clone は `git remote set-url origin git@github.com:Fandhe-AI/fandhe-db.git` で更新してください

## ライセンス

MIT OR Apache-2.0 のデュアルライセンスです（[LICENSE-MIT](./LICENSE-MIT) / [LICENSE-APACHE](./LICENSE-APACHE)）。
