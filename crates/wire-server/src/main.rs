//! wire-server: PostgreSQL wire プロトコル v3 互換の自作実装を持つバイナリ層。クライアント接続の受け付け・
//! wire プロトコルのパース/応答整形を担い、クエリの実処理は `engine` クレート（コアロジック層）へ委譲する。
//! 仕様のポインタは `docs/spec/05-tasks.md`。
//!
//! CLI: `wire-server --users <path> --db <path> [--bind <addr:port>]
//! [--surface sql|nosql]
//! [--planner-endpoint <host:port> --planner-model <name>]
//! [--embedder-hashing-dim <N>]
//! [--search-engine default|hnsw|hnsw_f16|hnsw_i8]
//! [--batch-max-files <N>]
//! [--hnsw-full-scan-ratio <num>/<den>]
//! [--hnsw-acorn-max-visible-ratio <num>/<den>]
//! [--hnsw-sparse-visited-max <N>]
//! [--auth-method cleartext|scram-sha-256] [--scram-mock-key-file <path>]
//! [--stopwords-file <path>] [--synonyms-file <path>]
//! [--reranker off|lexical|mmr|cross_encoder] [--rerank-window <N>] [--rerank-mmr-lambda <0..1>]
//! [--rerank-model <path> --rerank-tokenizer <path> [--rerank-timeout-ms <N>]]
//! [--ddl-allowed-users <user1>[,<user2>...]]
//! [--tls-cert <pem> --tls-key <pem> [--tls-mode require|allow]
//!  [--tls-scram-channel-binding enable|disable]]
//! [--fault-inject post-commit-panic]`
//! （既定 bind: `127.0.0.1:5432`）。`--db` は必須（省略時は fail-closed で非 0 終了。匿名・揮発 DB の
//! 暗黙生成はしない）。
//!
//! 共通契約: 値を取るフラグは原則として、不正な値・値欠落・2 回目以降の重複指定・前提フラグの欠落をすべて
//! fail-closed で起動エラーにし、既定へ黙って読み替えない。値の解決は各 `wire_server::*_opt` モジュールに
//! 一本化し、`EngineCore::with_*` へ起動時に 1 回だけ注入する（セッション・SQL・HTTP からは変更できない）。
//! 下記の `--max-*` 系は、特記が無ければプロセス全体の上限を起動時に**下げる方向だけ**設定できる opt-in
//! で、未指定はハード上限と同値（挙動不変）。各フラグの詳細は `docs/design/` の対応する設計文書にある。
//!
//! `--surface`（HTTP-1・HTTP-9）: クエリインターフェースを SQL 表層（PostgreSQL wire）／NoSQL 表層
//! （HTTP/1.1 最小サブセット）から排他選択する。未指定は `sql`。解決は `surface::parse`。両表層とも
//! `GuardedBindAddrs::resolve`／`bind()` を共有した**後**に accept ループだけを分岐する（nosql でも WIRE-7 の
//! bind ガードを通る）。`sql` は `server::accept_loop_with_engine`、`nosql` は
//! `http::listener::accept_loop_with_router`（読み取り 30 秒タイムアウト・同時接続数 64 の共有リミッターを
//! SQL wire と同一契約で適用し、`http::conn::handle_connection_with` を呼ぶ）。どちらも `match surface` の前に
//! 1 回だけ構築した同一の `limits::ConnectionLimiter` を受け取り、選ばれていない側のリスナーは bind されない。
//!
//! `--fault-inject post-commit-panic`（feature `fault-injection` 有効ビルド限定・**テスト専用**）:
//! `INSERT` の commit 成功直後に自プロセスを 1 回だけ panic させ、緊急応答（`C`=`XX000`・
//! `D`=`state=may_be_committed`。ERR-5）と後続の abort を外部クライアントから観測できるようにする。
//! 既定ビルドではフラグ自体が存在せず `unknown argument: --fault-inject` で非 0 終了する（fail-closed）。
//! `wire_server::fault_injection`・`docs/design/three-client-e2e-harness.md` 参照。
//!
//! `--search-engine`: 未指定または `default` は `EngineCore::open`（既定＝ブルートフォース）、
//! `hnsw`／`hnsw_f16`／`hnsw_i8` は `EngineCore::open_with_engine`（索引ノード常駐精度は f32／f16／I8）へ分岐する。
//! 解決は `search_engine_opt::parse`／`to_engine_kind_with`（untrusted な CLI 文字列から
//! `engine::search_engine::SearchEngineKind` へ至る唯一の入口）。選択結果は `EXPLAIN` の
//! `engine:`／`hnsw_params:` 行で確認できる。
//!
//! `--hnsw-full-scan-ratio`／`--hnsw-acorn-max-visible-ratio`／`--hnsw-sparse-visited-max`: `--search-engine` が
//! `hnsw*` のときのみ指定できる（`default`／未指定との同時指定、形状不正〔`<num>/<den>` 以外・非負整数以外〕、
//! 意味不正〔分母 0・`num > den`・`acorn_max_visible_ratio < full_scan_ratio`〕は起動エラー）。パースは
//! `search_engine_opt::parse_ratio`／`parse_sparse_visited_max`、意味検証は
//! `ValidatedHnswParams::with_full_scan_ratio`／`with_acorn_max_visible_ratio`。既定値（`full_scan_ratio`=1/10・
//! `acorn_max_visible_ratio`=none・`sparse_visited_max`=0）は未指定時のまま不変。`m`／`ef_*` の CLI 露出は対象外。
//! `full_scan_ratio`／`acorn_max_visible_ratio` はテナント存在情報に繋がるため `EXPLAIN` の `hnsw_params:` 行へ出さない。
//!
//! `--durability`: `immediate`／`none` の閉じた語彙のみ。未指定は `immediate`（既定）。`none` は commit 成功応答が
//! 永続を保証しなくなる（損失ウィンドウは `docs/design/ingest-write-path.md`）ため、選択時のみ起動ログへ英語の警告を
//! 1 行出す（`durability_opt::token_for`）。解決は `durability_opt::parse`。`--search-engine` との組合せは
//! `open_engine_core` の 4 分岐（既定 durability × エンジン有無・非既定 durability × エンジン有無）で処理する
//! （`EngineCore::from_storage` は `search_engine_kind()` が `None` になり `EXPLAIN` の `engine:` 行が
//! divergent するため使わない）。`EXPLAIN` への durability 設定の露出は対象外。
//!
//! `--ddl-allowed-users`（SQL-23。`engine::sql::ddl::require_ddl_permission` へ至る唯一の入口）: カンマ区切りの
//! username 列挙を `--users` のユーザーストアへ照合し、認証成功後の handshake がそれらの username に限り
//! `SessionState::allow_ddl` を呼ぶ。空要素・重複要素・未知 username も起動エラー。未指定は DDL 実行権限を持つ
//! ユーザーが 0 人のまま（全 DDL 文が `42501` で拒否される）。解決は `ddl_permission_opt::parse`・
//! `UserStore::with_ddl_allowed_users`。
//!
//! `--users` ファイルは**初期ブートストラップ専用**（SQL-39 (3)(5)）: 起動時に、ロールが無いテナントでだけ
//! ファイルの行から初期ロール（`LOGIN`・`CREATEROLE`・テナントのオブジェクトへの全権限）を作る。以後の認証・
//! 権限はカタログが正で、ファイルの書き換え・`--ddl-allowed-users` の後からの追加では権限が広がらない
//! （`--ddl-allowed-users` は初回の写像と、以後は永続の DDL 権限との積）。食い違いは起動ログの警告に出す。
//! ユーザーの追加・パスワードの変更は `CREATE ROLE`／`ALTER ROLE` で行う。
//!
//! スキーマ・走査・集計・JOIN 等の上限フラグ（範囲外・非数値・値欠落・重複指定は起動エラー。超過時の SQLSTATE は
//! 下記。`wire_server::<名>_opt::resolve` で解決し、`EngineCore::with_<名>` へ注入する）:
//!
//! - `--max-table-columns`（`1`〜`256`）・`--max-array-elements`（`1`〜`1024`）・`--max-enum-labels`（`1`〜`256`）:
//!   列数・配列列 1 個の要素数・ENUM 型 1 個のラベル数。定義が増える DDL（`CREATE TABLE`・`ADD COLUMN`・
//!   `CREATE TYPE`）にだけ効き、永続化済みスキーマの読み出しには効かない（`schema_limits_opt`。
//!   `docs/design/schema-limits-cli.md`）
//! - `--max-catalog-objects-per-tenant`・`--max-public-catalog-objects`（`1`〜`10000`）: テナントの全 SCHEMA の合計・
//!   共有の `public` が持てる ENUM 型・ビュー・索引・SEQUENCE・matview の数（種別ごと）。作成だけに効き、超過は
//!   `54000`（`schema_limits_opt`。`docs/design/schema-limits-cli.md`）
//! - `--max-scanned-rows`（`1`〜`1,000,000`）: 1 文あたりの総走査行数。原子経路の述語形 `UPDATE`／`DELETE`・
//!   辞書スナップショット・ファイル形 `INSERT` の置換走査に効き、`--partitioned-dml-scan-budget` とは連動しない
//!   （`scan_limits_opt`。`docs/design/scan-limits-cli.md`）
//! - `--max-group-by-columns`（`1`〜`8`）・`--max-groups`（`1`〜`10000`）: `GROUP BY` のキー列数・1 クエリの
//!   グループ数。集計の実行段（単一表・`SELECT DISTINCT`・集合演算の集計枝・ビュー・JOIN）にだけ効き、超過は
//!   `54000`（`group_by_limits_opt`。`docs/design/group-by-limits-cli.md`）
//! - `--max-temp-tables`（`1`〜`64`）・`--max-temp-bytes`（`1`〜`67108864`。確保済みページ総量）: 一時表
//!   （`CREATE TEMP TABLE`）のセッションあたりの件数・総バイト数。超過は `54000`。メモリの最悪値は
//!   「最大接続数 × バイト上限」（`temp_table_limits_opt`）
//! - `--max-functions`（`1`〜`64`）: UDF（`CREATE FUNCTION`）の件数。DDL 権限ありのカタログ（テナントごと。型付き
//!   引数・RETURNS 付きを含む）の件数に効き、超過は `54000`（権限なしの `CREATE`／`DROP FUNCTION` は `42501`）。
//!   起動時のロードには適用しない（下げても既存の関数は呼べる。`function_limits_opt`）
//! - `--max-jsonpath-steps`（`1`〜`4000000`）・`--max-jsonpath-depth`（`1`〜`1024`）: jsonpath 評価器の
//!   ステップ数・再帰深さ。超過は `54000`（`silent` でも抑止されない。`jsonpath_limits_opt`。
//!   `docs/design/jsonpath-limits-cli.md`）
//! - `--max-regex-pattern-len`（`1`〜`4096` バイト）・`--max-regex-input-len`（`1`〜`4194304` バイト）・
//!   `--max-regex-compiled-size`（`1`〜`10485760` バイト）: 正規表現マッチャのパターン長・入力長・
//!   コンパイル後サイズ。超過は `54000`（`silent` でも抑止されない。`regex_limits_opt`。
//!   `docs/design/regex-limits-cli.md`）
//! - `--max-text-query-terms`・`--max-text-query-prefix-expansions`（いずれも `1`〜`1024`）: 全文検索クエリの
//!   項数（グループごとの一意な語の総和）・前方一致の展開語数（可視集合で df > 0 の語）。超過は `54000`
//!   （`text_query_limits_opt`。`docs/design/text-query-limits-cli.md`）
//! - `--max-sparsevec-nnz`（`1`〜`16000`）: `SPARSEVEC(N)` 列へ書き込む値の非ゼロ要素数。超過は `54000`
//!   （`sparsevec_limits_opt`。`docs/design/sparsevec-limits-cli.md`）
//! - `--max-ts-headline-bytes`（`1`〜`4194304`）・`--max-ts-headline-fragments`（`1`〜`1024`）: `ts_headline` の
//!   出力バイト長・`MaxFragments` オプション。超過は切り詰めずに `54000`（`headline_limits_opt`。
//!   `docs/design/ts-headline-limits-cli.md`）
//! - `--max-subquery-depth`（`1`〜`4`）・`--max-subquery-executions`（`1`〜`16`）・`--max-cte-definitions`
//!   （`1`〜`16`）・`--max-cte-nesting-depth`（`1`〜`4`）: サブクエリの入れ子深さ・1 文あたりの内側サブクエリ
//!   実行回数・CTE 定義数・CTE 連鎖深さ。構文解析段とサブクエリ解決段に効き、超過は `54000`（格納済みビュー本文の
//!   再パースはハード上限のまま。`nesting_limits_opt`。`docs/design/nesting-limits-cli.md`）
//! - `--max-window-keys`（`1`〜`8`）: 窓の `PARTITION BY`／`ORDER BY` のキー数。構文解析段に効き、超過は `54000`
//!   （格納済みビュー本文の再パースはハード上限のまま。`window_limits_opt`。`docs/design/window-limits-cli.md`）
//! - `--max-trigger-depth`（`1`〜`16`）: トリガ呼び出しの入れ子（再帰）深さ。超過は `54001` で文全体を拒否する
//!   （`trigger_limits_opt`。`docs/design/trigger-depth-limit-cli.md`）
//! - `--max-join-relations`（`2`〜`8`）・`--max-join-input-rows`・`--max-join-output-rows`（いずれも `1`〜`100000`）:
//!   JOIN のリレーション数・1 辺の可視入力行数・結合の出力行数。JOIN の実行段にだけ効き、超過は `54000`
//!   （`join_limits_opt`。`docs/design/join-limits-cli.md`）
//! - `--max-correlated-reevaluations`（`1`〜`100000`）: 相関サブクエリの再評価回数（残余述語を評価する外側の行
//!   1 行ぶん。非集計形の相関スカラーの行ごとの引き当てを含む）の 1 文あたりの上限。超過は `54000`
//!   （`correlated_limits_opt`。`docs/design/sql-subquery.md`）
//! - `--max-recursive-cte-iterations`（`1`〜`1000`）・`--max-recursive-cte-rows`（`1`〜`100000`）: 再帰 CTE の
//!   反復回数（再帰項の実行回数）・累積行数（アンカー行を含む）。超過は `54000`（`recursive_cte_limits_opt`。
//!   `docs/design/recursive-cte.md`）
//! - `--max-plpgsql-statements`（`1`〜`100000`）・`--max-plpgsql-loop-iterations`（`1`〜`1000000`）・
//!   `--max-plpgsql-nesting-depth`（`1`〜`32`）・`--max-plpgsql-body-bytes`（`1`〜`65536`）・
//!   `--max-function-call-depth`（`1`〜`32`）: PL/pgSQL の文数・ループ反復数・入れ子深さ・本体バイト数と関数呼び出し
//!   深さ。文数・反復の超過は `54000`、入れ子・呼び出し深さの超過は `54001`。文数と呼び出し深さの上限は
//!   `LANGUAGE sql` 関数の本体にも同じ値が効き、入れ子の呼び出しを跨いで合算する（`plpgsql_limits_opt`。
//!   `docs/design/plpgsql-subset.md`）
//! - `--wasm-max-memory-bytes`（`65536`〜`8388608`）・`--wasm-max-call-duration-ms`（`100`〜`5000`。100 ms 刻みへ
//!   切り捨て）・`--wasm-max-fuel`（`1`〜`100000000`。命令数予算）: WASM UDF サンドボックスの線形メモリ・呼び出し
//!   1 回の実行時間・燃料。超過は `54000`。実際に効くのは engine の `wasm-udf` feature を有効にしたビルドだけ
//!   （`wasm_limits_opt`。`docs/design/wasmtime-adoption.md`）
//!
//! 次のフラグは上記と違い、既定の上下どちらへも設定できる（未指定は現行の既定と同値＝挙動不変）。
//!
//! - `--max-result-rows`（`1`〜`100000`・既定 10000。SQL-34）: 明示 `LIMIT` の範囲上限と `LIMIT` 省略時の結果行数
//!   上限。走査・kNN の `LIMIT k`・`FETCH n`・集合演算全体／JOIN 文の `LIMIT`・NoSQL の `limit` の範囲判定にだけ効き、
//!   超過は `22000`。`OFFSET` や他の内部上限とは連動しない（`result_limits_opt`。`docs/design/result-limits-cli.md`）
//! - `--read-timeout-secs`（`1`〜`600`・既定 30）・`--max-connections`（`1`〜`256`・既定 64）・
//!   `--max-prepared-statements`（`1`〜`1024`・既定 64。接続あたりの名前付き prepared statement 件数）: 読み取り
//!   タイムアウト・同時接続数上限・prepared statement 件数上限。SQL 表層・NoSQL（HTTP）表層で同じ値を共有し、
//!   書き込みロック待機とは連動しない（`connection_limits_opt`）
//! - `--write-lock-wait-ms`（`100`〜`60000`・既定 `30000`）: 書き込みロック（単一ライタ）の待機上限。超過は `55P03`。
//!   autocommit 書き込み・明示トランザクションの最初の書き込み文（`BEGIN` では待たない）・分割実行 DML のチャンクに
//!   効く（`write_lock_wait_opt`。`docs/design/write-lock-wait-cli.md`）
//! - `--statement-timeout-ms`（`0`〜`2147483647`・既定 `0`＝無効。SQL-71）: 全セッションの `statement_timeout` の
//!   既定値。セッションは `SET statement_timeout` で上書きでき、`RESET` は本値へ戻る。超過した文は `57014`
//!   （`statement_timeout_opt`。`EngineCore::with_default_statement_timeout`）
//! - `--max-transaction-duration-ms`（`100`〜`60000`・既定 20000）・`--max-transaction-statements`（`1`〜`10000`・
//!   既定 1000）: 明示トランザクション（暗黙トランザクションにも同じ値が効く）の最大持続時間・最大文数。超過は
//!   `54000`。明示指定した持続時間が書き込みロック待ち上限（30 秒）を超える場合は起動ログに `WARNING` 行を出す
//!   （`transaction_limits_opt`。`docs/design/transaction-limits-cli.md`）
//!
//! `--max-dml-affected-rows`／`--max-insert-rows`: 述語形 `UPDATE`／`DELETE` の 1 文あたり影響行数上限・複数行
//! `VALUES` の 1 文あたり行数上限（`1`〜`1,000,000`＝`MAX_DML_ROW_LIMIT`）。**汎用 RDB の挙動に合わせ、未指定時は
//! 上限なし**（`engine::sql::parser::DmlLimits::default`＝両フィールドとも `None`）。未指定でも SQL 文長上限・
//! 総走査行数上限（`MAX_SCANNED_ROWS`。`--max-scanned-rows` で下げられる）は機能する。行の形の一括投入
//! （複数行 `VALUES`・UPSERT・NoSQL `rows[]`・COPY FROM）は別上限 `batch_limits.max_batch_chunks`（④。既定 4096・
//! 環境変数 `FANDHE_DB_BATCH_MAX_CHUNKS`）も通り、実効上限は本フラグ（指定時）と ④ の小さい方。SQL テキストでは
//! 1 メッセージ 1 MiB・トークン数・文長の上限が先に効きうる。`--max-insert-rows` を明示して ④ を超える場合のみ
//! 起動ログへ `WARNING` 行を出す（`dml_limits_opt::insert_rows_cap_warning`）。解決は
//! `dml_limits_opt::resolve`、注入は `EngineCore::with_dml_limits`（`docs/design/predicate-dml-exec.md` §6）。
//!
//! `--batch-max-files <N>`: `batch_limits.max_files_per_batch`（ファイル形の一括投入にだけ効く 1 バッチ件数上限。
//! 複数行 `VALUES`・UPSERT・NoSQL `rows[]`・COPY FROM には効かない）。優先順位は **CLI 明示 > 環境変数
//! `FANDHE_DB_BATCH_MAX_FILES` > 既定 64**。範囲は `1`〜`1,000,000`（`engine::batch_limits::MAX_BATCH_MAX_FILES`）。
//! 解決は `dml_limits_opt::resolve_batch_limits` に一本化し、同じ値を `EngineCore::with_batch_limits` と
//! `insert_rows_cap_warning` の両方へ渡す（警告は ④ だけを見る）。
//!
//! `--partitioned-dml-chunk-rows`・`--partitioned-dml-scan-budget`・`--partitioned-dml-max-hold-ms`・
//! `--partitioned-dml-max-jobs-per-tenant`・`--partitioned-dml-max-jobs`・`--partitioned-dml-max-interrupted-records`・
//! `--partitioned-dml-chunk-interval-ms`・`--partitioned-dml-max-run-ms`（`docs/design/partitioned-dml.md` §15.2）:
//! 述語形 `UPDATE`／`DELETE ... PARTITIONED` の分割実行の設定。1 チャンクの適用行数（既定 1,000・`1..=1,000,000`）・
//! 走査予算（既定 100,000・`1..=1,000,000`）・writer 保持時間の上限（既定 1,000 ms・`100..=5,000`）・テナント単位の
//! 同時実行数（既定 1・`1..=64`・全体の上限以下）・プロセス全体の同時実行数（既定 4・`1..=64`）・`(tenant, table)`
//! 単位の中断記録数の上限（既定 1,000・`1..=1,000,000`）・チャンク commit 後の待機（既定 0＝待たない・
//! `0..=60,000` ms）・1 回の実行の時間上限（既定 0＝無効・`0..=86,400,000` ms。ジョブ全体ではなく 1 回の実行にかかる）。
//! 環境変数は設けない。組合せ違反（テナント単位 > 全体）も起動エラー。解決は
//! `dml_limits_opt::resolve_partitioned_dml_limits`、注入は `EngineCore::with_partitioned_dml_limits`。
//!
//! `--hnsw-scope`: HNSW opt-in（`--search-engine hnsw*`）時に HNSW 経路を使うテーブルの範囲を選ぶ（`all`＝全テーブル
//! 〔既定〕／`declared`＝`CREATE INDEX ... USING hnsw` を宣言したテーブルのみ、未宣言テーブルは厳密）。閉じた語彙のみ
//! 受理し、HNSW opt-in が無効な構成では値は参照されない（組合せエラーにもしない）。解決は `hnsw_scope_opt::parse`、
//! 注入は `EngineCore::with_hnsw_scope`（`docs/design/index-declaration-effects.md`）。
//!
//! `--require-operation-id`（RECOVER-1）: 値を取らないスイッチ。指定すると書き込み文の `USING OPERATION_ID` 省略を
//! `23502` で拒否する必須契約で起動する。重複指定・`=` 連結形・後続の値（未知引数として扱われる）は起動エラー。
//! 解決は `require_operation_id_opt::resolve`、注入は `EngineCore::with_ledger_mode`。未指定時は operation_id 任意
//! （省略した書き込みは台帳に記録しない通常の書き込み。分割実行 DML のみ常に必須。
//! `docs/design/operation-id-optional.md`）。
//!
//! `--stopwords-file <path>`／`--synonyms-file <path>`（SEARCH-16）: 疎検索（BM25）のストップワード一覧・同義語辞書。
//! 読めない／上限超過／不正な内容は起動エラー（エラー文にファイルの中身を出さない）。解決は
//! `text_analysis_opt::resolve`、注入は `EngineCore::with_text_analysis`。未指定時は辞書なし
//! （`docs/design/stopword-synonym-files.md`）。
//!
//! `--reranker <off|lexical|mmr|cross_encoder>`／`--rerank-window <N>`（SEARCH-15）: ハイブリッド検索の後段の
//! リランカーと、リランク対象の窓幅 `W`（`1..=10000`・既定 200）。既定は `off`（従来経路。結果もレイテンシも
//! 変わらない）。`mmr` は多様性を考慮し、`--rerank-mmr-lambda <0..1>`（既定 0.5。`mmr` 以外での指定は拒否）で
//! 関連度と多様性を釣り合わせる。`cross_encoder` は `--rerank-model`／`--rerank-tokenizer`（必須）と
//! `--rerank-timeout-ms`（`1..=60000`・既定 1000。超過時は検索を拒否せずリランキング前の順位へ縮退）を伴い、engine の
//! `cross-encoder` feature 付きビルド（`--features engine/cross-encoder`）でのみ受理する。`off` のままの
//! `--rerank-window` も起動エラー。リランカーの契約違反は検索を拒否せずリランキング前の順位で応答し、縮退は実行ログと
//! カウンタに残る。解決は `rerank_opt::resolve`、注入は `EngineCore::with_rerank`
//! （`docs/design/rerank-wiring-policy.md`）。
//!
//! `--english-stemmer`（SEARCH-16）: 値を取らないスイッチ。`--features engine/english-stemmer` でビルドしたときだけ
//! 受理し（索引・クエリの英語語形をそろえる。起動時固定）、既定ビルドでは固定文言で起動エラーにする（fail-closed。
//! `english_stemmer_opt`。`docs/design/stemming-crate-adoption.md`）。
//!
//! `--change-log`（RECOVER-14）: 値を取らないスイッチ。永続変更ログ（増分バックアップ・PITR の土台）の opt-in。
//! engine の `Storage::enable_change_log` で有効にする。一度有効にした DB をフラグなしで起動すると、LSN の欠落を
//! 作らないよう固定文言で起動エラーにする（fail-closed。`change_log_opt`。`docs/design/change-log-pitr.md`）。
//!
//! matview の掃除ジョブ（TABLE-42・Issue #3949。フラグなし）: 常駐スレッド `matview-cleanup`（`matview_cleanup`）が、
//! 起動直後と固定の周期（60 秒）で、DROP 系が書いた掃除要求を起点に旧世代の実体・印を分割 commit で消す。
//! 読み取りレプリカでは起動しない。起動に成功しても stderr には何も出さない（`docs/design/matview-materialization-boundary.md`）。
//! 起動時の掃除（Issue #3950）: 注入（`with_materialization_contexts`）の後・実体化の再開の要求の前に
//! `request_matview_startup_sweep` を呼ぶ。認証構成から外れた文脈の実体・印と、定義・要求に属さない世代を実行器の
//! スレッドが回収する（注入なし・空の注入・読み取りレプリカでは何もしない。成功時は何も出さない）。
//!
//! `--change-log-archive-dir <dir>`・`--change-log-retain-records <n>`・`--change-log-archive-interval-secs <n>`:
//! 変更ログのアーカイブ先・保持件数・書き出し周期。`--change-log` が前提で、保持・周期はアーカイブ先が前提。保持の
//! 既定は刈り込まない。常駐スレッドが周期的に書き出し（`change_log_archive`）、`change-log-verify` サブコマンドが
//! アーカイブを検査する。`change-log-disable --db <path> [--discard-unarchived]` は停止中の DB の変更ログを
//! 無効化する（未アーカイブのレコードが在ると既定では拒否する）。
//!
//! `--change-log-max-unarchived-bytes <n>`・`--change-log-max-unarchived-records <n>`（RECOVER-14 (2)）: 未アーカイブの
//! 変更ログ量の上限（1 以上）。超過すると利用者の書き込みを `54000` で拒否し、アーカイブが進めば再開する。
//! `--change-log-archive-dir` が前提（0 も起動エラー）。アーカイブ先を指定した起動ではバイト上限に実装既定値
//! （4 GiB）を適用する。
//!
//! `--replication-bind <addr>`・`--replication-roles <file>`・`--replication-allow <ip|cidr>`・
//! `--replication-max-connections <n>`・`--replication-max-unacked-bytes <n>`・`--replication-ack-timeout-secs <n>`・
//! `--replication-max-lag-records <n>`（RECOVER-15・WIRE-9）: ストリーミングレプリケーションの送信側（プライマリ）の
//! opt-in。テナント向けとは別のリスナーを作り、専用ロールで認証した許可リスト内のレプリカへ変更ログを送る。
//! `--change-log` が前提で、bind は TLS 未構成ならループバックだけ（非ループバックは起動エラー）。不正値・前提の
//! 欠落は DB を開く前に起動エラー（`replication_opt`・`replication`。`docs/design/replication-streaming.md`）。
//!
//! `--replication-tls-cert <pem>`・`--replication-tls-key <pem>`（両方指定か両方なし）: レプリケーション専用の
//! TLS 1.3（Ed25519 の証明書・鍵。テナント向けの `--tls-*` とは独立）。構成すると全接続が TLS 必須になり、
//! 非ループバックの bind が使える（平文の接続は何も返さず閉じる）。受信側は `--primary-tls-cert <pem>`（`replica`・
//! `replica-resync`）／`--replica-primary-tls-cert <pem>`（読み取りレプリカモード）で同じ証明書をピン留めし、一致を
//! 確かめてから資格情報を送る。ピンなしの非ループバックは起動拒否。
//!
//! `--replication-sync-standby <role>`（繰り返し可）・`--replication-sync-commit <remote_write|on|remote_apply>`・
//! `--replication-sync-timeout-secs <n>`・`--replication-sync-on-timeout <degrade|reject>`: 同期レプリケーション
//! （オプション。既定は非同期）。指定したロールのレプリカの確認を待ってから commit の成功応答を返す。
//! `--replication-bind` が前提で、ロールは `--replication-roles` に存在すること。上限を指定したときは超過時の扱い
//! （`degrade`／`reject`）が必須。調停役を `EngineCore::with_sync_commit` へ 1 回だけ注入する
//! （`sync_commit_wait`。`docs/design/replication-streaming.md`）。
//!
//! `replica --db <path> --primary <ip:port> --credentials <file>`: ストリーミングレプリケーションの受信側サブコマンド。
//! ベースのコピーをプライマリの `--replication-bind` に追従させ、変更を commit 番号順に原子的に適用する
//! （`replica_opt`・`replica`）。接続先は `--primary-tls-cert` なしではループバックのみ。終了コード 10＝適用停止、
//! 11＝プライマリの拒否（TLS 証明書のピン不一致を含む）、2＝引数の不備。
//!
//! `replica-resync --socket <path> --out <path> --primary <ip:port> --credentials <file>`: レプリカの再同期。プライマリの
//! バックアップソケットからフルバックアップを取り、整合・変更ログの連続性・プライマリへの確認を通ったものだけを
//! 新しいレプリカ DB として公開する（`replica_resync_opt`・`replica_resync`）。
//!
//! `replica-promote --db <path>`（RECOVER-15 (4)(5)）: 停止中のレプリカ DB を運用者の明示操作で昇格する（自動
//! フェイルオーバーではない）。整合検査の後に timeline を分岐させ、確定した適用済みの commit 番号と失われる範囲を
//! 標準出力へ出す。昇格した DB は `--change-log` 付きの通常起動でプライマリになる（`replica_promote_opt`。
//! 終了コードは `replica-resync` と揃える）。
//!
//! `oid-floor --db <path> (--show | --floor <N>)`（Issue #4382）: 復元・昇格の後に止めた OID の払い出しを、
//! 復元元の最終の上限以上の下限を与えて再開する（停止中の DB が対象。`oid_floor_opt`）。停止中の DB で
//! サーバー・`replica` を起動すると、標準エラーへ固定文言の警告を 1 行出す（Issue #4459）。
//!
//! `--replica-primary <ip:port>`・`--replica-credentials <file>`（任意で `--replica-max-backoff-secs`・
//! `--replica-batch-records`・`--replica-batch-bytes`）: 読み取りレプリカモード。通常のテナント向けリスナーと
//! `replica` サブコマンドの適用ループを同じプロセスで動かし、書き込み・DDL・`COPY FROM` は `25006` で拒否する。
//! `--change-log`・`--replication-*`・`--backup-socket` との併用とベースでない DB は起動拒否。適用が停止したら
//! プロセスを終了する（終了コード 10・11。`docs/design/replication-streaming.md`）。
//!
//! `--require-where-for-dml`（SQL-36）: 値を取らないスイッチ。指定すると `WHERE` 省略の SQL `UPDATE`／`DELETE` を
//! 変更開始前に `42601` で拒否する（明示した述語は受理。MySQL の `sql_safe_updates` 相当）。重複指定・`=` 連結形・
//! 後続の値は起動エラー。解決は `require_where_for_dml_opt::resolve`、注入は
//! `EngineCore::with_require_where_for_dml`。NoSQL 表層は対象外。未指定時は `WHERE` 省略を受理する
//! （`docs/design/require-where-for-dml-cli.md`）。
//!
//! `--tls-cert`／`--tls-key`／`--tls-mode`（WIRE-7・WIRE-9）: TLS opt-in の唯一の入口。`--tls-cert`（証明書チェーン
//! PEM）・`--tls-key`（Ed25519 PKCS#8 秘密鍵 PEM）は両方揃って意味を持ち、片方のみは起動エラー。読み込み・検証は
//! `tls_opt::load_server_config`（`TlsServerConfig`）に一本化し、鍵・証明書の内容・長さはエラーへ出さない。
//! `--tls-mode`（`require`／`allow`。既定は安全側の `require`）は `--tls-cert`／`--tls-key` 指定時のみ意味を持ち、
//! 単独指定は組合せ不正として拒否する。`--surface nosql` でも同じ意味で受理し、HTTP リスナーも先頭バイトで
//! TLS／平文を判定して HTTPS として終端する（`wire_server::http::tls_transport`。`require` では平文 HTTP 接続へ
//! 一切応答せず切断する）。`bind_guard::TransportSecurity` は TLS 未指定で `Cleartext`、`require` で `TlsRequired`
//! （非ループバック bind を許可し WIRE-9 を満たす）、`allow` で `TlsOptional`（平文を受理する以上 WIRE-9 を満たせない
//! ため、警告だけで済ませず `Cleartext` と同じくループバック限定にして起動を拒否する）。TLS 有効時は起動ログへ
//! `TLS enabled (mode=...)` の 1 行のみを出す（鍵・証明書の内容は出さない。`docs/design/tls-wire-connection.md`）。
//!
//! `--tls-scram-channel-binding`（`enable`／`disable`。既定 `disable`。WIRE-9・WIRE-18）: SCRAM-SHA-256-PLUS
//! （`p=tls-server-end-point`）を機構リストへ提示するか（`TlsServerConfig::with_scram_channel_binding`）を選ぶ唯一の
//! 入口。`--tls-mode` と同じく `--tls-cert`／`--tls-key` 指定時のみ意味を持ち、単独指定は組合せ不正として拒否する。
//! `enable` で葉証明書の署名アルゴリズムに RFC 5929 が定義するハッシュが無い場合（Ed25519 など。libpq の
//! `channel_binding=prefer`／`require` が `could not find digest for NID UNDEF` で失敗しうる。実測は
//! `docs/design/tls-channel-binding.md`）は、`tls_opt::check_scram_channel_binding` により起動時に非 0 終了で拒否する
//! （PLUS 非提示へ黙って縮退させない）。RSA／ECDSA の CA が署名した葉証明書なら受理し、起動ログへ運用上の注意を
//! 1 行追加で出す。**この拒否判定は SQL 表層（既定）に限る**。NoSQL 表層は SASL 往復自体を持たないため、`enable` は
//! 葉証明書の署名アルゴリズムに関わらず無条件で no-op として受理する（H5）。
//!
//! `wire-server login-identifier --tenant <id> --role <name>` サブコマンドは、カタログのロール
//! （`CREATE ROLE ... LOGIN PASSWORD`）で SCRAM 接続するときの user（ログイン識別子）を表示する（WIRE-18。DB は開かない）。
//!
//! `--backup-socket <path>`（opt-in。既定は作らない。unix 限定）は、稼働中のサーバーから書き込みを止めずに書き出す
//! ための運用者専用 Unix ドメインソケットを作る（親ディレクトリが自分の所有で 0700 相当でなければ起動拒否。ソケットは
//! 0600。詳細は `backup_socket`）。`wire-server backup --socket <path> --out <path>` がそこへ依頼する（`--db` と排他）。
//! `wire-server backup --db <path> --out <path>` は、**停止中**の DB ファイルを開いて一貫スナップショットを新規
//! ファイルへ書き出す（RECOVER-13。方式は `docs/design/backup-snapshot.md`）。稼働中のサーバーが同じ `--db` を
//! 開いている間は `DatabaseAlreadyOpen` で fail-closed に非 0 終了し、稼働中のプロセスとデータには影響しない。
//! 終了コード: 0=成功、1=実行時の失敗、2=引数／出力先パスの拒否、3=出力は公開済みだが後始末を確かめられなかった
//! （バックアップは存在する。検証してから使う）。`--users` ファイルは対象外。
//!
//! `wire-server verify --db <path> [--memory-budget-bytes <n>]` は、**停止中**の DB を開いて整合検査を実行し、結果を
//! `key=value` 行で標準出力へ出す（RECOVER-13 (6)。行・索引は読み取りだけ。open 自体がヘッダを書き換えうる）。
//! 終了コード: 0=整合（Warning のみを含む）、1=実行時の失敗（稼働中のサーバーが使用中を含む）、2=引数／パスの拒否、
//! 4=矛盾あり、5=検査できなかった項目のみ（3=検査は完了したが一時コピーを消せなかった。失敗時は本来のコード）。
//! 詳細は `verify_opt`。
//!
//! `wire-server restore --from <backup> --db <new path> [--incremental <file>]...` は、バックアップを一時名へ
//! コピーして検査し、通った場合だけ新規パスへ公開する（既存の出力先は上書きしない。通らなければ何も公開せず 4 または
//! 5 で終了。詳細は `restore_opt`）。`--incremental` を指定すると、検査の前に増分バックアップ（古い順）を一時コピーへ
//! 適用する（連鎖が切れていれば何も公開せず 1 で終了）。`--change-log-archive-dir <dir>` と `--until-lsn <n>`
//! （または `--until-time <RFC 3339・ゾーン必須>`）を指定すると、アーカイブの変更ログを指定点のコミット境界まで
//! 適用する（PITR。RECOVER-14。範囲外・欠落・破損は何も公開せず 1。`--until-*` の組み合わせの不正は DB に触れる前に
//! 2 で終了）。`--generation-state <path>` を指定すると、復元をまたぐ世代の高水位を状態ファイルに持ち、繰り返し
//! 復元でも世代が単調に増える（RECOVER-17。保持できなければ何も公開せず 1、引数の不正は 2 で終了）。
//!
//! `wire-server backup-incremental --socket <path> --base <path> --out <path>` は、稼働中のサーバーの運用者専用
//! ソケットへ増分を依頼する（`--db` と排他。ベースの終点は CLI が読んで送る）。`--db <path>` 形は**停止中**の DB から、
//! 直前のベース（フルバックアップまたは前回の増分）が終わった commit の次から最新までのログ区間を増分
//! バックアップとして書き出す（RECOVER-13・RECOVER-14。`--change-log` を有効にした DB に限る）。終了コード:
//! 0=成功、1=実行時の失敗（連鎖の切断・別 DB・区間が空・稼働中を含む）、2=引数／出力先の拒否。
//! `--change-log-archive-dir <dir>` を足すと、保持設定で刈り込まれた区間をアーカイブから補う（欠落・改ざんは
//! 何も公開せず 1）。詳細は `incremental_opt`。
//!
//! `wire-server dump --db <path> --out <file> (--tenant <id> | --shared-only) [--schema-only | --data-only]
//! [--format copy|insert]` は、**停止中**の DB から論理ダンプ（SQL スクリプト形式）を新規ファイルへ書き出す
//! （RECOVER-16。方式は `docs/design/logical-dump.md` 第 12 節）。`--tenant` は共有の定義に指定テナントの固有分と行を
//! 足した範囲、`--shared-only` は共有の定義だけ（どちらかが必須。全テナントを暗黙に書き出さない）。出力は 0600 の
//! 一時名へ書き、成功したときだけ公開する。`wire-server dump-restore --from <file> --db <new path>
//! [--expect-tenant <id>]` は、ダンプを一時名の新規 DB へ流し込み、整合検査に通ったときだけ新規パスへ公開する
//! （既存の復元先は拒否＝空の DB のみ。途中の失敗は何も公開しない）。終了コード: 0=成功、1=実行時の失敗、
//! 2=引数／パスの拒否、3=公開済みだが後始末を確かめられなかった、4=ダンプファイルの拒否（`dump-restore` のみ）、
//! 5=復元結果の整合検査の失敗（`dump-restore` のみ）、6=公開済みだが中身なしで戻したマテリアライズド VIEW がある
//! （`dump-restore` のみ）。詳細は `dump_opt`・`dump_run`・`dump_restore`。
//!
//! `wire-server hash-password` は、ユーザーストア（`username:tenant_id:phc`）に登録する 1 行を生成する補助コマンド
//! （stdin からパスワードを読み、平文をログ・引数に残さない）。
//!
//! `--planner-endpoint`／`--planner-model`（PLAN-9）: 両方指定時のみ `engine::query_planner::OllamaClient` を構築して
//! `EngineCore::with_query_planner` へ注入する（未指定が既定＝`CoreError::QueryPlannerUnavailable` で `USING PLAN` を
//! fail-closed 拒否する。片方だけの指定は起動時エラー）。`--embedder-hashing-dim` は `engine::embedding::HashingEmbedder`
//! （決定的・ネットワーク不要な**検証用参照実装**であり意味的埋め込みではない）を opt-in 注入する。いずれも wire 経由の
//! `USING PLAN` 受け入れ検証のための注入点で、実運用の埋め込み/プランナー接続先は別途の構成を要する。
//!
//! `--bind` は [`wire_server::bind_guard::GuardedBindAddrs::resolve`] により、通信路の保護状態
//! （[`wire_server::bind_guard::TransportSecurity`]。TLS 未構成なら `Cleartext`、`--tls-mode require` なら
//! `TlsRequired`、`allow` なら `TlsOptional`）に応じて非ループバックアドレスを起動時に fail-closed で拒否したうえで、
//! 検証済みの数値アドレスへ直接 bind する（TLS 未構成・`allow` 選択時は平文パスワードを非ループバックへ公開しない。
//! ホスト名の再解決による TOCTOU も作らない）。同時接続数上限・認証前後の読み取りタイムアウトは
//! [`wire_server::limits`] の契約値を [`wire_server::server::accept_loop_with_limiter`]／
//! [`wire_server::server::accept_loop_with_tls_mode`] が適用する。起動時に `engine::recovery::fail_fast::install` を
//! 結線し、panic を経路・スレッド問わずプロセス終了へ統一する（RECOVER-8）。

// RECOVER-8（fail_fast）の例外は engine 側 `recovery::stderr_log::write_line`／
// `engine::log_stderr!` に一本化する（Issue #1081）。CLI 診断出力・起動ログを
// 含め、通常ビルドでは `eprintln!` の再混入を lint で防ぐ（テストコードは
// 対象外。`docs/design/stderr-log-write-failure.md` 参照）。
#![cfg_attr(not(test), deny(clippy::print_stderr))]

use std::io::Read as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use wire_server::auth::{self, UserStore};
use wire_server::bind_guard::{GuardedBindAddrs, TransportSecurity};
use wire_server::limits;
use wire_server::server;

const DEFAULT_BIND: &str = "127.0.0.1:5432";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();

    if args.get(1).map(String::as_str) == Some("hash-password") {
        return run_hash_password(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("login-identifier") {
        return run_login_identifier(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("backup") {
        return run_backup(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("backup-incremental") {
        return run_backup_incremental(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("dump") {
        return run_dump(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("dump-restore") {
        return run_dump_restore(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("change-log-verify") {
        return run_change_log_verify(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("change-log-cleanup") {
        return run_change_log_cleanup(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("change-log-disable") {
        return run_change_log_disable(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("verify") {
        return run_verify(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("restore") {
        return run_restore(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("replica") {
        return run_replica(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("replica-resync") {
        return run_replica_resync(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("replica-promote") {
        return run_replica_promote(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("oid-floor") {
        return run_oid_floor(&args[2..]);
    }

    run_server(&args)
}

/// `wire-server --users <path> --db <path> [--bind <addr:port>]`。
fn run_server(args: &[String]) -> ExitCode {
    // TASK-97（対象ビヘイビア: RECOVER-6・ERR-1）: commit 成功境界を跨いだ panic の
    // 観測可能性側（緊急応答の送出）を有効化する。プロセス全体で 1 回だけ導入し
    // （`engine::recovery::panic_hook::install_panic_hook` は `Once` で冪等）、
    // 起動処理の他のどの失敗経路よりも前に呼ぶことで、後続の初期化中に commit を
    // 伴う処理が万一走っても保護対象から漏れないようにする。engine のライブラリ
    // 初期化（`EngineCore::open` 等）からは呼ばない契約（`panic_hook` モジュール
    // ドキュメント参照。engine 単体のテスト・他バイナリの panic 挙動を変えない）。
    engine::recovery::panic_hook::install_panic_hook();
    // TASK-99（対象ビヘイビア: RECOVER-8）: 内部エラーの 2 系統統一のうち panic 側
    // ―― 経路・スレッドを問わない fail-fast ―― を有効化する。`panic_hook` の
    // **直後**に呼ぶ契約（`engine::recovery::fail_fast` モジュールドキュメント
    // 「導入順序」参照）: `std::panic::set_hook` は 1 プロセスに 1 フックしか
    // 保持できないため、`fail_fast::install` は自分がフックへ差し替わる際に
    // 捕捉した直前のフック（＝ここまでに導入済みの `panic_hook`）を必ず先に
    // 呼んでから abort する。この順序を逆にする（`fail_fast` を先に呼ぶ）と
    // `panic_hook` が緊急応答を送る前段が失われ、TASK-97・RECOVER-6 の緊急応答が
    // 退行する。
    engine::recovery::fail_fast::install();

    let mut users_path: Option<PathBuf> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut bind_addr = DEFAULT_BIND.to_string();
    let mut surface_raw: Option<String> = None;
    let mut planner_endpoint: Option<String> = None;
    let mut planner_model: Option<String> = None;
    let mut embedder_hashing_dim: Option<String> = None;
    let mut search_engine_raw: Option<String> = None;
    let mut full_scan_ratio_raw: Option<String> = None;
    let mut acorn_max_visible_ratio_raw: Option<String> = None;
    let mut sparse_visited_max_raw: Option<String> = None;
    let mut durability_raw: Option<String> = None;
    let mut backup_socket_raw: Option<String> = None;
    let mut hnsw_scope_raw: Option<String> = None;
    let mut require_operation_id = false;
    let mut change_log = false;
    let mut change_log_archive_dir: Option<std::path::PathBuf> = None;
    let mut change_log_retain_records: Option<u64> = None;
    let mut change_log_interval_secs: Option<u64> = None;
    let mut change_log_max_unarchived_records: Option<u64> = None;
    let mut change_log_max_unarchived_bytes: Option<u64> = None;
    let mut replication_args = wire_server::replication_opt::ReplicationArgs::default();
    // Issue #2175（RECOVER-15 ポインタ）: 読み取りレプリカモードの `--replica-*` フラグ（`replica` サブコマンドの
    // フラグ名へ写して集め、検証は `replica_opt::parse` に一本化する。重複指定もそこで拒否される）。
    let mut replica_pairs: Vec<(&'static str, String)> = Vec::new();
    let mut require_where_for_dml = false;
    let mut max_dml_affected_rows_raw: Option<String> = None;
    let mut max_insert_rows_raw: Option<String> = None;
    let mut batch_max_files_raw: Option<String> = None;
    let mut max_table_columns_raw: Option<String> = None;
    let mut max_array_elements_raw: Option<String> = None;
    let mut max_enum_labels_raw: Option<String> = None;
    let mut max_catalog_objects_per_tenant_raw: Option<String> = None;
    let mut max_public_catalog_objects_raw: Option<String> = None;
    let mut max_scanned_rows_raw: Option<String> = None;
    let mut max_group_by_columns_raw: Option<String> = None;
    let mut max_groups_raw: Option<String> = None;
    let mut max_temp_tables_raw: Option<String> = None;
    let mut max_functions_raw: Option<String> = None;
    let mut max_temp_bytes_raw: Option<String> = None;
    let mut max_jsonpath_steps_raw: Option<String> = None;
    let mut max_jsonpath_depth_raw: Option<String> = None;
    let mut max_regex_pattern_len_raw: Option<String> = None;
    let mut max_regex_input_len_raw: Option<String> = None;
    let mut max_regex_compiled_size_raw: Option<String> = None;
    let mut max_text_query_terms_raw: Option<String> = None;
    let mut max_text_query_prefix_expansions_raw: Option<String> = None;
    let mut max_sparsevec_nnz_raw: Option<String> = None;
    let mut max_ts_headline_bytes_raw: Option<String> = None;
    let mut max_ts_headline_fragments_raw: Option<String> = None;
    let mut max_subquery_depth_raw: Option<String> = None;
    let mut max_subquery_executions_raw: Option<String> = None;
    let mut max_cte_definitions_raw: Option<String> = None;
    let mut max_cte_nesting_depth_raw: Option<String> = None;
    let mut max_window_keys_raw: Option<String> = None;
    let mut max_trigger_depth_raw: Option<String> = None;
    let mut max_join_relations_raw: Option<String> = None;
    let mut max_join_input_rows_raw: Option<String> = None;
    let mut max_join_output_rows_raw: Option<String> = None;
    let mut max_correlated_reevaluations_raw: Option<String> = None;
    let mut max_recursive_cte_iterations_raw: Option<String> = None;
    let mut max_recursive_cte_rows_raw: Option<String> = None;
    let mut plpgsql_limits_raw: [Option<String>; 5] = Default::default();
    let mut wasm_limits_raw: [Option<String>; 3] = Default::default();
    let mut max_result_rows_raw: Option<String> = None;
    let mut write_lock_wait_raw: Option<String> = None;
    let mut statement_timeout_raw: Option<String> = None;
    let mut read_timeout_secs_raw: Option<String> = None;
    let mut max_connections_raw: Option<String> = None;
    let mut max_prepared_statements_raw: Option<String> = None;
    let mut max_transaction_duration_ms_raw: Option<String> = None;
    let mut max_transaction_statements_raw: Option<String> = None;
    let mut partitioned_chunk_rows_raw: Option<String> = None;
    let mut partitioned_scan_budget_raw: Option<String> = None;
    let mut partitioned_max_hold_ms_raw: Option<String> = None;
    let mut partitioned_chunk_interval_ms_raw: Option<String> = None;
    let mut partitioned_max_run_ms_raw: Option<String> = None;
    let mut partitioned_max_jobs_per_tenant_raw: Option<String> = None;
    let mut partitioned_max_jobs_raw: Option<String> = None;
    let mut partitioned_max_interrupted_raw: Option<String> = None;
    let mut ddl_allowed_users_raw: Option<String> = None;
    let mut auth_method_raw: Option<String> = None;
    let mut scram_mock_key_file_raw: Option<PathBuf> = None;
    let mut english_stemmer_raw = false;
    let mut stopwords_file_raw: Option<PathBuf> = None;
    let mut synonyms_file_raw: Option<PathBuf> = None;
    let mut reranker_raw: Option<String> = None;
    let mut rerank_window_raw: Option<String> = None;
    let mut rerank_model_raw: Option<PathBuf> = None;
    let mut rerank_tokenizer_raw: Option<PathBuf> = None;
    let mut rerank_timeout_raw: Option<String> = None;
    let mut rerank_mmr_lambda_raw: Option<String> = None;
    let mut tls_cert_raw: Option<PathBuf> = None;
    let mut tls_key_raw: Option<PathBuf> = None;
    let mut tls_mode_raw: Option<String> = None;
    let mut tls_scram_channel_binding_raw: Option<String> = None;
    // Issue #705（テスト専用・feature `fault-injection` 限定）。feature 無効
    // ビルドではこの変数自体が存在せず、`--fault-inject` は下記 `other =>`
    // 分岐で未知引数として拒否される。
    #[cfg(feature = "fault-injection")]
    let mut fault_inject_raw: Option<String> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--users" => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!("wire-server: --users requires a path argument");
                    return ExitCode::FAILURE;
                };
                users_path = Some(PathBuf::from(v));
                i += 2;
            }
            "--db" => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!("wire-server: --db requires a path argument");
                    return ExitCode::FAILURE;
                };
                db_path = Some(PathBuf::from(v));
                i += 2;
            }
            "--bind" => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!("wire-server: --bind requires an address argument");
                    return ExitCode::FAILURE;
                };
                bind_addr = v.clone();
                i += 2;
            }
            "--planner-endpoint" => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: --planner-endpoint requires a host:port argument"
                    );
                    return ExitCode::FAILURE;
                };
                planner_endpoint = Some(v.clone());
                i += 2;
            }
            "--planner-model" => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!("wire-server: --planner-model requires a name argument");
                    return ExitCode::FAILURE;
                };
                planner_model = Some(v.clone());
                i += 2;
            }
            "--embedder-hashing-dim" => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: --embedder-hashing-dim requires a numeric argument"
                    );
                    return ExitCode::FAILURE;
                };
                embedder_hashing_dim = Some(v.clone());
                i += 2;
            }
            wire_server::surface::FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires one of {:?}",
                        wire_server::surface::FLAG,
                        wire_server::surface::TOKENS
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #734: 起動後に変更できない構成値のため、
                // `--search-engine`（D6）と同じ理由で 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if surface_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::surface::FLAG
                    );
                    return ExitCode::FAILURE;
                }
                surface_raw = Some(v.clone());
                i += 2;
            }
            "--search-engine" => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: --search-engine requires one of {:?}",
                        wire_server::search_engine_opt::TOKENS
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #656 D6: 起動後に変更できない構成値のため、typo・
                // スクリプトの二重指定で意図しないエンジンが黙って選ばれる
                // 事故を防ぐ目的で 2 回目以降の指定を fail-closed に拒否する
                // （他フラグの last-wins とは意図的に方針を変える）。
                if search_engine_raw.is_some() {
                    engine::log_stderr!("wire-server: --search-engine specified more than once");
                    return ExitCode::FAILURE;
                }
                search_engine_raw = Some(v.clone());
                i += 2;
            }
            wire_server::search_engine_opt::FULL_SCAN_RATIO_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a <num>/<den> argument",
                        wire_server::search_engine_opt::FULL_SCAN_RATIO_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #657 D2: `--search-engine` の重複指定拒否（D6 注釈参照）
                // と同じ理由で、起動後に変更できない構成値の 2 回目以降の
                // 指定を fail-closed に拒否する（last-wins にしない）。
                if full_scan_ratio_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::search_engine_opt::FULL_SCAN_RATIO_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                full_scan_ratio_raw = Some(v.clone());
                i += 2;
            }
            wire_server::search_engine_opt::ACORN_MAX_VISIBLE_RATIO_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a <num>/<den> argument",
                        wire_server::search_engine_opt::ACORN_MAX_VISIBLE_RATIO_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                if acorn_max_visible_ratio_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::search_engine_opt::ACORN_MAX_VISIBLE_RATIO_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                acorn_max_visible_ratio_raw = Some(v.clone());
                i += 2;
            }
            wire_server::search_engine_opt::SPARSE_VISITED_MAX_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::search_engine_opt::SPARSE_VISITED_MAX_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                if sparse_visited_max_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::search_engine_opt::SPARSE_VISITED_MAX_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                sparse_visited_max_raw = Some(v.clone());
                i += 2;
            }
            // Issue #2152: 運用者専用のバックアップ用 Unix ドメインソケット（opt-in。既定は作らない）。
            wire_server::backup_opt::SOCKET_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a socket path",
                        wire_server::backup_opt::SOCKET_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                if backup_socket_raw.is_some() || v.is_empty() {
                    engine::log_stderr!(
                        "wire-server: {} must be given once with a non-empty path",
                        wire_server::backup_opt::SOCKET_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                backup_socket_raw = Some(v.clone());
                i += 2;
            }
            wire_server::durability_opt::FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires one of {:?}",
                        wire_server::durability_opt::FLAG,
                        wire_server::durability_opt::TOKENS
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #850: 起動後に変更できない構成値のため、
                // `--search-engine`（D6）と同じ理由で 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if durability_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::durability_opt::FLAG
                    );
                    return ExitCode::FAILURE;
                }
                durability_raw = Some(v.clone());
                i += 2;
            }
            wire_server::require_operation_id_opt::FLAG => {
                // Issue #1703: 値なしスイッチ。起動後に変更できない構成値のため、
                // 他フラグと同じ理由で 2 回目以降の指定を fail-closed に拒否する。
                if require_operation_id {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::require_operation_id_opt::FLAG
                    );
                    return ExitCode::FAILURE;
                }
                require_operation_id = true;
                i += 1;
            }
            wire_server::require_where_for_dml_opt::FLAG => {
                // Issue #2210: 値なしスイッチ。起動後に変更できない構成値のため、
                // 2 回目以降の指定を fail-closed に拒否する。
                if require_where_for_dml {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::require_where_for_dml_opt::FLAG
                    );
                    return ExitCode::FAILURE;
                }
                require_where_for_dml = true;
                i += 1;
            }
            wire_server::hnsw_scope_opt::FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires one of {:?}",
                        wire_server::hnsw_scope_opt::FLAG,
                        wire_server::hnsw_scope_opt::TOKENS
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1065: 起動後に変更できない構成値のため、
                // `--durability` と同じ理由で 2 回目以降の指定を fail-closed に
                // 拒否する（last-wins にしない）。
                if hnsw_scope_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::hnsw_scope_opt::FLAG
                    );
                    return ExitCode::FAILURE;
                }
                hnsw_scope_raw = Some(v.clone());
                i += 2;
            }
            wire_server::dml_limits_opt::MAX_AFFECTED_ROWS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::dml_limits_opt::MAX_AFFECTED_ROWS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #997: 起動後に変更できない構成値のため、他の閉じた
                // 語彙フラグ（`--search-engine` 等）と同じ理由で 2 回目以降の
                // 指定を fail-closed に拒否する（last-wins にしない）。
                if max_dml_affected_rows_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::dml_limits_opt::MAX_AFFECTED_ROWS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_dml_affected_rows_raw = Some(v.clone());
                i += 2;
            }
            wire_server::dml_limits_opt::MAX_INSERT_ROWS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::dml_limits_opt::MAX_INSERT_ROWS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #997: `--max-dml-affected-rows` と同じ理由で 2 回目
                // 以降の指定を fail-closed に拒否する（last-wins にしない）。
                if max_insert_rows_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::dml_limits_opt::MAX_INSERT_ROWS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_insert_rows_raw = Some(v.clone());
                i += 2;
            }
            wire_server::dml_limits_opt::BATCH_MAX_FILES_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::dml_limits_opt::BATCH_MAX_FILES_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1166: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if batch_max_files_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::dml_limits_opt::BATCH_MAX_FILES_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                batch_max_files_raw = Some(v.clone());
                i += 2;
            }
            wire_server::schema_limits_opt::MAX_TABLE_COLUMNS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::schema_limits_opt::MAX_TABLE_COLUMNS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1548: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_table_columns_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::schema_limits_opt::MAX_TABLE_COLUMNS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_table_columns_raw = Some(v.clone());
                i += 2;
            }
            wire_server::schema_limits_opt::MAX_ARRAY_ELEMENTS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::schema_limits_opt::MAX_ARRAY_ELEMENTS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1548: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_array_elements_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::schema_limits_opt::MAX_ARRAY_ELEMENTS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_array_elements_raw = Some(v.clone());
                i += 2;
            }
            wire_server::schema_limits_opt::MAX_ENUM_LABELS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::schema_limits_opt::MAX_ENUM_LABELS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1548: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_enum_labels_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::schema_limits_opt::MAX_ENUM_LABELS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_enum_labels_raw = Some(v.clone());
                i += 2;
            }
            wire_server::schema_limits_opt::MAX_CATALOG_OBJECTS_PER_TENANT_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::schema_limits_opt::MAX_CATALOG_OBJECTS_PER_TENANT_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #4551: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_catalog_objects_per_tenant_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::schema_limits_opt::MAX_CATALOG_OBJECTS_PER_TENANT_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_catalog_objects_per_tenant_raw = Some(v.clone());
                i += 2;
            }
            wire_server::schema_limits_opt::MAX_PUBLIC_CATALOG_OBJECTS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::schema_limits_opt::MAX_PUBLIC_CATALOG_OBJECTS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #4551: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_public_catalog_objects_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::schema_limits_opt::MAX_PUBLIC_CATALOG_OBJECTS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_public_catalog_objects_raw = Some(v.clone());
                i += 2;
            }
            wire_server::scan_limits_opt::MAX_SCANNED_ROWS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::scan_limits_opt::MAX_SCANNED_ROWS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1549: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_scanned_rows_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::scan_limits_opt::MAX_SCANNED_ROWS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_scanned_rows_raw = Some(v.clone());
                i += 2;
            }
            wire_server::group_by_limits_opt::MAX_GROUP_BY_COLUMNS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::group_by_limits_opt::MAX_GROUP_BY_COLUMNS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1550: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_group_by_columns_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::group_by_limits_opt::MAX_GROUP_BY_COLUMNS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_group_by_columns_raw = Some(v.clone());
                i += 2;
            }
            wire_server::group_by_limits_opt::MAX_GROUPS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::group_by_limits_opt::MAX_GROUPS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1550: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_groups_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::group_by_limits_opt::MAX_GROUPS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_groups_raw = Some(v.clone());
                i += 2;
            }
            wire_server::function_limits_opt::MAX_FUNCTIONS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::function_limits_opt::MAX_FUNCTIONS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1922: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_functions_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::function_limits_opt::MAX_FUNCTIONS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_functions_raw = Some(v.clone());
                i += 2;
            }
            wire_server::temp_table_limits_opt::MAX_TEMP_TABLES_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::temp_table_limits_opt::MAX_TEMP_TABLES_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1683: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_temp_tables_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::temp_table_limits_opt::MAX_TEMP_TABLES_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_temp_tables_raw = Some(v.clone());
                i += 2;
            }
            wire_server::temp_table_limits_opt::MAX_TEMP_BYTES_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::temp_table_limits_opt::MAX_TEMP_BYTES_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1683: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_temp_bytes_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::temp_table_limits_opt::MAX_TEMP_BYTES_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_temp_bytes_raw = Some(v.clone());
                i += 2;
            }
            wire_server::jsonpath_limits_opt::MAX_JSONPATH_STEPS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::jsonpath_limits_opt::MAX_JSONPATH_STEPS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #2184: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_jsonpath_steps_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::jsonpath_limits_opt::MAX_JSONPATH_STEPS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_jsonpath_steps_raw = Some(v.clone());
                i += 2;
            }
            wire_server::jsonpath_limits_opt::MAX_JSONPATH_DEPTH_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::jsonpath_limits_opt::MAX_JSONPATH_DEPTH_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #2184: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_jsonpath_depth_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::jsonpath_limits_opt::MAX_JSONPATH_DEPTH_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_jsonpath_depth_raw = Some(v.clone());
                i += 2;
            }
            wire_server::regex_limits_opt::MAX_REGEX_PATTERN_LEN_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::regex_limits_opt::MAX_REGEX_PATTERN_LEN_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1786: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_regex_pattern_len_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::regex_limits_opt::MAX_REGEX_PATTERN_LEN_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_regex_pattern_len_raw = Some(v.clone());
                i += 2;
            }
            wire_server::regex_limits_opt::MAX_REGEX_INPUT_LEN_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::regex_limits_opt::MAX_REGEX_INPUT_LEN_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1786: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_regex_input_len_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::regex_limits_opt::MAX_REGEX_INPUT_LEN_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_regex_input_len_raw = Some(v.clone());
                i += 2;
            }
            wire_server::regex_limits_opt::MAX_REGEX_COMPILED_SIZE_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::regex_limits_opt::MAX_REGEX_COMPILED_SIZE_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1786: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_regex_compiled_size_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::regex_limits_opt::MAX_REGEX_COMPILED_SIZE_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_regex_compiled_size_raw = Some(v.clone());
                i += 2;
            }
            wire_server::text_query_limits_opt::MAX_TEXT_QUERY_TERMS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::text_query_limits_opt::MAX_TEXT_QUERY_TERMS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #2115: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_text_query_terms_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::text_query_limits_opt::MAX_TEXT_QUERY_TERMS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_text_query_terms_raw = Some(v.clone());
                i += 2;
            }
            wire_server::text_query_limits_opt::MAX_TEXT_QUERY_PREFIX_EXPANSIONS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::text_query_limits_opt::MAX_TEXT_QUERY_PREFIX_EXPANSIONS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #2115: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_text_query_prefix_expansions_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::text_query_limits_opt::MAX_TEXT_QUERY_PREFIX_EXPANSIONS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_text_query_prefix_expansions_raw = Some(v.clone());
                i += 2;
            }
            wire_server::sparsevec_limits_opt::MAX_SPARSEVEC_NNZ_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::sparsevec_limits_opt::MAX_SPARSEVEC_NNZ_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #2027: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_sparsevec_nnz_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::sparsevec_limits_opt::MAX_SPARSEVEC_NNZ_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_sparsevec_nnz_raw = Some(v.clone());
                i += 2;
            }
            wire_server::headline_limits_opt::MAX_TS_HEADLINE_BYTES_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::headline_limits_opt::MAX_TS_HEADLINE_BYTES_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #2125: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_ts_headline_bytes_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::headline_limits_opt::MAX_TS_HEADLINE_BYTES_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_ts_headline_bytes_raw = Some(v.clone());
                i += 2;
            }
            wire_server::headline_limits_opt::MAX_TS_HEADLINE_FRAGMENTS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::headline_limits_opt::MAX_TS_HEADLINE_FRAGMENTS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #2125: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_ts_headline_fragments_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::headline_limits_opt::MAX_TS_HEADLINE_FRAGMENTS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_ts_headline_fragments_raw = Some(v.clone());
                i += 2;
            }
            wire_server::nesting_limits_opt::MAX_SUBQUERY_DEPTH_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::nesting_limits_opt::MAX_SUBQUERY_DEPTH_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1552: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_subquery_depth_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::nesting_limits_opt::MAX_SUBQUERY_DEPTH_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_subquery_depth_raw = Some(v.clone());
                i += 2;
            }
            wire_server::nesting_limits_opt::MAX_SUBQUERY_EXECUTIONS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::nesting_limits_opt::MAX_SUBQUERY_EXECUTIONS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1552: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_subquery_executions_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::nesting_limits_opt::MAX_SUBQUERY_EXECUTIONS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_subquery_executions_raw = Some(v.clone());
                i += 2;
            }
            wire_server::nesting_limits_opt::MAX_CTE_DEFINITIONS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::nesting_limits_opt::MAX_CTE_DEFINITIONS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1552: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_cte_definitions_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::nesting_limits_opt::MAX_CTE_DEFINITIONS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_cte_definitions_raw = Some(v.clone());
                i += 2;
            }
            wire_server::nesting_limits_opt::MAX_CTE_NESTING_DEPTH_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::nesting_limits_opt::MAX_CTE_NESTING_DEPTH_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1552: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_cte_nesting_depth_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::nesting_limits_opt::MAX_CTE_NESTING_DEPTH_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_cte_nesting_depth_raw = Some(v.clone());
                i += 2;
            }
            wire_server::window_limits_opt::MAX_WINDOW_KEYS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::window_limits_opt::MAX_WINDOW_KEYS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1900: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_window_keys_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::window_limits_opt::MAX_WINDOW_KEYS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_window_keys_raw = Some(v.clone());
                i += 2;
            }
            wire_server::trigger_limits_opt::MAX_TRIGGER_DEPTH_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::trigger_limits_opt::MAX_TRIGGER_DEPTH_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1727: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_trigger_depth_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::trigger_limits_opt::MAX_TRIGGER_DEPTH_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_trigger_depth_raw = Some(v.clone());
                i += 2;
            }
            wire_server::write_lock_wait_opt::FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::write_lock_wait_opt::FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1554: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if write_lock_wait_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::write_lock_wait_opt::FLAG
                    );
                    return ExitCode::FAILURE;
                }
                write_lock_wait_raw = Some(v.clone());
                i += 2;
            }
            wire_server::statement_timeout_opt::FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::statement_timeout_opt::FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1954: 他の起動時構成フラグと同じく 2 回目以降の指定を fail-closed に拒否する。
                if statement_timeout_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::statement_timeout_opt::FLAG
                    );
                    return ExitCode::FAILURE;
                }
                statement_timeout_raw = Some(v.clone());
                i += 2;
            }
            wire_server::connection_limits_opt::READ_TIMEOUT_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::connection_limits_opt::READ_TIMEOUT_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #2454: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if read_timeout_secs_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::connection_limits_opt::READ_TIMEOUT_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                read_timeout_secs_raw = Some(v.clone());
                i += 2;
            }
            wire_server::connection_limits_opt::MAX_CONNECTIONS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::connection_limits_opt::MAX_CONNECTIONS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #2454: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_connections_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::connection_limits_opt::MAX_CONNECTIONS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_connections_raw = Some(v.clone());
                i += 2;
            }
            wire_server::connection_limits_opt::MAX_PREPARED_STATEMENTS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::connection_limits_opt::MAX_PREPARED_STATEMENTS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #2454: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_prepared_statements_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::connection_limits_opt::MAX_PREPARED_STATEMENTS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_prepared_statements_raw = Some(v.clone());
                i += 2;
            }
            wire_server::join_limits_opt::MAX_JOIN_RELATIONS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::join_limits_opt::MAX_JOIN_RELATIONS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1551: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_join_relations_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::join_limits_opt::MAX_JOIN_RELATIONS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_join_relations_raw = Some(v.clone());
                i += 2;
            }
            wire_server::join_limits_opt::MAX_JOIN_INPUT_ROWS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::join_limits_opt::MAX_JOIN_INPUT_ROWS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1551: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_join_input_rows_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::join_limits_opt::MAX_JOIN_INPUT_ROWS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_join_input_rows_raw = Some(v.clone());
                i += 2;
            }
            wire_server::join_limits_opt::MAX_JOIN_OUTPUT_ROWS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::join_limits_opt::MAX_JOIN_OUTPUT_ROWS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1551: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_join_output_rows_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::join_limits_opt::MAX_JOIN_OUTPUT_ROWS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_join_output_rows_raw = Some(v.clone());
                i += 2;
            }
            wire_server::correlated_limits_opt::MAX_CORRELATED_REEVALUATIONS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::correlated_limits_opt::MAX_CORRELATED_REEVALUATIONS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1847: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_correlated_reevaluations_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::correlated_limits_opt::MAX_CORRELATED_REEVALUATIONS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_correlated_reevaluations_raw = Some(v.clone());
                i += 2;
            }
            wire_server::recursive_cte_limits_opt::MAX_RECURSIVE_CTE_ITERATIONS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::recursive_cte_limits_opt::MAX_RECURSIVE_CTE_ITERATIONS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1871: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_recursive_cte_iterations_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::recursive_cte_limits_opt::MAX_RECURSIVE_CTE_ITERATIONS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_recursive_cte_iterations_raw = Some(v.clone());
                i += 2;
            }
            wire_server::recursive_cte_limits_opt::MAX_RECURSIVE_CTE_ROWS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::recursive_cte_limits_opt::MAX_RECURSIVE_CTE_ROWS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1871: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_recursive_cte_rows_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::recursive_cte_limits_opt::MAX_RECURSIVE_CTE_ROWS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_recursive_cte_rows_raw = Some(v.clone());
                i += 2;
            }
            // Issue #2225: PL/pgSQL 実行上限の 5 フラグ（添字は `plpgsql_limits_opt::FLAGS`）。
            flag if wire_server::plpgsql_limits_opt::flag_index(flag).is_some() => {
                let Some(idx) = wire_server::plpgsql_limits_opt::flag_index(flag) else {
                    return ExitCode::FAILURE;
                };
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {flag} requires a non-negative integer argument"
                    );
                    return ExitCode::FAILURE;
                };
                // 他の起動時構成フラグと同じく 2 回目以降の指定を fail-closed に拒否する。
                let Some(slot) = plpgsql_limits_raw.get_mut(idx) else {
                    return ExitCode::FAILURE;
                };
                if slot.is_some() {
                    engine::log_stderr!("wire-server: {flag} specified more than once");
                    return ExitCode::FAILURE;
                }
                *slot = Some(v.clone());
                i += 2;
            }
            // Issue #1927: WASM UDF サンドボックス上限の 3 フラグ（添字は `wasm_limits_opt::FLAGS`）。
            flag if wire_server::wasm_limits_opt::flag_index(flag).is_some() => {
                let Some(idx) = wire_server::wasm_limits_opt::flag_index(flag) else {
                    return ExitCode::FAILURE;
                };
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {flag} requires a non-negative integer argument"
                    );
                    return ExitCode::FAILURE;
                };
                let Some(slot) = wasm_limits_raw.get_mut(idx) else {
                    return ExitCode::FAILURE;
                };
                if slot.is_some() {
                    engine::log_stderr!("wire-server: {flag} specified more than once");
                    return ExitCode::FAILURE;
                }
                *slot = Some(v.clone());
                i += 2;
            }
            wire_server::result_limits_opt::MAX_RESULT_ROWS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::result_limits_opt::MAX_RESULT_ROWS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1555: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_result_rows_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::result_limits_opt::MAX_RESULT_ROWS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_result_rows_raw = Some(v.clone());
                i += 2;
            }
            wire_server::transaction_limits_opt::MAX_TRANSACTION_DURATION_MS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::transaction_limits_opt::MAX_TRANSACTION_DURATION_MS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1553: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_transaction_duration_ms_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::transaction_limits_opt::MAX_TRANSACTION_DURATION_MS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_transaction_duration_ms_raw = Some(v.clone());
                i += 2;
            }
            wire_server::transaction_limits_opt::MAX_TRANSACTION_STATEMENTS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::transaction_limits_opt::MAX_TRANSACTION_STATEMENTS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1553: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if max_transaction_statements_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::transaction_limits_opt::MAX_TRANSACTION_STATEMENTS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                max_transaction_statements_raw = Some(v.clone());
                i += 2;
            }
            wire_server::dml_limits_opt::PARTITIONED_CHUNK_ROWS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::dml_limits_opt::PARTITIONED_CHUNK_ROWS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1128: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if partitioned_chunk_rows_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::dml_limits_opt::PARTITIONED_CHUNK_ROWS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                partitioned_chunk_rows_raw = Some(v.clone());
                i += 2;
            }
            wire_server::dml_limits_opt::PARTITIONED_SCAN_BUDGET_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::dml_limits_opt::PARTITIONED_SCAN_BUDGET_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1128: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if partitioned_scan_budget_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::dml_limits_opt::PARTITIONED_SCAN_BUDGET_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                partitioned_scan_budget_raw = Some(v.clone());
                i += 2;
            }
            wire_server::dml_limits_opt::PARTITIONED_MAX_HOLD_MS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::dml_limits_opt::PARTITIONED_MAX_HOLD_MS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1128: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if partitioned_max_hold_ms_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::dml_limits_opt::PARTITIONED_MAX_HOLD_MS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                partitioned_max_hold_ms_raw = Some(v.clone());
                i += 2;
            }
            wire_server::dml_limits_opt::PARTITIONED_CHUNK_INTERVAL_MS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::dml_limits_opt::PARTITIONED_CHUNK_INTERVAL_MS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #2073: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if partitioned_chunk_interval_ms_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::dml_limits_opt::PARTITIONED_CHUNK_INTERVAL_MS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                partitioned_chunk_interval_ms_raw = Some(v.clone());
                i += 2;
            }
            wire_server::dml_limits_opt::PARTITIONED_MAX_RUN_MS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::dml_limits_opt::PARTITIONED_MAX_RUN_MS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #2073: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if partitioned_max_run_ms_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::dml_limits_opt::PARTITIONED_MAX_RUN_MS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                partitioned_max_run_ms_raw = Some(v.clone());
                i += 2;
            }
            wire_server::dml_limits_opt::PARTITIONED_MAX_JOBS_PER_TENANT_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::dml_limits_opt::PARTITIONED_MAX_JOBS_PER_TENANT_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1129: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if partitioned_max_jobs_per_tenant_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::dml_limits_opt::PARTITIONED_MAX_JOBS_PER_TENANT_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                partitioned_max_jobs_per_tenant_raw = Some(v.clone());
                i += 2;
            }
            wire_server::dml_limits_opt::PARTITIONED_MAX_JOBS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::dml_limits_opt::PARTITIONED_MAX_JOBS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1129: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if partitioned_max_jobs_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::dml_limits_opt::PARTITIONED_MAX_JOBS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                partitioned_max_jobs_raw = Some(v.clone());
                i += 2;
            }
            wire_server::dml_limits_opt::PARTITIONED_MAX_INTERRUPTED_RECORDS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a non-negative integer argument",
                        wire_server::dml_limits_opt::PARTITIONED_MAX_INTERRUPTED_RECORDS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #1129: 他の起動時構成フラグと同じく 2 回目以降の指定を
                // fail-closed に拒否する（last-wins にしない）。
                if partitioned_max_interrupted_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::dml_limits_opt::PARTITIONED_MAX_INTERRUPTED_RECORDS_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                partitioned_max_interrupted_raw = Some(v.clone());
                i += 2;
            }
            wire_server::ddl_permission_opt::FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a comma-separated list of usernames",
                        wire_server::ddl_permission_opt::FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #902: 起動後に変更できない構成値のため、他の閉じた
                // 語彙フラグ（`--search-engine` 等）と同じ理由で 2 回目以降の
                // 指定を fail-closed に拒否する（last-wins にしない）。
                if ddl_allowed_users_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::ddl_permission_opt::FLAG
                    );
                    return ExitCode::FAILURE;
                }
                ddl_allowed_users_raw = Some(v.clone());
                i += 2;
            }
            wire_server::auth_method_opt::FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires one of {:?}",
                        wire_server::auth_method_opt::FLAG,
                        wire_server::auth_method_opt::TOKENS
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #940: 起動後に変更できない構成値のため、他の閉じた
                // 語彙フラグ（`--search-engine` 等）と同じ理由で 2 回目以降の
                // 指定を fail-closed に拒否する（last-wins にしない）。
                if auth_method_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::auth_method_opt::FLAG
                    );
                    return ExitCode::FAILURE;
                }
                auth_method_raw = Some(v.clone());
                i += 2;
            }
            wire_server::auth_method_opt::SCRAM_MOCK_KEY_FILE_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a path argument",
                        wire_server::auth_method_opt::SCRAM_MOCK_KEY_FILE_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #940 P0 是正: 起動後に変更できない構成値のため、他の
                // 閉じた語彙フラグと同じ理由で 2 回目以降の指定を fail-closed
                // に拒否する（last-wins にしない）。
                if scram_mock_key_file_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::auth_method_opt::SCRAM_MOCK_KEY_FILE_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                scram_mock_key_file_raw = Some(PathBuf::from(v));
                i += 2;
            }
            wire_server::text_analysis_opt::STOPWORDS_FILE_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a path argument",
                        wire_server::text_analysis_opt::STOPWORDS_FILE_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // 起動後に変更できない構成値のため、2 回目以降の指定は fail-closed で拒否する
                // （last-wins にしない。Issue #2130）。
                if stopwords_file_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::text_analysis_opt::STOPWORDS_FILE_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                stopwords_file_raw = Some(PathBuf::from(v));
                i += 2;
            }
            wire_server::text_analysis_opt::SYNONYMS_FILE_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a path argument",
                        wire_server::text_analysis_opt::SYNONYMS_FILE_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // 起動後に変更できない構成値のため、2 回目以降の指定は fail-closed で拒否する
                // （last-wins にしない。Issue #2130）。
                if synonyms_file_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::text_analysis_opt::SYNONYMS_FILE_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                synonyms_file_raw = Some(PathBuf::from(v));
                i += 2;
            }
            wire_server::rerank_opt::RERANKER_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires an argument",
                        wire_server::rerank_opt::RERANKER_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // 起動後に変更できない構成値のため、2 回目以降の指定は fail-closed で拒否する
                // （last-wins にしない。Issue #2142）。
                if reranker_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::rerank_opt::RERANKER_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                reranker_raw = Some(v.clone());
                i += 2;
            }
            wire_server::rerank_opt::RERANK_WINDOW_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires an integer argument",
                        wire_server::rerank_opt::RERANK_WINDOW_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                if rerank_window_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::rerank_opt::RERANK_WINDOW_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                rerank_window_raw = Some(v.clone());
                i += 2;
            }
            wire_server::rerank_opt::RERANK_MODEL_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a path argument",
                        wire_server::rerank_opt::RERANK_MODEL_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                if rerank_model_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::rerank_opt::RERANK_MODEL_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                rerank_model_raw = Some(PathBuf::from(v));
                i += 2;
            }
            wire_server::rerank_opt::RERANK_TOKENIZER_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a path argument",
                        wire_server::rerank_opt::RERANK_TOKENIZER_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                if rerank_tokenizer_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::rerank_opt::RERANK_TOKENIZER_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                rerank_tokenizer_raw = Some(PathBuf::from(v));
                i += 2;
            }
            wire_server::rerank_opt::RERANK_TIMEOUT_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires an integer argument",
                        wire_server::rerank_opt::RERANK_TIMEOUT_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                if rerank_timeout_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::rerank_opt::RERANK_TIMEOUT_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                rerank_timeout_raw = Some(v.clone());
                i += 2;
            }
            wire_server::rerank_opt::RERANK_MMR_LAMBDA_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires an argument",
                        wire_server::rerank_opt::RERANK_MMR_LAMBDA_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                if rerank_mmr_lambda_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::rerank_opt::RERANK_MMR_LAMBDA_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                rerank_mmr_lambda_raw = Some(v.clone());
                i += 2;
            }
            wire_server::tls_opt::CERT_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a path argument",
                        wire_server::tls_opt::CERT_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                // Issue #967: 起動後に変更できない構成値のため、他の閉じた
                // 語彙フラグ・パス引数フラグ（`--scram-mock-key-file` 等）と
                // 同じ理由で 2 回目以降の指定を fail-closed に拒否する
                // （last-wins にしない）。
                if tls_cert_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::tls_opt::CERT_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                tls_cert_raw = Some(PathBuf::from(v));
                i += 2;
            }
            wire_server::tls_opt::KEY_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a path argument",
                        wire_server::tls_opt::KEY_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                if tls_key_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::tls_opt::KEY_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                tls_key_raw = Some(PathBuf::from(v));
                i += 2;
            }
            wire_server::tls_opt::MODE_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires one of {:?}",
                        wire_server::tls_opt::MODE_FLAG,
                        wire_server::tls_opt::MODE_TOKENS
                    );
                    return ExitCode::FAILURE;
                };
                if tls_mode_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::tls_opt::MODE_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                tls_mode_raw = Some(v.clone());
                i += 2;
            }
            wire_server::tls_opt::SCRAM_CHANNEL_BINDING_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires one of {:?}",
                        wire_server::tls_opt::SCRAM_CHANNEL_BINDING_FLAG,
                        wire_server::tls_opt::SCRAM_CHANNEL_BINDING_TOKENS
                    );
                    return ExitCode::FAILURE;
                };
                if tls_scram_channel_binding_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::tls_opt::SCRAM_CHANNEL_BINDING_FLAG
                    );
                    return ExitCode::FAILURE;
                }
                tls_scram_channel_binding_raw = Some(v.clone());
                i += 2;
            }
            // Issue #705（テスト専用・feature `fault-injection` 限定）。feature
            // 無効ビルドではこのアームごとコンパイルされず、`--fault-inject`
            // は下の `other =>` で未知引数として拒否される（fail-closed）。
            #[cfg(feature = "fault-injection")]
            wire_server::fault_injection::FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires one of [{:?}]",
                        wire_server::fault_injection::FLAG,
                        wire_server::fault_injection::POST_COMMIT_PANIC_TOKEN
                    );
                    return ExitCode::FAILURE;
                };
                // 他の起動後変更不能な構成値（`--search-engine` 等）と同じ理由で
                // last-wins にせず 2 回目以降の指定を fail-closed に拒否する。
                if fault_inject_raw.is_some() {
                    engine::log_stderr!(
                        "wire-server: {} specified more than once",
                        wire_server::fault_injection::FLAG
                    );
                    return ExitCode::FAILURE;
                }
                fault_inject_raw = Some(v.clone());
                i += 2;
            }
            // Issue #2129・#3050（SEARCH-16 ポインタ）。値を取らないスイッチ。engine の
            // `english-stemmer` feature 無効のビルドでは固定文言で拒否し、有効でも重複は拒否する。
            wire_server::english_stemmer_opt::FLAG => {
                if let Err(msg) = wire_server::english_stemmer_opt::accept(english_stemmer_raw) {
                    engine::log_stderr!("wire-server: {msg}");
                    return ExitCode::FAILURE;
                }
                english_stemmer_raw = true;
                i += 1;
            }
            // Issue #3067・#3069（RECOVER-14 ポインタ）。値を取らないスイッチ。重複指定は固定文言で拒否する。
            wire_server::change_log_opt::FLAG => {
                if let Err(msg) = wire_server::change_log_opt::accept(change_log) {
                    engine::log_stderr!("wire-server: {msg}");
                    return ExitCode::FAILURE;
                }
                change_log = true;
                i += 1;
            }
            // Issue #2167（RECOVER-14 ポインタ）。アーカイブ先・保持件数・書き出し周期。値の検証と重複指定の
            // 拒否は `change_log_opt`（エラー文は固定の英語で、値を含めない）。
            wire_server::change_log_opt::ARCHIVE_DIR_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a value",
                        wire_server::change_log_opt::ARCHIVE_DIR_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                match wire_server::change_log_opt::accept_archive_dir(
                    change_log_archive_dir.is_some(),
                    v,
                ) {
                    Ok(p) => change_log_archive_dir = Some(p),
                    Err(msg) => {
                        engine::log_stderr!("wire-server: {msg}");
                        return ExitCode::FAILURE;
                    }
                }
                i += 2;
            }
            wire_server::change_log_opt::RETAIN_RECORDS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a value",
                        wire_server::change_log_opt::RETAIN_RECORDS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                match wire_server::change_log_opt::accept_retain_records(
                    change_log_retain_records.is_some(),
                    v,
                ) {
                    Ok(n) => change_log_retain_records = Some(n),
                    Err(msg) => {
                        engine::log_stderr!("wire-server: {msg}");
                        return ExitCode::FAILURE;
                    }
                }
                i += 2;
            }
            wire_server::change_log_opt::INTERVAL_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a value",
                        wire_server::change_log_opt::INTERVAL_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                match wire_server::change_log_opt::accept_interval_secs(
                    change_log_interval_secs.is_some(),
                    v,
                ) {
                    Ok(n) => change_log_interval_secs = Some(n),
                    Err(msg) => {
                        engine::log_stderr!("wire-server: {msg}");
                        return ExitCode::FAILURE;
                    }
                }
                i += 2;
            }
            // Issue #3091（RECOVER-14 (2) ポインタ）。未アーカイブの変更ログ量の上限。値の検証と重複指定の
            // 拒否は `change_log_opt`（エラー文は固定の英語で、値を含めない）。
            wire_server::change_log_opt::MAX_UNARCHIVED_RECORDS_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a value",
                        wire_server::change_log_opt::MAX_UNARCHIVED_RECORDS_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                match wire_server::change_log_opt::accept_max_unarchived_records(
                    change_log_max_unarchived_records.is_some(),
                    v,
                ) {
                    Ok(n) => change_log_max_unarchived_records = Some(n),
                    Err(msg) => {
                        engine::log_stderr!("wire-server: {msg}");
                        return ExitCode::FAILURE;
                    }
                }
                i += 2;
            }
            wire_server::change_log_opt::MAX_UNARCHIVED_BYTES_FLAG => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!(
                        "wire-server: {} requires a value",
                        wire_server::change_log_opt::MAX_UNARCHIVED_BYTES_FLAG
                    );
                    return ExitCode::FAILURE;
                };
                match wire_server::change_log_opt::accept_max_unarchived_bytes(
                    change_log_max_unarchived_bytes.is_some(),
                    v,
                ) {
                    Ok(n) => change_log_max_unarchived_bytes = Some(n),
                    Err(msg) => {
                        engine::log_stderr!("wire-server: {msg}");
                        return ExitCode::FAILURE;
                    }
                }
                i += 2;
            }
            // Issue #2173（RECOVER-15 ポインタ）。レプリケーション送信側の専用リスナー・認証ロール・許可リスト・
            // 接続数とバックプレッシャの上限。値の検証と重複指定の拒否は `replication_opt`（エラー文は固定の英語で、
            // 値・パスを含めない）。
            flag @ ("--replication-bind"
            | "--replication-tls-cert"
            | "--replication-tls-key"
            | "--replication-roles"
            | "--replication-allow"
            | "--replication-max-connections"
            | "--replication-max-unacked-bytes"
            | "--replication-ack-timeout-secs"
            | "--replication-max-lag-records"
            | "--replication-sync-standby"
            | "--replication-sync-commit"
            | "--replication-sync-timeout-secs"
            | "--replication-sync-on-timeout") => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!("wire-server: {flag} requires a value");
                    return ExitCode::FAILURE;
                };
                if let Err(msg) = replication_args.accept(flag, v) {
                    engine::log_stderr!("wire-server: {msg}");
                    return ExitCode::FAILURE;
                }
                i += 2;
            }
            flag @ ("--replica-primary"
            | "--replica-primary-tls-cert"
            | "--replica-credentials"
            | "--replica-max-backoff-secs"
            | "--replica-batch-records"
            | "--replica-batch-bytes") => {
                let Some(v) = args.get(i + 1) else {
                    engine::log_stderr!("wire-server: {flag} requires a value");
                    return ExitCode::FAILURE;
                };
                let mapped = match flag {
                    "--replica-primary" => "--primary",
                    "--replica-primary-tls-cert" => "--primary-tls-cert",
                    "--replica-credentials" => "--credentials",
                    "--replica-max-backoff-secs" => "--max-backoff-secs",
                    "--replica-batch-records" => "--batch-records",
                    _ => "--batch-bytes",
                };
                replica_pairs.push((mapped, v.clone()));
                i += 2;
            }
            other => {
                engine::log_stderr!("wire-server: unknown argument: {other}");
                return ExitCode::FAILURE;
            }
        }
    }

    // Issue #2167: アーカイブ系フラグの組み合わせ（`--change-log` が前提、保持・周期はアーカイブ先が前提）を
    // DB を開く前に検査する（fail-closed）。
    let change_log_archive = match wire_server::change_log_opt::resolve_with_limits(
        change_log,
        change_log_archive_dir,
        change_log_retain_records,
        change_log_interval_secs,
        change_log_max_unarchived_records,
        change_log_max_unarchived_bytes,
    ) {
        Ok(a) => a,
        Err(msg) => {
            engine::log_stderr!("wire-server: {msg}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #2173: レプリケーション系フラグの組み合わせ（`--change-log` が前提、bind・ロール・許可リストが
    // 必須、ループバックのみ）と値・資格情報ファイルを DB を開く前に検査する（fail-closed）。
    let replication = match replication_args.resolve(change_log) {
        Ok(r) => r,
        Err(msg) => {
            engine::log_stderr!("wire-server: {msg}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #2175: 読み取りレプリカモード。変更ログ・送信側・バックアップとの併用は DB を開く前に拒否する
    // （変更ログを有効にすると適用が拒否され履歴が分岐する。カスケード・レプリカからのバックアップは対象外）。
    // 値・資格情報ファイルの検証は `replica_opt::parse`（DB は既存のベースだけを受け付ける）。
    // 非 unix では `replica`・`replica_opt` モジュールが無いため、`--replica-*` は起動拒否（unix only）。
    #[cfg(not(unix))]
    let replica_opts: Option<std::convert::Infallible> = {
        if !replica_pairs.is_empty() {
            engine::log_stderr!("wire-server: --replica-* is supported on unix only");
            return ExitCode::FAILURE;
        }
        None
    };
    #[cfg(unix)]
    let replica_opts = if replica_pairs.is_empty() {
        None
    } else {
        if change_log || replication.is_some() || backup_socket_raw.is_some() {
            engine::log_stderr!(
                "wire-server: --replica-* cannot be combined with --change-log, --replication-* or --backup-socket"
            );
            return ExitCode::FAILURE;
        }
        let Some(db) = db_path.as_ref().and_then(|p| p.to_str()) else {
            engine::log_stderr!("wire-server: --replica-* requires --db <path> (UTF-8)");
            return ExitCode::FAILURE;
        };
        let mut replica_args: Vec<String> = vec!["--db".to_string(), db.to_string()];
        for (flag, value) in &replica_pairs {
            replica_args.push((*flag).to_string());
            replica_args.push(value.clone());
        }
        match wire_server::replica_opt::parse(&replica_args) {
            Ok(o) => Some(o),
            Err(msg) => {
                engine::log_stderr!("wire-server: replica: {msg}");
                return ExitCode::FAILURE;
            }
        }
    };

    // TASK-117（PLAN-9）: `--planner-endpoint`／`--planner-model` は両方揃って
    // 初めて `OllamaClient` を構築できる契約（片方のみは操作ミスの検出漏れを防ぐ
    // ため fail-closed で起動を拒否する。未接続の既定＝`QueryPlannerUnavailable`
    // 拒否を静かに維持したまま片方だけ設定漏れした状態を作らせない）。
    let query_planner = match (planner_endpoint.as_deref(), planner_model.as_deref()) {
        (None, None) => None,
        (Some(_), None) => {
            engine::log_stderr!(
                "wire-server: --planner-endpoint requires --planner-model to also be set"
            );
            return ExitCode::FAILURE;
        }
        (None, Some(_)) => {
            engine::log_stderr!(
                "wire-server: --planner-model requires --planner-endpoint to also be set"
            );
            return ExitCode::FAILURE;
        }
        (Some(endpoint), Some(model)) => match build_query_planner(endpoint, model) {
            Ok(client) => Some(client),
            Err(e) => {
                engine::log_stderr!("wire-server: invalid --planner-endpoint/--planner-model: {e}");
                return ExitCode::FAILURE;
            }
        },
    };

    let embedder = match embedder_hashing_dim.as_deref() {
        None => None,
        Some(raw_dim) => match build_hashing_embedder(raw_dim) {
            Ok(embedder) => Some(embedder),
            Err(e) => {
                engine::log_stderr!("wire-server: invalid --embedder-hashing-dim: {e}");
                return ExitCode::FAILURE;
            }
        },
    };

    // Issue #656: 未指定は `resolve_search_engine(None)` が `Ok(None)` を返し、
    // 既存の `EngineCore::open` 経路（下記）をそのまま通す。不正な語彙・
    // `ValidatedHnswParams` 検証失敗はいずれもここで起動エラーとして確定させる
    // （fail-closed。bind・ユーザーストア読込より前に決着させることで、受理
    // 不能な構成のまま listen へ進む経路を作らない）。
    let hnsw_tuning_raw = RawHnswTuning {
        full_scan_ratio: full_scan_ratio_raw.as_deref(),
        acorn_max_visible_ratio: acorn_max_visible_ratio_raw.as_deref(),
        sparse_visited_max: sparse_visited_max_raw.as_deref(),
    };
    let search_engine_kind =
        match resolve_search_engine(search_engine_raw.as_deref(), &hnsw_tuning_raw) {
            Ok(kind) => kind,
            Err(e) => {
                engine::log_stderr!("wire-server: invalid search engine configuration: {e}");
                return ExitCode::FAILURE;
            }
        };

    // Issue #850: `--search-engine` と同じく bind・ユーザーストア読込より前に
    // 決着させる（fail-closed。受理不能な構成のまま listen へ進む経路を
    // 作らない）。未指定は `resolve_durability(None)` が既定値
    // （`WriteDurability::Immediate`）を返し、後段の `open_engine_core` が
    // 既存の `EngineCore::open`／`open_with_engine` 経路とビット同一の分岐を
    // 通る。
    let durability = match resolve_durability(durability_raw.as_deref()) {
        Ok(d) => d,
        Err(e) => {
            engine::log_stderr!(
                "wire-server: invalid {}: {e}",
                wire_server::durability_opt::FLAG
            );
            return ExitCode::FAILURE;
        }
    };

    // Issue #1065: `--durability` と同じく bind・ユーザーストア読込より前に
    // 決着させる（fail-closed）。未指定は `resolve_hnsw_scope(None)` が既定値
    // （`HnswScope::All`＝全テーブル HNSW。既存挙動とビット同一）を返す。
    let hnsw_scope = match resolve_hnsw_scope(hnsw_scope_raw.as_deref()) {
        Ok(scope) => scope,
        Err(e) => {
            engine::log_stderr!(
                "wire-server: invalid {}: {e}",
                wire_server::hnsw_scope_opt::FLAG
            );
            return ExitCode::FAILURE;
        }
    };

    // Issue #997: `--search-engine`／`--durability` と同じく bind・ユーザー
    // ストア読込より前に決着させる（fail-closed。受理不能な構成のまま
    // listen へ進む経路を作らない）。未指定は `dml_limits_opt::resolve` が
    // 既定値（`engine::sql::parser::DmlLimits::default`＝現行挙動の 1,000）を
    // 返す。
    let dml_limits = match wire_server::dml_limits_opt::resolve(
        max_dml_affected_rows_raw.as_deref(),
        max_insert_rows_raw.as_deref(),
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid DML row limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #1166: `--batch-max-files` を bind・ユーザーストア読込より前に
    // 解決する（fail-closed）。`BatchLimits::default()` が環境変数
    // `FANDHE_DB_BATCH_MAX_FILES`・既定を解決済みで、CLI 明示があれば上書きする
    // （CLI > 環境変数 > 既定）。この値を `with_batch_limits` と警告判定の両方へ
    // 渡し、engine の実効値と警告の判定値を一致させる。
    let batch_limits = match wire_server::dml_limits_opt::resolve_batch_limits(
        engine::batch_limits::BatchLimits::default(),
        batch_max_files_raw.as_deref(),
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid batch limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // 改名前の環境変数 `VECTOR_DB_BATCH_MAX_*` は読まれない（既定の上限に戻り、
    // より厳しい側＝fail-closed へ倒れる）ため、設定されていれば移行を促す警告を
    // 1 変数 1 行で出す。起動は止めず、警告に設定値は含めない。
    for (old, new) in engine::batch_limits::legacy_batch_env_vars_set() {
        engine::log_stderr!("warning: {old} is no longer read; use {new}");
    }

    // Issue #1548・#4551: スキーマ定義系の上限（列数・配列要素数・ENUM ラベル数・オブジェクト数）を bind・
    // ユーザーストア読込より前に解決する（fail-closed。範囲外・非数値は listen へ
    // 進まず起動エラー）。未指定は `SchemaLimits::default()`＝ハード上限＝現行挙動。
    let schema_limits = match wire_server::schema_limits_opt::resolve(
        wire_server::schema_limits_opt::SchemaLimitsRawFlags {
            max_table_columns: max_table_columns_raw.as_deref(),
            max_array_elements: max_array_elements_raw.as_deref(),
            max_enum_labels: max_enum_labels_raw.as_deref(),
            max_catalog_objects_per_tenant: max_catalog_objects_per_tenant_raw.as_deref(),
            max_public_catalog_objects: max_public_catalog_objects_raw.as_deref(),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid schema limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #1549: 1 文あたりの総走査行数上限を bind・ユーザーストア読込より前に解決する
    // （fail-closed。範囲外・非数値は listen へ進まず起動エラー）。未指定は
    // `ScanLimits::default()`＝ハード上限＝現行挙動。
    let scan_limits = match wire_server::scan_limits_opt::resolve(max_scanned_rows_raw.as_deref()) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid scan limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #1550: `GROUP BY` の列数・グループ数上限を bind・ユーザーストア読込より前に
    // 解決する（fail-closed。範囲外・非数値は listen へ進まず起動エラー）。未指定は
    // `GroupByLimits::default()`＝ハード上限＝現行挙動。
    let group_by_limits = match wire_server::group_by_limits_opt::resolve(
        wire_server::group_by_limits_opt::GroupByLimitsRawFlags {
            max_group_by_columns: max_group_by_columns_raw.as_deref(),
            max_groups: max_groups_raw.as_deref(),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid group by limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #1683: 一時表のセッションあたり件数・総バイト数上限を bind・ユーザーストア読込より
    // 前に解決する（fail-closed。範囲外・非数値は listen へ進まず起動エラー）。未指定は
    // `TempTableLimits::default()`＝ハード上限＝現行挙動。
    let temp_table_limits = match wire_server::temp_table_limits_opt::resolve(
        wire_server::temp_table_limits_opt::TempTableLimitsRawFlags {
            max_temp_tables: max_temp_tables_raw.as_deref(),
            max_temp_bytes: max_temp_bytes_raw.as_deref(),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid temp table limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #1922: UDF 件数上限を bind・ユーザーストア読込より前に解決する（fail-closed）。
    // 未指定は `FunctionLimits::default()`＝ハード上限＝現行挙動。
    let function_limits =
        match wire_server::function_limits_opt::resolve(max_functions_raw.as_deref()) {
            Ok(limits) => limits,
            Err(e) => {
                engine::log_stderr!("wire-server: invalid function limit configuration: {e}");
                return ExitCode::FAILURE;
            }
        };

    // Issue #2184: jsonpath 評価のステップ数・再帰深さ上限を bind・ユーザーストア読込より
    // 前に解決する（fail-closed。範囲外・非数値は listen へ進まず起動エラー）。未指定は
    // `JsonPathLimits::default()`＝ハード上限。
    let jsonpath_limits = match wire_server::jsonpath_limits_opt::resolve(
        wire_server::jsonpath_limits_opt::JsonPathLimitsRawFlags {
            max_steps: max_jsonpath_steps_raw.as_deref(),
            max_depth: max_jsonpath_depth_raw.as_deref(),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid jsonpath limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #1786: 正規表現マッチャのパターン長・入力長・コンパイル後サイズ上限を bind・
    // ユーザーストア読込より前に解決する（fail-closed。範囲外・非数値は listen へ進まず起動
    // エラー）。未指定は `RegexLimits::default()`＝ハード上限。
    let regex_limits = match wire_server::regex_limits_opt::resolve(
        wire_server::regex_limits_opt::RegexLimitsRawFlags {
            max_pattern_len: max_regex_pattern_len_raw.as_deref(),
            max_input_len: max_regex_input_len_raw.as_deref(),
            max_compiled_size: max_regex_compiled_size_raw.as_deref(),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid regex limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #2115: 全文検索クエリの項数・前方一致展開数の上限を bind・ユーザーストア読込より前に
    // 解決する（fail-closed。範囲外・非数値は listen へ進まず起動エラー）。未指定は
    // `TextQueryLimits::default()`＝ハード上限。
    let text_query_limits = match wire_server::text_query_limits_opt::resolve(
        wire_server::text_query_limits_opt::TextQueryLimitsRawFlags {
            max_terms: max_text_query_terms_raw.as_deref(),
            max_prefix_expansions: max_text_query_prefix_expansions_raw.as_deref(),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid text query limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #2027: SPARSEVEC の非ゼロ数上限を bind・ユーザーストア読込より前に解決する
    // （fail-closed。範囲外・非数値は listen へ進まず起動エラー）。未指定は
    // `SparseVecLimits::default()`＝ハード上限。
    let sparsevec_limits = match wire_server::sparsevec_limits_opt::resolve(
        wire_server::sparsevec_limits_opt::SparseVecLimitsRawFlags {
            max_nnz: max_sparsevec_nnz_raw.as_deref(),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid sparsevec limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #2125: ts_headline の出力バイト長・断片数の上限を bind・ユーザーストア読込より前に
    // 解決する（fail-closed。範囲外・非数値は listen へ進まず起動エラー）。未指定は
    // `HeadlineLimits::default()`＝ハード上限。
    let headline_limits = match wire_server::headline_limits_opt::resolve(
        wire_server::headline_limits_opt::HeadlineLimitsRawFlags {
            max_bytes: max_ts_headline_bytes_raw.as_deref(),
            max_fragments: max_ts_headline_fragments_raw.as_deref(),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid ts_headline limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #2130（SEARCH-16 ポインタ）: ストップワード・同義語のファイルを bind・ユーザーストア
    // 読込より前に読み、検証する（fail-closed。不正・上限超過・読めないファイルは listen へ
    // 進まず起動エラー）。未指定は恒等＝従来どおりのトークン化。
    let text_analysis = match wire_server::text_analysis_opt::resolve(
        wire_server::text_analysis_opt::TextAnalysisRawFlags {
            stopwords: stopwords_file_raw.as_deref(),
            synonyms: synonyms_file_raw.as_deref(),
            english_stemmer: english_stemmer_raw,
        },
    ) {
        Ok(a) => a,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid text analysis configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #2142（SEARCH-15 ポインタ）: リランカーの方式・窓幅を bind・ユーザーストア読込より
    // 前に解決する（fail-closed。語彙外・未対応・範囲外・`off` のままの窓幅指定は listen へ
    // 進まず起動エラー）。未指定は off＝従来経路。
    let rerank_settings =
        match wire_server::rerank_opt::resolve(wire_server::rerank_opt::RerankRawFlags {
            reranker: reranker_raw.as_deref(),
            window: rerank_window_raw.as_deref(),
            model: rerank_model_raw.as_deref(),
            tokenizer: rerank_tokenizer_raw.as_deref(),
            timeout_ms: rerank_timeout_raw.as_deref(),
            mmr_lambda: rerank_mmr_lambda_raw.as_deref(),
        }) {
            Ok(s) => s,
            Err(e) => {
                engine::log_stderr!("wire-server: invalid rerank configuration: {e}");
                return ExitCode::FAILURE;
            }
        };

    // Issue #1552: サブクエリ深さ・実行回数・CTE 定義数・CTE 連鎖深さの上限を bind・
    // ユーザーストア読込より前に解決する（fail-closed。範囲外・非数値は listen へ進まず
    // 起動エラー）。未指定は `NestingLimits::default()`＝ハード上限＝現行挙動。
    let nesting_limits = match wire_server::nesting_limits_opt::resolve(
        wire_server::nesting_limits_opt::NestingLimitsRawFlags {
            max_subquery_depth: max_subquery_depth_raw.as_deref(),
            max_subquery_executions: max_subquery_executions_raw.as_deref(),
            max_cte_definitions: max_cte_definitions_raw.as_deref(),
            max_cte_nesting_depth: max_cte_nesting_depth_raw.as_deref(),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid nesting limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #1900: 窓キー数上限を bind・ユーザーストア読込より前に解決する（fail-closed）。
    // 未指定は `WindowLimits::default()`＝ハード上限＝現行挙動。
    let window_limits = match wire_server::window_limits_opt::resolve(
        wire_server::window_limits_opt::WindowLimitsRawFlags {
            max_window_keys: max_window_keys_raw.as_deref(),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid window limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #1727: トリガの入れ子深さ上限を bind・ユーザーストア読込より前に解決する
    // （fail-closed）。未指定は `TriggerLimits::default()`＝ハード上限 16。
    let trigger_limits = match wire_server::trigger_limits_opt::resolve(
        wire_server::trigger_limits_opt::TriggerLimitsRawFlags {
            max_trigger_depth: max_trigger_depth_raw.as_deref(),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid trigger limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #1551: JOIN のリレーション数・入出力行数上限を bind・ユーザーストア読込より前に
    // 解決する（fail-closed）。未指定は `JoinSizeLimits::default()`＝ハード上限＝現行挙動。
    let join_limits = match wire_server::join_limits_opt::resolve(
        wire_server::join_limits_opt::JoinLimitsRawFlags {
            max_relations: max_join_relations_raw.as_deref(),
            max_input_rows: max_join_input_rows_raw.as_deref(),
            max_output_rows: max_join_output_rows_raw.as_deref(),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid join limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #1847: 相関サブクエリの再評価回数上限を bind・ユーザーストア読込より前に解決する
    // （fail-closed）。未指定は `CorrelatedLimits::default()`＝ハード上限＝現行挙動。
    let correlated_limits = match wire_server::correlated_limits_opt::resolve(
        max_correlated_reevaluations_raw.as_deref(),
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid correlated limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #1871: 再帰 CTE の反復回数・累積行数上限を bind・ユーザーストア読込より前に
    // 解決する（fail-closed）。未指定は `RecursiveCteLimits::default()`＝ハード上限＝現行挙動。
    let recursive_cte_limits = match wire_server::recursive_cte_limits_opt::resolve(
        wire_server::recursive_cte_limits_opt::RecursiveCteLimitsRawFlags {
            max_iterations: max_recursive_cte_iterations_raw.as_deref(),
            max_rows: max_recursive_cte_rows_raw.as_deref(),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid recursive CTE limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #2225: PL/pgSQL の実行上限を bind・ユーザーストア読込より前に解決する（fail-closed）。
    // 未指定は `PlpgsqlLimits::default()`＝ハード上限＝現行挙動。
    let plpgsql_limits = match wire_server::plpgsql_limits_opt::resolve(
        wire_server::plpgsql_limits_opt::PlpgsqlLimitsRawFlags {
            max_statements: plpgsql_limits_raw.first().and_then(|v| v.as_deref()),
            max_loop_iterations: plpgsql_limits_raw.get(1).and_then(|v| v.as_deref()),
            max_nesting_depth: plpgsql_limits_raw.get(2).and_then(|v| v.as_deref()),
            max_body_bytes: plpgsql_limits_raw.get(3).and_then(|v| v.as_deref()),
            max_call_depth: plpgsql_limits_raw.get(4).and_then(|v| v.as_deref()),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid PL/pgSQL limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #1927: WASM UDF サンドボックスの上限を bind・ユーザーストア読込より前に解決する
    // （fail-closed）。未指定は `SandboxLimits::default()`＝ハード上限＝現行挙動。
    let wasm_limits = match wire_server::wasm_limits_opt::resolve(
        wire_server::wasm_limits_opt::WasmLimitsRawFlags {
            max_memory_bytes: wasm_limits_raw.first().and_then(|v| v.as_deref()),
            max_call_duration_ms: wasm_limits_raw.get(1).and_then(|v| v.as_deref()),
            max_fuel: wasm_limits_raw.get(2).and_then(|v| v.as_deref()),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid WASM sandbox limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #1555: 明示 `LIMIT` の範囲上限を bind・ユーザーストア読込より前に解決する
    // （fail-closed）。未指定は `ResultLimits::default()`＝従来の 10,000＝現行挙動。
    let result_limits =
        match wire_server::result_limits_opt::resolve(max_result_rows_raw.as_deref()) {
            Ok(limits) => limits,
            Err(e) => {
                engine::log_stderr!("wire-server: invalid result limit configuration: {e}");
                return ExitCode::FAILURE;
            }
        };

    // Issue #2454: 読み取りタイムアウト・最大接続数・prepared statement 件数上限を
    // bind・ユーザーストア読込より前に解決する（fail-closed）。未指定は現行の既定値
    // （`ConnectionLimits::default()`）。書き込みロック待機（SQL-46）とは独立。
    let connection_limits = match wire_server::connection_limits_opt::resolve(
        wire_server::connection_limits_opt::ConnectionLimitsRawFlags {
            read_timeout_secs: read_timeout_secs_raw.as_deref(),
            max_connections: max_connections_raw.as_deref(),
            max_prepared_statements: max_prepared_statements_raw.as_deref(),
        },
    ) {
        Ok(l) => l,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid connection limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #1554: 書き込みロック待機上限を bind・ユーザーストア読込より前に解決する
    // （fail-closed）。未指定は `DEFAULT_WRITE_LOCK_WAIT`＝現行挙動。
    let write_lock_wait =
        match wire_server::write_lock_wait_opt::resolve(write_lock_wait_raw.as_deref()) {
            Ok(wait) => wait,
            Err(e) => {
                engine::log_stderr!("wire-server: invalid write lock wait configuration: {e}");
                return ExitCode::FAILURE;
            }
        };

    // Issue #1954: `statement_timeout` の既定値を bind・ユーザーストア読込より前に解決する
    // （fail-closed）。未指定は 0（無効）＝現行挙動。
    let default_statement_timeout =
        match wire_server::statement_timeout_opt::resolve(statement_timeout_raw.as_deref()) {
            Ok(d) => d,
            Err(e) => {
                engine::log_stderr!("wire-server: invalid statement timeout configuration: {e}");
                return ExitCode::FAILURE;
            }
        };

    // Issue #1553: 明示トランザクションの最大持続時間・最大文数を bind・ユーザーストア読込より
    // 前に解決する（fail-closed）。未指定は `TransactionLimits::default()`＝現行挙動。
    let transaction_limits = match wire_server::transaction_limits_opt::resolve(
        wire_server::transaction_limits_opt::TransactionLimitsRawFlags {
            max_duration_ms: max_transaction_duration_ms_raw.as_deref(),
            max_statements: max_transaction_statements_raw.as_deref(),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid transaction limit configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #1128・#1129: 分割実行 DML の設定（チャンク幅・走査予算・writer 保持時間・
    // チャンク間隔・1 回の実行の時間上限（Issue #2073）・同時実行数・中断記録数の上限）を
    // bind・ユーザーストア読込より前に解決する（fail-closed。範囲外・非数値は
    // listen へ進まず起動エラー）。環境変数は設けない（ADR §15.2）。
    let partitioned_dml_limits = match wire_server::dml_limits_opt::resolve_partitioned_dml_limits(
        engine::sql::parser::PartitionedDmlLimits::default(),
        wire_server::dml_limits_opt::PartitionedDmlRawFlags {
            chunk_rows: partitioned_chunk_rows_raw.as_deref(),
            scan_budget: partitioned_scan_budget_raw.as_deref(),
            max_hold_ms: partitioned_max_hold_ms_raw.as_deref(),
            chunk_interval_ms: partitioned_chunk_interval_ms_raw.as_deref(),
            max_run_ms: partitioned_max_run_ms_raw.as_deref(),
            max_jobs_per_tenant: partitioned_max_jobs_per_tenant_raw.as_deref(),
            max_jobs: partitioned_max_jobs_raw.as_deref(),
            max_interrupted_records: partitioned_max_interrupted_raw.as_deref(),
        },
    ) {
        Ok(limits) => limits,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid partitioned DML configuration: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Issue #705（テスト専用・feature `fault-injection` 限定）: `--search-engine`
    // と同じく bind・ユーザーストア読込より前に確定させる（fail-closed。
    // 不正な構成のまま listen へ進む経路を作らない）。`arm` 自体は listen
    // 直前（`guarded.bind()` 成功後）まで遅延する。
    #[cfg(feature = "fault-injection")]
    let fault_kind = match fault_inject_raw.as_deref() {
        None => None,
        Some(raw) => match wire_server::fault_injection::parse(raw) {
            Ok(kind) => Some(kind),
            Err(e) => {
                engine::log_stderr!(
                    "wire-server: invalid {}: {e}",
                    wire_server::fault_injection::FLAG
                );
                return ExitCode::FAILURE;
            }
        },
    };

    // Issue #734: `--search-engine` と同じく bind・ユーザーストア読込より前に
    // 決着させる（fail-closed。受理不能な構成のまま listen へ進む経路を
    // 作らない）。
    let surface = match resolve_surface(surface_raw.as_deref()) {
        Ok(s) => s,
        Err(e) => {
            engine::log_stderr!("wire-server: invalid {}: {e}", wire_server::surface::FLAG);
            return ExitCode::FAILURE;
        }
    };

    // Issue #940: `--search-engine`／`--durability` と同じく bind・ユーザー
    // ストア読込より前に決着させる（fail-closed。受理不能な構成のまま
    // listen へ進む経路を作らない）。未指定は `resolve_auth_method(None)` が
    // 既定値（`AuthMethod::Cleartext`）を返し、既存の cleartext フローと
    // ビット同一のまま不変。
    let auth_method = match resolve_auth_method(auth_method_raw.as_deref()) {
        Ok(m) => m,
        Err(e) => {
            engine::log_stderr!(
                "wire-server: invalid {}: {e}",
                wire_server::auth_method_opt::FLAG
            );
            return ExitCode::FAILURE;
        }
    };
    // NoSQL 表層（`POST /v1/session`。TASK-174・HTTP-6）は `auth::verify`
    // （Argon2id）を直接呼ぶ別経路であり、SASL のような往復を持たない
    // （HTTP-10 が別方式の新設を禁じているため対応しない）。`scram-sha-256`
    // モードでは SQL 表層の cleartext PasswordMessage 自体を受け付けなくなる
    // ため、この組合せを起動時に fail-closed で拒否する。
    if auth_method == wire_server::auth::AuthMethod::ScramSha256
        && surface == wire_server::surface::Surface::Nosql
    {
        engine::log_stderr!(
            "wire-server: {} scram-sha-256 cannot be combined with {} nosql (NoSQL surface has no SASL flow; see HTTP-10)",
            wire_server::auth_method_opt::FLAG,
            wire_server::surface::FLAG
        );
        return ExitCode::FAILURE;
    }

    // Issue #940 P0 是正: `--scram-mock-key-file` は `scram-sha-256` 選択時
    // のみ意味を持つ注入点であり、他フラグ（`--hnsw-*` が `--search-engine`
    // を要求するのと同じ設計）と同様に組合せ不正を fail-closed で拒否する。
    match (
        auth_method == wire_server::auth::AuthMethod::ScramSha256,
        scram_mock_key_file_raw.is_some(),
    ) {
        (true, false) => {
            engine::log_stderr!(
                "wire-server: {} <path> is required when {} scram-sha-256 is selected \
                 (fail-closed: a user-store-independent secret prevents the mock salt for \
                 unknown users from acting as a user-existence oracle across store updates)",
                wire_server::auth_method_opt::SCRAM_MOCK_KEY_FILE_FLAG,
                wire_server::auth_method_opt::FLAG
            );
            return ExitCode::FAILURE;
        }
        (false, true) => {
            engine::log_stderr!(
                "wire-server: {} requires {} scram-sha-256",
                wire_server::auth_method_opt::SCRAM_MOCK_KEY_FILE_FLAG,
                wire_server::auth_method_opt::FLAG
            );
            return ExitCode::FAILURE;
        }
        _ => {}
    }

    // Issue #967: `--tls-cert`／`--tls-key`／`--tls-mode` の組合せ検証は
    // `resolve_tls_options` に一本化する（`resolve_search_engine` と同じ
    // 「純関数へ切り出して単体テストできるようにする」流儀）。片方のみの
    // 指定・`--tls-mode` 単独指定・不正な語彙値はいずれも fail-closed で
    // 起動エラー（D3・D4）。
    let tls_options = match resolve_tls_options(
        tls_cert_raw.as_deref(),
        tls_key_raw.as_deref(),
        tls_mode_raw.as_deref(),
        tls_scram_channel_binding_raw.as_deref(),
    ) {
        Ok(opt) => opt,
        Err(e) => {
            engine::log_stderr!("wire-server: {e}");
            return ExitCode::FAILURE;
        }
    };
    // 旧 D5（NoSQL 表層は TLS 未結線として起動を拒否）は Issue #968 で置き換え
    // 済み: `--surface nosql` も `--tls-cert`／`--tls-key`／`--tls-mode` を
    // SQL 表層と同じ意味で受理し、HTTP リスナーを HTTPS として終端する
    // （`http::listener::accept_loop_with_router_tls`。詳細は
    // `docs/design/tls-wire-connection.md`「HTTPS 表層（#968）」節）。
    // `--auth-method scram-sha-256 × nosql`（SASL 往復を持たないため別方式の
    // 新設を禁じる HTTP-10 により対応しない）とは独立の判断であり、上の
    // 拒否は変更しない。

    let Some(users_path) = users_path else {
        engine::log_stderr!(
            "wire-server: --users <path> is required (fail-closed: no anonymous login)"
        );
        return ExitCode::FAILURE;
    };
    let Some(db_path) = db_path else {
        engine::log_stderr!(
            "wire-server: --db <path> is required (fail-closed: no implicit anonymous/volatile database)"
        );
        return ExitCode::FAILURE;
    };

    // Issue #3094: 起動時の掃除（`--change-log-archive-dir`）が消す予約名の形式のファイルを、永続ファイル・
    // 入力ファイルとして受け取らない（新規・既存を問わず終了コード 2。シンボリックリンクの実体も検査する）。
    // 同じ集合は掃除の保護対象にも渡す（開いている DB を消さない多層防御）。
    let protected_inputs: Vec<&std::path::Path> = [
        Some(db_path.as_path()),
        Some(users_path.as_path()),
        tls_cert_raw.as_deref(),
        tls_key_raw.as_deref(),
        scram_mock_key_file_raw.as_deref(),
        stopwords_file_raw.as_deref(),
        synonyms_file_raw.as_deref(),
        rerank_model_raw.as_deref(),
        rerank_tokenizer_raw.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect();
    for p in &protected_inputs {
        if let Err(msg) =
            wire_server::backup_opt::reject_reserved_name("--db and other file flags", p)
        {
            engine::log_stderr!("wire-server: {msg}");
            return ExitCode::from(wire_server::backup_opt::EXIT_USAGE);
        }
    }

    // Issue #967: 証明書・鍵の読み込みは `--users`／`--db` 必須チェックの後・
    // `GuardedBindAddrs::resolve` の前に行う（受理不能な TLS 構成のまま
    // bind 検証・listen へ進む経路を作らない。fail-closed）。読み込み・検証
    // 失敗時のエラーメッセージは `TlsConfigLoadError` の内容非依存な
    // `Display` に委譲するため、鍵・証明書のバイト列・長さは出力されない。
    let tls_config = match &tls_options {
        None => None,
        Some((cert, key, _mode, scram_channel_binding)) => {
            match wire_server::tls_opt::load_server_config_arc_with_options(
                cert,
                key,
                *scram_channel_binding,
            ) {
                Ok(cfg) => {
                    // 読み込み・証明書/鍵の整合性検査を通った
                    // 構成でも、`enable` と RFC 5929 が定義するハッシュを
                    // 持たない署名アルゴリズムの葉証明書（Ed25519 など）の
                    // 組合せは libpq と相互運用できないため、bind 検証・
                    // listen へ進む前にここで拒否する（fail-closed）。
                    // ただし本チェックは SQL 表層の SASL（SCRAM-SHA-256-PLUS）
                    // 提示可否に対する落とし穴の是正であり、NoSQL 表層は
                    // SASL 往復自体を持たないため `enable` は無条件で no-op
                    // として受理する契約（H5・Issue #968。
                    // docs/design/implementation-status.md「NoSQL 表層…H5」）。
                    // ここで surface を分岐しないと、Ed25519 葉証明書を使う
                    // 既存の nosql 構成が `enable` 指定だけで起動不能になり、
                    // H5 の契約を破る。
                    // fail-closed の既定は「チェックを実行する」側とし、
                    // SASL 往復を持たないと分かっている nosql の場合のみ
                    // 明示的に除外する（`!= Nosql` であって `== Sql` ではない。
                    // 将来 `Surface` に variant が増えても黙って未検査へ
                    // 倒さないため）。
                    if surface != wire_server::surface::Surface::Nosql {
                        if let Err(e) = wire_server::tls_opt::check_scram_channel_binding(
                            &cfg,
                            *scram_channel_binding,
                        ) {
                            engine::log_stderr!("wire-server: {e}");
                            return ExitCode::FAILURE;
                        }
                    }
                    Some(cfg)
                }
                Err(e) => {
                    engine::log_stderr!("wire-server: failed to load TLS configuration: {e}");
                    return ExitCode::FAILURE;
                }
            }
        }
    };

    // 通信路の保護状態は TLS opt-in の有無・`--tls-mode` によって決まる
    // （Issue #967。TLS 未指定は従来どおり `Cleartext`）。bind の検証を
    // ユーザーストア読込より前に行うことで、ユーザーストアの内容に関わらず
    // bind 先が拒否対象であれば即座に終了できる（fail-closed を早期に
    // 確定させる）。
    let transport_security = match tls_options.as_ref().map(|(_, _, mode, _)| *mode) {
        None => TransportSecurity::Cleartext,
        Some(wire_server::tls_opt::TlsMode::Require) => TransportSecurity::TlsRequired,
        Some(wire_server::tls_opt::TlsMode::Allow) => TransportSecurity::TlsOptional,
        // `TlsMode` は `#[non_exhaustive]`（将来 variant 追加時に下流の
        // exhaustive match を破壊しないため）。現時点で他 variant は存在
        // せず構造的に到達しないが、fail-closed に起動拒否へ倒す
        // （黙って `Cleartext` 等へ読み替えない）。
        Some(_) => {
            engine::log_stderr!("wire-server: unsupported TLS mode");
            return ExitCode::FAILURE;
        }
    };
    let guarded = match GuardedBindAddrs::resolve(&bind_addr, transport_security) {
        Ok(g) => g,
        Err(e) => {
            engine::log_stderr!("wire-server: {e}");
            // D1: `--tls-mode allow` を選んだ場合のみ、`require` へ切り替える
            // ことで非ループバック bind が受理されうる旨を補足する（`allow`
            // は平文接続を受理する以上、通信路保護の観点で `require` へ
            // 切り替えない限り非ループバックへは出せないため）。
            if transport_security == TransportSecurity::TlsOptional {
                engine::log_stderr!(
                    "wire-server: hint: {} allow accepts plaintext connections; use {} require \
                     for non-loopback binds (WIRE-9)",
                    wire_server::tls_opt::MODE_FLAG,
                    wire_server::tls_opt::MODE_FLAG
                );
            }
            return ExitCode::FAILURE;
        }
    };

    let store = match UserStore::load_from_file(&users_path) {
        Ok(s) => s,
        Err(e) => {
            engine::log_stderr!("wire-server: failed to load user store: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Issue #940: `scram-sha-256` モードでは全レコードが SCRAM 検証子を持つ
    // ことを起動時に要求する（fail-closed。検証子を欠くレコードは Argon2id
    // 照合が使えず恒久的にログイン不能になるだけでなく、モック相当の扱いに
    // なりタイミング対称性が崩れるのを未然に防ぐ）。
    //
    // Issue #940 P0 是正: モック鍵導出用の秘密は `--scram-mock-key-file` から
    // 読む（ユーザーストアの内容から独立させるため。上の組合せ検証により
    // `ScramSha256` のときは必ず `Some` が入っている）。ファイルが短すぎる
    // 場合はエントロピー不足として fail-closed に拒否する。
    let store = if auth_method == wire_server::auth::AuthMethod::ScramSha256 {
        let Some(mock_key_path) = scram_mock_key_file_raw.as_deref() else {
            engine::log_stderr!(
                "wire-server: {} <path> is required when {} scram-sha-256 is selected",
                wire_server::auth_method_opt::SCRAM_MOCK_KEY_FILE_FLAG,
                wire_server::auth_method_opt::FLAG
            );
            return ExitCode::FAILURE;
        };
        // PR #1006 P1 是正: ファイルサイズを検証してから読む（fail-closed）。
        // メタデータで通常ファイルであることを確認したうえで、
        // `Read::take` により `SCRAM_MOCK_KEY_FILE_MAX_LEN + 1` バイトまで
        // しか読まない。メタデータの `len()` は `/dev/zero` のような
        // 特殊ファイルでは信用できないため、事前チェックに加えて
        // 読み込み自体も固定上限で打ち切る二重の防御とする。
        let mock_key_secret = match std::fs::metadata(mock_key_path) {
            Ok(meta) if !meta.is_file() => {
                engine::log_stderr!(
                    "wire-server: {} {mock_key_path:?} is not a regular file",
                    wire_server::auth_method_opt::SCRAM_MOCK_KEY_FILE_FLAG
                );
                return ExitCode::FAILURE;
            }
            Ok(_) => match std::fs::File::open(mock_key_path) {
                Ok(file) => {
                    let max_len = wire_server::auth_method_opt::SCRAM_MOCK_KEY_FILE_MAX_LEN;
                    let mut buf = Vec::new();
                    match file
                        .take((max_len as u64).saturating_add(1))
                        .read_to_end(&mut buf)
                    {
                        Ok(_) if buf.len() > max_len => {
                            engine::log_stderr!(
                                "wire-server: {} {mock_key_path:?} exceeds the maximum allowed size ({max_len} bytes)",
                                wire_server::auth_method_opt::SCRAM_MOCK_KEY_FILE_FLAG
                            );
                            return ExitCode::FAILURE;
                        }
                        Ok(_) => buf,
                        Err(e) => {
                            engine::log_stderr!(
                                "wire-server: failed to read {} {mock_key_path:?}: {e}",
                                wire_server::auth_method_opt::SCRAM_MOCK_KEY_FILE_FLAG
                            );
                            return ExitCode::FAILURE;
                        }
                    }
                }
                Err(e) => {
                    engine::log_stderr!(
                        "wire-server: failed to read {} {mock_key_path:?}: {e}",
                        wire_server::auth_method_opt::SCRAM_MOCK_KEY_FILE_FLAG
                    );
                    return ExitCode::FAILURE;
                }
            },
            Err(e) => {
                engine::log_stderr!(
                    "wire-server: failed to read {} {mock_key_path:?}: {e}",
                    wire_server::auth_method_opt::SCRAM_MOCK_KEY_FILE_FLAG
                );
                return ExitCode::FAILURE;
            }
        };
        if mock_key_secret.len() < wire_server::auth_method_opt::SCRAM_MOCK_KEY_FILE_MIN_LEN {
            engine::log_stderr!(
                "wire-server: {} must contain at least {} bytes of secret material (got {})",
                wire_server::auth_method_opt::SCRAM_MOCK_KEY_FILE_FLAG,
                wire_server::auth_method_opt::SCRAM_MOCK_KEY_FILE_MIN_LEN,
                mock_key_secret.len()
            );
            return ExitCode::FAILURE;
        }
        // 検証子の必須検査はブートストラップの後（カタログが検証子を持つ行を許すため。Issue #2238）。
        store.require_scram_deferred(&mock_key_secret)
    } else {
        store
    };
    // Issue #902（SQL-23・TASK-203）: `--search-engine`／`--durability` と同じく
    // 起動後に変更できない構成値のため、bind・listen より前に確定させる
    // （fail-closed）。未指定は `ddl_allowed_users_raw == None` のままとなり、
    // `UserStore::with_ddl_allowed_users` を呼ばない（既定＝DDL 実行権限を
    // 持つユーザーが 0 人。`sql::ddl::require_ddl_permission` の既定拒否）。
    let store = match ddl_allowed_users_raw.as_deref() {
        None => store,
        Some(raw) => {
            let usernames = match wire_server::ddl_permission_opt::parse(raw) {
                Ok(u) => u,
                Err(e) => {
                    engine::log_stderr!(
                        "wire-server: invalid {}: {e}",
                        wire_server::ddl_permission_opt::FLAG
                    );
                    return ExitCode::FAILURE;
                }
            };
            match store.with_ddl_allowed_users(&usernames) {
                Ok(s) => s,
                Err(e) => {
                    engine::log_stderr!("wire-server: {e}");
                    return ExitCode::FAILURE;
                }
            }
        }
    };
    let store = Arc::new(store);

    // engine（永続化 + SQL 表層）を起動する。ユーザーストア読込に続けて bind 前に
    // 開くことで、DB を開けない状態のまま listen してしまう経路を避ける
    // （fail-closed。TASK-73・WIRE-1）。
    //
    // Issue #656・#850: `search_engine_kind`（`None`＝未指定／`default`）と
    // `durability`（既定＝`WriteDurability::Immediate`）の組合せに応じて
    // 4 分岐で構築する（詳細は [`open_engine_core`] のドキュメント参照）。
    // 両方が既定のときは従来どおり `EngineCore::open` をそのまま呼ぶため、
    // エラー型・メッセージまで既存経路とビット同一に保たれる。
    //
    // Issue #3069（RECOVER-14 ポインタ）: `--change-log` 指定時は `Storage` を開いて変更ログを有効にしてから
    // 構築する（[`open_engine_core_with_change_log`]）。未指定でも、一度有効にした DB は書き込むと LSN が
    // 欠落するため、起動を拒否する（fail-closed。無効の DB の経路は従来とビット同一）。
    let opened = if change_log {
        // 未アーカイブ量の上限（Issue #3091）はアーカイブ先を指定した起動だけに適用する（既定値の理由は
        // `change_log_opt::DEFAULT_MAX_UNARCHIVED_BYTES`）。
        let unarchived_limit =
            change_log_archive
                .as_ref()
                .map_or(engine::storage::UnarchivedLimit::default(), |a| {
                    engine::storage::UnarchivedLimit {
                        max_records: a.max_unarchived_records,
                        max_bytes: a.max_unarchived_bytes,
                    }
                });
        open_engine_core_with_change_log(&db_path, durability, search_engine_kind, unarchived_limit)
    } else {
        open_engine_core(&db_path, durability, search_engine_kind)
    };
    let mut core = match opened {
        Ok(c) => c,
        Err(e) => {
            engine::log_stderr!("wire-server: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Issue #2175: 読み取りレプリカとして構成する（ベースでなければ起動を拒否。以後の利用者経路の書き込みは
    // すべて `25006`）。レプリカのベースは「変更ログを一度有効にして、有効にしないまま開いた」状態なので、
    // 下の `change_log_required` による起動拒否はこのモードでは適用しない。
    if replica_opts.is_some() {
        core = match core.with_read_replica() {
            Ok(c) => c,
            Err(_) => {
                engine::log_stderr!(
                    "wire-server: replica: the database is not a replica base (restore a backup first)"
                );
                return ExitCode::FAILURE;
            }
        };
    }
    // Issue #4459: OID の払い出しが停止中のまま起動したことを、どの構成でも 1 行だけ警告する（起動可否は変えない）。
    if let Some(w) = wire_server::oid_floor_opt::startup_warning(&core) {
        engine::log_stderr!("{w}");
    }
    if !change_log && replica_opts.is_none() && core.change_log_required() {
        engine::log_stderr!(
            "wire-server: {}",
            wire_server::change_log_opt::REQUIRED_MESSAGE
        );
        return ExitCode::FAILURE;
    }
    if change_log {
        engine::log_stderr!(
            "wire-server: {}",
            wire_server::change_log_opt::ENABLED_MESSAGE
        );
    }
    // WIRE-18・Issue #2233: カタログのロールのログイン名対応表を後追いで登録する（#1962 以降に作られた
    // 既存のロールを SCRAM 認証の対象にする。冪等）。失敗したら listen せず起動を拒否する（fail-closed。
    // 対応表が不整合のままログイン可否を決めない）。エラーは固定文言で、識別子・テナントを含まない。
    // 読み取りレプリカは DB へ書かない（ログイン名の対応表・ブートストラップはプライマリ側で作られ複製される）。
    if replica_opts.is_none() && core.sync_login_names().is_err() {
        engine::log_stderr!("wire-server: failed to synchronize role login names");
        return ExitCode::FAILURE;
    }
    // SQL-39 (3)(5)・Issue #2238: `--users` ファイルは初期ブートストラップ専用。ロールが無いテナントでだけ
    // ファイルの行から初期ロールを作り（既存ロールのあるテナントはマーカーだけを補う）、以後の認証・
    // 権限はカタログを正とする。`--ddl-allowed-users` の適用後（上）に呼ぶ。失敗したらカタログへ何も
    // 書かれていないので listen せず起動を拒否する（fail-closed。固定文言で、資格情報・テナントを含めない）。
    let bootstrap_result = if replica_opts.is_some() {
        engine::log_stderr!("wire-server: users file bootstrap skipped on read replica");
        Ok(wire_server::auth::bootstrap::BootstrapSummary::default())
    } else {
        wire_server::auth::bootstrap::bootstrap_users_file(&store, &core)
    };
    match bootstrap_result {
        Ok(summary) => {
            if summary.tenants_bootstrapped + summary.tenants_adopted > 0 {
                engine::log_stderr!(
                    "wire-server: users file bootstrapped {} tenant(s) and adopted {} existing tenant(s)",
                    summary.tenants_bootstrapped,
                    summary.tenants_adopted
                );
            }
            for w in &summary.warnings {
                engine::log_stderr!("{w}");
            }
        }
        Err(e) => {
            engine::log_stderr!("wire-server: users file bootstrap failed: {e}");
            return ExitCode::FAILURE;
        }
    }
    // Issue #4384: 共有の `public` の OID の払い出し方式が無い構成ではカタログを有効にしない。
    // 判定は構成だけで決まるため、プライマリ・レプリカの両方で listen の前に 1 回だけ警告する。
    if let Some(w) = wire_server::system_catalog_opt::system_catalog_startup_warning(&core) {
        engine::log_stderr!("{w}");
    }
    // Issue #4380: 台帳の結線より前に作られたオブジェクトへ OID を後付けする（冪等）。初期ロールを作る
    // ブートストラップの後、listen の前に 1 回だけ走る。読み取りレプリカは書かない（複製で届く）。
    // 失敗したら listen せず起動を拒否する（fail-closed）。出力は件数だけで、テナント・OID を含まない。
    if replica_opts.is_none() {
        match core.assign_missing_object_identifiers() {
            // 停止中の警告は上の `startup_warning` で出済み（ここでは重ねて出さない）。
            Ok(summary) if summary.suspended => {}
            Ok(summary) => {
                if summary.assigned > 0 {
                    engine::log_stderr!(
                        "wire-server: assigned {} object identifier(s) to existing objects",
                        summary.assigned
                    );
                }
                if summary.skipped_tenants > 0 {
                    engine::log_stderr!(
                        "wire-server: object identifier assignment skipped {} tenant(s)",
                        summary.skipped_tenants
                    );
                }
            }
            Err(_) => {
                engine::log_stderr!(
                    "wire-server: failed to assign object identifiers to existing objects"
                );
                return ExitCode::FAILURE;
            }
        }
    }
    if auth_method == wire_server::auth::AuthMethod::ScramSha256 {
        match store.ensure_scram_ready(&core) {
            Ok(warnings) => {
                for w in &warnings {
                    engine::log_stderr!("{w}");
                }
            }
            Err(e) => {
                engine::log_stderr!("wire-server: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    // TASK-117（PLAN-9）: opt-in 注入。未指定（既定）では `query_planner`/
    // `embedder` とも未設定のままとなり、`USING PLAN` は従来どおり
    // `CoreError::QueryPlannerUnavailable`/`EmbedderUnavailable`
    // （wire 応答は `XX000`・固定の一般化メッセージ。`SqlSurfaceError::Internal`
    // 経由）で fail-closed 拒否される。
    if let Some(embedder) = embedder {
        core = core.with_embedder(embedder);
    }
    if let Some(query_planner) = query_planner {
        core = core.with_query_planner(query_planner);
    }
    // Issue #997: 未指定でも常に呼ぶ（`dml_limits` は `dml_limits_opt::resolve`
    // が既定値まで含めて解決済みのため、`embedder`／`query_planner` のような
    // `Option` 分岐は不要——`with_dml_limits` は `DmlLimits::default()` を渡しても
    // 既存挙動とビット同一）。
    core = core.with_dml_limits(dml_limits);
    // Issue #2245: 同期レプリケーション（`--replication-sync-standby` 指定時だけ）。テナント向けリスナーの
    // accept より前に 1 回だけ注入する。指定が無ければ調停役を作らず、既定の非同期の経路は変わらない。
    if let Some(sync) = replication.as_ref().and_then(|r| r.sync.clone()) {
        core = core.with_sync_commit(Arc::new(engine::storage::SyncCommitCoordinator::new(sync)));
    }
    // Issue #1548: 未指定でも常に呼ぶ（`schema_limits` は既定まで解決済み。既定は
    // ハード上限と同値で、未注入と挙動が同一）。
    core = core.with_schema_limits(schema_limits);
    // Issue #1549: 未指定でも常に呼ぶ（`scan_limits` は既定まで解決済み。既定は
    // ハード上限と同値で、未注入と挙動が同一）。
    core = core.with_scan_limits(scan_limits);
    // Issue #1550: 未指定でも常に呼ぶ（`group_by_limits` は既定まで解決済み。既定は
    // ハード上限と同値で、未注入と挙動が同一）。
    core = core.with_group_by_limits(group_by_limits);
    // Issue #1683: 未指定でも常に呼ぶ（`temp_table_limits` は既定まで解決済み。既定は
    // ハード上限と同値で、未注入と挙動が同一）。
    core = core.with_temp_table_limits(temp_table_limits);
    // Issue #1922: 未指定でも常に呼ぶ（既定はハード上限と同値で、未注入と挙動が同一）。
    core = core.with_function_limits(function_limits);
    // Issue #2184: 未指定でも常に呼ぶ（`jsonpath_limits` は既定まで解決済み。既定は
    // ハード上限と同値）。SQL 表層からの利用は Issue #2185 以降。
    core = core.with_jsonpath_limits(jsonpath_limits);
    // Issue #1786: 未指定でも常に呼ぶ（`regex_limits` は既定まで解決済み。既定は
    // ハード上限と同値）。SQL 表層からの利用は Issue #1787 以降。
    core = core.with_regex_limits(regex_limits);
    // Issue #2115: 未指定でも常に呼ぶ（既定はハード上限と同値）。SQL／NoSQL 表層からの
    // 読み出しは Issue #2116 以降。
    core = core.with_text_query_limits(text_query_limits);
    // Issue #2027: 未指定でも常に呼ぶ（`sparsevec_limits` は既定まで解決済み。既定は
    // ハード上限と同値で、未注入と挙動が同一）。
    core = core.with_sparsevec_limits(sparsevec_limits);
    // Issue #2125: 未指定でも常に呼ぶ（`headline_limits` は既定まで解決済み。既定は
    // ハード上限と同値で、未注入と挙動が同一）。
    core = core.with_headline_limits(headline_limits);
    // Issue #2130: 疎検索のストップワード・同義語（セッション・SQL からは変更できない）。
    core = core.with_text_analysis(text_analysis);
    // Issue #2142: リランカー（セッション・SQL・NoSQL からは変更できない）。未指定でも常に
    // 呼ぶ（既定は off で、未注入と挙動が同一）。
    core = core.with_rerank(rerank_settings);
    // Issue #1552: 未指定でも常に呼ぶ（`nesting_limits` は既定まで解決済み。既定は
    // ハード上限と同値で、未注入と挙動が同一）。
    core = core.with_nesting_limits(nesting_limits);
    // Issue #1900: 未指定でも常に呼ぶ（既定はハード上限と同値で、未注入と挙動が同一）。
    core = core.with_window_limits(window_limits);
    // Issue #1727: 未指定でも常に呼ぶ（既定はハード上限 16 で、未注入と挙動が同一）。
    core = core.with_trigger_limits(trigger_limits);
    // Issue #1551: 未指定でも常に呼ぶ（既定はハード上限と同値で、未注入と挙動が同一）。
    core = core.with_join_limits(join_limits);
    // Issue #1847: 未指定でも常に呼ぶ（既定はハード上限と同値で、未注入と挙動が同一）。
    core = core.with_correlated_limits(correlated_limits);
    // Issue #1871: 未指定でも常に呼ぶ（既定はハード上限と同値で、未注入と挙動が同一）。
    core = core.with_recursive_cte_limits(recursive_cte_limits);
    core = core.with_plpgsql_limits(plpgsql_limits);
    // Issue #1927: 未指定でも常に呼ぶ（既定はハード上限と同値で、未注入と挙動が同一）。
    core = core.with_wasm_limits(wasm_limits);
    // Issue #1555: 未指定でも常に呼ぶ（既定は従来の 10,000 と同値で、未注入と挙動が同一）。
    core = core.with_result_limits(result_limits);
    // Issue #1664（TABLE-42）: MATERIALIZED VIEW の初回実体化の対象文脈は、認証構成（ユーザー
    // ストア）のテナント集合から導出して 1 回だけ注入する（クライアントの申告値は使わない）。
    // 導出に失敗したら起動エラーにする（作成者の文脈だけへ黙って縮退する fail-open を作らない）。
    match store.materialization_contexts() {
        Ok(contexts) => core = core.with_materialization_contexts(contexts),
        Err(e) => {
            engine::log_stderr!("wire-server: failed to derive materialization contexts: {e}");
            return ExitCode::FAILURE;
        }
    }
    // Issue #1554: 未指定でも常に呼ぶ（既定は `DEFAULT_WRITE_LOCK_WAIT` で、未注入と
    // 挙動がビット同一）。
    core = core.with_write_lock_wait(write_lock_wait);
    // Issue #1954: 未指定でも常に呼ぶ（既定は 0＝無効で、未注入と挙動が同一）。
    core = core.with_default_statement_timeout(default_statement_timeout);
    // Issue #1553: 未指定でも常に呼ぶ（既定は `TransactionLimits::default()` で、未注入と挙動が同一）。
    core = core.with_transaction_limits(transaction_limits);
    // Issue #1128: 未指定でも常に呼ぶ（既定は `PartitionedDmlLimits::default()`）。
    core = core.with_partitioned_dml_limits(partitioned_dml_limits);
    // Issue #1166: 未指定でも常に呼ぶ（`batch_limits` は既定・環境変数まで
    // 解決済みで、`EngineCore` の既定 `BatchLimits::default()` とビット同一）。
    core = core.with_batch_limits(batch_limits);
    // Issue #1065: 未指定でも常に呼ぶ（既定 `HnswScope::All` は
    // `with_hnsw_scope` を呼ばない構築とビット同一）。HNSW opt-in なしの構築
    // では engine 側で参照されない。
    core = core.with_hnsw_scope(hnsw_scope);
    // Issue #1703: 未指定でも常に呼ぶ（未指定は `LedgerMode::default()` で、
    // 呼ばない構築とビット同一）。SQL・NoSQL 両表層が同一の `Arc<EngineCore>` を
    // 共有するため両方に効く（HTTP 側の任意化の意味付けは #2203）。
    core = core.with_ledger_mode(wire_server::require_operation_id_opt::resolve(
        require_operation_id,
    ));
    // Issue #2210: 未指定でも常に呼ぶ（未指定は既定の `false` で、呼ばない構築とビット同一）。
    // SQL 表層の `WHERE` 省略 DML だけが対象で、NoSQL 表層の filter 必須契約は不変。
    core = core.with_require_where_for_dml(wire_server::require_where_for_dml_opt::resolve(
        require_where_for_dml,
    ));
    let core = Arc::new(core);

    // Issue #2175: 読み取りレプリカの適用ループを常駐させる（redb は 1 プロセスが排他的に開くため、
    // 適用と読み取りの提供は同じプロセス・同じ `EngineCore` で行う）。適用が停止（整合性違反・プライマリの
    // 拒否）したら、古いデータを黙って配り続けないよう固定の終了コードでプロセスごと終える（fail-closed）。
    // 進捗は標準エラーだけに出る（テナントのセッションからは参照できない）。
    #[cfg(unix)]
    if let Some(opts) = replica_opts {
        let apply_core = Arc::clone(&core);
        let spawned = std::thread::Builder::new()
            .name("replica-apply".to_string())
            .spawn(move || {
                // 適用スレッドの panic でも listener だけが生き残って古いデータを配り続けないよう、
                // panic を捕捉してプロセスごと終える（fail-closed）。
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    wire_server::replica::run(&apply_core, &opts)
                }));
                match outcome {
                    Ok(halt) => {
                        engine::log_stderr!("wire-server: replica: apply loop stopped, exiting");
                        std::process::exit(i32::from(halt.exit_code()));
                    }
                    Err(_) => {
                        engine::log_stderr!("wire-server: replica: apply loop panicked, exiting");
                        std::process::exit(1);
                    }
                }
            });
        if spawned.is_err() {
            engine::log_stderr!("wire-server: failed to start the replica apply thread");
            return ExitCode::FAILURE;
        }
        engine::log_stderr!("wire-server: read replica mode (writes are rejected)");
    }

    // Issue #3949: matview の掃除ジョブ（DROP 系が書いた掃除要求を起点に、旧世代の実体・印を分割 commit で消す）を
    // 常駐させる。起動直後に 1 巡、以降は固定の周期で回す。読み取りレプリカでは起動しない。スレッドを作れなければ
    // 起動を拒否する（fail-closed）。起動に成功したときは何も出さない（既存の起動ログをビット同一に保つ）。
    if let Err(e) = wire_server::matview_cleanup::start_if_enabled(&core) {
        engine::log_stderr!("wire-server: failed to start the matview cleanup thread: {e}");
        return ExitCode::FAILURE;
    }

    // Issue #3950: 起動時の掃除を要求する（認証構成から外れた文脈の実体・印と、定義・要求に属さない世代の回収。O(1) で、
    // 走査・削除は実行器のスレッドで進む。起動処理は完了を待たない）。注入集合が無い・空の構成・読み取りレプリカでは何もしない。
    // 呼び出し位置は注入（`with_materialization_contexts`）の後・再開の要求の前（実行器は掃除が残る間は再開走査を取らない）。
    core.request_matview_startup_sweep();

    // Issue #3942: 起動時の実体化の再開を要求する（O(1) で、走査・無効な印の消去・ジョブは実行器のスレッドで進む。
    // 起動処理は完了を待たない）。呼び出し位置は注入（`with_materialization_contexts`）の後・実行器スレッドの起動の前。
    // 外れた文脈の実体の掃除（#3950）は上の要求で結線済みで、この呼び出しより前に置く。順序が入れ替わっても、ジョブは
    // 書く txn の中の再確認で外れた文脈へ書かない。注入集合が無い構成・読み取りレプリカでは何もしない。
    core.request_materialization_resume();

    // Issue #3941: matview 実体化ジョブの実行器を常駐させる（注入集合が無い構成・読み取りレプリカでは起動せず、
    // 何も出さない）。スレッドを作れないときは、実体化が止まったまま配り続けないよう起動を拒否する（fail-closed）。
    if wire_server::matview_executor::start_if_enabled(&core).is_err() {
        engine::log_stderr!("wire-server: failed to start the materialization executor thread");
        return ExitCode::FAILURE;
    }

    // `guarded.bind()` は検証済みの数値アドレスへ直接 bind し、`bind_addr`
    // （文字列）を別途 `TcpListener::bind` へ渡すことはしない（検証時と bind 時で
    // DNS 再解決が起きる TOCTOU を作らないため。TASK-67 review 指摘）。
    let listener = match guarded.bind() {
        Ok(l) => l,
        Err(e) => {
            engine::log_stderr!(
                "wire-server: failed to bind {bind_addr} ({:?}): {e}",
                guarded.addrs()
            );
            return ExitCode::FAILURE;
        }
    };

    // Issue #705（テスト専用・feature `fault-injection` 限定）: bind 成功後・
    // `listening on` 出力より前に arm する（テストが両行の出力順に依存できる
    // ようにするため）。プロセス起動あたり高々 1 回だけ呼ばれる。
    #[cfg(feature = "fault-injection")]
    if let Some(kind) = fault_kind {
        wire_server::fault_injection::arm(kind);
        engine::log_stderr!("wire-server: fault injection armed: post-commit-panic (test only)");
    }

    // Issue #1703: フラグ指定時に限り必須契約で起動した旨を 1 行出す（未指定時は
    // 何も出さず既存 stderr をビット同一に保つ。`listening on` より前・bind 成功後）。
    if require_operation_id {
        engine::log_stderr!(
            "wire-server: {}",
            wire_server::require_operation_id_opt::STARTUP_NOTICE
        );
    }

    // Issue #2210: フラグ指定時に限り 1 行出す（未指定時は何も出さず stderr をビット同一に保つ）。
    if require_where_for_dml {
        engine::log_stderr!(
            "wire-server: {}",
            wire_server::require_where_for_dml_opt::STARTUP_NOTICE
        );
    }

    // Issue #850: 非既定 durability（`WriteDurability::None`）を選んだ場合に
    // 限り、commit 成功応答が永続を保証しない旨を起動ログへ明示する。既定
    // （`Immediate`）選択時・未指定時はこの行を一切出さない（既存 stderr を
    // ビット同一のまま保つ。`fault injection armed` → `listening on` の行順序
    // 依存ハーネスと同じ理由で、`listening on` より前・bind 成功後に置く）。
    if durability != engine::storage::WriteDurability::default() {
        engine::log_stderr!(
            "wire-server: WARNING: --durability {} selected; commit success responses do not guarantee data survives a process crash or power loss until a later durable commit (see docs/design/ingest-write-path.md, RECOVER-5/RECOVER-6)",
            wire_server::durability_opt::token_for(durability)
        );
    }

    // `--max-insert-rows` を
    // `batch_limits.max_batch_chunks`（④）超に設定した場合、行の形の一括投入は引き続き
    // ④ で `54000` になり CLI の引き上げが黙って無効化される。`--durability none` の
    // `WARNING` 行と同じ「安全上の含意を見落とさせない」設計判断でログへ出す
    // （エラーにはしない。①は行の形に効かないため見ない。
    // `dml_limits_opt::insert_rows_cap_warning` ドキュメント参照）。
    if let Some(warning) =
        wire_server::dml_limits_opt::insert_rows_cap_warning(&dml_limits, &batch_limits)
    {
        engine::log_stderr!("wire-server: WARNING: {warning}");
    }

    // 明示指定した最大持続時間が書き込みロック待ち上限を超える場合、ほかの
    // セッションの書き込みが `55P03` を受け得るため `WARNING` 行で知らせる（エラーにはしない。
    // `transaction_limits_opt::duration_over_write_lock_wait_warning` ドキュメント参照）。
    if let Some(warning) =
        wire_server::transaction_limits_opt::duration_over_write_lock_wait_warning(
            &transaction_limits,
            max_transaction_duration_ms_raw.is_some(),
            write_lock_wait,
        )
    {
        engine::log_stderr!("wire-server: WARNING: {warning}");
    }

    // Issue #735（HTTP-1）: `nosql` 選択時のみ、選ばれた表層を示す 1 行を
    // `listening on` の直前に出す（`listening on` より前に置くのは、
    // `wait_for_listening` 系ヘルパーがその行で読み取りを打ち切るため。
    // 停止後に stderr を drain するテストであれば収集済み行に必ず含まれる）。
    // `sql` では出力しない（既存の E2E ハーネスが `fault injection armed` →
    // `listening on` の行順序に依存しているため、SQL 側の stderr をビット
    // 同一のまま保つ）。
    if surface == wire_server::surface::Surface::Nosql {
        engine::log_stderr!(
            "wire-server: surface nosql: HTTP/1.1 listener (30s read timeout, 64 max connections; POST /v1/session, POST /v1/session/close, and POST /v1/query (Bearer-gated) available; POST /v1/query op=search, op=scan, op=aggregate, and op=insert all execute against the engine; other paths and non-POST methods rejected with 08P01)"
        );
    }

    // Issue #967: TLS 有効時に限り、有効であることと `--tls-mode` を起動ログへ
    // 1 行だけ出す（鍵・証明書の内容は出さない）。未指定時はこの行を一切出さず
    // 既存 stderr をビット同一のまま保つ（`durability`／`surface nosql` の行と
    // 同じ方針。`listening on` より前・bind 成功後に置く）。
    if let Some((_, _, mode, scram_channel_binding)) = &tls_options {
        engine::log_stderr!("wire-server: TLS enabled (mode={})", mode.token());
        // Issue #970・#1088: `--tls-scram-channel-binding enable` を選んだ
        // 場合のみ注意を 1 行追加する（既定 `disable` では従来どおりこの行を
        // 出さず stderr をビット同一のまま保つ）。SQL 表層でこの行に到達して
        // いる時点で `check_scram_channel_binding` は通過済み（葉証明書は
        // RFC 5929 が定義するハッシュを持つ）なので、Ed25519 特有の失敗を
        // 警告する必要はもう無い。NoSQL 表層は同チェックを適用しない
        // （H5・上の `check_scram_channel_binding` 呼び出し箇所のコメント
        // 参照）ため Ed25519 葉証明書のままここへ到達しうるが、SASL 往復を
        // 持たず本文言の対象外（「only takes effect for scram-sha-256
        // authentication」）なので実害はない。
        if *scram_channel_binding {
            // この行は `--tls-scram-channel-binding
            // enable` 指定の事実のみを示す（「実際に提示された」という確定的な
            // 主張はしない）。実際の提示は `--auth-method scram-sha-256` の
            // 接続に限る（`--auth-method cleartext` では SASL 自体を送らない
            // ため PLUS は一切提示されない）。
            engine::log_stderr!(
                "wire-server: SCRAM-SHA-256-PLUS advertisement enabled ({} enable); only takes \
                 effect for scram-sha-256 authentication (see docs/design/tls-channel-binding.md)",
                wire_server::tls_opt::SCRAM_CHANNEL_BINDING_FLAG
            );
        }
    }

    // Issue #2152: バックアップ用ソケット（opt-in）。TCP の bind 後・「listening on」の前に作り、
    // 失敗（親ディレクトリの権限不備・既存パス等）は fail-closed で起動を拒否する。
    // ガードはサーバー停止時にソケットを片付ける（片付けられなくても次回起動が置換する）。
    #[cfg(unix)]
    let _backup_socket_guard = match backup_socket_raw.as_deref() {
        None => None,
        Some(path) => match wire_server::backup_socket::bind(std::path::Path::new(path)) {
            Ok((l, guard)) => {
                if wire_server::backup_socket::spawn_server(l, Arc::clone(&core)).is_err() {
                    engine::log_stderr!("wire-server: failed to start the backup socket thread");
                    return ExitCode::FAILURE;
                }
                Some(guard)
            }
            Err(msg) => {
                engine::log_stderr!(
                    "wire-server: {}: {msg}",
                    wire_server::backup_opt::SOCKET_FLAG
                );
                return ExitCode::FAILURE;
            }
        },
    };
    #[cfg(not(unix))]
    if backup_socket_raw.is_some() {
        engine::log_stderr!(
            "wire-server: {} is supported only on unix platforms",
            wire_server::backup_opt::SOCKET_FLAG
        );
        return ExitCode::FAILURE;
    }

    // Issue #2167: 変更ログのアーカイブ常駐スレッド（`--change-log-archive-dir` 指定時だけ）。起動直後に
    // 1 回、以降は周期的に engine の `archive_change_log` を呼ぶ。スレッドを作れなければ起動を拒否する。
    if let Some(settings) = change_log_archive.as_ref() {
        // Issue #3094: スレッドを動かす前（自分の一時名がまだ無い）に、前回の異常終了が残した一時名を
        // 掃除する。失敗・見送りでも起動は止めない（共有ディレクトリは直後の周期が既存どおり拒否する）。
        match engine::storage::sweep_change_log_archive_temps(&settings.dir, &protected_inputs) {
            Ok(s) => {
                for line in wire_server::change_log_archive::stale_temp_report_lines(
                    "change log archive",
                    &settings.dir,
                    &s,
                ) {
                    engine::log_stderr!("{line}");
                }
            }
            Err(_) => {
                engine::log_stderr!(
                    "wire-server: change log archive: stale temporary file sweep failed for {}",
                    settings.dir.display()
                );
            }
        }
        if wire_server::change_log_archive::spawn(Arc::clone(&core), settings).is_err() {
            engine::log_stderr!("wire-server: failed to start the change log archive thread");
            return ExitCode::FAILURE;
        }
    }

    // Issue #2173: レプリケーション送信側のリスナー（`--replication-bind` 指定時だけ）。テナント向けの
    // リスナーとは別のソケット・別の認証で、「listening on」の前に bind して常駐スレッドを起動する。
    // 失敗は fail-closed で起動を拒否する。出力行に「listening on」を使わない（テストの待機ヘルパーが
    // テナント向けの行と取り違えないため）。
    #[cfg(unix)]
    if let Some(settings) = replication {
        let listener = match std::net::TcpListener::bind(settings.bind) {
            Ok(l) => l,
            Err(_) => {
                engine::log_stderr!("wire-server: failed to bind the replication listener");
                return ExitCode::FAILURE;
            }
        };
        match listener.local_addr() {
            Ok(addr) => engine::log_stderr!("wire-server: replication endpoint bound to {addr}"),
            Err(_) => engine::log_stderr!("wire-server: replication endpoint bound"),
        }
        // 行末を変えない別の行で TLS 必須であることを示す（bind の行はテストの待機ヘルパーが解析する）。
        if settings.tls.is_some() {
            engine::log_stderr!("wire-server: replication endpoint requires TLS");
        }
        if wire_server::replication::spawn_server(listener, Arc::clone(&core), settings).is_err() {
            engine::log_stderr!("wire-server: failed to start the replication thread");
            return ExitCode::FAILURE;
        }
    }
    #[cfg(not(unix))]
    if replication.is_some() {
        engine::log_stderr!("wire-server: --replication-bind is supported only on unix platforms");
        return ExitCode::FAILURE;
    }

    // 実際に bind されたアドレスを出す（`--bind 127.0.0.1:0` の ephemeral port
    // 割り当て結果を E2E テストハーネスがこの行から取得する前提。TASK-73）。
    match listener.local_addr() {
        Ok(addr) => engine::log_stderr!("wire-server: listening on {addr}"),
        Err(_) => engine::log_stderr!("wire-server: listening on {bind_addr}"),
    }

    // Issue #735（HTTP-1）: 選択された表層のリスナーだけを 1 本起動する。
    // 両表層とも直前までの `GuardedBindAddrs::resolve`／`bind()` を共有して
    // いるため（HTTP-9）、ここでは accept ループの実装だけが分岐する。
    //
    // Issue #743: 同時接続数リミッターは `match surface` の前に 1 回だけ
    // 構築し、選ばれた表層のループへ渡す（1 プロセス 1 表層のため、同じ
    // 構築箇所・同じ定数・同じ型＝共有リミッターという契約を満たす）。
    let limiter = limits::ConnectionLimiter::new(connection_limits.max_connections);
    let read_timeout = connection_limits.read_timeout;
    match surface {
        wire_server::surface::Surface::Sql => {
            // Issue #967: TLS 有効時は `accept_loop_with_tls_mode` へ切り替える
            // （`Surface::Sql` 分岐。`Surface::Nosql` は Issue #968 で TLS 併用が
            // 許可されており独自の accept ループへ分岐する。旧 D5 の
            // 併用拒否は撤廃済み）。無効時は従来どおり `accept_loop_with_engine`
            // を呼び、既存経路とビット同一のまま維持する。
            match (&tls_config, &tls_options) {
                (Some(cfg), Some((_, _, mode, _))) => {
                    server::accept_loop_with_session_limits(
                        listener,
                        store,
                        Some(core),
                        Some(Arc::clone(cfg)),
                        *mode,
                        limiter,
                        read_timeout,
                        connection_limits.session,
                    );
                }
                _ => {
                    server::accept_loop_with_session_limits(
                        listener,
                        store,
                        Some(core),
                        None,
                        wire_server::tls_opt::TlsMode::Allow,
                        limiter,
                        read_timeout,
                        connection_limits.session,
                    );
                }
            }
        }
        wire_server::surface::Surface::Nosql => {
            // Issue #752: `store` はセッション認証（`POST /v1/session`）の
            // ユーザーストアとして `Router` へ渡す。セッションストアは
            // 表層選択のたびに新規構築する（プロセス内で 1 表層のみ起動
            // するため、SQL wire 側の `store`／`limiter` と同じ「1 回だけ
            // 構築」方針）。`core`（クエリ実行）は `search`（Issue #764）・
            // `scan`（TASK-186・NOSQL-3・Issue #766）・`aggregate`
            // （Issue #768）・`insert`（Issue #771・#772）の 4 op すべての
            // 実行に使う。
            let sessions = wire_server::http::session::store::SessionStore::new();
            let router = wire_server::http::router::Router::with_engine(
                Arc::clone(&store),
                sessions,
                Arc::clone(&core),
            );
            // Issue #968: TLS 有効時は `accept_loop_with_router_tls` へ切り替える
            // （SQL 表層の `accept_loop_with_tls_mode` 分岐と同じ流儀。
            // `tls_config`／`tls_options` は D3・D4 の組合せ検証を経て両方
            // `Some` のときのみ意味を持つ）。無効時は従来どおり
            // `accept_loop_with_router` を呼び、既存経路とビット同一のまま
            // 維持する。
            match (&tls_config, &tls_options) {
                (Some(cfg), Some((_, _, mode, _))) => {
                    wire_server::http::listener::accept_loop_with_router_tls(
                        listener,
                        limiter,
                        read_timeout,
                        router,
                        Arc::clone(cfg),
                        *mode,
                    );
                }
                _ => {
                    wire_server::http::listener::accept_loop_with_router(
                        listener,
                        limiter,
                        read_timeout,
                        router,
                    );
                }
            }
        }
    }
    ExitCode::SUCCESS
}

/// `--planner-endpoint <host:port>`／`--planner-model <name>` から
/// `engine::query_planner::OllamaClient` を構築する（TASK-117・PLAN-9）。
///
/// `host:port` は最後の `:` で分割する（IPv6 リテラルの角括弧表記は本 CLI では
/// 受理しない。検証用途の loopback 接続のみを想定するため、IPv4/ホスト名の
/// 単純な `host:port` 表記に限定して曖昧さを避ける）。ホストの loopback 検証
/// 自体は `OllamaConfig::with_host` が担う（IP リテラルは構築時点で非 loopback
/// を拒否。ホスト名は接続直前の名前解決結果検証へ委譲。同メソッドドキュメント
/// 参照）。モデル名は空文字・制御文字混入・過大な長さを CLI 引数の時点で
/// fail-closed に拒否する（プロンプトへ連結される値のため、明らかに不正な値を
/// 早期に弾く防御的措置。実際の SSRF 対策の主体は `OllamaConfig` 側）。
fn build_query_planner(
    endpoint: &str,
    model: &str,
) -> Result<Box<dyn engine::query_planner::LlmClient>, String> {
    let Some(colon_idx) = endpoint.rfind(':') else {
        return Err(format!("expected host:port, got {endpoint:?}"));
    };
    let (host, port_str) = endpoint.split_at(colon_idx);
    let port_str = &port_str[1..];
    if host.is_empty() {
        return Err(format!("expected host:port, got {endpoint:?}"));
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| format!("invalid port in {endpoint:?}"))?;

    if model.is_empty() {
        return Err("model name must not be empty".to_string());
    }
    if model.len() > 256 {
        return Err("model name exceeds 256 bytes".to_string());
    }
    if model.contains(['\0', '\n', '\r']) {
        return Err("model name must not contain control characters".to_string());
    }

    let config = engine::query_planner::OllamaConfig::new(model)
        .with_host(host)
        .map_err(|e| format!("{e:?}"))?
        .with_port(port);
    Ok(Box::new(engine::query_planner::OllamaClient::new(config)))
}

/// `--embedder-hashing-dim <N>` から `engine::embedding::HashingEmbedder`
/// （検証用の決定的参照実装。意味的埋め込みではない。同モジュールドキュメント
/// 参照）を構築する（TASK-117・PLAN-9）。`u32` へのパース失敗・`HashingEmbedder::
/// new` の範囲外拒否をそのまま呼び出し元へ fail-closed で伝える。
fn build_hashing_embedder(raw_dim: &str) -> Result<Box<dyn engine::embedding::Embedder>, String> {
    let dim: u32 = raw_dim
        .parse()
        .map_err(|_| format!("invalid dimension {raw_dim:?}"))?;
    let embedder = engine::embedding::HashingEmbedder::new(dim).map_err(|e| format!("{e:?}"))?;
    Ok(Box::new(embedder))
}

/// `--hnsw-full-scan-ratio`／`--hnsw-acorn-max-visible-ratio`／
/// `--hnsw-sparse-visited-max` の 3 フラグの未パース値（Issue #657）。
/// `resolve_search_engine` へ渡す前段の入れ物で、`std::env::args()` を直接
/// 読まずに単体テストできるようにする（`RawHnswTuning` を経由することで
/// 値をパースする責務を `resolve_search_engine` 側へ寄せ、`run_server` の
/// 引数走査ループには形状検証を持たせない）。
struct RawHnswTuning<'a> {
    full_scan_ratio: Option<&'a str>,
    acorn_max_visible_ratio: Option<&'a str>,
    sparse_visited_max: Option<&'a str>,
}

/// `--search-engine` の値（未指定は `None`）と `--hnsw-*` 探索パラメータの
/// 未パース値（Issue #657）から `EngineCore::open_with_engine` へ渡す
/// `SearchEngineKind` を解決する（Issue #656・#657）。純関数として切り出し、
/// `std::env::args()` を直接読まずに単体テストできるようにする（`--planner-*`
/// 系の `build_query_planner`／`build_hashing_embedder` と同じ流儀）。
///
/// `raw` が `None`（`--search-engine` 未指定）かつ `tuning_raw` が全 `None`
/// の場合は `Ok(None)` を返し、`run_server` は既存の `EngineCore::open` 経路を
/// そのまま通す。`raw` が [`wire_server::search_engine_opt::TOKENS`] のいずれ
/// とも厳密一致しない場合・`tuning_raw` の各値が形状不正（`<num>/<den>`
/// 以外・非負整数以外）の場合・`raw` が `None`／`default` なのに `tuning_raw`
/// が非空の場合・意味検証（`ValidatedHnswParams::with_full_scan_ratio`／
/// `with_acorn_max_visible_ratio`）が失敗する場合はいずれも `Err` で
/// fail-closed（既定へ黙って読み替えない）。
fn resolve_search_engine(
    raw: Option<&str>,
    tuning_raw: &RawHnswTuning<'_>,
) -> Result<Option<engine::search_engine::SearchEngineKind>, String> {
    let choice = match raw {
        None => wire_server::search_engine_opt::SearchEngineChoice::Default,
        Some(raw) => wire_server::search_engine_opt::parse(raw)?,
    };

    let mut tuning = wire_server::search_engine_opt::HnswTuning::default();
    if let Some(raw) = tuning_raw.full_scan_ratio {
        tuning.full_scan_ratio = Some(wire_server::search_engine_opt::parse_ratio(raw).map_err(
            |e| {
                format!(
                    "{}: {e}",
                    wire_server::search_engine_opt::FULL_SCAN_RATIO_FLAG
                )
            },
        )?);
    }
    if let Some(raw) = tuning_raw.acorn_max_visible_ratio {
        tuning.acorn_max_visible_ratio = Some(
            wire_server::search_engine_opt::parse_ratio(raw).map_err(|e| {
                format!(
                    "{}: {e}",
                    wire_server::search_engine_opt::ACORN_MAX_VISIBLE_RATIO_FLAG
                )
            })?,
        );
    }
    if let Some(raw) = tuning_raw.sparse_visited_max {
        tuning.sparse_visited_max = Some(
            wire_server::search_engine_opt::parse_sparse_visited_max(raw).map_err(|e| {
                format!(
                    "{}: {e}",
                    wire_server::search_engine_opt::SPARSE_VISITED_MAX_FLAG
                )
            })?,
        );
    }

    choice.to_engine_kind_with(tuning)
}

/// `--surface` の値（未指定は `None`）から [`wire_server::surface::Surface`]
/// を解決する（Issue #734）。純関数として切り出し、`std::env::args()` を
/// 直接読まずに単体テストできるようにする（`resolve_search_engine` と同じ
/// 流儀）。`raw` が `None` は既定 `Surface::Sql`、[`wire_server::surface::
/// TOKENS`] のいずれとも厳密一致しない場合は `Err`（fail-closed。既定へ
/// 黙って読み替えない）。
fn resolve_surface(raw: Option<&str>) -> Result<wire_server::surface::Surface, String> {
    match raw {
        None => Ok(wire_server::surface::Surface::Sql),
        Some(raw) => wire_server::surface::parse(raw),
    }
}

/// `--durability` の値（未指定は `None`）から
/// [`engine::storage::WriteDurability`] を解決する（Issue #850）。純関数として
/// 切り出し、`std::env::args()` を直接読まずに単体テストできるようにする
/// （`resolve_search_engine`・`resolve_surface` と同じ流儀）。`raw` が `None`
/// は既定 [`engine::storage::WriteDurability::default`]（`Immediate`）、
/// [`wire_server::durability_opt::TOKENS`] のいずれとも厳密一致しない場合は
/// `Err`（fail-closed。既定へ黙って読み替えない）。
fn resolve_durability(raw: Option<&str>) -> Result<engine::storage::WriteDurability, String> {
    match raw {
        None => Ok(engine::storage::WriteDurability::default()),
        Some(raw) => wire_server::durability_opt::parse(raw),
    }
}

/// `--hnsw-scope` の値（未指定は `None`）から
/// [`engine::search_engine::HnswScope`] を解決する（Issue #1065）。純関数として
/// 切り出し、`std::env::args()` を直接読まずに単体テストできるようにする
/// （`resolve_durability` と同じ流儀）。`raw` が `None` は既定
/// [`engine::search_engine::HnswScope::default`]（`All`）、
/// [`wire_server::hnsw_scope_opt::TOKENS`] のいずれとも厳密一致しない場合は
/// `Err`（fail-closed。既定へ黙って読み替えない）。
fn resolve_hnsw_scope(raw: Option<&str>) -> Result<engine::search_engine::HnswScope, String> {
    match raw {
        None => Ok(engine::search_engine::HnswScope::default()),
        Some(raw) => wire_server::hnsw_scope_opt::parse(raw),
    }
}

/// `--auth-method` の値（未指定は `None`）から `wire_server::auth::AuthMethod`
/// を解決する（Issue #940・WIRE-18・TASK-222）。純関数として切り出し、
/// `std::env::args()` を直接読まずに単体テストできるようにする
/// （`resolve_durability`・`resolve_surface` と同じ流儀）。`raw` が `None` は
/// 既定 [`wire_server::auth::AuthMethod::default`]（`Cleartext`。既存の挙動と
/// ビット同一）、[`wire_server::auth_method_opt::TOKENS`] のいずれとも厳密
/// 一致しない場合は `Err`（fail-closed。既定へ黙って読み替えない）。
fn resolve_auth_method(raw: Option<&str>) -> Result<wire_server::auth::AuthMethod, String> {
    match raw {
        None => Ok(wire_server::auth::AuthMethod::default()),
        Some(raw) => wire_server::auth_method_opt::parse(raw),
    }
}

/// `--tls-cert`／`--tls-key`／`--tls-mode`／`--tls-scram-channel-binding`
/// の未パース値（Issue #967・#970）から `(cert_path, key_path, TlsMode,
/// scram_channel_binding)` を解決する。純関数として切り出し、
/// `std::env::args()` を直接読まずに単体テストできるようにする
/// （`resolve_search_engine`・`resolve_durability` と同じ流儀。
/// `--scram-mock-key-file` の組合せ検証を参考にした設計）。
///
/// - `cert`・`key` がいずれも `None`: TLS 未指定。`mode_raw`・
///   `scram_channel_binding_raw` のいずれかが `Some` でも単独指定として
///   `Err`（D4。`--hnsw-*` が `--search-engine` を要求するのと同じ設計）。
///   それ以外は `Ok(None)`（TLS 無効のまま既存経路を通す）。
/// - `cert`・`key` の片方のみ `Some`: 組合せ不正として `Err`。
/// - `cert`・`key` がいずれも `Some`: `mode_raw` を [`wire_server::tls_opt::
///   parse`] で解決する（`None`＝未指定は既定 `TlsMode::Require`。D3:
///   安全側の既定値）。`scram_channel_binding_raw` は
///   [`wire_server::tls_opt::parse_scram_channel_binding`] で解決する
///   （`None`＝未指定は既定 `false`＝非提示。Ed25519 葉証明書での libpq
///   相互運用実測に基づく安全側の既定値。`docs/design/
///   tls-channel-binding.md` 参照）。不正な語彙値はいずれも `Err`
///   （fail-closed。既定へ黙って読み替えない）。
fn resolve_tls_options(
    cert: Option<&std::path::Path>,
    key: Option<&std::path::Path>,
    mode_raw: Option<&str>,
    scram_channel_binding_raw: Option<&str>,
) -> Result<Option<(PathBuf, PathBuf, wire_server::tls_opt::TlsMode, bool)>, String> {
    match (cert, key) {
        (None, None) => {
            if mode_raw.is_some() {
                return Err(format!(
                    "{} requires {} and {} to also be set",
                    wire_server::tls_opt::MODE_FLAG,
                    wire_server::tls_opt::CERT_FLAG,
                    wire_server::tls_opt::KEY_FLAG
                ));
            }
            if scram_channel_binding_raw.is_some() {
                return Err(format!(
                    "{} requires {} and {} to also be set",
                    wire_server::tls_opt::SCRAM_CHANNEL_BINDING_FLAG,
                    wire_server::tls_opt::CERT_FLAG,
                    wire_server::tls_opt::KEY_FLAG
                ));
            }
            Ok(None)
        }
        (Some(_), None) => Err(format!(
            "{} requires {} to also be set",
            wire_server::tls_opt::CERT_FLAG,
            wire_server::tls_opt::KEY_FLAG
        )),
        (None, Some(_)) => Err(format!(
            "{} requires {} to also be set",
            wire_server::tls_opt::KEY_FLAG,
            wire_server::tls_opt::CERT_FLAG
        )),
        (Some(cert), Some(key)) => {
            let mode = match mode_raw {
                None => wire_server::tls_opt::TlsMode::Require,
                Some(raw) => wire_server::tls_opt::parse(raw)?,
            };
            let scram_channel_binding = match scram_channel_binding_raw {
                None => false,
                Some(raw) => wire_server::tls_opt::parse_scram_channel_binding(raw)?,
            };
            Ok(Some((
                cert.to_path_buf(),
                key.to_path_buf(),
                mode,
                scram_channel_binding,
            )))
        }
    }
}

/// `durability`・`search_engine_kind` の組合せから `EngineCore` を構築する
/// choke point（Issue #850）。4 分岐すべてを 1 箇所へ集約することで、
/// `run_server` からは `match` を持ち出さずに呼べるようにし、`main.rs` 内
/// `#[cfg(test)] mod tests` から直接呼んで検証できるようにする。
///
/// - 既定 durability・既定エンジン: [`engine::core::EngineCore::open`] を
///   従来どおりそのまま呼ぶ（エラー型・メッセージまで既存経路とビット同一に
///   保つ設計判断。`search_engine_opt.rs` モジュールドキュメント参照）。
/// - 既定 durability・ANN opt-in: [`engine::core::EngineCore::open_with_engine`]。
/// - 非既定 durability・既定エンジン: [`engine::core::EngineCore::open_with_durability`]
///   （Issue #849 が公開した durability 版）。
/// - 非既定 durability・ANN opt-in: [`engine::storage::Storage::open_with_durability`]
///   で `Storage` を開いたうえで [`engine::core::EngineCore::from_storage_with_engine`]
///   へ渡す。
///
/// **`EngineCore::from_storage`（`search_engine_kind()` が構造的に `None` に
/// なる）は使わない**: 非既定 durability・既定エンジンのセルでこれを使うと
/// `EXPLAIN` の `engine:` 行が `parallel_brute_force` から `(custom_provider)`
/// へ divergent し、Issue #411 の契約が崩れる。
fn open_engine_core(
    db_path: &std::path::Path,
    durability: engine::storage::WriteDurability,
    search_engine_kind: Option<engine::search_engine::SearchEngineKind>,
) -> Result<engine::core::EngineCore, String> {
    let is_default_durability = durability == engine::storage::WriteDurability::default();
    match (is_default_durability, search_engine_kind) {
        (true, None) => engine::core::EngineCore::open(db_path)
            .map_err(|e| format!("failed to open database at {db_path:?}: {e}")),
        (true, Some(kind)) => engine::core::EngineCore::open_with_engine(db_path, kind)
            .map_err(|e| format!("failed to open database at {db_path:?}: {e}")),
        (false, None) => engine::core::EngineCore::open_with_durability(db_path, durability)
            .map_err(|e| format!("failed to open database at {db_path:?}: {e}")),
        (false, Some(kind)) => {
            let storage = engine::storage::Storage::open_with_durability(db_path, durability)
                .map_err(|e| format!("failed to open database at {db_path:?}: {e}"))?;
            Ok(engine::core::EngineCore::from_storage_with_engine(
                storage, kind,
            ))
        }
    }
}

/// `--change-log` 指定時の `EngineCore` 構築（Issue #3069・RECOVER-14 ポインタ）。`Storage` を
/// [`engine::storage::Storage::open_with_durability`] で開き、`enable_change_log` で変更ログを有効にして
/// から [`engine::core::EngineCore::from_storage_with_engine`] へ渡す。`kind` 未指定は既定の検索エンジン
/// （[`engine::search_engine::default_kind`]）で、`EngineCore::open` と同じ構成になる（`EXPLAIN` の
/// `engine:` 行が変わる `from_storage` は使わない）。有効化の失敗（記録の連続性が切れている等）は
/// 起動エラーで、エラー文に表名・行の値を含めない。
fn open_engine_core_with_change_log(
    db_path: &std::path::Path,
    durability: engine::storage::WriteDurability,
    search_engine_kind: Option<engine::search_engine::SearchEngineKind>,
    unarchived_limit: engine::storage::UnarchivedLimit,
) -> Result<engine::core::EngineCore, String> {
    let mut storage = engine::storage::Storage::open_with_durability(db_path, durability)
        .map_err(|e| format!("failed to open database at {db_path:?}: {e}"))?;
    storage
        .enable_change_log_with_unarchived_limit(unarchived_limit)
        .map_err(|e| format!("failed to enable the change log: {e}"))?;
    let kind = search_engine_kind.unwrap_or_else(engine::search_engine::default_kind);
    Ok(engine::core::EngineCore::from_storage_with_engine(
        storage, kind,
    ))
}

/// `login-identifier --tenant <tenant_id> --role <role_name>` サブコマンド（Issue #2233・WIRE-18）。
/// カタログのロールで SCRAM 接続するときの user（ログイン識別子）を stdout へ出力する。DB は開かない純関数
/// （識別子は `tenant_id` から決定的に導出される）。運用者がこの値を利用者へ渡す。未知の引数・欠落・
/// 不正な値は fail-closed に拒否する。
fn run_login_identifier(args: &[String]) -> ExitCode {
    let mut tenant: Option<&str> = None;
    let mut role: Option<&str> = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--tenant" => tenant = it.next().map(String::as_str),
            "--role" => role = it.next().map(String::as_str),
            other => {
                engine::log_stderr!("wire-server: login-identifier: unknown argument: {other}");
                return ExitCode::FAILURE;
            }
        }
    }
    let (Some(tenant), Some(role)) = (tenant, role) else {
        engine::log_stderr!("wire-server: login-identifier requires --tenant and --role");
        return ExitCode::FAILURE;
    };
    match engine::core::EngineCore::login_identifier(tenant, role) {
        Ok(ident) => {
            println!("{ident}");
            ExitCode::SUCCESS
        }
        Err(_) => {
            engine::log_stderr!("wire-server: login-identifier: invalid tenant or role name");
            ExitCode::FAILURE
        }
    }
}

/// `backup --db <path> --out <path>` サブコマンド（Issue #2152）。引数と出力先パスを検証してから
/// `--db` を開き、`Storage::export_snapshot` で `--out` へ書き出す。稼働中のサーバーが DB を
/// 開いている場合は open が失敗して非 0 で終わる（fail-closed）。エラー文に行の値・パスの内容・
/// 表名は含めない。
fn run_backup(args: &[String]) -> ExitCode {
    use engine::storage::Storage;
    use wire_server::backup_opt;

    let parsed = match backup_opt::parse(args) {
        Ok(p) => p,
        Err(msg) => {
            engine::log_stderr!("wire-server: backup: {msg}");
            return ExitCode::from(backup_opt::EXIT_USAGE);
        }
    };
    // Issue #3135: 前回の異常終了が `--out` の親に残したスナップショットの作業ディレクトリ・一時ファイルを、
    // 自分の書き出しの前に掃除する（`--db`・`--socket` の両方）。掃除の失敗・見送りで書き出しは失敗させない
    // （終了コードの意味は変えない）。入力（`--db`・ソケット）が一時名の形式なら掃除を見送る。
    let protected_input = match &parsed.target {
        backup_opt::Target::Db(p) | backup_opt::Target::Socket(p) => p.as_path(),
    };
    if let Some((dir, s)) = backup_opt::sweep_stale_backup_temps(&parsed.out, &[protected_input]) {
        for line in wire_server::change_log_archive::stale_temp_report_lines("backup", &dir, &s) {
            engine::log_stderr!("{line}");
        }
    }
    let db = match &parsed.target {
        backup_opt::Target::Db(db) => db,
        backup_opt::Target::Socket(sock) => return run_backup_via_socket(sock, &parsed.out),
    };
    let storage = match Storage::open(db) {
        Ok(s) => s,
        Err(e) => {
            if backup_opt::is_already_open(&e) {
                engine::log_stderr!(
                    "wire-server: backup: database is in use by another process \
                     (stop the server first)"
                );
            } else {
                engine::log_stderr!("wire-server: backup: failed to open database");
            }
            return ExitCode::from(backup_opt::EXIT_FAILURE);
        }
    };
    let result = storage.export_snapshot(&parsed.out);
    let (code, msg) = backup_opt::classify(&result);
    match code {
        0 => {
            println!("backup written: {msg}");
            ExitCode::SUCCESS
        }
        _ => {
            engine::log_stderr!("wire-server: backup: {msg}");
            ExitCode::from(code)
        }
    }
}

/// `backup-incremental (--db <path> | --socket <path>) --base <path> --out <path>` サブコマンド（Issue #2168・RECOVER-13・
/// RECOVER-14 ポインタ）。ベースの終点を読み（フルバックアップは読み取り専用で開き、増分は全体を検証する）、
/// 停止中の DB を読み取り専用で開いて、その次から最新までのログ区間を `--out` へ書き出す。稼働中のサーバーが
/// 開いている DB は拒否する（終了コード 1）。DB・ベースへは書き込まない。エラー文に行の値・パス・表名・
/// commit 番号は含めない。`--socket`（Issue #3098）は稼働中のサーバーの運用者専用ソケットへ依頼する
/// （[`run_backup_incremental_via_socket`]）。
fn run_backup_incremental(args: &[String]) -> ExitCode {
    use engine::storage::{chain_point_of, IncrementalError, ReadOnlyOpenError, ReadOnlyStorage};
    use wire_server::{backup_opt, incremental_opt};

    let parsed = match incremental_opt::parse(args) {
        Ok(p) => p,
        Err(msg) => {
            engine::log_stderr!("wire-server: backup-incremental: {msg}");
            return ExitCode::from(backup_opt::EXIT_USAGE);
        }
    };
    let db = match &parsed.target {
        backup_opt::Target::Db(db) => db,
        backup_opt::Target::Socket(sock) => {
            return run_backup_incremental_via_socket(sock, &parsed.base, &parsed.out)
        }
    };
    let result = chain_point_of(&parsed.base).and_then(|base| {
        let ro = ReadOnlyStorage::open(db).map_err(|e| match e {
            ReadOnlyOpenError::InUse => IncrementalError::InUse,
            _ => IncrementalError::SourceUnreadable,
        })?;
        match &parsed.archive_dir {
            // 刈り込み済みの区間をアーカイブから補う（Issue #3099・RECOVER-14）。
            Some(dir) => ro.export_incremental_with_archive(&base, dir, &parsed.out),
            None => ro.export_incremental(&base, &parsed.out),
        }
    });
    let (code, msg) = incremental_opt::classify(&result);
    match code {
        0 => {
            if write_stdout(&format!("backup-incremental written: {msg}\n")).is_err() {
                return ExitCode::from(backup_opt::EXIT_FAILURE);
            }
            ExitCode::SUCCESS
        }
        _ => {
            engine::log_stderr!("wire-server: backup-incremental: {msg}");
            ExitCode::from(code)
        }
    }
}

/// `dump --db <path> --out <file> ...` サブコマンド（Issue #2162・RECOVER-16 ポインタ）。引数と出力先を検証してから
/// `--db` を開き、ダンプを一時名へ書いて成功したときだけ `--out` へ公開する。稼働中のサーバーが DB を
/// 開いている場合は open が失敗して非 0 で終わる（fail-closed）。エラー文に DDL・行の値・名前・パスの内容は
/// 含めない。
#[cfg(unix)]
fn run_dump(args: &[String]) -> ExitCode {
    use wire_server::{dump_opt, dump_run};

    let parsed = match dump_opt::parse_dump(args) {
        Ok(p) => p,
        Err(msg) => {
            engine::log_stderr!("wire-server: dump: {msg}");
            return ExitCode::from(dump_opt::EXIT_USAGE);
        }
    };
    // 前回の異常終了が残した一時名を、自分の一時名を作る前に掃除する（Issue #3136。報告のみで成否に影響させない）。
    if let Some((dir, sweep)) = dump_run::sweep_stale_dump_temps(&parsed.out, &[&parsed.db]) {
        for line in wire_server::change_log_archive::stale_temp_report_lines("dump", &dir, &sweep) {
            engine::log_stderr!("{line}");
        }
    }
    let mut leftover = None;
    let result = dump_run::dump(&parsed, &mut leftover);
    if let Some(p) = &leftover {
        report_dump_leftover("dump", p);
    }
    let (code, msg) = dump_run::classify(&result);
    match code {
        0 => {
            if write_stdout(&format!("dump written: {msg}\n")).is_err() {
                return ExitCode::from(dump_opt::EXIT_FAILURE);
            }
            ExitCode::SUCCESS
        }
        _ => {
            engine::log_stderr!("wire-server: dump: {msg}");
            ExitCode::from(code)
        }
    }
}

/// 非 unix では論理ダンプを提供しない（一時名の公開に unix のファイル API を使う）。
#[cfg(not(unix))]
fn run_dump(_args: &[String]) -> ExitCode {
    engine::log_stderr!("wire-server: dump: not supported on this platform");
    ExitCode::from(wire_server::dump_opt::EXIT_FAILURE)
}

/// `dump-restore --from <file> --db <new path>` サブコマンド（Issue #2162・RECOVER-16 ポインタ）。
/// 公開手順と終了コードは `wire_server::dump_restore`。失敗の報告は標準エラーへ出す（標準出力は成功時の要約だけ）。
#[cfg(unix)]
fn run_dump_restore(args: &[String]) -> ExitCode {
    use wire_server::{dump_opt, dump_restore};

    let parsed = match dump_opt::parse_restore(args) {
        Ok(p) => p,
        Err(msg) => {
            engine::log_stderr!("wire-server: dump-restore: {msg}");
            return ExitCode::from(dump_opt::EXIT_USAGE);
        }
    };
    // 前回の異常終了が残した作業ディレクトリを、自分の作業ディレクトリを作る前に掃除する（Issue #3136。
    // 報告のみで成否に影響させない）。
    if let Some((dir, sweep)) =
        dump_restore::sweep_stale_dump_restore_temps(&parsed.db, &[&parsed.from])
    {
        for line in
            wire_server::change_log_archive::stale_temp_report_lines("dump-restore", &dir, &sweep)
        {
            engine::log_stderr!("{line}");
        }
    }
    let mut leftover = None;
    let mut unpopulated = Vec::new();
    let result = dump_restore::restore(
        &parsed.from,
        &parsed.db,
        parsed.expect_tenant.as_deref(),
        &mut leftover,
        &mut unpopulated,
    );
    if let Some(p) = &leftover {
        report_dump_leftover("dump-restore", p);
    }
    let (code, msg) = dump_restore::classify(&result);
    // 中身なしで戻したマテリアライズド VIEW は、公開したとき（0・3）だけ知らせる。
    if matches!(code, 0 | dump_opt::EXIT_PUBLISHED_UNVERIFIED) {
        for line in &unpopulated {
            engine::log_stderr!("wire-server: dump-restore: {line}");
        }
    }
    match code {
        0 if !unpopulated.is_empty() => {
            let n = unpopulated.len();
            let line = format!("dump-restore written: {msg} matviews_not_populated={n}\n");
            if write_stdout(&line).is_err() {
                return ExitCode::from(dump_opt::EXIT_FAILURE);
            }
            ExitCode::from(dump_opt::EXIT_MATVIEWS_NOT_POPULATED)
        }
        0 => {
            if write_stdout(&format!("dump-restore written: {msg}\n")).is_err() {
                return ExitCode::from(dump_opt::EXIT_FAILURE);
            }
            ExitCode::SUCCESS
        }
        _ => {
            engine::log_stderr!("wire-server: dump-restore: {msg}");
            ExitCode::from(code)
        }
    }
}

/// 非 unix では論理ダンプを提供しない。
#[cfg(not(unix))]
fn run_dump_restore(_args: &[String]) -> ExitCode {
    engine::log_stderr!("wire-server: dump-restore: not supported on this platform");
    ExitCode::from(wire_server::dump_opt::EXIT_FAILURE)
}

/// 消せなかった一時ファイルの場所を標準エラーへ固定の英語文で通知する（ダンプ・復元中の DB は
/// テナントのデータを含むため手動で消す必要がある）。
#[cfg(unix)]
fn report_dump_leftover(sub: &str, path: &std::path::Path) {
    engine::log_stderr!(
        "wire-server: {sub}: WARNING: a temporary file could not be removed and remains at {}; \
         delete it manually (it may contain tenant data)",
        path.display()
    );
}

/// 消せなかった一時コピーの場所を標準エラーへ固定の英語文で通知する（全テナントのデータを
/// 含むため手動で消す必要がある）。
fn report_leftover(sub: &str, path: &std::path::Path) {
    engine::log_stderr!(
        "wire-server: {sub}: WARNING: a temporary copy of the database could not be removed \
         and remains at {}; delete it manually (it contains data of all tenants)",
        path.display()
    );
}

/// 標準出力へ書いて flush する。失敗（EPIPE 等）は呼び出し側が終了コード 1 にする
/// （`print!` は失敗で panic し 101 で終わるため使わない）。
fn write_stdout(text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    out.write_all(text.as_bytes())?;
    out.flush()
}

/// `verify --db <path>` サブコマンド（Issue #2156・#3074・RECOVER-13 (6) ポインタ）。引数を検証してから
/// `--db` を読み取り専用で開いて検査し、報告と検査経路（`verify_mode=read_only|copy`）を標準出力へ出す。
/// 稼働中のサーバーが DB を開いている場合はロックが取れず終了コード 1（fail-closed。`backup` と同じ）。
/// 元ファイルへは書き込まない（修復・形式更新が要るときだけ一時コピーを検査する。
/// `restore_opt::verify_db`）。エラー文に行の値・パスの内容・表名は含めない。
fn run_verify(args: &[String]) -> ExitCode {
    use wire_server::{backup_opt, verify_opt};

    let parsed = match verify_opt::parse(args) {
        Ok(p) => p,
        Err(msg) => {
            engine::log_stderr!("wire-server: verify: {msg}");
            return ExitCode::from(backup_opt::EXIT_USAGE);
        }
    };
    // 前回の異常終了が残したコピー経路の作業ディレクトリ・一時名を、経路によらず先に掃除する
    // （Issue #3136。次の verify がどの経路になるかに依存させない。報告のみで成否・標準出力に影響させない）。
    if let Some((dir, sweep)) = wire_server::restore_opt::sweep_stale_verify_temps(&parsed.db) {
        for line in wire_server::change_log_archive::stale_temp_report_lines("verify", &dir, &sweep)
        {
            engine::log_stderr!("{line}");
        }
    }
    // 元ファイルへは書き込まない。まず読み取り専用で開いて直接検査し（コピーなし）、修復・形式更新が
    // 要るときだけ排他ロックを保持した一時コピーの検査へ切り替える（`restore_opt::verify_db`）。
    let mut leftover = None;
    let verified = wire_server::restore_opt::verify_db(&parsed.db, &parsed.options, &mut leftover);
    let mode = verified.as_ref().ok().map(|(_, m)| *m);
    let result = verified.map(|(report, _)| report);
    // 終了コードは restore と同じ規則: 検査が完了した（Ok）うえで消せなかった場合だけ 3、
    // 失敗（Err）は本来の失敗の文言と終了コードを保ち、残置は併せて通知する。
    let code = wire_server::restore_opt::verify_exit_code(&result, leftover.is_some());
    match &result {
        Ok(report) => {
            // 出力先の閉鎖（EPIPE 等）で panic させない。書けなければ実行時の失敗（1）。
            // どの経路で検査したかを key=value 行で末尾に添える（`Ok` のときは常に `Some`）。
            let mode_line = mode.map_or(String::new(), |m| format!("verify_mode={}\n", m.as_str()));
            if write_stdout(&format!("{}{mode_line}", verify_opt::render(report))).is_err() {
                if let Some(p) = &leftover {
                    report_leftover("verify", p);
                }
                return ExitCode::from(backup_opt::EXIT_FAILURE);
            }
        }
        Err(e) => {
            engine::log_stderr!(
                "wire-server: verify: {}",
                wire_server::restore_opt::verify_failure_message(e)
            );
        }
    }
    if let Some(p) = &leftover {
        report_leftover("verify", p);
    }
    ExitCode::from(code)
}

/// `replica --db <path> --primary <ip:port> --credentials <file>` サブコマンド（Issue #2174・
/// RECOVER-15 ポインタ）。プライマリのレプリケーション endpoint から変更ログを受け取り、LSN 順に
/// 原子的に適用し続ける。引数と資格情報は `wire_server::replica_opt`、受信・適用・再接続は
/// `wire_server::replica`。停止は固定の終了コード（適用停止 / プライマリの拒否）で、DB は
/// 変更ログを有効にしないまま開く（通常の書き込みは拒否される）。
#[cfg(unix)]
fn run_replica(args: &[String]) -> ExitCode {
    use wire_server::{backup_opt, replica, replica_opt};

    let opts = match replica_opt::parse(args) {
        Ok(o) => o,
        Err(msg) => {
            engine::log_stderr!("wire-server: replica: {msg}");
            return ExitCode::from(backup_opt::EXIT_USAGE);
        }
    };
    let core = match engine::core::EngineCore::open(&opts.db) {
        Ok(c) => c,
        Err(_) => {
            engine::log_stderr!("wire-server: replica: failed to open the database");
            return ExitCode::from(backup_opt::EXIT_FAILURE);
        }
    };
    if let Some(w) = wire_server::oid_floor_opt::startup_warning(&core) {
        engine::log_stderr!("{w}");
    }
    engine::log_stderr!("wire-server: replica: started");
    let halt = replica::run(&core, &opts);
    ExitCode::from(halt.exit_code())
}

#[cfg(not(unix))]
fn run_replica(_args: &[String]) -> ExitCode {
    engine::log_stderr!("wire-server: replica is supported only on unix platforms");
    ExitCode::from(wire_server::backup_opt::EXIT_USAGE)
}

/// `replica-resync --socket <path> --out <path> --primary <ip:port> --credentials <file>` サブコマンド
/// （Issue #2176・RECOVER-15・RECOVER-13 ポインタ）。プライマリのバックアップソケットからフルバックアップを
/// 取り、整合・変更ログの連続性・プライマリへの確認を通ったものだけを新しいレプリカ DB として `--out` へ公開する。
/// 手順と終了コードは `wire_server::replica_resync`・`wire_server::replica_resync_opt`。標準出力は成功時の
/// 要約（切り替え点の LSN。運用者向けでテナントからは見えない）だけで、失敗の報告は標準エラーへ出す。
#[cfg(unix)]
fn run_replica_resync(args: &[String]) -> ExitCode {
    use wire_server::{replica_resync, replica_resync_opt};

    let opts = match replica_resync_opt::parse(args) {
        Ok(o) => o,
        Err(msg) => {
            engine::log_stderr!("wire-server: replica-resync: {msg}");
            return ExitCode::from(replica_resync_opt::EXIT_USAGE);
        }
    };
    // Issue #3135: 前回の異常終了が `--out` の親に残した作業ディレクトリを、自分の作業ディレクトリを作る前に
    // 掃除する。掃除の失敗・見送りで再同期は失敗させない（終了コードの意味は変えない）。
    let protected: Vec<&std::path::Path> = std::iter::once(opts.socket.as_path())
        .chain(opts.input_files.iter().map(|p| p.as_path()))
        .collect();
    if let Some((dir, s)) = replica_resync::sweep_stale_resync_temps(&opts.out, &protected) {
        for line in
            wire_server::change_log_archive::stale_temp_report_lines("replica-resync", &dir, &s)
        {
            engine::log_stderr!("{line}");
        }
    }
    let mut leftover = Vec::new();
    let result = replica_resync::resync(&opts, &mut leftover);
    for p in &leftover {
        report_leftover("replica-resync", p);
    }
    match result {
        Ok(lsn) => {
            if write_stdout(&format!("replica-resync written: base_lsn={lsn}\n")).is_err() {
                return ExitCode::from(replica_resync_opt::EXIT_FAILURE);
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            engine::log_stderr!("wire-server: replica-resync: {e}");
            ExitCode::from(e.exit_code())
        }
    }
}

#[cfg(not(unix))]
fn run_replica_resync(_args: &[String]) -> ExitCode {
    engine::log_stderr!("wire-server: replica-resync is supported only on unix platforms");
    ExitCode::from(wire_server::backup_opt::EXIT_USAGE)
}

/// `replica-promote --db <path>` サブコマンド（Issue #3132・RECOVER-15 (4)(5) ポインタ。運用手順は
/// `docs/design/replication-operations.md` §5）。停止中のレプリカ DB を整合検査し、排他で開いて
/// `Storage::promote_replica`（1 本の保守 commit で timeline を分岐）を実行する。昇格した DB は
/// `--change-log` 付きの通常起動でプライマリになる。昇格前の失敗では DB は変わらない（fail-closed）。昇格後に標準出力へ書けなかったときだけ
/// 専用の終了コード（`EXIT_PROMOTED_OUTPUT_FAILED`）で、DB は昇格済みである。
/// 標準出力は成功時の 2 行（適用済みの commit 番号と、失われる範囲）だけで、失敗の報告は標準エラーへ出す。
/// 引数・出力・終了コードは `wire_server::replica_promote_opt`。
#[cfg(unix)]
fn run_replica_promote(args: &[String]) -> ExitCode {
    use engine::storage::{PromoteError, Storage};
    use wire_server::{backup_opt, replica_promote_opt as opt, restore_opt, verify_opt};

    let parsed = match opt::parse(args) {
        Ok(o) => o,
        Err(msg) => {
            engine::log_stderr!("wire-server: replica-promote: {msg}");
            return ExitCode::from(opt::EXIT_USAGE);
        }
    };
    // 整合検査（元ファイルへは書き込まない）。矛盾・検査できない項目があれば昇格しない。
    let mut leftover = None;
    let verified = restore_opt::verify_db(
        &parsed.db,
        &engine::storage::IntegrityOptions::default(),
        &mut leftover,
    );
    if let Some(p) = &leftover {
        report_leftover("replica-promote", p);
    }
    match verified {
        Ok((report, _)) => {
            let code = verify_opt::classify(&report);
            if code != 0 {
                engine::log_stderr!(
                    "wire-server: replica-promote: integrity check did not pass; \
                     the database was not changed (run verify for details)"
                );
                return ExitCode::from(code);
            }
        }
        Err(e) => {
            // 使用中だけは、運用手順（レプリカの停止）に合わせた文言にする。
            let msg = match e {
                restore_opt::RestoreError::SourceInUse => {
                    "database is in use by another process (stop the replica first)"
                }
                _ => restore_opt::verify_failure_message(&e),
            };
            engine::log_stderr!("wire-server: replica-promote: {msg}");
            return ExitCode::from(match e {
                restore_opt::RestoreError::InvalidSource => opt::EXIT_USAGE,
                _ => opt::EXIT_FAILURE,
            });
        }
    }
    let mut storage = match Storage::open(&parsed.db) {
        Ok(s) => s,
        Err(e) => {
            if backup_opt::is_already_open(&e) {
                engine::log_stderr!(
                    "wire-server: replica-promote: database is in use by another process \
                     (stop the replica first)"
                );
            } else {
                engine::log_stderr!("wire-server: replica-promote: failed to open database");
            }
            return ExitCode::from(opt::EXIT_FAILURE);
        }
    };
    match storage.promote_replica() {
        Ok(report) => {
            // 昇格は確定済み。報告の書き込み失敗を「DB は変わらない」終了コード 1 にしてはならない
            // （運用者が再実行すると timeline がさらに分岐する）。専用の終了コードと診断で知らせる。
            if write_stdout(&opt::success_report(report.applied_lsn)).is_err() {
                engine::log_stderr!("{}", opt::output_failed_message(report.applied_lsn));
                return ExitCode::from(opt::EXIT_PROMOTED_OUTPUT_FAILED);
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            engine::log_stderr!("wire-server: replica-promote: {e}");
            ExitCode::from(match e {
                PromoteError::NotReplicaBase | PromoteError::BaseDiscontinuous => {
                    opt::EXIT_NOT_REPLICA_BASE
                }
                _ => opt::EXIT_FAILURE,
            })
        }
    }
}

/// `oid-floor --db <path> (--show | --floor <N>)` サブコマンド（Issue #4382）。排他で開いた停止中の DB に対し、
/// 状態を標準出力へ 1 行出す、または下限を与えて払い出しの停止を解く。引数・出力・終了コードは
/// `wire_server::oid_floor_opt`。エラー文にパスを含めない。
#[cfg(unix)]
fn run_oid_floor(args: &[String]) -> ExitCode {
    use engine::catalog::oid_floor::OidFloorError;
    use engine::storage::Storage;
    use wire_server::oid_floor_opt::{self as opt, OidFloorAction};

    let parsed = match opt::parse(args) {
        Ok(o) => o,
        Err(msg) => {
            engine::log_stderr!("wire-server: oid-floor: {msg}");
            return ExitCode::from(opt::EXIT_USAGE);
        }
    };
    let mut storage = match Storage::open(&parsed.db) {
        Ok(s) => s,
        Err(e) => {
            if wire_server::backup_opt::is_already_open(&e) {
                engine::log_stderr!(
                    "wire-server: oid-floor: database is in use by another process (stop the server first)"
                );
            } else {
                engine::log_stderr!("wire-server: oid-floor: failed to open database");
            }
            return ExitCode::from(opt::EXIT_FAILURE);
        }
    };
    let result = match parsed.action {
        OidFloorAction::Show => storage.oid_floor_status(),
        OidFloorAction::SetFloor(n) => storage.set_oid_floor(n),
    };
    match result {
        Ok(st) => {
            let text = match parsed.action {
                OidFloorAction::Show => opt::status_report(st.suspended, st.floor, st.minimum),
                OidFloorAction::SetFloor(_) => opt::done_report(st.floor),
            };
            if write_stdout(&text).is_err() {
                if matches!(parsed.action, OidFloorAction::SetFloor(_)) {
                    engine::log_stderr!("{}", opt::output_failed_message(st.floor));
                    return ExitCode::from(opt::EXIT_SET_OUTPUT_FAILED);
                }
                return ExitCode::from(opt::EXIT_FAILURE);
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            engine::log_stderr!("wire-server: oid-floor: {e}");
            ExitCode::from(match e {
                OidFloorError::OutOfRange | OidFloorError::BelowMinimum => opt::EXIT_FLOOR_REJECTED,
                _ => opt::EXIT_FAILURE,
            })
        }
    }
}

#[cfg(not(unix))]
fn run_oid_floor(_args: &[String]) -> ExitCode {
    engine::log_stderr!("wire-server: oid-floor is supported only on unix platforms");
    ExitCode::from(wire_server::backup_opt::EXIT_USAGE)
}

#[cfg(not(unix))]
fn run_replica_promote(_args: &[String]) -> ExitCode {
    engine::log_stderr!("wire-server: replica-promote is supported only on unix platforms");
    ExitCode::from(wire_server::backup_opt::EXIT_USAGE)
}

/// `restore --from <backup> --db <path>` サブコマンド（Issue #2156・RECOVER-13 (3)(7) ポインタ）。
/// 公開手順と終了コードは `wire_server::restore_opt`。検査に通らなかったときの報告は標準エラーへ出す
/// （標準出力は成功時の要約だけ）。
fn run_restore(args: &[String]) -> ExitCode {
    use wire_server::{backup_opt, restore_opt};

    let parsed = match restore_opt::parse(args) {
        Ok(p) => p,
        Err(msg) => {
            engine::log_stderr!("wire-server: restore: {msg}");
            return ExitCode::from(backup_opt::EXIT_USAGE);
        }
    };
    // Issue #3094: 前回の異常終了が復元先の親に残した一時名を、自分の一時コピーを作る前に掃除する。
    // 掃除の失敗・見送りで復元は失敗させない（終了コードの意味は変えない）。
    // 明示された入力（--from・--incremental・--generation-state）が一時名の形式なら掃除を見送る。
    let protected: Vec<&std::path::Path> = std::iter::once(parsed.from.as_path())
        .chain(parsed.incrementals.iter().map(|p| p.as_path()))
        .chain(parsed.generation_state.as_deref())
        .collect();
    if let Some((dir, s)) = restore_opt::sweep_stale_restore_temps(&parsed.db, &protected) {
        for line in wire_server::change_log_archive::stale_temp_report_lines("restore", &dir, &s) {
            engine::log_stderr!("{line}");
        }
    }
    let mut leftover = None;
    let result = restore_opt::restore_with_args(&parsed, &mut leftover);
    if matches!(
        &result,
        Err(restore_opt::RestoreError::UncheckedContentPublished)
    ) {
        // 検査していない内容が公開先に残っている（取り消しの削除に失敗）。終了コードは 1。
        engine::log_stderr!(
            "wire-server: restore: WARNING: {} holds content that was not checked; \
             delete it manually",
            parsed.db.display()
        );
    }
    if let Some(p) = &leftover {
        // 公開しなかった経路で一時コピーを消せなかった。終了コードは失敗の種別のまま通知する。
        report_leftover("restore", p);
    }
    let (code, msg) = restore_opt::classify(&result);
    match (&result, code) {
        (Ok(_), 0) => {
            if write_stdout(&format!("restore written: {msg}\n")).is_err() {
                return ExitCode::from(backup_opt::EXIT_FAILURE);
            }
            ExitCode::SUCCESS
        }
        (Err(restore_opt::RestoreError::NotConsistent(report)), _) => {
            engine::log_stderr!("wire-server: restore: {msg}");
            for line in wire_server::verify_opt::render(report).lines() {
                engine::log_stderr!("{line}");
            }
            ExitCode::from(code)
        }
        _ => {
            engine::log_stderr!("wire-server: restore: {msg}");
            ExitCode::from(code)
        }
    }
}

/// `change-log-verify --archive-dir <dir> [--db <path>]` サブコマンド（Issue #2167・RECOVER-14 ポインタ）。
/// アーカイブ先のセグメントを検証し、欠落（LSN の飛び・先頭や末尾の紛失）・チェックサム不一致・別 DB／別
/// timeline を非 0 終了で知らせる。`--db` を付けると停止中の DB のメタ情報（DB 識別子・timeline・有効化時の
/// 世代・水位）と突き合わせ、付けなければディレクトリ内の整合だけを検査する。アーカイブ先のファイルも
/// DB も変更しない（`--db` は engine の読み取り専用 open〔`ReadOnlyStorage`〕で開く。書き込みを要する状態の
/// DB は拒否し、コピーでの検査を案内する）。結果は運用者向けの標準出力（パス・テナント情報を含まない）。
fn run_change_log_verify(args: &[String]) -> ExitCode {
    use wire_server::change_log_opt;

    let parsed = match change_log_opt::parse_verify(args) {
        Ok(p) => p,
        Err(msg) => {
            engine::log_stderr!("wire-server: change-log-verify: {msg}");
            return ExitCode::from(change_log_opt::EXIT_VERIFY_USAGE);
        }
    };
    // `--base`: 保持しているフルバックアップの最も古い終点より前を、意図して消したアーカイブとして検査する
    // （Issue #3092）。DB を読み取り専用で開く前に、DB と各バックアップの位置を読む（同じファイルを
    // 二重に開かない）。DB 識別子・timeline が食い違うバックアップは拒否する（検査の緩和に使わせない）。
    let retained_from = match (&parsed.db, parsed.bases.is_empty()) {
        (Some(db), false) => match retained_from_bases(db, &parsed.bases) {
            Ok(l) => Some(l),
            Err(msg) => {
                engine::log_stderr!("wire-server: change-log-verify: {msg}");
                return ExitCode::from(change_log_opt::EXIT_VERIFY_FAILED);
            }
        },
        _ => None,
    };
    let result = match &parsed.db {
        Some(db) => match engine::storage::ReadOnlyStorage::open(db) {
            Ok(ro) => match retained_from {
                Some(l) => ro.verify_change_log_archive_from(&parsed.dir, l),
                None => ro.verify_change_log_archive(&parsed.dir),
            },
            Err(e) => {
                let msg = match e {
                    engine::storage::ReadOnlyOpenError::InUse => {
                        "database is in use by another process (stop the server first)"
                    }
                    engine::storage::ReadOnlyOpenError::NeedsWrite => {
                        "database needs repair or upgrade before it can be opened read-only \
                         (verify a copy, or start the server once)"
                    }
                    _ => "failed to open database",
                };
                engine::log_stderr!("wire-server: change-log-verify: {msg}");
                return ExitCode::from(change_log_opt::EXIT_VERIFY_FAILED);
            }
        },
        None => engine::storage::verify_archive_dir(
            &parsed.dir,
            &engine::storage::ArchiveExpectation::default(),
        ),
    };
    match result {
        Ok(s) => {
            let range = match (s.first_lsn, s.last_lsn) {
                (Some(a), Some(b)) => format!("{a}..{b}"),
                _ => "none".to_string(),
            };
            println!(
                "change log archive ok: segments={} records={} lsn={range}",
                s.segments, s.records
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            engine::log_stderr!("wire-server: change-log-verify: {e}");
            ExitCode::from(change_log_opt::EXIT_VERIFY_FAILED)
        }
    }
}

/// `change-log-verify --base` の始点（保持しているフルバックアップの最も古い終点の次）を求める。
/// DB と各バックアップの DB 識別子・timeline が一致しなければ拒否する。エラー文は固定の英語。
fn retained_from_bases(
    db: &std::path::Path,
    bases: &[std::path::PathBuf],
) -> Result<u64, &'static str> {
    let db_point = engine::storage::retention_point_of(db)
        .map_err(|_| "failed to read the database position (stop the server first)")?;
    let mut min_end = u64::MAX;
    for b in bases {
        let p = engine::storage::retention_point_of(b)
            .map_err(|_| "failed to read a --base backup as a full backup")?;
        if p.db_id != db_point.db_id || p.timeline != db_point.timeline {
            return Err("a --base backup belongs to a different database or timeline");
        }
        min_end = min_end.min(p.end_lsn);
    }
    min_end
        .checked_add(1)
        .ok_or("a --base backup position is out of range")
}

/// `change-log-cleanup` サブコマンド（Issue #3092・RECOVER-14 (7) のポインタ）。保持しているフルバックアップ
/// （`--backup`）から PITR するのに要らないアーカイブ済みセグメントだけを、先頭から連続して消す。既定は
/// dry-run（消す予定の件数と LSN 範囲を出力するだけ）で、`--execute` を付けたときだけ消す。バックアップが
/// 1 つも無い・識別子の不一致・アーカイブの検証失敗・他者が書けるアーカイブ先では何も消さない。
/// 出力は運用者向けの標準出力（パス・テナント情報を含まない）。終了コード: 0 成功・1 失敗・2 引数の不備。
fn run_change_log_cleanup(args: &[String]) -> ExitCode {
    use wire_server::change_log_cleanup_opt as opt;

    let parsed = match opt::parse(args) {
        Ok(p) => p,
        Err(msg) => {
            engine::log_stderr!("wire-server: change-log-cleanup: {msg}");
            return ExitCode::from(opt::EXIT_USAGE);
        }
    };
    let fail = |e: &dyn std::fmt::Display| {
        engine::log_stderr!("wire-server: change-log-cleanup: {e}");
        ExitCode::from(opt::EXIT_FAILED)
    };
    let mut backups = Vec::with_capacity(parsed.backups.len());
    for b in &parsed.backups {
        match engine::storage::retention_point_of(b) {
            Ok(p) => backups.push(p),
            Err(e) => return fail(&e),
        }
    }
    let db = match &parsed.db {
        Some(path) => match engine::storage::retention_point_of(path) {
            Ok(p) => Some(p),
            Err(e) => return fail(&e),
        },
        None => None,
    };
    let now_us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_micros()).ok());
    let Some(now_us) = now_us else {
        return fail(&"system clock is out of range");
    };
    let policy = engine::storage::CleanupPolicy {
        backups,
        db,
        keep_secs: parsed.keep_secs,
        keep_segments: parsed.keep_segments,
        now_us,
    };
    let plan = match engine::storage::plan_archive_cleanup(&parsed.dir, &policy) {
        Ok(p) => p,
        Err(e) => return fail(&e),
    };
    let range = match plan.lsn_range() {
        Some((a, b)) => format!("{a}..{b}"),
        None => "none".to_string(),
    };
    if !parsed.execute {
        println!(
            "change log cleanup (dry-run): segments={} lsn={range} cutoff={}",
            plan.segments(),
            plan.cutoff()
        );
        return ExitCode::SUCCESS;
    }
    match engine::storage::execute_archive_cleanup(&parsed.dir, &plan) {
        Ok(r) => {
            println!(
                "change log cleanup (removed): segments={} lsn={range} cutoff={}",
                r.removed,
                plan.cutoff()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            if let engine::storage::CleanupError::Partial { removed } = &e {
                println!("change log cleanup (partial): segments={removed}");
            }
            fail(&e)
        }
    }
}

/// `change-log-disable --db <path> [--discard-unarchived]` サブコマンド（Issue #3093・RECOVER-14 ポインタ。
/// 設計は `docs/design/change-log-pitr.md` の D13）。停止中の DB の変更ログを無効化し、有効にしない起動・
/// 書き込みができる状態へ戻す。未アーカイブのレコードが在ると既定では拒否し（終了コード 1）、
/// `--discard-unarchived` の明示でだけ破棄する。稼働中のサーバーが開いている DB は拒否する。
/// 標準出力・標準エラーは固定文言（件数・LSN・パスを含めない）。
fn run_change_log_disable(args: &[String]) -> ExitCode {
    use engine::storage::{DisableOptions, Storage};
    use wire_server::{backup_opt, change_log_opt};

    let parsed = match change_log_opt::parse_disable(args) {
        Ok(p) => p,
        Err(msg) => {
            engine::log_stderr!("wire-server: change-log-disable: {msg}");
            return ExitCode::from(change_log_opt::EXIT_DISABLE_USAGE);
        }
    };
    let mut storage = match Storage::open(&parsed.db) {
        Ok(s) => s,
        Err(e) => {
            if backup_opt::is_already_open(&e) {
                engine::log_stderr!(
                    "wire-server: change-log-disable: database is in use by another process \
                     (stop the server first)"
                );
            } else {
                engine::log_stderr!("wire-server: change-log-disable: failed to open database");
            }
            return ExitCode::from(change_log_opt::EXIT_DISABLE_FAILED);
        }
    };
    let opts = DisableOptions {
        discard_unarchived: parsed.discard_unarchived,
    };
    match storage.disable_change_log(&opts) {
        Ok(()) => {
            println!("{}", change_log_opt::DISABLED_MESSAGE);
            ExitCode::SUCCESS
        }
        Err(e) => {
            engine::log_stderr!("wire-server: change-log-disable: {e}");
            ExitCode::from(change_log_opt::EXIT_DISABLE_FAILED)
        }
    }
}

/// `backup --socket` の経路 (ii): 稼働中のサーバーの運用者専用ソケットへ出力先を依頼し、
/// 応答の結果コードをそのまま終了コードにする（Issue #2152）。
#[cfg(unix)]
fn run_backup_via_socket(sock: &std::path::Path, out: &std::path::Path) -> ExitCode {
    if let Err(msg) = wire_server::backup_socket::check_socket_owner(sock) {
        engine::log_stderr!("wire-server: backup: {msg}");
        return ExitCode::from(wire_server::backup_opt::EXIT_USAGE);
    }
    match wire_server::backup_socket::request(sock, out) {
        Ok(r) => match r.counts {
            Some((tables, entries)) if r.code == 0 => {
                println!("backup written: tables={tables} entries={entries}");
                ExitCode::SUCCESS
            }
            _ => {
                engine::log_stderr!(
                    "wire-server: backup: {}",
                    wire_server::backup_socket::code_message(r.code)
                );
                ExitCode::from(r.code)
            }
        },
        Err(msg) => {
            engine::log_stderr!("wire-server: backup: {msg}");
            ExitCode::from(wire_server::backup_opt::EXIT_FAILURE)
        }
    }
}

/// `backup-incremental --socket` の経路: ベースの終点（フルバックアップは読み取り専用で開き、増分は全体を
/// 検証する）を CLI 側で読み、終点と出力先をサーバーへ依頼する。サーバーは運用者指定のファイルを開かない。
/// 応答の結果コードをそのまま終了コードにし、メッセージは固定文言だけを出す（Issue #3098）。
#[cfg(unix)]
fn run_backup_incremental_via_socket(
    sock: &std::path::Path,
    base: &std::path::Path,
    out: &std::path::Path,
) -> ExitCode {
    use wire_server::{backup_opt, backup_socket, incremental_opt};

    if let Err(msg) = backup_socket::check_socket_owner(sock) {
        engine::log_stderr!("wire-server: backup-incremental: {msg}");
        return ExitCode::from(backup_opt::EXIT_USAGE);
    }
    let point = match engine::storage::chain_point_of(base) {
        Ok(p) => p,
        Err(e) => {
            let (code, msg) = incremental_opt::classify(&Err(e));
            engine::log_stderr!("wire-server: backup-incremental: {msg}");
            return ExitCode::from(code);
        }
    };
    match backup_socket::request_incremental(sock, &point, out) {
        Ok(r) => match r.records {
            Some(records) if r.code == 0 => {
                if write_stdout(&format!("backup-incremental written: records={records}\n"))
                    .is_err()
                {
                    return ExitCode::from(backup_opt::EXIT_FAILURE);
                }
                ExitCode::SUCCESS
            }
            _ => {
                engine::log_stderr!(
                    "wire-server: backup-incremental: {}",
                    backup_socket::incremental_code_message(r.code)
                );
                ExitCode::from(r.code)
            }
        },
        Err(msg) => {
            engine::log_stderr!("wire-server: backup-incremental: {msg}");
            ExitCode::from(backup_opt::EXIT_FAILURE)
        }
    }
}

#[cfg(not(unix))]
fn run_backup_incremental_via_socket(
    _sock: &std::path::Path,
    _base: &std::path::Path,
    _out: &std::path::Path,
) -> ExitCode {
    engine::log_stderr!(
        "wire-server: backup-incremental: --socket is supported only on unix platforms"
    );
    ExitCode::from(wire_server::backup_opt::EXIT_USAGE)
}

#[cfg(not(unix))]
fn run_backup_via_socket(_sock: &std::path::Path, _out: &std::path::Path) -> ExitCode {
    engine::log_stderr!("wire-server: backup: --socket is supported only on unix platforms");
    ExitCode::from(wire_server::backup_opt::EXIT_USAGE)
}

/// `hash-password` サブコマンド: stdin からパスワードを 1 行読み、新規 salt を
/// 生成して PHC 文字列を stdout へ出力する。パスワードを引数・ログに残さない。
/// `hash-password [--with-scram-sha-256]` サブコマンド。既定は従来どおり PHC
/// のみを出力する。`--with-scram-sha-256`（WIRE-18）を
/// 付けると、ユーザーストアの 4 番目のフィールド（`username:tenant_id:` より
/// 後ろの部分。`phc:scram_verifier`）を出力する。未知の追加引数は fail-closed
/// に拒否する（typo で `--with-scram-sha-256` のつもりが無視される事故を防ぐため）。
fn run_hash_password(args: &[String]) -> ExitCode {
    let mut with_scram = false;
    for arg in args {
        match arg.as_str() {
            "--with-scram-sha-256" => with_scram = true,
            other => {
                engine::log_stderr!("wire-server: hash-password: unknown argument: {other}");
                return ExitCode::FAILURE;
            }
        }
    }

    let mut password = String::new();
    if let Err(e) = std::io::stdin().read_line(&mut password) {
        engine::log_stderr!("wire-server: failed to read password from stdin: {e}");
        return ExitCode::FAILURE;
    }
    let password = password.trim_end_matches(['\n', '\r']);
    if password.is_empty() {
        engine::log_stderr!("wire-server: empty password is not allowed");
        return ExitCode::FAILURE;
    }

    let salt = match auth::generate_salt() {
        Ok(s) => s,
        Err(e) => {
            engine::log_stderr!("wire-server: failed to read salt from CSPRNG: {e}");
            return ExitCode::FAILURE;
        }
    };

    let phc = match auth::argon2id::encode_phc(password.as_bytes(), &salt, &auth::DEFAULT_PARAMS) {
        Ok(phc) => phc,
        Err(e) => {
            engine::log_stderr!("wire-server: failed to compute password hash: {e}");
            return ExitCode::FAILURE;
        }
    };

    if !with_scram {
        println!("{phc}");
        return ExitCode::SUCCESS;
    }

    // SASLprep（RFC 4013）は自作しない。印字可能 ASCII 以外を含むパスワードは
    // 拒否する（`scram::generate_verifier` の制約。README に明記）。
    let scram_salt = match auth::generate_salt() {
        Ok(s) => s,
        Err(e) => {
            engine::log_stderr!("wire-server: failed to read salt from CSPRNG: {e}");
            return ExitCode::FAILURE;
        }
    };
    match auth::scram::generate_verifier(
        password.as_bytes(),
        &scram_salt,
        auth::scram::SCRAM_ITERATIONS,
    ) {
        Ok(verifier) => {
            println!("{phc}:{}", verifier.to_verifier_string());
            ExitCode::SUCCESS
        }
        Err(e) => {
            engine::log_stderr!(
                "wire-server: failed to compute SCRAM verifier: {e:?} \
                 (password must contain only printable ASCII characters, 0x20-0x7e)"
            );
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // workspace の雛形が成立していること（wire-server から engine への path 依存が
    // リンクできること）を確認する smoke テスト。対象ビヘイビア ID なし。
    #[test]
    fn engine_is_linked() {
        assert_eq!(engine::ENGINE_NAME, "engine");
    }

    // TASK-117（PLAN-9）: `--planner-endpoint`／`--planner-model`／
    // `--embedder-hashing-dim` の引数パース単体テスト。wire 経由の実行契約
    // （fail-closed 応答の中身）は `tests/wire_using_plan.rs` が担う。
    //
    // `build_query_planner`/`build_hashing_embedder` の `Ok` 側（`Box<dyn
    // LlmClient>`/`Box<dyn Embedder>`）は `Debug` を実装しないため
    // `unwrap_err()` が使えない。`Result::err()` で `Option<String>` へ変換して
    // から展開する（`Err` の中身＝`String` のみを見る、両関数共通のヘルパー）。
    fn expect_err<T>(result: Result<T, String>) -> String {
        result.err().expect("expected an error")
    }

    #[test]
    fn build_query_planner_accepts_loopback_host_and_port() {
        build_query_planner("127.0.0.1:11434", "dummy-model").expect("valid endpoint/model");
    }

    #[test]
    fn build_query_planner_rejects_missing_colon() {
        let err = expect_err(build_query_planner("127.0.0.1", "dummy-model"));
        assert!(err.contains("host:port"), "unexpected error: {err}");
    }

    #[test]
    fn build_query_planner_rejects_empty_host() {
        let err = expect_err(build_query_planner(":11434", "dummy-model"));
        assert!(err.contains("host:port"), "unexpected error: {err}");
    }

    #[test]
    fn build_query_planner_rejects_non_numeric_port() {
        let err = expect_err(build_query_planner("127.0.0.1:not-a-port", "dummy-model"));
        assert!(err.contains("port"), "unexpected error: {err}");
    }

    #[test]
    fn build_query_planner_rejects_non_loopback_ip_host() {
        // `OllamaConfig::with_host` が非 loopback IP リテラルを構築時点で拒否する
        // 既存契約（TASK-72 未実装のうちは平文接続を loopback へ限定する）を、
        // CLI 経由でも維持できていることを確認する。
        let err = expect_err(build_query_planner("10.0.0.5:11434", "dummy-model"));
        assert!(!err.is_empty());
    }

    #[test]
    fn build_query_planner_rejects_empty_model_name() {
        let err = expect_err(build_query_planner("127.0.0.1:11434", ""));
        assert!(err.contains("empty"), "unexpected error: {err}");
    }

    #[test]
    fn build_query_planner_rejects_model_name_with_control_characters() {
        let err = expect_err(build_query_planner("127.0.0.1:11434", "bad\nmodel"));
        assert!(err.contains("control"), "unexpected error: {err}");
    }

    #[test]
    fn build_query_planner_rejects_overlong_model_name() {
        let long_name = "a".repeat(257);
        let err = expect_err(build_query_planner("127.0.0.1:11434", &long_name));
        assert!(err.contains("256"), "unexpected error: {err}");
    }

    #[test]
    fn build_hashing_embedder_accepts_valid_dim() {
        build_hashing_embedder("16").expect("valid dim");
    }

    #[test]
    fn build_hashing_embedder_rejects_zero_dim() {
        expect_err(build_hashing_embedder("0"));
    }

    #[test]
    fn build_hashing_embedder_rejects_non_numeric_dim() {
        let err = expect_err(build_hashing_embedder("not-a-number"));
        assert!(err.contains("invalid dimension"), "unexpected error: {err}");
    }

    #[test]
    fn build_hashing_embedder_rejects_dim_exceeding_max() {
        // `MAX_EMBEDDER_DIM`（= `storage::MAX_EMBEDDING_DIM`）を超える値は
        // `HashingEmbedder::new` が `Result::Err` で拒否する契約
        // （`embedding.rs` モジュールドキュメント参照）。上限値そのものは
        // engine 側の実装既定であり本テストでは転記せず、`u32::MAX` という
        // どの上限設定でも確実に超過する値で契約を確認する。
        expect_err(build_hashing_embedder(&u32::MAX.to_string()));
    }

    // Issue #656・#657: `--search-engine`／`--hnsw-*` の解決結果パーステスト。
    // wire 経由の実行契約（`EXPLAIN` 一致・RLS 非漏えい）は
    // `tests/wire_search_engine_opt.rs`（in-process）・
    // `tests/wire_search_engine_cli.rs`（子プロセス）が担う。

    const EMPTY_TUNING: RawHnswTuning<'static> = RawHnswTuning {
        full_scan_ratio: None,
        acorn_max_visible_ratio: None,
        sparse_visited_max: None,
    };

    #[test]
    fn resolve_search_engine_none_is_default_engine_core_open_path() {
        // R2: 未指定は `EngineCore::open` をそのまま通す契約の入口
        // （`run_server` 側の分岐は `None` を既存経路として扱う）。
        assert_eq!(resolve_search_engine(None, &EMPTY_TUNING), Ok(None));
    }

    #[test]
    fn resolve_search_engine_default_token_is_also_none() {
        assert_eq!(
            resolve_search_engine(Some("default"), &EMPTY_TUNING),
            Ok(None)
        );
    }

    #[test]
    fn resolve_search_engine_accepts_hnsw_variants() {
        for tok in ["hnsw", "hnsw_f16", "hnsw_i8"] {
            let kind = resolve_search_engine(Some(tok), &EMPTY_TUNING)
                .unwrap_or_else(|e| panic!("expected {tok:?} to resolve, got error: {e}"));
            assert!(kind.is_some(), "expected Some(kind) for {tok:?}");
        }
    }

    #[test]
    fn resolve_search_engine_rejects_unknown_value_fail_closed() {
        // R3: 不正な値は既定へ読み替えず起動エラーにする。
        let err = expect_err(resolve_search_engine(Some("bogus"), &EMPTY_TUNING));
        assert!(err.contains("--search-engine"), "unexpected error: {err}");
    }

    #[test]
    fn resolve_search_engine_rejects_case_variant() {
        // 厳密一致のみ受理（`search_engine_opt::parse` の契約）。
        expect_err(resolve_search_engine(Some("HNSW"), &EMPTY_TUNING));
    }

    // Issue #657: `--hnsw-*` 探索パラメータ opt-in の `resolve_search_engine`
    // 結線テスト。フラグ単位のパース・意味検証自体は
    // `search_engine_opt::tests` が担うため、ここでは「未パース raw 文字列 →
    // `SearchEngineKind`」の配線と D1（`Default` との組合せ拒否）を確認する。

    #[test]
    fn resolve_search_engine_accepts_hnsw_with_valid_tuning() {
        let tuning = RawHnswTuning {
            full_scan_ratio: Some("1/4"),
            acorn_max_visible_ratio: Some("1/2"),
            sparse_visited_max: Some("8"),
        };
        let kind = resolve_search_engine(Some("hnsw"), &tuning)
            .expect("valid tuning must resolve")
            .expect("Some for hnsw");
        let engine::search_engine::SearchEngineKind::Hnsw(params) = kind else {
            panic!("expected Hnsw kind");
        };
        assert_eq!(
            params.full_scan_ratio(),
            engine::hnsw::Ratio {
                numerator: 1,
                denominator: 4
            }
        );
        assert_eq!(
            params.acorn_max_visible_ratio(),
            Some(engine::hnsw::Ratio {
                numerator: 1,
                denominator: 2
            })
        );
        assert_eq!(params.sparse_visited_max(), 8);
    }

    #[test]
    fn resolve_search_engine_rejects_tuning_without_opt_in_engine() {
        // D1: `--search-engine` 未指定のまま `--hnsw-*` を指定する構成は
        // fail-closed で拒否する（黙って無視しない）。
        let tuning = RawHnswTuning {
            full_scan_ratio: Some("1/4"),
            acorn_max_visible_ratio: None,
            sparse_visited_max: None,
        };
        let err = expect_err(resolve_search_engine(None, &tuning));
        assert!(err.contains("--search-engine"), "unexpected error: {err}");

        let err = expect_err(resolve_search_engine(Some("default"), &tuning));
        assert!(err.contains("--search-engine"), "unexpected error: {err}");
    }

    #[test]
    fn resolve_search_engine_rejects_malformed_ratio_with_flag_name() {
        let tuning = RawHnswTuning {
            full_scan_ratio: Some("not-a-ratio"),
            acorn_max_visible_ratio: None,
            sparse_visited_max: None,
        };
        let err = expect_err(resolve_search_engine(Some("hnsw"), &tuning));
        assert!(
            err.contains(wire_server::search_engine_opt::FULL_SCAN_RATIO_FLAG),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_search_engine_rejects_semantically_invalid_ratio_with_flag_name() {
        let tuning = RawHnswTuning {
            full_scan_ratio: Some("1/0"),
            acorn_max_visible_ratio: None,
            sparse_visited_max: None,
        };
        let err = expect_err(resolve_search_engine(Some("hnsw"), &tuning));
        assert!(
            err.contains(wire_server::search_engine_opt::FULL_SCAN_RATIO_FLAG),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_search_engine_rejects_malformed_sparse_visited_max_with_flag_name() {
        let tuning = RawHnswTuning {
            full_scan_ratio: None,
            acorn_max_visible_ratio: None,
            sparse_visited_max: Some("not-a-number"),
        };
        let err = expect_err(resolve_search_engine(Some("hnsw_i8"), &tuning));
        assert!(
            err.contains(wire_server::search_engine_opt::SPARSE_VISITED_MAX_FLAG),
            "unexpected error: {err}"
        );
    }

    // Issue #734: `--surface` の解決結果パーステスト。wire 経由の実行契約
    // （受理・拒否の外形挙動）は `tests/http1_surface_select.rs`（子プロセス）が
    // 担う。

    #[test]
    fn resolve_surface_none_is_sql() {
        assert_eq!(
            resolve_surface(None),
            Ok(wire_server::surface::Surface::Sql)
        );
    }

    #[test]
    fn resolve_surface_accepts_both_tokens() {
        assert_eq!(
            resolve_surface(Some("sql")),
            Ok(wire_server::surface::Surface::Sql)
        );
        assert_eq!(
            resolve_surface(Some("nosql")),
            Ok(wire_server::surface::Surface::Nosql)
        );
    }

    #[test]
    fn resolve_surface_rejects_unknown_value_fail_closed() {
        let err = expect_err(resolve_surface(Some("bogus")));
        assert!(
            err.contains(wire_server::surface::FLAG),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_surface_rejects_case_variant() {
        // 厳密一致のみ受理（`surface::parse` の契約）。
        expect_err(resolve_surface(Some("SQL")));
    }

    // Issue #940: `--auth-method` の解決結果パーステスト。wire 経由の実行契約
    // （SASL 往復・起動時 fail-closed 検証）は `tests/wire18_scram.rs`・
    // `tests/wire_auth_method_cli.rs`（子プロセス）が担う。

    #[test]
    fn resolve_auth_method_none_is_cleartext_default() {
        assert_eq!(
            resolve_auth_method(None),
            Ok(wire_server::auth::AuthMethod::Cleartext)
        );
    }

    #[test]
    fn resolve_auth_method_accepts_both_tokens() {
        assert_eq!(
            resolve_auth_method(Some("cleartext")),
            Ok(wire_server::auth::AuthMethod::Cleartext)
        );
        assert_eq!(
            resolve_auth_method(Some("scram-sha-256")),
            Ok(wire_server::auth::AuthMethod::ScramSha256)
        );
    }

    #[test]
    fn resolve_auth_method_rejects_unknown_value_fail_closed() {
        let err = expect_err(resolve_auth_method(Some("bogus")));
        assert!(
            err.contains(wire_server::auth_method_opt::FLAG),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_auth_method_rejects_case_variant() {
        expect_err(resolve_auth_method(Some("SCRAM-SHA-256")));
    }

    // Issue #850: `--durability` の解決・`open_engine_core` 4 分岐の単体テスト。
    // 子プロセス経由の外形的検証（起動受理・拒否・警告出力）は
    // `tests/wire_durability_cli.rs` が担う。

    #[test]
    fn resolve_durability_none_is_immediate_default() {
        assert_eq!(
            resolve_durability(None),
            Ok(engine::storage::WriteDurability::default())
        );
        assert_eq!(
            engine::storage::WriteDurability::default(),
            engine::storage::WriteDurability::Immediate
        );
    }

    #[test]
    fn resolve_durability_accepts_both_tokens() {
        assert_eq!(
            resolve_durability(Some("immediate")),
            Ok(engine::storage::WriteDurability::Immediate)
        );
        assert_eq!(
            resolve_durability(Some("none")),
            Ok(engine::storage::WriteDurability::None)
        );
    }

    #[test]
    fn resolve_durability_rejects_unknown_value_fail_closed() {
        let err = expect_err(resolve_durability(Some("sync")));
        assert!(
            err.contains(wire_server::durability_opt::FLAG),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_durability_rejects_case_variant() {
        // 厳密一致のみ受理（`durability_opt::parse` の契約）。
        expect_err(resolve_durability(Some("Immediate")));
    }

    // Issue #1065: `--hnsw-scope` の解決の単体テスト。子プロセス経由の外形的
    // 検証（起動受理・拒否・重複指定・値欠落）は `tests/wire_hnsw_scope_cli.rs`
    // が担う。

    #[test]
    fn resolve_hnsw_scope_none_is_all_default() {
        assert_eq!(
            resolve_hnsw_scope(None),
            Ok(engine::search_engine::HnswScope::All)
        );
    }

    #[test]
    fn resolve_hnsw_scope_accepts_both_tokens() {
        assert_eq!(
            resolve_hnsw_scope(Some("all")),
            Ok(engine::search_engine::HnswScope::All)
        );
        assert_eq!(
            resolve_hnsw_scope(Some("declared")),
            Ok(engine::search_engine::HnswScope::Declared)
        );
    }

    #[test]
    fn resolve_hnsw_scope_rejects_unknown_and_case_variant_fail_closed() {
        for raw in ["tables", "Declared", "", "all "] {
            let err = expect_err(resolve_hnsw_scope(Some(raw)));
            assert!(
                err.contains(wire_server::hnsw_scope_opt::FLAG),
                "unexpected error: {err}"
            );
        }
    }

    // Issue #967・#970: `--tls-cert`／`--tls-key`／`--tls-mode`／
    // `--tls-scram-channel-binding` の組合せ解決の単体テスト。子プロセス
    // 経由の外形的検証（起動受理・拒否・TLS ハンドシェイク完走・`08P01`
    // 平文拒否）は `tests/wire_tls_cli.rs` が担う。

    #[test]
    fn resolve_tls_options_none_when_all_unset() {
        assert_eq!(resolve_tls_options(None, None, None, None), Ok(None));
    }

    #[test]
    fn resolve_tls_options_mode_alone_is_rejected() {
        // D4: `--tls-mode` 単独指定は組合せ不正（`--hnsw-*` が
        // `--search-engine` を要求するのと同じ設計）。
        let err = expect_err(resolve_tls_options(None, None, Some("require"), None));
        assert!(
            err.contains(wire_server::tls_opt::MODE_FLAG),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_tls_options_scram_channel_binding_alone_is_rejected() {
        // `--tls-mode` と同じ組合せ不正の設計を `--tls-scram-channel-binding`
        // にも適用する（Issue #970）。
        let err = expect_err(resolve_tls_options(None, None, None, Some("enable")));
        assert!(
            err.contains(wire_server::tls_opt::SCRAM_CHANNEL_BINDING_FLAG),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_tls_options_cert_alone_is_rejected() {
        let err = expect_err(resolve_tls_options(
            Some(std::path::Path::new("cert.pem")),
            None,
            None,
            None,
        ));
        assert!(
            err.contains(wire_server::tls_opt::KEY_FLAG),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_tls_options_key_alone_is_rejected() {
        let err = expect_err(resolve_tls_options(
            None,
            Some(std::path::Path::new("key.pem")),
            None,
            None,
        ));
        assert!(
            err.contains(wire_server::tls_opt::CERT_FLAG),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_tls_options_mode_unset_defaults_to_require() {
        // D3: モード省略時の既定は安全側の `require`。
        let (cert, key, mode, scram_channel_binding) = resolve_tls_options(
            Some(std::path::Path::new("cert.pem")),
            Some(std::path::Path::new("key.pem")),
            None,
            None,
        )
        .expect("cert+key must be accepted")
        .expect("cert+key must yield Some");
        assert_eq!(cert, std::path::PathBuf::from("cert.pem"));
        assert_eq!(key, std::path::PathBuf::from("key.pem"));
        assert_eq!(mode, wire_server::tls_opt::TlsMode::Require);
        // Issue #970: 未指定時の既定は非提示（`false`）。libpq 相互運用実測
        // に基づく安全側の既定値（`docs/design/tls-channel-binding.md`）。
        assert!(!scram_channel_binding);
    }

    #[test]
    fn resolve_tls_options_accepts_explicit_allow() {
        let (_, _, mode, _) = resolve_tls_options(
            Some(std::path::Path::new("cert.pem")),
            Some(std::path::Path::new("key.pem")),
            Some("allow"),
            None,
        )
        .expect("cert+key+allow must be accepted")
        .expect("cert+key+allow must yield Some");
        assert_eq!(mode, wire_server::tls_opt::TlsMode::Allow);
    }

    #[test]
    fn resolve_tls_options_rejects_unknown_mode_value() {
        let err = expect_err(resolve_tls_options(
            Some(std::path::Path::new("cert.pem")),
            Some(std::path::Path::new("key.pem")),
            Some("prefer"),
            None,
        ));
        assert!(
            err.contains(wire_server::tls_opt::MODE_FLAG),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_tls_options_scram_channel_binding_unset_defaults_to_disabled() {
        // Issue #970: cert+key のみ指定した既存経路が壊れないことも確認する
        // （新フラグ追加が既定挙動を変えない回帰確認）。
        let (_, _, _, scram_channel_binding) = resolve_tls_options(
            Some(std::path::Path::new("cert.pem")),
            Some(std::path::Path::new("key.pem")),
            None,
            None,
        )
        .expect("cert+key must be accepted")
        .expect("cert+key must yield Some");
        assert!(!scram_channel_binding);
    }

    #[test]
    fn resolve_tls_options_accepts_explicit_enable() {
        let (_, _, _, scram_channel_binding) = resolve_tls_options(
            Some(std::path::Path::new("cert.pem")),
            Some(std::path::Path::new("key.pem")),
            None,
            Some("enable"),
        )
        .expect("cert+key+enable must be accepted")
        .expect("cert+key+enable must yield Some");
        assert!(scram_channel_binding);
    }

    #[test]
    fn resolve_tls_options_rejects_unknown_scram_channel_binding_value() {
        let err = expect_err(resolve_tls_options(
            Some(std::path::Path::new("cert.pem")),
            Some(std::path::Path::new("key.pem")),
            None,
            Some("true"),
        ));
        assert!(
            err.contains(wire_server::tls_opt::SCRAM_CHANNEL_BINDING_FLAG),
            "unexpected error: {err}"
        );
    }

    /// テストごとに衝突しない一時ディレクトリ（DB ファイルの置き場）を確保し、
    /// `Drop` で確実に削除するガード（`tests/wire_search_engine_cli.rs::
    /// TempFixtureDir` と同型）。`open_engine_core` のテストは redb ファイルを
    /// 実際に作成するため、テスト間の衝突・残留を避ける。
    struct TempDbDir {
        dir: std::path::PathBuf,
    }

    impl TempDbDir {
        fn new(label: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "wire-server-open-engine-core-{label}-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("system clock")
                    .as_nanos(),
                seq
            ));
            std::fs::create_dir(&dir).expect("create unique fixture dir");
            Self { dir }
        }

        fn db_path(&self) -> std::path::PathBuf {
            self.dir.join("db.redb")
        }
    }

    impl Drop for TempDbDir {
        fn drop(&mut self) {
            // 削除失敗はテストを失敗させず（Drop 内 panic は二重 panic の恐れがある）、
            // パスとエラーだけを stderr へ出す（Issue #1303）。
            if let Err(e) = std::fs::remove_dir_all(&self.dir) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!(
                        "warning: failed to remove temp entry {}: {e}",
                        self.dir.display()
                    );
                }
            }
        }
    }

    /// (true, None) セル: 既定 durability・既定エンジン。`EngineCore::open`
    /// 経路がそのまま通るため `search_engine_kind()` は既定エンジンを表す
    /// `Some(default_kind())` のまま（advisor 指摘 2: `open_engine_core` が
    /// 誤って `EngineCore::from_storage` を使うと構造的に `None` へ化ける
    /// ため、ここでしか検出できない非 vacuous な回帰点）。
    #[test]
    fn open_engine_core_default_durability_no_engine_keeps_default_kind() {
        let fixture = TempDbDir::new("default-default");
        let core = open_engine_core(
            &fixture.db_path(),
            engine::storage::WriteDurability::default(),
            None,
        )
        .expect("open default engine core");
        assert_eq!(
            core.search_engine_kind(),
            Some(engine::search_engine::default_kind())
        );
    }

    /// (false, None) セル: 非既定 durability・既定エンジン。
    /// `EngineCore::open_with_durability` 経由でも `search_engine_kind()` は
    /// 既定エンジンを表す `Some(default_kind())` のまま保たれること
    /// （`EngineCore::from_storage` を誤用していないことの検証。誤用すると
    /// `None` へ化ける）。
    #[test]
    fn open_engine_core_non_default_durability_no_engine_keeps_default_kind() {
        let fixture = TempDbDir::new("none-default");
        let core = open_engine_core(
            &fixture.db_path(),
            engine::storage::WriteDurability::None,
            None,
        )
        .expect("open non-default durability engine core");
        assert_eq!(
            core.search_engine_kind(),
            Some(engine::search_engine::default_kind())
        );
    }

    /// (false, Some(hnsw_kind)) セル: 非既定 durability・ANN opt-in。
    /// `Storage::open_with_durability` + `EngineCore::from_storage_with_engine`
    /// 経由で `search_engine_kind()` が指定した Hnsw kind を保持すること。
    #[test]
    fn open_engine_core_non_default_durability_with_hnsw_engine_sets_hnsw_kind() {
        let fixture = TempDbDir::new("none-hnsw");
        let hnsw_kind = wire_server::search_engine_opt::SearchEngineChoice::Hnsw
            .to_engine_kind()
            .expect("valid hnsw params")
            .expect("Some for hnsw");
        let core = open_engine_core(
            &fixture.db_path(),
            engine::storage::WriteDurability::None,
            Some(hnsw_kind),
        )
        .expect("open non-default durability + hnsw engine core");
        assert!(matches!(
            core.search_engine_kind(),
            Some(engine::search_engine::SearchEngineKind::Hnsw(_))
        ));
    }
}
