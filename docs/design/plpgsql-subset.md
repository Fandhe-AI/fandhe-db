# PL/pgSQL サブセットの範囲と実行モデル（Issue #2223）

- ステータス: **採用（設計記録。実装は Issue #2224〜#2229）**
- 対応: Issue #2223（親 #2222）
- ポインタ: SQL-68（関連: SQL-67・SQL-70・SQL-46・SQL-47・TABLE-45・RLS-10・RECOVER-1・
  RECOVER-11・TASK-311）。`docs/spec/04-behavior/sql-surface.md`・`docs/spec/05-tasks.md`
- 前提: Issue #2215 配下（#2216 ドル引用の字句化・#2217 `LANGUAGE` 句と属性・
  #2218 `LANGUAGE sql` 本体の実行・#2220 集合返却関数の `FROM` 利用）、UDF の永続化
  （PR #2775 で追加予定の UDF カタログ設計。本体は原文テキストで保存）
- 関連 ADR: [explicit-transaction.md](explicit-transaction.md)・
  [sql-cursor.md](sql-cursor.md)・[statement-interrupt.md](statement-interrupt.md)・
  [recursive-cte.md](recursive-cte.md)・[nesting-limits-cli.md](nesting-limits-cli.md)・
  [cast-conversion-rules.md](cast-conversion-rules.md)・
  [error-enum-non-exhaustive-policy.md](error-enum-non-exhaustive-policy.md)・
  [sql-parse-bind-cache.md](sql-parse-bind-cache.md)

本書は設計記録であり、コードは変更しない。出典は public な Issue・PostgreSQL 17 公式
ドキュメントの PL/pgSQL 章・既存コード／ADR に限る。spec 本文は転記しない。

## 背景

- 現状の UDF は宣言的な式 1 つで、束縛時に `BoundExpr` へインライン展開される
  （`crates/engine/src/sql/udf_call.rs`）。`eval` は純粋関数で、ストレージ・セッション・
  トランザクションへの経路を持たない。手続き言語は無い
- #2222 は `LANGUAGE plpgsql` の関数・トリガ関数・`DO` を、主要な制御構文に絞った
  サブセットとして PostgreSQL 17 と同等に実行することを目標にする
- 後続の #2224〜#2229 が共有する契約（受理する構文と拒否方針・変数のスコープ・
  埋め込み SQL の実行・上限・台帳の整合・トリガ／`DO` との接続点）を本書で確定する

## 決定

### D1. モジュール配置と「第 2 の SQL 実行器を作らない」原則

- 新モジュール `crates/engine/src/plpgsql/`（`lexer`・`ast`・`parser`〔#2224〕、
  `interp`〔#2225〕、`host`〔埋め込み SQL の実行口。#2226〕、`trigger`／`do_block`
  〔#2228〕）。上限は `crates/engine/src/plpgsql_limits.rs`、CLI は
  `crates/wire-server/src/plpgsql_limits_opt.rs`
- インタプリタは AST を辿る木構造インタプリタ。SQL の実行は `host` のトレイト
  （core が実装）経由で、既存の実行経路（`EngineCore` の `execute_*_in_session` 系・
  明示 Tx の `execute_in_active_txn`）へ委ねる。cursor・評価後射影形ビューと同じ
  「内側の文を既存経路で実行して結果を後処理する」方式
- host は明示的な引数（`&mut dyn` の文脈）で渡す。thread-local に借用を載せる方式は
  `unsafe` が要るため採らない（`coding-rust.md`）。所有データだけを持つ thread-local の
  RAII ガード（`sql::const_expr` の遅延モード・`sql::colref_sink` の記録区間が先例。借用・ポインタを
  載せず、Drop で必ず元へ戻る）は可。キャンセル確認だけは既存の `engine::interrupt::check()` を使う

### D2. 本体の受け取りと定義時・呼び出し時の検証

- 本体はドル引用または文字列リテラル 1 個として届く。**#2216 が前提**。現行の
  `sql::statement_splitter` は通常状態の `$` で分割しない（`SplitOutcome::Single`）ため、
  複数文メッセージで `$$` を正しく扱うには #2216 側で splitter の更新も要る
- `LANGUAGE plpgsql` の受理と属性（揮発性・`STRICT`）は #2217、保存は PR #2775 に揃える。
  AST は保存せず、原文を保存して呼び出し時に再解析する
- 定義時: PL/pgSQL の構文解析（範囲外は `0A000`、構文誤りは `42601`、上限超過は D7）と
  埋め込み SQL の定義時分類（D3。SQL 構文解析器の記録による変数参照の分類と構文検証）。表・列の名前解決は**呼び出し時**
  （PostgreSQL と同じ late binding。存在しない表は呼び出し時の `42P01`）。
  参照先への依存記録（`2BP01`）は行わない
- 初版は埋め込み文の計画キャッシュを持たず、実行のたびに許可リスト解析を通す
  （最適化の入口は `sql-parse-bind-cache.md`）

### D3. 変数の参照と値の受け渡し（インジェクションを構造的に塞ぐ）

- 埋め込み SQL の変数参照の分類は **SQL 構文解析器が行う**。PL/pgSQL 層は SQL 文法を再推定しない
  （識別子位置のマスクもダミー置換も持たない）。解析器（`sql::allowlist`）が列参照（裸／修飾）または
  リテラル専用位置として読んだ識別子のうち、PL/pgSQL のスコープで解決できるものだけが変数参照になる。
  列リスト・別名・型名・CTE 名・`SET` の代入先・関数名は解析器が列参照として読まないため、同名の変数が
  あっても変数にならない。記録の受け口は `sql::colref_sink`（所有データだけを持つ thread-local の
  RAII ガード。ガードが無いとき既存の挙動は変わらない）
- 分類は定義時に、正規化（行数制限句・名前付き `WINDOW`。冪等）後のトークン列に対して、変数を置換しない
  まま構造解析（カタログを引かない。SQL-68 ポインタ）へ通して行う。サブクエリ・CTE 本体は解析器が取り込んだ
  範囲ごとにルート上のスライスで再帰的に解析する。本体中の `$n` はスコープ内に見える合成識別子として扱う。
  結果（位置・役割・変数）を AST（`SqlExpr::var_refs`・`EmbeddedSql::var_refs`）へ保存する。役割は解析器が
  確定した `Value`／`WhereHead`／`SelectItemBare`／`OrderKey`／`GroupKey`／`LiteralSlot`
- 解析器が分類できない形は `0A000`（fail-closed）: ルートへ解決できない列参照（範囲外）・変数に解決できない
  リテラル専用位置・変数を受理しないリテラル専用位置（`ESCAPE`・型付きリテラル・`SIMILAR TO` 等）・記録されない
  `$n`・先送りのエラーで解析が途中で終わり未記録の変数名が残る文。**列しか受理しない位置**（窓の
  `PARTITION BY`／`ORDER BY`・`DISTINCT`・`RETURNING`・`IN (SELECT)` の左辺・集合演算の枝等）に変数が来た場合は、
  値を置いても構文として成立しないため、定義時に `0A000`（記録した位置へ型付きのリテラルを置いた再解析で判定）
- 呼び出し時（#2226）は、定義時に記録した位置と役割を使って、変数の**型付きの値から**、字句解析器が同じ値を
  リテラルで書いた SQL から生成するのと同一のトークン列を組み立てて置換し、通常の許可リスト解析へ渡す。
  `sql::params` の型付き置換（`substitute_values_typed`・`ParamLiteralKind`）と同じ構成原理を共有する。
  値は SQL テキストにも字句解析器にも戻らず、値経由のインジェクション経路は存在しない。役割別の置換
  （`OrderKey`／`GroupKey` は整数リテラルが序数参照へ化けないよう包むか拒否、`SelectItemBare` は出力列名を
  保つ別名付与）は #2226 の範囲
- `sql::params::validate_param_positions` の受理位置制限（WIRE-12）は**適用しない**。
  その制限は拡張プロトコルの Parse 時点で値と型が未知であることに由来し、PL/pgSQL では
  どちらも既知。適用すると一般的な本体が定義時に `42601` になり PostgreSQL との差が
  大きくなる。リテラルを置けない位置（識別子位置など）の変数は許可リストの `42601`
- 構造解析で起きる表・列・型だけの失敗（`42P01`・`42703` 等）は定義時に拒否せず呼び出し時の検証へ回す
  （呼び出し時に完全に検証するため書き込み経路は fail-open にならない）。定義時に拒否するのは構文誤り
  （`42601`）・範囲外（`0A000`）・上限超過（`54000`／`54001`）
- 左辺が式の `IS [NOT] NULL`・`[NOT] BETWEEN`・`[NOT] IN (...)` を SQL 側が受理する（SQL-24 のポインタ。
  `sql::allowlist`。括弧付きの左辺・演算を含む左辺の変数がこれで分類できる）
- 変数名と列名が衝突する参照は PostgreSQL の既定（`variable_conflict = error`）と同じく
  `42702`（`ErrorClass::AmbiguousColumn`）。検出は #2226 が文の束縛時に行う
- 1 文が参照できる変数の数に上限を置く（`sql::params` の 1 文あたり番号上限と同じ流儀。
  超過は `54000`）

### D4. 変数のスコープと値

- ブロック単位のスコープ（内側が外側を隠す）・ラベル修飾（`<<lbl>>` と `lbl.var`）・
  引数は名前と `$n` の両方で参照・`FOUND` は関数ごと・`GET DIAGNOSTICS ... ROW_COUNT`
  は直前の SQL 文の行数（PostgreSQL 17 ドキュメント「宣言」「基本的な文」節）
- 代入の型変換は既存の代入時 CAST 規則（`cast-conversion-rules.md`・SQL-47 ポインタ）。
  値の表現は既存の型付きセル（`sql::exec::Cell`＋`catalog::ColumnType`）の再利用を推奨し、
  最終判断は #2225
- `%TYPE`・`%ROWTYPE`・`RECORD` は呼び出し時に表のカタログから解決する。対応は既存
  `ColumnType` の集合に限り、それ以外（多相型など）は `0A000`。参照先の表の SELECT 権限は要求せず（PG17 と同じ）、
  修飾名のときだけ SCHEMA の USAGE を要求する（`42501`。「Issue #3630 追記」）

### D5. 実行モデル: 同一 Tx・同一 RLS・書き込み経路の事前決定

- 本体の SQL はすべて呼び出し元と同じ `PolicyContext`（同じテナント・RLS-7 の暗黙適用）・
  同じトランザクションで実行する。`SECURITY DEFINER` は `0A000`（SQL-67 の権限の確定まで）。
  テナントの文脈を切り替える API を host に作らない
- **書き込み経路は事前に決める**。読み取りスナップショットから書き込みトランザクションへ
  文の途中で昇格する設計は、スナップショットの一貫性が崩れるため採らない。定義時に本体から
  「書き得る」フラグ（DML・`EXECUTE`・ユーザー定義関数呼び出しを含むか）を計算し、
  `VOLATILE` で「書き得る」関数を呼ぶ文と `DO` は最初から書き込み経路（writer gate を取得し、
  `WriteTarget::InTxn` 相当の 1 つの書き込みトランザクションを本体の全文へ渡す）で実行する。
  それ以外は外側と同じ読み取りスナップショット
- `IMMUTABLE`／`STABLE` 関数の本体が書き込もうとした時点で `0A000`（PostgreSQL と同じ）。
  読み取り経路で書き込みが試みられた場合（分類の配線漏れ）も fail-closed で拒否する
- 明示トランザクション中は既存の共有書き込みトランザクションに参加し、本体の書き込みも
  `mark_written`・`written_tables` の記録対象にする（`explicit-transaction.md`）。本体の
  後続文は同じ Tx の未 commit の変更を読む。本体のエラーは外側の文を失敗させる
  （autocommit は副作用ゼロ、明示 Tx は `Failed`／`25P02`）。`EXCEPTION` 節は #2227
- 複数文メッセージ（WIRE-16）: 字句段の `statement_splitter` は揮発性を知らないため、
  関数呼び出しを含みうる文と `DO` を保守的に書き込みと分類し、必要なら暗黙 Tx に倒す
  （偽陽性は暗黙 Tx 化するだけで正しさを損なわない）。実装は #2226
- **再入の不変条件**: host が入れ子の文を実行するのは、外側の実行器が同じ書き込み
  トランザクションの redb の表ハンドルを開いていない時点に限る（同じ書き込み
  トランザクションで同じ表を二重に開くと `TableAlreadyOpen`）。外側の対象行・可視行は
  関数の評価より前に確定させ、本体の書き込みの影響を受けない
- 呼び出し位置の初版範囲（#2218 が先に基盤を入れていれば共有し、本書は不変条件と最小集合を定める）:

| 呼び出し位置 | 初版 |
| ------------ | ---- |
| `DO` | 受理（トップレベル文として core が直接インタプリタを起動） |
| FROM の無い `SELECT f(...)`、本体内の代入・条件式・`PERFORM`・`SELECT INTO` | 受理 |
| 表を読む `SELECT` の投影 | 受理。外側の走査を実体化した後に行ごとに呼ぶ |
| `INSERT ... VALUES (f(...))` の値 | 受理。書き込み実行器を呼ぶ前に評価 |
| トリガ関数の呼び出し口（#2228 の内部 API） | 受理。発火位置は #1720／#1721 が不変条件を満たす位置に置く |
| `WHERE`・`ON`・`GROUP BY`・`HAVING`・`ORDER BY`・窓・`CHECK`・`DEFAULT`・式索引・部分索引・ビュー本文・NoSQL 表層 | `0A000`（拡大は別 Issue） |

- **UPDATE・DELETE の `WHERE` のルーチン呼び出しは意図的に拒否する**（Issue #3857・#3852 の確認。SQL-80 のポインタ。親 #3729。2026-12-03 のオーナー判断）:
  - 拒否する形: `UPDATE`・`DELETE` の `WHERE` に、SQL 関数・PL/pgSQL 関数の呼び出しを含む文。autocommit・DDL なしの Tx・DDL 済みの Tx のどれでも、束縛器（`sql::udf_call`）が同じ `0A000` で拒否し、本体は起動しない
  - 固定文言: `0A000: feature not supported: calling a LANGUAGE sql or plpgsql function is not supported in this context`
  - 意図的である理由: 本体は確定済みカタログと確定済みの権限・ポリシーを読む経路で動くため、DDL 済みの Tx では旧定義を読ませる境界の問題が出る（fail-closed の安全弁）。呼び出し位置の初版範囲（上の表の `0A000` 行）を広げない方針で、DDL 済みの Tx にだけ固有の欠落ではない
  - PostgreSQL 17 との差: PG17 は UPDATE・DELETE の `WHERE` でも関数を呼べて受理する。本実装は意図的に受理しない差である
  - 受理に変える場合は別 Issue でオーナーが判断する（autocommit を含む D5 の設計事項。write txn の読み口と権限・ポリシーの判定元の確認が要る）
  - 固定するテスト: `sql80_txn_table_ddl.rs` の `routine_call_in_update_or_delete_after_ddl_is_rejected`・`routine_call_in_update_or_delete_where_matches_the_rejection_without_ddl`（注記は `intentional: docs/design/plpgsql-subset.md`）。確認記録は `explicit-transaction.md` の「#3852 の確認記録」
- 純粋な式評価器（`udf_call::eval`）へ PL/pgSQL 呼び出しが届いた場合（配線漏れ）は内部
  エラーで fail-closed に拒否する

### D6. 動的 SQL（`EXECUTE`）

- 受理する。文字列は通常の文と同じ字句解析・許可リスト解析（SQL-8 ポインタ）・権限・RLS を
  通して実行し、動的 SQL によって本体の外の権限・テナントを得られない
- `USING` の値は文字列中の `$n`（`Token::Param`）を D3 と同じ型付きの値のトークンで置換して
  渡す（文字列連結ではない）。`$n` の番号の欠落・過剰は `42601`
- `EXECUTE ... INTO [STRICT]` は `SELECT INTO` と同じ規則。`FOR ... IN EXECUTE`・
  `RETURN QUERY EXECUTE` の初版での受理可否は #2224 で決め、受理しない場合は `0A000`

### D7. 資源上限（既定値＋起動時 CLI。下げる方向だけ）

`recursive_cte_limits`（#1871）・`nesting_limits`（#1552）と同型。
`engine::plpgsql_limits::PlpgsqlLimits`（`Copy`・フィールド非公開・ハード上限で飽和）を
`EngineCore::with_plpgsql_limits` で起動時に 1 回注入する。範囲検証は engine の
`validate_*` に一本化し、wire-server は CLI 文字列を厳密パースするだけ。グローバル状態は
使わない。全テナント同値（SQL-46 ポインタ）。以下は**実装既定値であり spec 由来の数値ではない**
（最終確定は #2225）。

| 上限 | CLI（案） | 既定＝ハード上限（案） | 超過時 |
| ---- | --------- | ---------------------- | ------ |
| トップレベル 1 回で実行する文の数（入れ子呼び出しを合算） | `--max-plpgsql-statements` | 100,000 | `54000` |
| ループ反復の回数（同上・合算） | `--max-plpgsql-loop-iterations` | 1,000,000 | `54000` |
| ブロック・制御構文の入れ子の深さ（構文段） | `--max-plpgsql-nesting-depth` | 32 | `54001` |
| 関数呼び出しの入れ子の深さ（再帰含む。`LANGUAGE sql` と共有） | `--max-function-call-depth`（#2218 と共有。先に入った名前に揃える） | 32 | `54001` |
| 本体の長さ | `--max-plpgsql-body-bytes` | 64 KiB（PR #2775 の格納上限と同値） | `54000` |

- 本体長は字句解析の前に検査する（untrusted 入力の無制限確保の禁止）。深さの上限は
  Rust の再帰スタックの保護も兼ねる
- `FOR` の問い合わせループ・`RETURN QUERY` の行は既存の実行器で実体化し
  （INSENSITIVE。`sql-cursor.md` と同じ判断）、`--max-result-rows`（SQL-34）を上限とする
- 集合返却（`RETURN NEXT`／繰り返し実行される `RETURN QUERY`）の蓄積結果にも上限を置く。
  個々の問い合わせが `--max-result-rows` 以下でも、ループでの追加を重ねて全体が上限を
  超えないよう、関数呼び出し単位（入れ子呼び出しは合算）で累積行数と保持バイト数を持ち、
  **行を追加する前に**検査する（追加後検査にしない。無制限確保の禁止）。行数の上限は
  `--max-result-rows`、バイト数の上限は既存の結果実体化のバイト上限と同値とする
  （新規 CLI は加えない。最終確定は #2225）。超過は `54000` で文全体を取り消す
  （部分結果を返さない・fail-closed）
- キャンセル: 文の実行ごと・ループの反復ごとに `interrupt::check()?` を呼び `57014`。
  確認点を commit・台帳の後ろに置かない（`statement-interrupt.md` の不変条件）
- NoSQL 表層には CLI を加えない

### D8. 台帳（operation_id）の整合

- 台帳のエントリは**外側の文の単位で 1 つ**（`recovery::ledger::record_in_txn` は外側の
  文だけが呼ぶ）。本体の文は台帳を記録しない。同じ `operation_id` の再送は既存どおり
  `23505` で外側の文ごと再実行せず、本体の副作用を重複させない
- `DO` は書き込み文として扱い、既存 DML と同じ文末の `USING OPERATION_ID '<id>'` を受け付ける
  （`DO` の単位で 1 エントリ）。内容照合（content_hash）は `DO` の本文テキストを含めて
  決定的に計算する（#2216 のドル引用トークンの直列化が前提）
- 本体の中・`EXECUTE` の文字列の中の `USING OPERATION_ID`・`PARTITIONED`（分割実行は文の
  途中で commit するため原子性が崩れる）は `0A000`
- `--require-operation-id`（`LedgerMode::Ledgered`）の構成で、`operation_id` を持たない文
  （`SELECT` を含む）から本体が最初に書き込もうとした時点で `23502` とし、文全体を取り消す
  （副作用ゼロ）。`SELECT` に `USING OPERATION_ID` を足すかは #2218 の判断に揃え、本書では
  追加しない
- 同一の書き込みトランザクションに載るため、クラッシュ後に外側と本体の書き込みの一方だけが
  残ることはない（redb の原子性。検証は #2229 の crash-test）
- 既知の性質: 同じ operation_id の再送の間に関数が再定義されても、台帳が記録済みなら
  `23505` で本体は実行しない（内容照合の対象は外側の文のテキスト）

### D9. トリガ関数と `DO` の接続点（関数側の契約だけ）

- `RETURNS trigger` の関数を通常の関数として呼ぶと `0A000`（PostgreSQL と同じ）。#2228 が
  内部 API（例: `invoke_trigger_function(ctx, TriggerCall) -> Result<TriggerOutcome, _>`）を
  用意する。`TriggerCall` は `NEW`・`OLD`（`RECORD`）と `TG_OP`・`TG_NAME`・`TG_WHEN`・
  `TG_LEVEL`・`TG_TABLE_NAME`・`TG_TABLE_SCHEMA`・`TG_NARGS`・`TG_ARGV`
  （PostgreSQL 17 ドキュメントのトリガ関数の節）を持つ。`TriggerOutcome` は「続行（書き換えた
  `NEW` を含む）」「NULL（当該行の操作をしない）」。返した行の構造が対象表と合わなければ
  `42804`（`ErrorClass::DatatypeMismatch`）
- 発火の規則・`WHEN`・発火順序・再帰上限・トリガ経由の台帳の整合は **#1721 の ADR が定める**。
  本書は重複して書かず、D5 の再入の不変条件と D8 の台帳の単位を #1721 への前提として列挙する
- `DO [LANGUAGE plpgsql] <本体> [USING OPERATION_ID '<id>']`: 無名ブロックを 1 回実行し、
  結果を返さない（CommandComplete のタグは `DO`）。`LANGUAGE sql` は `0A000`、未知の言語は
  `42704`（`ErrorClass::UndefinedObject`）。`Statement` への `Do` variant 追加は公開 enum の変更

### D10. エラー分類（SQLSTATE は PostgreSQL 17 の公開挙動を出典とする）

| 事象 | SQLSTATE | 方針 |
| ---- | -------- | ---- |
| `SELECT ... INTO STRICT` が 0 行 | `P0002` | 新 variant（例 `NoDataFound`）。既存 `RowNotFound`（`P0002`・HTTP 404）と `wire_code` を共有するため `error_format::SHARED_WIRE_CODES` に `P0002` を追加し、HTTP 射影を 404 に揃える |
| `SELECT ... INTO STRICT` が 2 行以上 | `P0003` | 新 variant |
| `ELSE` の無い `CASE` 文がどの分岐にも一致しない | `20000` | 新 variant |
| `RETURN` に達せず関数の終わりに到達（`void`・集合返却・トリガ関数を除く） | `2F005` | 新 variant |
| `NOT NULL` 変数への NULL 代入 | `22004` | 既存 `NullValueNotAllowed` |
| 変数名と列名の衝突 | `42702` | 既存 `AmbiguousColumn` |
| サブセットの範囲外 | `0A000` | 既存 `FeatureNotSupported` |
| 上限超過 | `54000`／`54001` | 既存 `PayloadTooLarge`／`StatementTooComplex` |

- 文言は PostgreSQL と同じ固定の英語とし、変数の値・行の内容・テナント情報を含めない
- `ErrorClass` と `Statement` は公開 enum のため variant 追加は破壊的変更
  （`error-enum-non-exhaustive-policy.md`）。#2224（`Statement`）・#2225（`ErrorClass`）・
  #2228（`Do`／トリガ関数）は `feat(engine)!:` と `BREAKING CHANGE:` フッタで出す

## 構文表

出典は #2222 の目標欄（public）と PostgreSQL 17 ドキュメントの PL/pgSQL 章の節立て。
細目で迷う要素は #2224 で PostgreSQL 17 ドキュメントに基づき確定する（SQL-68 ポインタ）。
Issue #2222 の目標欄は `RAISE` を挙げつつ #2227 へ配置しているため、初版は `RAISE` も `0A000` とし、
Issue #2227 で受理した（末尾の「Issue #2227 追記」節）。

| 区分 | 受理（初版） | 範囲外（`0A000`） |
| ---- | ------------ | ----------------- |
| ブロック | ラベル付きブロック、`DECLARE`、`BEGIN ... END`、`NULL;`、`EXCEPTION` 節（#2227） | `#variable_conflict` 等のコンパイラ指示 |
| 宣言 | 型・`CONSTANT`・`NOT NULL`・`:=`／`DEFAULT` の初期値・`%TYPE`・`%ROWTYPE`・`RECORD` | `ALIAS FOR`・カーソル変数（`refcursor`）・多相型 |
| 代入 | `:=`・`=` | — |
| 条件 | `IF`／`ELSIF`／`ELSE`、`CASE`（単純形・検索形） | — |
| ループ | `LOOP`・`WHILE`・`FOR`（整数範囲〔`REVERSE`・`BY`〕・問い合わせ結果の行）、`EXIT`／`CONTINUE`（ラベル・`WHEN`） | `FOREACH`、カーソルの `FOR`（`FOR ... IN EXECUTE` は #2224 で確定） |
| 戻り値 | `RETURN`、`RETURN NEXT`／`RETURN QUERY`（集合返却は #2220 の基盤が前提。未整備なら `0A000`） | `OUT`／`INOUT` 引数（引数モードは PR #2773 で拒否済み） |
| SQL | `SELECT ... INTO [STRICT]`、`PERFORM`、`INSERT`／`UPDATE`／`DELETE`（`RETURNING ... INTO`）、`EXECUTE ... [INTO] [USING]`、`FOUND`、`GET DIAGNOSTICS ... = ROW_COUNT` | DDL・トランザクション制御（`COMMIT`／`ROLLBACK`）・`SET`／`RESET`（`SET CONSTRAINTS` は受理。Issue #4507）・`CALL`・`COPY`、`ROW_COUNT` 以外の診断項目・`GET STACKED DIAGNOSTICS` |
| 通知・例外 | `RAISE`（全水準・書式・`USING` の `MESSAGE`／`DETAIL`／`HINT`／`ERRCODE`・条件名・`SQLSTATE`・引数なしの再送出。#2227。SQL-70 ポインタ） | `ASSERT`・`GET STACKED DIAGNOSTICS`・`USING` の `COLUMN`／`TABLE` 等（`0A000`） |
| カーソル | — | `OPEN`／`FETCH`／`MOVE`／`CLOSE` |

範囲外の構文は `0A000` で拒否し、別の意味へ読み替えない（fail-closed）。

## セキュリティ観点（OWASP Top 10）

| 観点 | 対応 |
| ---- | ---- |
| インジェクション | 変数・`USING` の値は型付きの値から組み立てたトークンで置換し、SQL テキストへ連結しない（D3・D6）。`EXECUTE` の文字列は許可リストを必ず通す。本体内の `USING OPERATION_ID`・`PARTITIONED` は `0A000` |
| アクセス制御の不備 | 全文を呼び出し元の `PolicyContext`・同じ Tx で実行し、テナント切替 API を作らない。`SECURITY DEFINER` は `0A000`。関数定義はテナント単位 |
| 不安全な設計（DoS） | 文数・ループ回数・入れ子深さ・呼び出し深さ・本体長・1 文あたり変数数の上限（D7）、キャンセル（`57014`）、`--max-result-rows` 配下の実体化。超過は文全体を拒否 |
| 情報漏えい | エラー文言は固定の英語で、値・行・他テナントの存在を含めない |
| 整合性（台帳） | 台帳は外側の文の単位で 1 エントリ。再送は `23505` で本体を再実行しない。`--require-operation-id` で `23502`。単一の書き込み Tx で crash に対し原子的 |
| 脆弱な依存 | 外部クレートを追加しない（`dependency-policy.md`） |

## 既知の制限

- テキスト型変数を文字列リテラルとして置換するため、PostgreSQL が型付きパラメータとして
  `42883` にする比較が暗黙変換で通りうる。#2226 で PostgreSQL と照合し、差が出る形は
  `CAST(... AS <型>)` で包む（許可リストが CAST を受理する位置）か表に記録する
- 計画キャッシュなし（実行のたびに再解析）。最適化は別 Issue
- 呼び出し位置の初版範囲（D5 の表の `0A000` 行）。拡大は別 Issue で追跡する。ただし UPDATE・DELETE の `WHERE` は拡大の対象にせず、意図的な拒否とする決定（D5「UPDATE・DELETE の `WHERE` のルーチン呼び出しは意図的に拒否する」）に従う
- 追跡対象（起票は別途承認が必要）: 呼び出し位置の拡大、`SELECT` への `USING OPERATION_ID`、
  `FOR ... IN EXECUTE`

## 後続 Issue への引き継ぎ

| Issue | 引き継ぐ前提 |
| ----- | ------------ |
| #2216 | ドル引用トークン・`statement_splitter` の `$` の扱い・content_hash への反映 |
| #2217／#2218／#2220 | `LANGUAGE plpgsql` の受理（それまで `0A000`）・揮発性属性・呼び出し位置の基盤・関数呼び出し深さカウンタの共有・集合返却 |
| #2224 | 構文表の網羅テスト・範囲外の `0A000`・本体長と入れ子深さ・D3 の定義時分類（記録した位置と役割を AST に保存） |
| #2225 | 変数環境・D7 の上限と CLI・キャンセル・D10 の新 variant（`!`） |
| #2226 | D3 の値置換（役割別の置換、`42702` の判定規則）・D5 の経路決定と再入の不変条件・D6・D8・`42702` 検出・既知の制限の照合 |
| #2228 | D9 の内部 API と `DO`（実装記録は「Issue #2228 追記」節） |
| #2229 | 越境マトリクス（RLS-10 ポインタ）・上限超過の fail-closed・再送で副作用が重複しないこと・crash-test |
| #2227 | `RAISE`・`EXCEPTION` 節（SAVEPOINT #1941 の後） |
| #1721／#1720 | 発火規則・発火位置が D5 の不変条件を満たすこと・トリガ経由の台帳 |

## Issue #2224 追記: 構文解析器の実装方針

ポインタ: SQL-68。実装は `crates/engine/src/plpgsql/`（`lexer`・`ast`・`parser`・`embedded`）と
`crates/engine/src/plpgsql_limits.rs`（ハード上限）、`core/plpgsql_validate.rs`（定義時検証）。

- 方針: PL/pgSQL 独自の式パーサーは持たない。制御構造だけを再帰下降で解析し、式・埋め込み SQL は
  括弧の深さ 0 の終端（`;`・`THEN`・`LOOP`・`..`・`BY`・`INTO`・`USING`・`WHEN` 等）で原文の範囲を
  切り出して `sql::lexer::tokenize_with_params` に通す。本体をそのまま SQL 字句解析器へ通せない
  （`:=`・`1..10`・`<<l>>`・`%TYPE`）ため、span 付きのスキャナを別に置く。文字列・引用識別子・
  コメントの区切りは SQL 字句解析器の関数を共有する
- 結線しない単体モジュール（`pub(crate)`）。`LANGUAGE plpgsql` の受理（#2217）と実行（#2225）が
  結線するまで呼び出し元はテストだけ。公開 enum（`Statement`・`ErrorClass`・`SqlSurfaceError`）は
  変えないため非 BREAKING。**D10 の「#2224（`Statement`）」は撤回する**（`Do` variant は #2228 で入れる）
- 定義時の分類（D3）: `parse_body` は純粋な構文解析で、各文・式にその時点のスコープ（`ScopeView`）を
  保存する。`plpgsql::embedded::validate_embedded` が、`EmbeddedSqlChecker`（core が
  `sql::embedded_unit::parse_unit` へ委譲して実装）経由で、記録区間（`sql::colref_sink`）の下の構造解析に
  変数を置換しないトークン列を通し、記録された位置のうちスコープで解決できる名前を `VarSite`（位置・役割・
  変数）として AST へ書き込む。あわせて、正規化後のトークン列・文種・書き込みの有無（データ変更 CTE を含む
  `WITH` は解析木の `SessionWith::DataModifying` から）も確定する。構造解析はカタログを引かず、定義時に
  伝播する wire_code は `42601`／`0A000`／`54000`／`54001` だけ。許可リストは比較・論理演算を `WHERE` の中でしか
  受理しないため、条件式（`IF`・`WHILE`・検索形 `CASE`・`EXIT/CONTINUE WHEN`）は
  `SELECT 1 FROM <仮の表> WHERE <cond>`、値の式は `SELECT <expr>` の形で解析する
- 例外: データ変更 CTE を含む最上位の `WITH` 文は、書き込みの実行形（副文の `RETURNING` 公開列・主クエリの
  形）が構造解析だけでは判定できないため、core の実装がカタログ付きの解析（`ParsedSql::DataModifyingCte`）へ
  回す。表が無く判定できなければ書き込みの有無を決められないので `0A000`（fail-closed）
- 変数参照の分類: PL/pgSQL 側に識別子位置の判定は無い。解析器が列参照と確定しなかった位置（関数名・
  `FROM`／`JOIN` の表名・別名・`INSERT` の列リスト・`UPDATE ... SET` の代入先・型名・CTE 名）は変数にならない。
  分類結果（位置・役割）は #2226 の呼び出し時の値置換が使う
- 範囲外の追加確定: `FOR ... IN EXECUTE`・`RETURN QUERY EXECUTE`・カーソル `FOR` は `0A000`。
  本体内の `USING OPERATION_ID`・深さ 0 の `PARTITIONED` は `0A000`（D8）。`RAISE`・`EXCEPTION` は
  #2227 で受理した。`ASSERT` は `0A000` のまま
- 本体内のドル引用（例: `EXECUTE $q$...$q$`）は、#2216 のマージまでは SQL 字句解析器が `$` を拒否するため
  `42601`。スキャナはドル引用 1 個を 1 トークンとして読み飛ばす（中の `;` で文を分けない）
- 変数名・ラベルが PL/pgSQL の予約語（`BEGIN`・`END`・`IF`・`LOOP` 等）と同じ場合は `42601`
  （PostgreSQL より厳しい。fail-closed）。識別子の比較は ASCII の大小を無視し、引用付きと引用無しの
  同名を区別しない（既知の差）
- `FOR rec IN <query> LOOP` の単独かつ未宣言の対象は、ループ範囲に暗黙のレコード変数として宣言する
  （PostgreSQL と同じ）。整数 `FOR` の変数は暗黙の整数型で、ループ範囲のスコープを持つ
- `$n` の番号が引数の個数を超える場合は `42P02`。`RETURN` の値の有無の検査は `ReturnShape` で行う
  （`void`／集合返却で値付き `RETURN` は `42804`、集合返却以外の `RETURN NEXT`／`QUERY` は `42601`。
  SQLSTATE は PostgreSQL 17 の挙動の記憶に基づくため、#2225 で実測照合する）
- 上限: `plpgsql_limits.rs` のハード定数（本体長は格納上限と同値・入れ子 32・トークン数・1 文あたり
  変数数は `sql::params::MAX_PARAMS`）。`ParseOptions::with_limits` はハード上限へ飽和し、`PlpgsqlLimits`・
  CLI は #2225 で入れる。入れ子の深さ超過は `54001`、それ以外は `54000`
- エラー文言は固定の英語で、本体の断片・変数名を含めない

### 変数名の制限（Issue #2224 レビュー対応）

- **規則**: 変数・関数パラメータ・ループ変数の名前に使えないのは、PL/pgSQL の予約語（`BEGIN`・`END`・`IF`・
  `LOOP` 等。`42601`）、SQL 字句解析が `Token::Keyword` にする語（`select`・`from`・`where`・`and`・`order`・
  `by`・`limit`。記録できないため。`42601`）、SQL の予約語（PostgreSQL 公開ドキュメント付録「SQL Key Words」の
  「reserved」列の 78 語。`true`・`false`・`null` を含む。`0A000`）だけ（比較は大小無視。エラー文言に名前は
  含めない）。**引用なしの宣言だけ**が対象で、引用付き `"..."` は PostgreSQL と同じく予約語でも宣言でき、
  引用付きで参照できる（`pl_scanner.c` は引用付きの語を未予約キーワード表と照合せず `T_WORD` にする）。
  例外（fail-closed。引用付きでも `0A000`）: SQL 字句解析が引用付きでも拒否する Keyword 語
  （`select`・`from`・`where`・`and`・`order`・`by`・`limit`）と、引用付きを専用トークンにして変数参照へ
  解決できない語（`true`・`false`・`null`・`array`・`default`・SQL 値関数）。引数名は引用の有無が不明な
  ため引用なし相当で検査する。既知の差: 埋め込み SQL 内の引用なしの語（例 `loop`）は引用の有無を保持
  しないため、引用付きで宣言した同名の変数に束縛される（PostgreSQL は構文エラー）
- 理由: 変数参照は SQL 構文解析器の記録（列参照と確定した位置）で解決するため、SQL 側の文脈キーワードや
  文の語と同名の変数（`set`・`values`・`is`・`filter`・`over` 等）も、構文上の語を横取りしない。位置の推定を
  持たないので、語ごとの拒否一覧とその漏れ検出テストは持たない。PostgreSQL でも予約語は宣言できない
  （`src/include/parser/kwlist.h` の `RESERVED_KEYWORD`）ため、この制限は PostgreSQL の挙動の範囲内
- 定数は `crates/engine/src/plpgsql/parser.rs` の `RESERVED`・`SQL_KEYWORD_NAMES`・`SQL_RESERVED`
- ラベル名は対象外（識別子位置に現れず `lbl.name` の修飾子としてだけ使われるため曖昧さが無い）
- `FOUND` は引数より後に暗黙宣言される（PostgreSQL の `do_compile` が引数を名前空間へ入れた後に `found` を
  作り、`plpgsql_ns_lookup` が新しい項目から検索する順序と一致）。`found` という名前の引数は `FOUND` に隠れる
- `WITH` 文の種別とデータ変更 CTE の有無は解析木から取る。CTE 名が `"update"` 等でも誤分類しない。
  形を読み解けない `WITH`（許可リストが受理しない主文を含む）は `42601` で拒否する

- 宣言の既定値は、その変数を宣言する前のスコープで解決する（PostgreSQL と同じ。`DECLARE x int := x`
  の右辺の `x` は外側の `x`）。宣言後の本体では内側の変数が外側を隠す（D4）
- 引用付き識別子: SQL 字句解析器は `"into"` も `into` も `Ident("into")` にするため、`INTO` 句・禁止句・
  先頭の語の判定（`split_into`・`reject_forbidden_clauses`・`head_kind`）は並走する引用ビット
  （`sql::lexer::tokenize_with_params_quoted`）で引用付きを常に識別子として扱う。変数参照の分類は
  解析器の記録を使うので、引用ビットには依存しない
- 式の定義時の分類は、値の式なら `SELECT <expr>`、条件式なら `SELECT 1 FROM <仮の表> WHERE <expr>` を順に試し、
  最初に受理された形の記録を採る。すべて拒否なら最初の `42601` を返す（変数がリテラル専用位置にあって
  拒否された場合だけ `0A000`）。許可リストが比較・論理演算を `WHERE` 内でだけ受理し、`FROM` の無い `WHERE` は
  単一の述語しか受理しないため仮の表を置く（構造解析では表は常に存在する扱い）

## Issue #2225 追記: インタプリタと実行上限（SQL-68 ポインタ）

D4（値の表現）・D7（上限と CLI）・D10（`ErrorClass` の新分類）の最終判断。実装は
`crates/engine/src/plpgsql/{host,interp,value}.rs`・`plpgsql_limits.rs`。

### 境界: `PlHost` トレイト

- インタプリタ（`interp.rs`）は制御フロー・変数環境・代入時の型変換・`INTO`／`STRICT` の行数規則・
  `FOUND`／`ROW_COUNT`・集合返却の蓄積・実行予算だけを持つ。式の評価・埋め込み SQL の実行・
  `%TYPE` 等の型解決は `&mut dyn PlHost`（`host.rs`）へ委ね、SQL 文字列を組み立てない
  （D1・D3。単純形 `CASE` の比較も `values_equal` をホストに頼む）。thread-local へ借用を載せる方式は採らない
- core の `PlHost` 実装（変数値のトークン置換・同じ Tx／RLS での実行・FOUND／ROW_COUNT の実測値・
  D5 の事前決定・D6 の動的 SQL・D8 の台帳）は #2226。#2225 の時点ではテスト専用ホストだけが実装する。
  メソッドの形は #2226 の要件で変えうる（予算を引数で渡すのは、式の中の関数呼び出しが同じ予算へ合算するため）
- `ReturnShape::Trigger` を通常の関数として呼ぶと `0A000`（入口は #2228）

### 値の表現（D4 の最終判断）

- スカラーは `PlScalar { cell: Cell, ty: ColumnType }`（NULL も型付き）。レコードは
  `PlRecord { fields: Option<Vec<(String, PlScalar)>> }` で、`None`（未代入）のフィールド参照は `55000`
  （`SqlSurfaceError::RecordNotAssigned`）
- 宣言型 `Named` は `CastType::from_sql_type_name` → `result_column_type` で解く。`%TYPE` 等は
  `resolve_type`（呼び出し時）
- 代入時 CAST は `plpgsql/value.rs`。変換の実体は既存の `sql::cast_value::apply_cast` で、ここは `Cell` と
  式評価値の往復だけ。代入規則（`cast_type_assignable`）に無い組は、PostgreSQL の PL/pgSQL と同じく
  「文字列への出力変換 → 入力変換」（I/O 変換）で通し、不正な文字列は `22P02`／`22003` になる

### 実行予算と上限（D7 の最終判断）

- `ExecBudget` はトップレベルの 1 回の起動ごとに 1 個作り、入れ子の呼び出しへ `&mut` で渡して合算する
  （文数・ループ反復・呼び出し深さ・集合返却の累積行数とバイト数）。検査はすべて**実行前・追加前**
- 文数・反復は `54000`、呼び出し深さは `54001`。上限ちょうどの文数・反復までは実行でき、次で超過
- 集合返却の行数上限は `--max-result-rows`、バイト数上限は `arena::MAX_ARENA_TOTAL_BYTES`
  （`MAX_RETURNING_RESULT_BYTES` と同値。新しい CLI は作らない）
- 毎文・毎反復で `interrupt::check()`（`57014`）。インタプリタは commit しないため確認点が commit の後ろに
  回らない。超過・エラー時は `Err` だけを返し部分結果を返さない
- CLI は 5 本（`--max-plpgsql-statements` 1〜100,000・`--max-plpgsql-loop-iterations` 1〜1,000,000・
  `--max-plpgsql-nesting-depth` 1〜32・`--max-plpgsql-body-bytes` 1〜65,536・`--max-function-call-depth` 1〜32）。
  既定値はハード上限と同値で、下げる方向だけ。実装既定値であり spec 由来の数値ではない。
  `--max-function-call-depth` の名前はここで確定する（#2218 は `EngineCore::plpgsql_limits().max_call_depth()` を読む）。
  入れ子・本体長は構文段（`ParseOptions::with_limits`）へ、文数・反復・呼び出し深さは `ExecBudget` へ渡す

### エラー分類（D10 の最終判断。破壊的変更）

| 事象 | SQLSTATE | `ErrorClass` |
| ---- | -------- | ------------ |
| `INTO STRICT` が 0 行 | `P0002` | `NoDataFound`（`RowNotFound` と `wire_code` を共有。`from_wire_code` は `RowNotFound`） |
| `INTO STRICT` が 2 行以上。DML の `RETURNING INTO` は STRICT 無しでも 2 行以上 | `P0003` | `TooManyRows` |
| `ELSE` の無い `CASE` 文が不一致 | `20000` | `CaseNotFound` |
| スカラー関数が `RETURN` に達せず終わりに到達 | `2F005` | `FunctionExecutedNoReturnStatement` |

- HTTP 射影は `NoDataFound` が 404、他は 400。NoSQL 表層から PL/pgSQL 関数を呼ぶ op は無く到達不能
- 既存の分類を再利用するもの: NOT NULL 変数への NULL・整数 `FOR` の境界が NULL・`EXECUTE` の文字列が NULL は
  `22004`、`BY` が 0 以下は `22023`、未代入レコードの参照は `55000`
- `ErrorClass` と `SqlSurfaceError`（公開 enum）への variant 追加のため BREAKING

### 制御構文の意味（PostgreSQL 17 の公開された挙動に合わせる）

- ブロックは入るたびに `DECLARE` の既定値を宣言順に評価する（ループ内のブロックは反復ごとに再初期化）
- `IF`／`WHILE`／`EXIT WHEN` の条件が NULL は偽。単純形 `CASE` はセレクタを 1 回だけ評価する
- 値として使う条件形（`flag := (a = b)`）は、比較の片側が NULL なら NULL を返す（`IF` 等の条件では偽として扱う）
- 整数 `FOR` は境界と `BY` を 1 回だけ int4 として評価し、`REVERSE` は書いた順（大..小）で、
  小..大の順に書くと 0 回。次の値が int4 を溢れる時点で終了する（オーバーフローしない）
- `FOR` は終了時に FOUND を「1 回以上反復したか」にする。`EXECUTE` は FOUND を変えず ROW_COUNT だけ変える
- `INTO`（STRICT 無し）は 0 行で NULL、2 行以上で先頭行。対象が複数のスカラーなら列順で、列が足りなければ NULL
- `RETURN NEXT`／`RETURN QUERY` は蓄積し、`RETURN` で打ち切る。`SETOF` は終わりに到達しても `2F005` にならない

### 既知の差（security.md P0 の優先。後続で縮められる）

- エラー文言は固定の英語で、PostgreSQL が含める変数名・値・行の内容は含めない
- 代入時 CAST の対象は数値 6 型・`boolean`・文字列 3 型。同じ型の組は素通しだが、それ以外の型の組
  （日時・配列・`json` 等の相互変換）は `0A000`。`bigint` の 2^53 超は式評価の制約で型をまたぐ変換が拒否される
- `RETURN QUERY` の行型と戻り値の型の厳密な照合は行わない（1 列の場合だけ戻り値の型へ代入変換する）

### 後続への引き継ぎ

- #2226: `PlHost` の core 実装。変数値のトークン置換、同じ Tx・同じ RLS での実行、FOUND／ROW_COUNT の
  実測値の検証、`resolve_type`（`%TYPE`／`%ROWTYPE` のカタログ解決）
- #2217: `LANGUAGE plpgsql` の受理と定義時の `parse_body` 呼び出し（`PlpgsqlLimits` の入れ子・本体長を
  `ParseOptions::with_limits` へ渡す）
- #2218: `--max-function-call-depth` と `EngineCore::plpgsql_limits()` を共有
- #2227: `RAISE`・`EXCEPTION`、#2228: `DO`・トリガ関数、#2229: 越境・crash 検証

## Issue #2226 追記: PL/pgSQL 内の SQL 文の実行（SQL-68 ポインタ）

D3・D5・D6・D8 の最終判断。実装は `crates/engine/src/core/plpgsql_host.rs`（`PlHost` の core 実装と
入口）と `crates/engine/src/plpgsql/subst.rs`（値 → トークンの純粋関数）。

### 入口と経路

- 入口は 2 つ（`pub(crate)`）: `EngineCore::run_plpgsql_in_txn`（開いている Tx に参加。`Idle` は
  `Internal`、`Failed` は `25P02`、本体のエラーで Tx を `Failed` にする）と `run_plpgsql_autocommit`
  （`Idle` なら暗黙 Tx を開き、成功で commit・失敗で abort。開いていれば前者へ）。呼び出し元は
  #2217／#2218／#2228 が結線するまでテストだけ
- 1 文の実行は `parse_tokens_gated`（許可リスト解析。一時カタログ・テナント SCHEMA 解決つき）→ 文種と
  書き込みのゲート → `execute_in_active_txn` の順。第 2 の実行器は作らず、`mark_written`・未 commit の
  変更の読み取り・`--max-result-rows`・DML の影響行数上限・RLS-7 の暗黙述語は呼び出し元の文と同一に効く。
  テナントの文脈を切り替える API は無い（`PolicyContext` は借用のまま）
- 本体の各文は `check_and_register_statement` を呼ばない（外側の 1 文の一部。operation_id を持たず、
  文数は `--max-plpgsql-statements`）。許す文は DML・`SELECT` 系だけで、DDL・Tx 制御・`SET`・`COPY`・
  `USING OPERATION_ID`・`PARTITIONED` は `0A000`（定義時の検査との二重化。`EXECUTE` の文字列にも適用）
- 書き込み可否は呼び出しごとの `PlCallOptions::may_write`（揮発性ゲート。#2217 が `Body::may_write` と
  属性から決める）。偽で書き込む文は `0A000`
- 再入の不変条件（D5）: 入口は、外側の実行器が同じ write txn の表ハンドルを開いていない時点からだけ呼ぶ

### 値の置換（D3・D6）

- 変数・`USING` の値は型付きの値から直接トークンを組み立てる（`subst::scalar_tokens`）。文字列は
  `StringLiteral`、真偽値は `true`／`false` の `Ident`、日付・時刻・timestamp は `CAST('...' AS 型)`。
  数値（整数・有限の浮動小数・numeric）は宣言型を保つため `CAST(<数値> AS <宣言型>)`（裸の整数は SQL 側が
  値から型を推定し直し、bigint 変数が int4 の演算になる等の型の取り違えを起こす）。NaN／Infinity・
  対応外の型は `0A000`。構築したトークン列が字句解析器の出力と一致することを、裸の形（`NumStyle::Bare`）
  の単体テストで固定した
- `CAST` を受理しない位置は、拡張クエリの `$n` の型付き置換（`sql::params::substitute_values_typed`）と
  同じく、字句解析器がリテラルから作るトークンで置換する（再試行・文字列の判定には頼らない）。
  (1) `LiteralSlot`（`LIMIT`・`IN` リスト・`BETWEEN` 境界・`LIKE`）は値を保つ裸のリテラル（指数表記・
  scale 0 の numeric を含む。NaN／Infinity は `0A000`）。(2) `ConstExpr`（`INSERT .. VALUES` の要素。
  定数式の束縛が利用者の `CAST` を拒否する。パーサーが `colref_sink::Role::ConstExpr` で記録し、
  `EXECUTE` は直前の `VALUES` から推定する）は、NULL は裸、日付・時刻は `DATE '...'` 等の型付きリテラル、
  整数（smallint／integer／bigint）と浮動小数（real／double）は内部専用の型付き値（合成識別子
  `$typed:<型>` + 数値。`$` で始まる識別子は字句解析器が生成せず利用者は書けない）で置換する。
  許可リストの定数式の解析がこれを `Expr::Call`（`udf_call::typed_value_expr`）へ変換し、束縛は
  `CAST` と同一に行うため、畳み込みが宣言型どおりの算術を行う（bigint の `p + 1` が int4 の範囲エラー
  にならない）。公開の `Token`・`Expr` の形は変えない。利用者の `CAST` は従来どおり定数式で拒否され、
  `VALUES (CAST(1 AS bigint))` は 0A000 のまま。
  numeric は、単独の要素（符号付きを含む）は裸の数値（列型が決める）、式の中は内部専用の
  `$typed:numeric` で置換して近似なしで畳み込む（Issue #2799 追記節）。
  静的 SQL の `VALUES (-p)` は定義時の検証が拒否する（素の SQL の `-col` と同じ）。
  負値の numeric を単項マイナスの下に置く形（`-(-3)`）は括弧付きになり定数式が受理しない。
  `WHERE` 形の比較の検査（`where_probe`）は
  値同士の比較なので裸の数値（`NumStyle::Bare`）
- 役割別: `SelectItemBare` は `AS <名前>` を付け、投影が裸の文字列・真偽値を受理しないため
  `CAST('...' AS text)`／`CAST('true' AS boolean)` で包む。数値の `CAST` 包みは `OrderKey`／`GroupKey` の
  序数参照への化け防止も兼ねる。NULL は `Value`・`SelectItemBare`・`OrderKey`・`GroupKey` で
  `CAST(NULL AS 型)`（裸の `NULL` は列名として解釈される）。型語の無い型は `OrderKey`／`GroupKey` で
  `0A000`。`LiteralSlot`・`WhereHead`・`ConstExpr` は裸の `NULL`（`sql::params` の NULL 束縛と同じ）
- `EXECUTE` の `$n` の役割は文字列のトークン走査で推定する（`param_role`）。`AND` は節境界とせず、
  `CASE .. END` の内側を読み飛ばす。リテラル専用位置は `LIMIT`／`OFFSET`／`LIKE`／`BETWEEN`／`IN (..)` の
  前後関係で判定する。推定を外しても数値は `CAST` 包みのため序数参照・型喪失にはならない
- 負値が `::` の前、または直前が `-` の位置に来るときは括弧で包む。置換後の総バイト数は
  `MAX_INPUT_LEN` 以下（超過は `54000`。同じ変数の多重参照で値を増幅させない）
- `EXECUTE ... USING`: 文字列は `MAX_INPUT_LEN` 以下・通常の字句解析（`$n` 許可）→ `$n` の最大番号と
  `USING` の個数が一致しなければ `42601`（欠落・過剰とも）→ 型付きトークンで置換 → 通常の文と同じ経路
- 式 1 個が変数 1 個だけ（`x := y`・`IF flag`）なら SQL を経由せず変数を直接返す（真偽値や日時が
  `SELECT` の項目に置けない形を避け、型を保つ）。値の式は `SELECT <式>`、条件は `SELECT 1 WHERE <条件>`

### `42702`（変数名と列名の衝突）の検出方式

SQL 構文解析器は列の存在を束縛段（実行時）まで確かめないため、「列参照として解析できるか」では判定
できない。そこで、文が参照する関係（`relation_positions` の関係位置。SCHEMA 修飾は解決済み）のスキーマを
引き、列としても読める位置（`Value`／`WhereHead`／`SelectItemBare`／`OrderKey`／`GroupKey`）の未修飾の
変数名が、その表の列名（疑似列 `id` を含む）と一致すれば `42702`（固定文言。変数名を含めない）とする。
`LiteralSlot` と `INSERT .. VALUES` の定数式（`ConstExpr`）は表の列を参照できないので対象外（列名と同名の
変数を `VALUES (id, n)` に置いても衝突にしない）。
関係名は本体の文と同じ読み取り源・同じ順序（未修飾名の `search_path` 解決 → 修飾名の解決）で解いてから引く
ため、`FROM t` が自テナントの SCHEMA の表へ解決される文はその表の列で判定する（Issue #3755。順位に従い、
他テナントの SCHEMA の同名の表は使わない）。読み取りの失敗・中断は伝播する。
検査結果は文・式・`search_path` の世代ごとにキャッシュし、ループで繰り返さない。

#### Issue #3636 追記: 式の最上位の `FROM`

- 式（代入の右辺・`RAISE` の引数・`DECLARE` の既定値・条件式）は実行時に `SELECT <式>` として評価される。
  検査は式のトークン列へ `SELECT` を前置した形で走査し、`v := 1 FROM t WHERE n >= m` の最上位の `FROM` の表も
  関係位置として拾う（`relation_positions` 本体は変えない。`EXTRACT(.. FROM ..)`・`IS DISTINCT FROM` は拾わない）
- 修正前は、この形で衝突があっても `42702` にならず、変数の値で置換して成功していた（所有者相当のセッションで再現）
- 権限の順序: 付与ゼロの主体（表単位・列単位とも付与なし）には衝突を判定せず、変数を値で置換して実行し、
  文の権限ゲートが `42501` を返す。付与を 1 つでも持つ主体は `42702`（#4293 で列単位の規則から付与ゼロの閾値へ統一。
  「Issue #3637 追記」参照）。衝突の有無で SQLSTATE・文言・行数が変わらず、列名の存在を付与ゼロの主体へ漏らさない（security.md P0）。
  評価の前に判定するので、短絡で評価されない枝や `LIMIT`・`ORDER BY` の値に依存する解析エラーを新しく誘発しない
- PostgreSQL 17 は名前解決の段で権限に関わらず `42702` を返す見込みで、権限のない主体への挙動が意図的に異なる
  （PG17 との直接比較は未検証）。権限が後で付与されると、スキップしていた式は `42702` になる
- 括弧付きの副問い合わせ・埋め込み SQL も同じ付与ゼロの規則（#4293）

### 既知の差（security.md P0 の優先。後続で縮められる）

- `42702` と権限ゲートの順序は「Issue #3637 追記」参照
- 条件式の `AND`／`OR`／`NOT`／`BETWEEN`／`IN (リスト)` は Issue #2880 で受理した（末尾の「Issue #2880 追記」節）。
  複合条件の中の `IN (SELECT ..)`・`BETWEEN SYMMETRIC`・`LIKE`・`IS DISTINCT FROM` は `0A000`
- `42702` の検査は永続の表だけが対象。CTE・導出表・ビュー・一時表の列と変数名の衝突は検出しない
  （衝突した名前は変数として読まれる）。一時表に当たる裸の名前と、`public` が隠れた path の裸の名前
  （文が `42P01`）も、public の同名の表の列では判定しない
- `x%TYPE`（変数の型を引く形）は `0A000`。`表.列%TYPE`・`スキーマ.表.列%TYPE`・`表%ROWTYPE` は呼び出し
  テナントの SCHEMA 解決器で解く。表が無い場合も他テナントの SCHEMA の表の場合も、区別のない同じ
  `42P01`（列が無ければ `42703`）。USAGE の無い自テナントの修飾名は表の有無より先に `42501`
- 真偽値・NULL・文字列の変数が、リテラルを受理しない位置（例: 真偽値を `SELECT` の項目の算術式の中）に
  来る場合は、許可リストの拒否（`42703`／`42601`）がそのまま返る。日付・時刻の変数は `CAST` が受理される
  位置でだけ使える。テキスト変数は文字列リテラルとして置換するため、PostgreSQL が型付きパラメータとして
  `42883` にする比較が暗黙変換で通りうる（D 既知の制限のとおり）
- `Ledgered` 構成（`--require-operation-id`）では、本体の書き込みを `23502` で拒否する（副作用ゼロ）。
  実行器が構成の台帳モードを直接参照するため、外側の operation_id を本体の書き込みへ引き継いで成功させる
  配線は、外側の operation_id を持つ入口（#2218 の呼び出し位置・#2228 の `DO`）と一緒に入れる

### レビュー対応の補足

- 小数点を持つ数値（Float・Numeric）は宣言型の `CAST` 包み（指数表記など小数点の無い形は
  `CAST('..' AS ..)`）で置換し、整数リテラルへ化けて整数除算になるのを防ぐ
- 置換の累積バイト数は値を複製する前に加算して上限（`MAX_INPUT_LEN`）を検査する
- 条件の単純比較は、各オペランドを `SELECT` で評価して NULL なら結果を NULL とし、非 NULL なら評価済みの値の
  リテラルに置き換えて比較する。`<式> IS [NOT] NULL` はオペランドの値から直接判定する
- 裸の `NULL`／`true`／`false` の式は SQL を経由せず値にする
- `%ROWTYPE` と `42702` の判定は、表が可視の `id` 疑似列を持つ場合に限り `id` を含める

### 後続への引き継ぎ

- #2217: `LANGUAGE plpgsql` の結線で `PlCallOptions::may_write` を属性と `Body::may_write` から決める
- #2218／#2228: 入口の呼び出し・複数文メッセージの分類（関数呼び出しを含む文の保守的な書き込み扱い）・
  外側 operation_id の引き継ぎ。トリガ関数の `TriggerWriteHandle` 経由の経路（#2228）は、文の実行を
  `CorePlHost::run_tokens` の 1 か所に集めてあるので、そこへ分岐を足す
- #2229: 越境マトリクス・crash-test

## Issue #2228 追記（トリガ関数の内部 API と `DO` ブロック）

SQL-68 ポインタ。D9 の内部 API と `DO` を実装した。公開 enum `SqlOutcome`・`ParsedSql` に `Do` variant を
追加したため BREAKING（`feat(engine)!:`）。

### トリガ変数と戻り値

- パーサーは `ReturnShape::Trigger` のときだけ `NEW`・`OLD`（レコード）、`TG_NAME`・`TG_WHEN`・`TG_LEVEL`・
  `TG_OP`・`TG_TABLE_NAME`・`TG_TABLE_SCHEMA`（text）、`TG_NARGS`（integer）を外側スコープへ暗黙宣言する
  （`VarKind::Trigger`）。`DO`・通常関数では宣言しない（PostgreSQL と同じ）。
- `NEW`／`OLD` は表の列名・型の固定行型。INSERT の OLD・DELETE の NEW・文トリガは未代入で、フィールド参照は
  `55000`、`RETURN` では NULL 扱い。
- `RETURN` が許す式は裸の `NULL` とレコード変数 1 個だけ。それ以外は式を評価せず `42804`。`RETURN;`・
  `RETURN NEXT`・`RETURN QUERY` は従来どおりパーサーで拒否する。
- **D10 の「トリガ関数は `2F005` を除く」を上書きする**: RETURN に達せず終わったトリガ関数は PostgreSQL 17 と同じく
  `2F005`。
- core の `invoke_trigger_function_in_txn` が `CorePlHost` 上で実行し、`NULL` は `TriggerOutcome::Skip`、行は
  `TableSchema.columns` の名前・数・順で照合して `Proceed`（合わなければ `42804`。列型を変換できなければ `0A000`）。
  `trigger::call::trigger_vars_from_call` が `TriggerCall` から変数を作る純粋関数で、`TG_TABLE_NAME` には
  呼び出し側が解決した利用者向けの名前を渡す（内部キーを出さない）。
- `RETURNS trigger` は `FunctionType::trigger()`（タグ `trigger`・戻り値の位置だけ有効）で保存し、
  `returns_trigger` は「PL/pgSQL・引数なし・戻り値が trigger」のときだけ真。blob の版は変えない。旧バイナリへ
  降格した場合、その定義は復号できず fail-closed になる。

### `DO`

- 構文は `DO [LANGUAGE <名>] '<文字列リテラル>' [LANGUAGE <名>]`。`sql` は `0A000`、未知の言語は `42704`
  （言語名は応答に含めない）。`USING OPERATION_ID`・`PARTITIONED` は `0A000`、それ以外の形は `42601`。
  `$$...$$` は #2216 のドル引用が入れば同じ経路で通る。
- `ParsedSql::Do` として持ち、`ParsedSql::Statement` には載せない（wire 側の非書き込み誤判定を避ける。D9 の
  `Statement::Do` からの変更）。autocommit は `execute_subquery_dml_autocommit` と同じ暗黙 Tx に載せ、明示 Tx は
  参加する。本体長は字句化の前に検査する（`54000`）。`Ledgered` 構成では本体の書き込みは `23502`。
- **`DO ... USING OPERATION_ID` を `0A000` で拒否する（D8 との差）**: 台帳のキーが `(テナント, 表, operation_id)` で、
  表を持たない文のキーが未設計。受理して記録しないと再送で二重実行になる（fail-open）ため。要対応事項。
- 本体内・`EXECUTE` の文字列内の `DO` は PL/pgSQL の構文表に無く `42601`（本体の文として解析できない）。
  `statement_splitter` は先頭語 `DO` を未知語として `Write` に分類する（D5 の保守的な書き込み扱い）。
- wire-server は CommandComplete タグ `DO`、Describe は NoData。

### 既知の差・対象外

- 本番の `TriggerFunctionInvoker` とトリガ文脈（`TriggerWriteHandle`・セッションなし）で本体を実行するホストは #1720。
  入れ子トリガ間の `ExecBudget` の合算（D11）は共有カウンタで実装済み（下記「既知の差」参照）。
- SQL の `CREATE FUNCTION ... RETURNS trigger LANGUAGE plpgsql` は #2217（ドル引用は #2216）。
- `TG_ARGV`・`TG_RELID` 等は未宣言。参照は通常の識別子扱いで、列として解決できず失敗する（fail-closed）。
  `TG_NARGS` は使える。

## Issue #2229 追記（RLS 境界・資源上限・台帳整合の検証。SQL-68・RLS-10 ポインタ）

本体の変更を伴わない回帰テストの追加（`test(engine)`）。到達経路の制約から、公開 API の `DO` と crate 内の
関数入口（`run_plpgsql_in_txn`／`run_plpgsql_autocommit`）の 2 系統で検証する。

### 追加したテストと性質

| 性質 | 場所 |
| ---- | ---- |
| 越境マトリクス（`DO`。3 テナント × 可視性 2 × 経路 2 × flood × 読み 4 形・書き 3 形。双子オラクル・真実値・flood 不変・他テナント行の不変・エラー文面・試行総数の固定） | `tests/table_rls/rls10_plpgsql_paths.rs` |
| 越境マトリクス（関数本体。`SELECT INTO`／`FOR`／`PERFORM`／`RETURN QUERY`／`UPDATE`／`DELETE`・読み取り専用関数の拒否・エラー文面） | `src/core/plpgsql_boundary_tests.rs` |
| 上限超過の fail-closed（文数・ループ・入れ子〔`54001`〕・本体長・結果行数。上限ちょうどは成功・+1 で失敗・明示 Tx は `25P02` から `ROLLBACK`・既定上限での陽性対照） | `tests/sql_t40_up/sql68_do_limits_ledger.rs`、関数本体は `plpgsql_boundary_tests.rs` |
| 台帳（`DO ... USING OPERATION_ID` の `0A000` と未記録・未実行、`Ledgered` の `23502`、証人 INSERT との順序 A／B の再送、失敗時に台帳が残らない、再オープン後の再送、テナント別の台帳） | `tests/sql_t40_up/sql68_do_limits_ledger.rs` |
| crash（SIGKILL 後の `DO` の全か無か・台帳と本体の原子性・第 2 テナントの不干渉・再送の `23505` と全体破棄） | `examples/crash_tool_sequence.rs` の `*-do` サブコマンド（`scripts/crash_test_sequence.sh` の 3 つ目のモード。新しい CI ジョブは作らない） |

### 到達経路の制約と既知の制限（起票はしない。要対応事項）

- `DO` の本体は単一引用リテラルのみ（#2216 のドル引用待ち）。PL/pgSQL 関数本体は crate 内入口のみ
  （#2217・#2218 待ち）。
- 呼び出し深さ（`54001`）の本番経路での検証は #2218 以降。ScriptedHost の `plpgsql/interp_tests.rs` で固定済み。
- `DO ... USING OPERATION_ID` の受理（台帳キーの設計）は #2228 追記の要対応事項のまま。明示 Tx の証人 INSERT が
  台帳の鍵になる形だけを固定した。外側の operation_id を本体の書き込みへ引き継ぐ形（`Ledgered` での `SELECT f()` 等）の
  再送検証は #2218 以降。
- `nextval()` を本体から使う採番の検証は行っていない（本体 SQL の `DEFAULT nextval` の扱いは別途）。
- トリガ発火経由の越境・crash は #1720。

## Issue #2217 追記（`CREATE FUNCTION` の `LANGUAGE` 句と属性）

- 構文: シグネチャの後は `RETURNS`・`LANGUAGE`・`AS`・属性を順不同で受理する。同じ種類の句の重複・矛盾は
  `42601`。`LANGUAGE` が無ければ従来の宣言的 UDF（本体は式）で、`AS $$...$$` も従来どおり定数式の本体。
  `LANGUAGE sql|plpgsql` は本体が文字列リテラル 1 個に限り、`RETURNS` と型付き引数が必須（欠落は
  `42P13`／`42601`）。保存する `body_source` は文字列を復号した本文。
- 属性: 揮発性・`STRICT`・`PARALLEL`・`COST` を blob v1 のまま保存する。`ROWS` は #2217 の時点では集合返却が無く
  常に非適用として拒否した（#2220 で集合返却のときだけ受理）。`SECURITY DEFINER` は `0A000`（ロール・権限の確定まで）。宣言的 UDF の `STRICT` は束縛時に式へ
  展開する方式では意味を保てないため `0A000`。
- 定義時検証: plpgsql は `core::function_define` が `parse_body`（構文 `42601`・範囲外 `0A000`・本体長
  `54000`）と `validate_embedded` を通す。AST は保存せず、呼び出し時に再解析する（D2）。`RETURNS trigger` は
  `ReturnShape::Trigger`・`FunctionType::trigger()` で保存し、`CREATE TRIGGER` が受理できる（発火は #1720 まで
  `0A000`）。
- 名前空間: セッションのレジストリは多重定義を持たないため、言語をまたぐ同名は `42723`（PostgreSQL は型で
  解決する）。`CREATE OR REPLACE` で宣言的 UDF を置き換えたら、commit 後にセッションの旧本体の展開を取り除く。
- 呼び出し: `sql`／`plpgsql` 関数は #2217 の時点では式から呼べず `42883` だった（#2218 で解消。下記の
  「Issue #2218 追記」）。`FunctionAttributes::allows_writes()`（`VOLATILE` のみ真）を #2218 が `PlCallOptions::may_write` の
  決定に使う。`IMMUTABLE`／`STABLE` の本体の書き込みは定義時に拒否せず、実行時に `0A000` にする。
- 式索引・部分索引: 構文段（カタログ非参照）は組み込み以外の関数に達した時点で判定を保留し、`core.rs` が
  権限検査の後（権限が無ければ従来の `0A000` のまま）に自テナントの UDF カタログで解決する
  （`sql::index_udf`）。非 IMMUTABLE の `sql`／`plpgsql` 関数は `42P17`、未定義・宣言的 UDF・IMMUTABLE は
  `0A000`。IMMUTABLE を受け入れないのは、本体の実行が未実装で索引の維持（空の UDF レジストリでの再束縛）が
  評価できず fail-open になるため。未定義名が `0A000`（PostgreSQL は `42883`）なのは既知の差。
- 既知の差・後続: 呼び出しと `STRICT` の実行時の意味は #2218、`RETURN`／`BEGIN ATOMIC` は #2219、
  `SETOF`／`TABLE`／`void` は #2220 以降。IMMUTABLE 関数・内容で決定的な宣言的 UDF を索引で受け入れる対応は未着手。

## Issue #2218 追記（`LANGUAGE sql` 関数の本体の実行と呼び出し位置）

SQL-67 の (2)(3)(5)(6)(7) のポインタ。仕様本文は転記しない。

- 登録: `UdfRegistry` に `routines` 表（`RoutineDefinition`。引数名・引数型・戻り値型・言語・属性・原文）を足し、
  宣言的 UDF・WASM UDF と同じ名前空間・出所管理（テナント scope・世代）を共有する。`sql::udf_load` が
  全引数が名前付き・型付きで `RETURNS` がある `sql`／`plpgsql` の行を読み込む（表せない行はその行だけ skip）。
  作成した同じセッションには commit 後に登録し、他セッションは世代の refresh で見える。
- 呼び出し位置（D5 の初版）: `FROM` の無い `SELECT` の投影項目と `WHERE` だけ。式木を `sql::routine_fold` が
  引数から先に・左から右へ畳み込み、引数を既存の束縛器・評価器で評価して起動し、結果を型付きリテラルの `Expr` に
  置き換えてから既存の束縛・評価へ渡す（`BoundExpr` に variant を足さないため公開 API の破壊的変更はない）。
  束縛・評価の対象外（その他の位置）の呼び出しは `bind_call` が `0A000`（未定義の `42883` に化けさせない）。
  `WHERE` が偽・NULL のときは投影の呼び出しを起動しない。Describe は型検査だけを行い、戻り値型の型付き NULL に
  置き換えて本体を実行しない。`STRICT` の関数は引数のいずれかが NULL なら本体を実行せず NULL を返す。
- 実行経路: ルーチンを呼ぶ `SELECT` は暗黙 Tx（`execute_subquery_dml_autocommit`）か明示 Tx の上で実行する
  （`core::routine_call`）。本体の各文は `CorePlHost`（`run_tokens`）が呼び出し元と同じ Tx・`PolicyContext`・
  許可リスト解析で実行するため、`mark_written`・未 commit の変更の読み取り・結果行数の上限・RLS の暗黙述語・
  `Ledgered` 構成の `23502`（本体の書き込みは operation_id を持たない）が呼び出し元の文と同一に効く。失敗時は
  暗黙 Tx の破棄か明示 Tx の `Failed` で副作用が残らない。
- `LANGUAGE sql` の本体（`plpgsql::sql_body`）: 括弧の深さ 0 の `;` で文に分け、先頭語が DML・`SELECT` 系で
  あることを確かめてから、PL/pgSQL の構文解析器が受理する単純ブロックへ組み替えて解析する（第 2 の解析器を
  作らない）。トランザクション制御・DDL・`SET`・`USING OPERATION_ID` 等は `0A000`、構文誤りは `42601`、
  空の本体・結果を返さない最後の文は `42P13`。実行（`interp::run_sql_function`）は最後の文の最初の行の第 1 列を
  戻り値にする（0 行は NULL）。列数が 1 でない・戻り値型へ代入変換できない場合は `42P13`。修飾子なしの
  `numeric` は値の scale を保つ。
- 上限（D7）: 文数・ループ反復・呼び出し深さのカウンタを `ExecBudget` が現スレッドの共有値として持つ。最外の
  `ExecBudget` の作成で零へ戻し、core を経由して再入した入れ子の起動は同じカウンタへ合算する。呼び出し深さの
  超過は `54001`、文数の超過は `54000`。`--max-plpgsql-statements`・`--max-function-call-depth` を `LANGUAGE sql` と
  共有し、新しい CLI は足さない。トリガの深さ（`--max-trigger-depth`）とは別のカウンタ。
- 揮発性: `IMMUTABLE`／`STABLE` の関数の本体の書き込みは `0A000`。その本体から呼んだ入れ子の関数も書き込み不可に
  する（PostgreSQL より厳しいが fail-closed）。`RETURNS trigger` の関数を式から呼ぶと `0A000`（D9）。
- 複数文メッセージ（D5）: 組み込みでない関数の呼び出しを含む `SELECT`／`WITH` は `Write` に分類する（構文語・
  CTE の列名リストは呼び出しと見なさない。誤分類は暗黙 Tx になるだけ）。
- 台帳（D8）: 本 Issue の呼び出し位置は operation_id を持たない `SELECT` だけで、`SELECT ... USING OPERATION_ID` は
  足さない。外側の operation_id を本体へ引き継ぐ配線は、`INSERT ... VALUES` の位置と一緒に入れる（要対応）。
- テスト: `tests/sql_t40_up/sql67_sql_function_exec.rs`（結果・DML・STRICT・揮発性・`42P13`・上限・`Ledgered`・
  位置の制限・テナント境界・Describe）、`sql67_function_language_attrs.rs`、`statement_splitter` の単体テスト。

### 既知の差と要対応事項（起票はしない）

- 呼び出し位置は `FROM` の無い `SELECT` の投影・`WHERE` のみ。表を読む `SELECT` の行ごとの呼び出し・`ON`・
  `GROUP BY`・`ORDER BY`・`CHECK`・`DEFAULT`・式索引・ビュー本文・`INSERT ... VALUES (f())` は `0A000`（宣言的 UDF の本体
  からの呼び出しも `0A000`）。条件付きで評価される位置（`CASE` の分岐・`COALESCE` の第 2 引数以降）・集計・
  `HAVING`・`LIMIT`／`OFFSET` を伴う文の呼び出しも `0A000`。
- 読み取りだけの関数も暗黙の書き込み Tx で実行する（読み取りスナップショットへの最適化は未着手）。
- 引数名と列名の衝突は `42702`（PostgreSQL の `LANGUAGE sql` は列名を優先する。回避は `$n`）。本体の列名 `found` は
  変数 `FOUND` として解釈される。
- 戻り値型の定義時検査（Describe 相当）は行わず、呼び出し時に `42P13` になる。
- 代入変換の範囲は PL/pgSQL と共有（数値・真偽値・文字列。他の型の組は同一型のみ）。戻り値型が配列の関数は
  呼び出し時に `0A000`。
- `IMMUTABLE` のルーチンを式索引・部分索引で使うのは `0A000` のまま（索引の維持を純粋な評価器で行えないため）。
- `--max-plpgsql-statements` を `LANGUAGE sql` と共有しているため、フラグ名が PL/pgSQL 寄りになっている。
- `RETURNS void` は未着手、`SETOF`・`FROM` 句は #2220 で対応（下記「Issue #2220 追記」）、`RETURN`／`BEGIN ATOMIC` は #2219、
  横断の検証テストは #2221。
- 裸の `NULL` を関数の引数に直接書く（`SELECT f(NULL)`）と、`FROM` の無い `SELECT` の既存規則により `42703` になる
  （`f(CAST(NULL AS int))` は可）。PostgreSQL との差で、定数式の `NULL` の扱いを広げる別の変更で解消する。
- `numeric` の引数を本体で算術に使うと、型付きの値の置換形（`CAST` の値）が算術に使えない既存の制限により `0A000`
  になる（PL/pgSQL と共有。値をそのまま返す・比較する・連結は可）。
- `ExecBudget` の共有カウンタにより、関数本体から発火したトリガ関数の文数・呼び出し深さも外側へ合算される
  （以前はトリガ起動ごとに新しい予算だった）。上限は下がる方向にだけ効くため緩和にはならない。
- 複数文メッセージの分類（組み込みでない関数の呼び出しを `Write`）は構文語の許可リストによる保守的な検出で、
  取りこぼした構文語は `Write` 側（暗黙 Tx・書き込みの配置制約）へ倒れる。

## Issue #2220 追記（集合返却の `LANGUAGE sql` 関数を `FROM` 句で使う。SQL-67 ポインタ）

- 定義: `CREATE [OR REPLACE] FUNCTION ... LANGUAGE sql` が `RETURNS SETOF <スカラー型>` と
  `RETURNS TABLE (<列名> <型>, ...)` を受理する。`ROWS n` は集合返却のときだけ受理し（それ以外は従来どおり
  `22000`）、句の順序は自由なので適用可否は句ループの後で判定する。`TABLE` の列名は識別子で、列名どうし・
  入力引数名との重複は `42P13`、列数は引数数の上限（`MAX_UDF_PARAMS`）以下（確保の前に検査し超過は `54000`）。
  `OR REPLACE` で戻り値の形（スカラーと `SETOF`、`TABLE` の列名・型）を変えると `42P13`。
- 呼び出し: セッション最上位の `SELECT` で、`FROM` が集合返却関数 1 件だけの形
  `FROM f(<定数式>...) [[AS] 別名 [(列名, ...)]]`。`sql::function_scan::extract` が関数呼び出しを公開名（別名、
  無ければ関数名）の 1 トークンへ置き換えて外側を既存の評価後射影形ビュー（`BufferedView`・本文は
  `Statement::FunctionScan`・`BufferedOrigin::FunctionScan`）へ流す。WHERE・射影・`ORDER BY`・集計・`LIMIT` は
  既存の外側処理（`finish_buffered_view`。読み取り経路と共有）が行う。派生表と同じく、セッション最上位以外の入口
  （ビュー本文・CTE 本文・サブクエリ・cursor・COPY・CTAS・`EXPLAIN`）は従来どおり下流が `42601` にする。
- 列名: `SETOF` は別名があれば別名、無ければ小文字化した関数名の 1 列。`TABLE` は宣言名。列名リスト
  （`AS x(c, d)`）は既存の `plan_outer` の改名処理を使う。
- 実行: autocommit は `calls_session_routine` が構造（本文が `FunctionScan`）で暗黙 Tx へ振り分け、明示 Tx は
  `execute_in_active_txn` の専用の腕へ来る。本体は呼び出し元と同じ Tx・`PolicyContext`（RLS）・権限で実行し
  （`run_set_routine_active`）、書き込み可否の規則（`IMMUTABLE`／`STABLE` は書き込み不可）はスカラー位置の起動と
  共通（`enter_routine_call`）。最後の文だけを全行で実行し、列数・型が宣言と合わなければ `42P13`（代入変換は
  スカラー関数と共有の `convert_result_cell`）。行ごとに `ExecBudget::add_set_row` を呼ぶため、行数は
  `--max-result-rows`、累積バイト数は固定上限で、超過は黙って切り詰めず `54000`。呼び出し深さ（`54001`）と文数
  （`54000`）は #2218 と同じ共有カウンタ。`STRICT` で引数に NULL があれば本体を実行せず空集合。
- Describe: Execute と同じ `sql::function_scan::plan`（解決・個数・型検査）を通って宣言列だけを返し、本体も引数の
  評価も行わない。他テナントの関数・不在・個数不一致はどれも同じ `42883`。
- 永続化: 集合返却の定義だけが blob v2 で保存される（`udf-catalog.md` の「blob v2」）。`RoutineDefinition::ret` は
  `RoutineReturn`（`Scalar`／`Trigger`／`Set`）の enum で、スカラー位置の起動（`routine_fold`・
  `run_routine_active`）は `Set` を `0A000` で拒否する（最初の 1 行をスカラーとして返す誤動作を作らない）。
- 対象外（固定文言の `0A000`、または下流の `42601`）: `RETURNS void`・`SETOF record`・`SETOF <表名>`、OUT／INOUT 引数、
  PL/pgSQL の `SETOF`／`TABLE`（`RETURN NEXT`／`RETURN QUERY`）と宣言的 UDF の `SETOF`、スカラー関数・宣言的 UDF・
  組み込み関数を `FROM` に置く形、`WITH ORDINALITY`・`ROWS FROM`・`LATERAL`、関数が先頭でない複数リレーション
  （`FROM t, f(1)`・`JOIN f(1)` は従来どおり `42601`）、`f(1), t`・`f(1) JOIN t`（`0A000`）、スカラー位置
  （投影・`WHERE`）で集合返却関数を呼ぶ形（target-list SRF）、引数の中のルーチン呼び出し、引数の列参照（`22000`）、
  拡張クエリの `$n` を引数に置く形（Parse で `42601`）。
- 既知の差: 列名リストが列数より多いと `42601`（PostgreSQL は `42P10`）。最後の文が `UNION` 等の `FROM` なし集合演算になる本体は埋め込み SQL の許可範囲外（`42601`）。

## Issue #2799 追記（定数式の畳み込みで numeric の算術を扱う。SQL-24・SQL-68 ポインタ）

- 式の中の numeric 変数（`VALUES (p / 2)`・`coalesce(p, 1) * 2` 等。静的 SQL と `EXECUTE ... USING` の
  両方）は、`plpgsql::subst` が内部専用の型付き値 `$typed:numeric <数値>` で置換する。`$` で始まる識別子
  は字句解析器が生成せず、利用者の SQL からは書けない。単独の要素は従来どおり裸の数値（列型が決める）。
- 束縛は `CAST ... AS numeric`（scale を固定する）を通さず、変数自身の scale の `Decimal` へ直接束縛する
  （`3 / 2` は `1.5000000000000000`、`p * 2` は scale を保つ）。畳み込みは `numeric::decimal_arith` で
  近似せず、桁あふれは `22003`、0 除算は `22012`。
- NUMERIC 算術の束縛モード（`BindEnv::numeric_arith`）は、式に `$typed:numeric` が含まれるときだけ
  `sql::const_expr` が立てる。含まない式の束縛経路は従来と同一で、int・float の畳み込みは変わらない。
  FROM なし SELECT（`const_select`）も不変。
- 結果は `InsertLiteral::Number`（Decimal の正規テキスト。小数部がすべて 0 なら整数表記）へ戻し、列側の
  リテラル束縛が列型で解釈し直す。`InsertLiteral` の variant は増やさないため content_hash・DDL・wire は
  不変。
- 境界（fail-closed または既存のリテラル規則）: 小数が残る値を INTEGER 系の列へ入れる場合は素のリテラル
  `1.5` と同じ規則で `22P02`（PostgreSQL は丸める）。numeric と real／double の混合、numeric 引数の関数
  （`abs` 等）、`CAST` は未対応で拒否する。素の小数リテラルは従来どおり f64 のまま扱う。

## Issue #2881 追記（定数式の畳み込みで 2^53 以上の整数と大きな double を扱う。SQL-45・SQL-24 ポインタ）

- `INSERT ... VALUES`／列 `DEFAULT` の定数式の畳み込み（`sql::const_expr`）は、`udf_call` の束縛器に
  整数モード（`BindEnv::exact_int`）を立てて評価する。2^53 を超える整数（葉は 2^63 まで）は scale 0 の
  `Numeric` の運び手で束縛し、整数どうしの `+ - * /`・比較（`ExactIntArith`／`ExactIntCompare`）を i128 で
  丸めなく計算する。結果は int2／int4／int8 の範囲で検査し、範囲外は `22003`、0 除算は `22012`。
  整数算術の中核は既存の投影用 `typed_arith` と共有する（意味論を分岐させない）。
- `INSERT`・`DEFAULT` の畳み込みでは、運び手は整数算術・整数比較と畳み込み結果にだけ流せる。関数・
  `NULLIF`・配列・浮動小数との混合算術へ流れる形は `22003`（既存文言）で拒否する（fail-closed。黙った
  丸めを返さない）。評価器そのものは `abs`・`NULLIF`・比較で運び手を正確に扱い、`setval` の式はこれを
  使う（`sequence-namespace-and-ledger.md`「Issue #4599 実装記録」）。
- double は構文的な判定（`$typed:float8`／`float4` を含む `+ - * /`）の式だけ 2^53 検査を外し、有限性のみ
  検査する（PG の float8 算術と同じ。非有限は `22003`）。型なしの小数リテラルは PG では numeric のため
  f64 へ丸めず従来どおり 2^53 以上を `22003` にする。float 型の整数値の結果は |v| < 2^63 なら整数表記、
  それ以上は指数表記のリテラルへ戻す。
- 拡張クエリ（`$n`）の型付き位置は、浮動小数を範囲に依らず `$typed:float8`／`float4` で置換する。整数は
  裸のままで整数モードが正確に畳み込む。
- 変更しないもの: `FROM` なし SELECT・投影・`WHERE`・`CHECK` の束縛経路（2^53 の上限のまま）。このため
  IF 条件の `native_compare` と、単独要素を裸の数値で渡す回避（`beyond_fold_precision`）は存続する。
- 対象外: 上記経路の 2^53 境界、i64 を超える整数リテラルを含む式（PG では numeric）、整数の運び手と
  float 型の算術の混合。

## Issue #2219 追記（SQL 標準形の関数本体 `RETURN`・`BEGIN ATOMIC`。SQL-67 (2)・SQL-66 (3) ポインタ）

`CREATE [OR REPLACE] FUNCTION` の本体として、`AS` の文字列・式に加えて SQL 標準形を受理する。`LANGUAGE` を
省略した場合は sql とみなす（`LANGUAGE plpgsql` との併用と `AS` との併記は `42P13`。本体の後ろに句は置けない）。

- **D1 内部表現**: 標準形は `LANGUAGE sql` の本体文字列へ組み替えて保存する（`RETURN e` は `SELECT e`、
  `BEGIN ATOMIC s1; ...; sN; END` は各文を `;` と改行で連結。文中の `RETURN e` も `SELECT e`）。呼び出し時の
  経路（`plpgsql_host` → `parse_sql_function_body` → `run_sql_function`）は文字列本体と同一のため、
  同じ内容なら同じ結果・同じ SQLSTATE になる。第 2 の実行器は作らない。
- **D2 描画**: 検証済みトークン列を `lexer::render_tokens` で描画する。`Token::Param`（`$n`）は字句段で
  受理されず `42601`、内部キー（SCHEMA 配下の名前）を含む本体は再解析で解決できないため `0A000`（fail-closed）。
  `RETURN` の式は `AND`・`OR` を含められるが、`FROM`・別名の `AS`・`ORDER BY` など SELECT の句が括弧の外に
  混ざる形は `42601`。
- **D3 目印**: 定義 blob の flags に `FLAG_SQL_STANDARD_BODY`（`0b100`）を足した。配置は変えず版も上げない
  （旧 blob の decode は不変。新 blob を旧バイナリが読むと未知ビットの `CorruptSchema`）。
- **D5・D6 定義時の束縛**: 標準形だけが定義時に名前を解決する。`EngineCore::validate_sql_standard_function_definition`
  が、実カタログの存在照会だけを委譲する `RecordingLookup`（ビューは展開せず、列集合も照会しない）で本体を
  検証し、不在の表・ビューを `42P01` にする。参照した表・ビュー・マテリアライズドビューと、本体が呼ぶ同じ
  テナントの永続関数が依存辺になる。`INSERT`／`UPDATE`／`DELETE` の対象表は構造解析が引かないため、ルート文の
  トークンから取り出して明示的に照合する。`LANGUAGE sql` の文字列本体は従来どおり late binding のまま。
- **D7・D8 依存辺**: `catalog/function_dependency.rs` が 2 表（参照先から引く表と関数から引く表）を持つ。
  遅延作成で、標準形を使わない DB のファイル構成は変わらない。辺は関数の作成・置換と同じ write txn で
  参照先の現存・自己参照・関数間の循環（`0A000`）を再検証してから記録し、置換で張り替え、関数の削除
  （`remove_function_in_txn`。`DROP SCHEMA ... CASCADE` を含む）で掃除する。関数あたり 64 件まで（`54000`）。
- **D9 DROP の RESTRICT**: 参照されている表・ビュー・マテリアライズドビュー・関数の DROP は `2BP01`。
  文言は削除対象自身の名前だけで、依存元の関数名・テナント・件数を含めない（列削除時のトリガ検査と同じ流儀。
  検査は全テナントの関数を見る）。
- **D10 DROP の CASCADE**: 依存する標準形の関数があれば CASCADE でも `2BP01`（fail-closed）。
- **D11 改名・列変更**: 参照されている表の `RENAME TO`・`RENAME COLUMN`・`DROP COLUMN`・`ALTER COLUMN TYPE` は
  表単位で `2BP01`（暫定ガード）。`ADD COLUMN` は影響を受けない。
- **D12 複数文メッセージ**: `statement_splitter` が `CREATE ... BEGIN ATOMIC` を認識し、本体の内側の `;` で
  分割しない（`BEGIN`・`CASE` で +1、`END` で -1。閉じない・深さ超過は `Single`＝拒否）。

### 既知の差・後続

- CASCADE での関数の連鎖削除、改名・列変更への追随（PostgreSQL は OID で束縛するため改名を許す）は未対応。
- SCHEMA 修飾付きの参照（内部キー）は `0A000`、一時表への参照は定義時に `42P01`。`$n` は字句段で `42601`
  （名前参照を使う）。
- 未定義の関数の呼び出しは定義時の `42883` ではなく呼び出し時のエラー（解決できた永続関数だけを依存にする）。
  入れ子の DML 文（データ変更 CTE の内側等）の対象表は依存に記録しないが、呼び出し時の検証で拒否される。
- `RETURNS void`／`SETOF`／`TABLE` の標準形は #2220、呼び出し位置の制限は #2218 のまま、RLS・権限・上限の横断検証は #2221。

## Issue #2221 追記（`LANGUAGE sql` 関数の RLS 境界・権限・資源上限の検証。SQL-67・RLS-10 ポインタ）

本体の変更を伴わない回帰テストの追加（`test(engine)`）。#2218・#2220 で既存の個別テストが固定している
形（スカラー位置の上限ちょうど・`--max-result-rows` の基本形・テナント境界の基本形）は重複させず、
未固定だった経路と、他の RLS-10 経路と同じ流儀の越境マトリクスを足した。

### 追加したテストと性質

| 性質 | 場所 |
| ---- | ---- |
| 越境マトリクス（3 テナント × 可視性 2 × 経路 2 × flood。読み 6 形〔スカラー・入れ子 sql・sql→plpgsql・`WHERE`・`FROM` の SETOF／TABLE〕・書き 4 形。双子オラクル・真実値・flood 不変・他テナント行の不変・他テナントの同名関数が結果に影響しない・試行総数の固定） | `tests/table_rls/rls10_sql_function_paths.rs` |
| エラー文面（失敗する書き込みの副作用ゼロ・存在しない表・他テナントだけが持つ関数と不在の関数が同じ `42883` で名前以外同一の文言・テナント名を含まない） | 同上 |
| 上限（`FROM` 位置の集合返却関数経由の深さ〔`54001`〕・文数〔`54000`〕がちょうど成功・+1 で失敗・相互再帰・明示 Tx は `25P02` から `ROLLBACK`・失敗後のカウンタ不漏れ・上限エラー文面の他テナント非依存・既定上限での陽性対照・返却行数の上限が呼び出し元の可視行だけを数える・`Ledgered` の `FROM` 位置の書き込みは `23502`） | `tests/sql_t40_up/sql67_sql_function_limits.rs` |
| 権限（DDL 権限の無いセッションの定義・削除は各形で `42501`〔明示 Tx 内でも先〕・権限の無いセッションからの呼び出し・呼び出し元の可視性での実行・本体内の DDL／Tx 制御／`SET`／`USING OPERATION_ID` の拒否・`EXECUTE` 経由の DDL の拒否・`SECURITY DEFINER` の全形の拒否・他テナントの DDL の不干渉） | `tests/sql_t40_up/sql67_function_privileges.rs` |

### 到達経路の制約と既知の制限（起票はしない。要対応事項）

- 失敗する書き込み（Private 不許可の文脈の `INSERT ... RETURNING`）は、素の SQL と同じ fail-closed の失敗
  （行は増えない）として固定した。関数経由でも同じ結果になることを双子オラクルで確認している。
- 呼び出し位置は `SELECT f()`・`WHERE f()`・`FROM f()` に限る。表を読む `SELECT` の行ごとの呼び出しなど、
  `0A000` で拒否される位置は、実装された時点でマトリクスへ足す。
- 本体の `FROM` 位置の関数呼び出しは構文段で拒否されるため、集合返却関数を含む相互再帰は到達できない。
- 外側の operation_id を本体へ引き継ぐ配線は未実装で、`Ledgered` の再送検証は #2218 追記の要対応事項のまま
  （ここでは `23502` の拒否だけを固定）。
- `SECURITY DEFINER` の意味づけはロール・権限の確定待ちで、拒否（`0A000`）だけを固定した。
- 関数経由の書き込みの crash 注入、レイテンシ観測、wire-server 結合テストは行っていない。
- トリガ発火経由の越境・上限は #1720。

## Issue #2227 追記（`RAISE` と `EXCEPTION` ブロック。SQL-70・SQL-68・SQL-69・ERR-1／2／4／5 ポインタ）

親 #2222・依存 #2226・#1941・#1943・#2228・#2217（いずれもマージ済み）。期待値は PostgreSQL 17 の公開された
挙動に合わせる。本節は設計判断の記録で、spec 本文は転記しない（ID ポインタのみ）。

### 受理範囲と構文段

- `RAISE [DEBUG|LOG|INFO|NOTICE|WARNING|EXCEPTION] '書式' [, 式...] [USING 項目 = 式, ...]`、`RAISE 条件名`、
  `RAISE SQLSTATE '...'`、`RAISE USING ...`、引数なしの `RAISE;`（再送出）。書式は文字列リテラル 1 個で、`%` を
  引数で順に置き換え、`%%` は `%`。`%` の数と引数の数の不一致は定義時に `42601`。値の NULL は `<NULL>`。
- `USING` は `MESSAGE`・`DETAIL`・`HINT`・`ERRCODE` だけ。他の項目は `0A000`、重複・書式と `MESSAGE` の併用は
  `42601`。`ERRCODE` は 5 文字のコードか条件名。実装定義クラス `VD` の指定（実行時の値を含む）と不正なコードは
  `42601`、未知の条件名は `42704`。`USING` の値が NULL なら `22004`。
- `EXCEPTION WHEN 条件 [OR 条件...] THEN ...`。条件は `OTHERS`・条件名・`SQLSTATE '...'`。条件名の表は
  `plpgsql::condition`（PostgreSQL 17 の公開仕様のエラー条件名。1 名が複数コードに対応する場合、`WHEN` は全部に
  一致し `RAISE` は表の先頭を使う）。コードがカテゴリ（末尾 `000`）なら同じクラスのエラーに一致する。
  `OTHERS` は `57014`（`query_canceled`）と `P0004`（`assert_failure`）を捕捉しない。
- ハンドラ内では暗黙の text 変数 `SQLSTATE`・`SQLERRM` を参照できる（入れ子のブロックの `EXCEPTION` ごとに 1 組）。
  `SQLERRM` は入口の出口と同じ `scrub_error` を通した文言（SCHEMA 配下の内部キー `#<id>.` を出さない）。
- ハンドラの外の引数なし `RAISE;` は定義時に `42601`（静的に判定できるため）。ハンドラ内のエラーは外側へ伝わる。

### 捕捉と巻き戻し

- `EXCEPTION` 節つきブロックは、`DECLARE` の初期化の後・本体の前に内部 savepoint を積む（初期化のエラーは
  そのブロックでは捕捉しない）。本体のエラーが `WHEN` に一致したら、巻き戻し → savepoint を除去 → ハンドラの順。
  savepoint は成功・捕捉・伝播のすべての出口で 1 回だけ除去する。**変数・`FOUND`・`RETURN NEXT` で蓄積した行は
  巻き戻さない**（PostgreSQL と同じ）。
- 内部 savepoint は `SessionTransaction::{pl_savepoint_push, pl_rollback_to, pl_release}`（`pub(crate)`）。利用者の
  `SAVEPOINT` と同じスタックを使うが、名前が NUL を含み利用者が書けないため `RELEASE`／`ROLLBACK TO` の名前検索には
  現れない。文数・持続時間に計上せず、暗黙 Tx（autocommit の `DO`）でも使える。巻き戻しの本体は名前検索から分離した
  `restore_at` を共有する。不変条件: redb の `restore_savepoint` は開いているテーブルハンドルがあると panic するが、
  「ハンドルが開いている」なら writer は dirty で、以降に積んだ savepoint は `Unrestorable` になり、復元の前に
  `0A000` で返す。つまり `Restorable` の復元は構造上ハンドルが無い境界でだけ起きる。
- **巻き戻せない場合は fail-closed**: 書き込み後に入ったブロック（`Unrestorable`）と一時表を使った Tx は、一致する
  ハンドラがあっても捕捉せず固定文言の `0A000` で Tx を失敗させる（巻き戻さずに捕捉すると取り消したつもりの書き込みが
  確定する fail-open になるため）。エラーが起きないブロックは `Unrestorable` でも普通に動く。巻き戻せる範囲の拡張
  （書き込み後の SAVEPOINT への `ROLLBACK TO`。engine 側の undo log）は既存の #2879 の範囲で、本 Issue では扱わない。
- **捕捉しないエラー**: `Internal`（`XX000`）・`SerializationFailure`（`40001`。`SessionTransaction::
  is_unrecoverable_error` と同じ集合）、実行上限の超過（文数・反復・深さ・集合返却。`ExecBudget` の共有カウンタに
  `exhausted` を立て、立っている間は捕捉しない＝上限の迂回を防ぐ）、Tx が失敗状態のとき。利用者が
  `RAISE ... ERRCODE = 'XX000'` で指定したコードは `RaisedException` なので `OTHERS` で捕捉できる（分類と照合コードは別軸）。
- トリガ関数の本番の呼び出し口（`UnwiredInvoker`）は #1720 系の未結線のまま。トリガ関数での捕捉は core の内部 API
  `invoke_trigger_function_in_txn` の経路で検証する範囲に留まる。本番結線時は、BEFORE トリガ内の捕捉でテーブル
  ハンドルが開いていないことを証明するか `0A000` にすること（`restore_savepoint` の panic 回避）。

### エラー型と wire

- `ErrorClass::RaisedException`（`P0001`）・`SqlSurfaceError::RaisedException(Box<RaisedError>)`（BREAKING）。
  `wire_code()` は静的な `P0001` で、利用者指定の SQLSTATE・文言・DETAIL・HINT・文脈は `RaisedError` が持ち、
  `SqlSurfaceError::raised()`／`effective_sqlstate()` で取り出す。既存の `Internal`／`SerializationFailure` を包まない
  ため `is_unrecoverable_error` の判定は変わらない。引数なしの `RAISE` のエラー（ハンドラ外。定義時に拒否済みの
  防御）は `RaisedException` に SQLSTATE `0Z002` を載せて返す（専用の `ErrorClass` は作らない）。
- 利用者テキスト（文言・DETAIL・HINT・文脈）は生成時に NUL を除去し 4 KiB へ切り詰める。`scrub_error` は
  `RaisedException` の利用者テキストを書き換えない。
- wire-server: `error_response::encode_sql_error` が `RaisedException` のとき `C` に利用者の SQLSTATE を出し、`D`・`H`・
  `W`（呼び出し文脈）を付ける。**PL 外（本 DB 自身）のエラーは従来どおり `S`/`C`/`M` の 3 フィールドのまま**で、
  `W` が付くのは `RAISE` 由来だけ。これにより利用者が指定した `23505` と本 DB 自身の `23505`（`DuplicateOperationId`
  等。再送判定の根拠になる）を `W` の有無で区別できる（SQL-70 (2)・RECOVER-7 ポインタ）。
- 通知: `engine::notice::StatementNotices`（thread-local の RAII 区間）。wire-server が文の実行を包み、応答の最初の
  フレームより前（エラー時も）に `NoticeResponse`（'N'。`S`・`V`・`C`・`M`、あれば `D`・`H`）を書く。簡易・拡張の
  両プロトコル。`INFO`／`NOTICE`／`WARNING` だけ送り、`DEBUG`／`LOG` は引数を評価して捨てる。既定の SQLSTATE は
  `NOTICE`／`INFO` が `00000`、`WARNING` が `01000`。区間の外（HTTP／NoSQL）の通知は捨てる（NoSQL の応答に通知を
  含めない）。上限は 1 文 1,024 件・1 MiB で、超過分は捨てて固定文言の `WARNING` を 1 件足す。
- `W` の形式は `PL/pgSQL function inline_code_block line <n> at RAISE`（`DO`）、関数・トリガ関数は
  `PL/pgSQL function line <n> at RAISE`（関数定義は名前を保持しないため名前は出さない）。行番号は本体の原文の
  先頭行が 1。
- HTTP: `RaisedException` は 400（`RAISED_EXCEPTION`）。利用者の SQLSTATE は NoSQL 側へは出さない。

### 既知差（PostgreSQL 17 との違い）

- `NoticeResponse` は RowDescription より前に送る（PostgreSQL は後）。
- `W` は `RAISE` 由来のエラーだけに付ける。`RAISE` 以外の PL 由来エラー（例: `SELECT INTO STRICT` の `P0002`）は
  `W` なし（文脈の thread-local 区間は未実装）。関数名は出ない。通知には `W` を付けない。
- `ASSERT`・`GET STACKED DIAGNOSTICS`・`USING` の `COLUMN`／`TABLE` 等は `0A000` のまま。
- NoSQL の書き込みがトリガを発火して PL のエラーが出る経路（SQL-70 (5)）は、トリガの本番結線（#1720 系）まで E2E で
  到達しない。

## Issue #2880 追記（SQL-68 ポインタ）

条件式（`IF`・`ELSIF`・`WHILE`・`EXIT/CONTINUE WHEN`・検索形 `CASE`）と、値として使う論理式で
`AND`・`OR`・`NOT`・`BETWEEN`・`IN (リスト)` を受理する。従来は実行時に `0A000` だった。定義時の分類は
もともと受理しており、実行時の評価だけが不足していた。

- 方式: `core::plpgsql_host` の `eval_cond` が、深さ 0 に上記の語を含む式を `eval_bool_range` へ送る。
  分割は `plpgsql::bool_expr`（トークン列の範囲を返す純粋関数。括弧と `CASE .. END` を入れ子として数え、
  `BETWEEN` と対になる `AND` は分割点にしない。変数の位置は演算子として扱わない）。葉（比較・`IS NULL`・
  真偽値のオペランド）は従来の `operand_value_in` と `native_compare` で評価し、Rust 側は 3 値論理の結合だけを
  持つ。演算・関数を含むオペランドは従来どおり同じ Tx・同じ RLS で `SELECT <式>` として実行するため、
  第 2 の式評価器は作らない（D1）
- FROM の無い `SELECT .. WHERE`（SQL-43）を拡張しない理由: その評価器は 2^53 以上の整数を扱えず、数値を値のまま
  比較する要件を満たせない。また公開 SQL 表層の挙動変更になる
- 3 値論理: NULL は `IF` 等で偽。`OR`/`AND` は左から右へ短絡評価する（PostgreSQL の評価順に合わせる）。
  `x NOT BETWEEN` は `x < lo OR x > hi` と同値、`IN` は一致で真・一致なしで NULL を含めば NULL
- 上限: 再帰深さ 32、`IN` の要素数 256（確保・再帰の前に検査。定義時の上限が先に効くため多層防御）
- 未対応の形は `where_probe` で NULL を偽に潰さず、固定文言の `0A000` で拒否する
- 既知の差: 短絡評価のため、評価されなかった右辺の型不一致や定数畳み込みのエラー（例 `IF false AND 1`）は
  PostgreSQL（計画時にエラー）と違い起きない場合がある。`IN`／`BETWEEN` の `NULL` リテラルは定義時に `0A000`

## Issue #3184 追記（本番のトリガ関数 invoker とセッション無しのホスト。TABLE-45・SQL-68・RLS-10 ポインタ）

トリガの発火点は `SessionState`・`SessionTransaction` を持たない（外側の write txn と `PolicyContext` の借用だけ）。
Issue #2228 の内部 API（`invoke_trigger_function_in_txn`）は両方を要求するため、発火経路から呼べなかった。本 Issue で
`TriggerFunctionInvoker` の本番実装（`PlpgsqlTriggerInvoker`）と、セッション無しで本体を実行するホストを用意した。
`EngineCore` の既定の差し替えと wire 経由の E2E は #3185 の担当で、本 Issue では
既定を変えない（テストが `with_trigger_invoker_for_test` で注入して確かめる。差し替えは「Issue #3185 追記」）。

### 構成

| 要素 | 置き場 | 役割 |
| ---- | ------ | ---- |
| `TriggerHost`（trait。`Sync`） | `trigger::call` | 発火文脈でトリガ関数を 1 回実行する口。`EngineCore` が実装する |
| `TriggerRuntime<'h>::bind` | `trigger::runtime` | 文の実行の間だけホストを束縛した通過証を作る（`Arc` の複製と上限の複写だけ）。`core` は書き込み経路へ `Some(&self.trigger_runtime.bind(self))` を渡す。`unsafe` もスレッドローカルへの参照格納も使わない |
| `PlpgsqlTriggerInvoker` | `trigger::call` | 本番の invoker。`TriggerCall::host` へ委譲するだけで、ホストが無い（未束縛の）経路は固定文言の `0A000` |
| 主体の写し | `trigger::subject`・`SessionState::trigger_subject_snapshot` | 文の実行入口（`session_time_zone_scope`）が発火元セッションの主体を現スレッドへ張る RAII 区間。ロール・`search_path`・TimeZone・一時カタログ・`row_security`・解決テナントは発火元のまま、セッションの宣言的 UDF だけ持ち込まない。全フィールドを明示列挙しており、フィールド追加時にコンパイルエラーで引き継ぎの要否を決めさせる |
| `TriggerWriteHandle` の拡張 | `trigger::write_handle` | `PolicyContext` の読み取りアクセサ・同じ write txn での関数定義と表スキーマの読み取り・`INSERT` の実行口（`run_insert`）。raw な write txn は外へ出さず、書いた表名を記録して遅延 FK の確定対象にする |
| ホスト本体 | `core::plpgsql_trigger_host` | `impl TriggerHost for EngineCore` と、トリガ発火文脈の文種ゲート |
| `CorePlHost` のバックエンド化 | `core::plpgsql_host` | 実行先を `HostTxn`（`Session`＝呼び出し元の Tx、`Trigger`＝窓口）の列挙にした。式評価・条件評価・`42702` 検査・`%TYPE` 解決・戻り値の写像（`map_trigger_return`）は両者で共有し、第 2 のホストを作らない |

### 実行の順序（`invoke_trigger`）

1. 主体の写しから派生セッションを作る。区間が無ければ固定文言の `0A000`（既定セッションで実行する fail-open を作らない）。
   解決テナントが発火文脈のテナントと食い違えば `Internal`
2. 関数定義を呼び出しテナントの scope から同じ write txn で引く（他テナントの定義は構造上引けず、不在と同じ `42883`）。
   `RETURNS trigger` の PL/pgSQL でない・`SECURITY DEFINER` は `0A000`（D9）
3. 定義時と同じ検証（`parse_body`・`validate_embedded`・本体長と入れ子の上限）を毎回行う（解析のキャッシュは持たない）
4. `trigger_vars_from_call` で `NEW`／`OLD`／`TG_*` を作る。`TG_TABLE_SCHEMA` は、SCHEMA 配下の内部キーを呼び出しテナントの
   SCHEMA 名へ逆引きし、裸の名前は `public`
5. トリガ用バックエンドで本体を実行し、戻り値を `TriggerOutcome`（NULL は `Skip`・行は表の列と照合して `Proceed`）へ写す。
   エラーは `scrub_error` を通す。文の取り消しは発火側が write txn ごと破棄して行い、明示 Tx の `Failed` 化（`25P02`）は
   既存の経路が担う

### 文種ゲート（トリガ発火文脈）

解析は通常の本体と同じ許可リスト解析・権限ゲート（派生セッションのロールで効く。権限は広がらない）。共通ゲート
（DDL・Tx 制御・`SET` 等・`USING OPERATION_ID`／`PARTITIONED`・揮発性）の後に、次の許可リストだけを実行する。
それ以外は固定の英語文言の `0A000`（値・表名・他テナントの情報を含めない）で、既存の `execute_in_active_txn` へは流さない。

| 文 | 扱い |
| -- | ---- |
| `FROM` なしの `SELECT`（式評価・条件） | 実行（派生セッションは UDF を持たないため、ルーチン呼び出しは未定義関数として `42883` で失敗する。fail-closed） |
| `INSERT ... VALUES`（単一行・複数行） | 実行。SQL `INSERT` と同じ束縛・実行関数を通す。行数・バッチの上限は通常と同じ。入れ子の発火には束縛済みの通過証を引き継ぐ（深さ上限 `54001`） |
| `UPDATE`（単一行 `id` 指定形・述語形） | 実行（Issue #3186。下の「Issue #3186 追記」） |
| `DELETE`・表を読む `SELECT`（`SELECT INTO`・`PERFORM`・`FOR` を含む） | 実行（「Issue #3187 追記」） |
| 自動更新可能なビューへの `INSERT`・`UPDATE`・`DELETE` | 実行（Issue #4228。「Issue #4228 追記」） |
| `INSERT` の `ON CONFLICT`・`RETURNING`・`INSERT ... SELECT`・データ変更 CTE・SCHEMA 修飾の書き込み先・一時表への振り分け | `0A000`（許可リストに無い形。既知の差） |

### 台帳（D10）

本体の書き込みは台帳に記録せず、要求もしない。実行は `LedgerMode::CompareOnlyWithoutLedger`（台帳に触れない `Disabled`）で行い、
構文解析中だけ書き込み文の `operation_id` 必須化（台帳必須の構成の `23502`）を外す（`parse_ledger_mode`）。外側の文の必須検査は
トリガを呼ぶ前に済んでおり、外側の 1 エントリだけが台帳に載る。再送は `23505` でトリガ本体を再実行しない。

### `EXCEPTION` 節

窓口は savepoint を持てない。既定の `rollback_block` は `Ok(())` を返すため、そのまま使うと書き込みを残したまま捕捉する fail-open に
なる。そこでブロックに入った時点の「書き込みの試行回数」（成功・失敗を問わない）を印にし、ブロック内で書き込みを試みていれば
捕捉せず `0A000` を伝える。書き込み前の純粋な評価エラー（0 除算等）だけ捕捉できる。

### 既知の差・対象外

- `UPDATE` は #3186、`DELETE`・表を読む `SELECT` は #3187 で対応済み
- 一時表・SCHEMA 修飾の書き込み先・`ON CONFLICT`・`RETURNING`・`INSERT ... SELECT`（ビューは #4228 で対応済み）:
  本 Issue では `0A000`（本体からのルーチン呼び出しは上記のとおり `42883`）（受け皿の Issue は無い。要対応事項）
- 書き込み後の `EXCEPTION` 捕捉は `0A000`（上記）
- 構文解析は確定済みのカタログで行う。同じ Tx 内で作ったばかりの表を本体が参照すると、解析段で不在になる（fail-closed）
- 本体は発火のたびに解析・検証する（キャッシュなし。性能は本 Issue の対象外）
- 入れ子のトリガ間の `ExecBudget` の合算（D11）は、`run_trigger_with_handle` が作る `ExecBudget` が、外側の予算が生きている間
  `interp.rs` の共有カウンタへ文数・反復数を合算する（テストでの固定は受け皿の Issue が無い。要対応事項）
- 既定の差し替え・wire 経由の E2E は #3185、RLS・台帳・crash の網羅的な再検証は #3188 で実施済み（[trigger-ledger-consistency.md](trigger-ledger-consistency.md)）

## Issue #3185 追記（既定 invoker の本番への差し替えと INSERT 発火の E2E。TABLE-45・SQL-68・RLS-10 ポインタ）

`EngineCore` の既定の呼び出し口を `PlpgsqlTriggerInvoker` に差し替えた（`TriggerRuntime::production`・`assemble` の 1 箇所）。
トリガのある表への INSERT は、SQL・wire のどちらからも `0A000` にならず BEFORE ROW・AFTER STATEMENT が発火する。
Issue #3184 節の「#3185 の担当」はこれで解消した。

- 未結線の `UnwiredInvoker`・`TriggerRuntime::unwired`・`with_invoker`・`EngineCore::with_trigger_invoker_for_test` は
  `cfg(test)` 限定のテスト専用口（発火側の意味論を invoker から切り離して固定する）。起動フラグ・セッション変数で
  invoker を差し替える経路は無い。
- セッションを持たない入口からの発火は、主体の写しが無いため固定文言の `0A000` のまま（fail-closed）。
- 経路ガード（D8）・本体の未対応形（#3186・#3187 ほか）の `0A000` は変えない。
- 検証: `tests/table_rls/table45_trigger_fire.rs`（公開 API のみ）・`wire_sql/wire_trigger_fire.rs`（簡易・拡張クエリ、
  末尾 `;` 付き単独文を含む）。台帳・RLS 越境・crash の網羅的な再検証は #3188 で実施済み。

## Issue #3186 追記（トリガ本体の `UPDATE`。TABLE-45・SQL-68・RLS-10・SQL-19 ポインタ）

トリガ関数の本体の `UPDATE` を、窓口（`TriggerWriteHandle`）経由で外側の文と同じ write txn・同じ呼び出しテナントの
文脈（行ポリシー・権限は発火元の主体のまま）で実行する。実装は `core/plpgsql_trigger_host.rs` の `execute_trigger_update`。

- 受け付ける形: 単一行 `id` 指定形と述語形（`SET` の式・`WHERE` に `NEW.x`／`OLD.x`・変数を使える）。
  SQL `UPDATE` と同じ束縛・実行関数（`bind_update_form`／`prepare_predicate_update`・`execute_update_with_schema_in`／
  `execute_predicate_update_in`）を通し、スキーマは窓口の同じ write txn から読む
- 台帳は `LedgerMode::CompareOnlyWithoutLedger` を明示する（`dml_ledger_mode()` は使わない。D10）。本体の `UPDATE` は
  `operation_id` を要求も記録もせず、外側の 1 エントリだけが台帳に載る
- 書いた表は窓口が記録し（`run_write`）、遅延 FK の確定・世代の更新・明示 Tx の書き込み印に使われる
- 入れ子の発火には束縛済みの通過証を引き継ぐ（深さ上限 `54001`）。書き込み前に `write_attempts` を数え、
  書き込み後の `EXCEPTION` 捕捉は `0A000` のまま
- 固定の `0A000` で拒否する形: `RETURNING`・WHERE 内のサブクエリ（#3187 は DELETE のみ対応。UPDATE への拡張は受け皿の Issue なし。要対応事項）・`UPDATE ... FROM`・
  一時表・データ変更 CTE・SCHEMA 修飾の書き込み先（内部キー）・`USING OPERATION_ID`／`PARTITIONED`

### 自己変更の衝突（D6）の安全弁

BEFORE ROW の UPDATE／DELETE の行ごとループの最中に、本体が同じ表を `UPDATE` すると、外側が BEFORE 前に読んだ OLD から
作った行で上書きする（失われた更新）。PostgreSQL は `27000` で文全体を失敗にするが、`ErrorClass` に該当 variant が無く
追加は公開 enum の破壊的変更になるため、本 Issue では入れない。代わりに `tenant/trigger_row_loop.rs` が候補ループの区間だけ
表名を記録し、その表への本体の `UPDATE` を固定文言の `0A000` で拒否する（fail-closed）。区間はループだけで、AFTER ROW・
AFTER STATEMENT からの同表 `UPDATE` は許す。入れ子（BEFORE UPDATE ON a → INSERT INTO b → b のトリガ → UPDATE a）も検出する。

既知の差: PostgreSQL は外側の文が触れない別の行なら成功するが、本実装は表単位で `0A000`。行単位の検出と `27000` は後続
（受け皿の Issue は無い。要対応事項）。

### 既知の差・対象外（#3186）

- 本体の `UPDATE ... RETURNING`・`UPDATE ... FROM`・一時表・SCHEMA 修飾の書き込み先は `0A000`（受け皿の Issue は無い）
- SCHEMA 修飾の書き込み先は、関数定義時の埋め込み SQL の検証で拒否される場合がある（実行時の拒否は多重防御）
- 一時表を持つ発火元セッションからの本体 `UPDATE` の `0A000` 固定テストは未整備（解析段で一時表の経路に振り分けられ、許可リストに無い）
- wire・psql 経由の E2E は #3185、RLS・台帳・crash の網羅的な再検証は #3188 で実施済み（[trigger-ledger-consistency.md](trigger-ledger-consistency.md)）

## Issue #3187 追記（トリガ本体の `DELETE` と表を読む `SELECT`。TABLE-45・SQL-68・RLS-10 ポインタ）

窓口（`TriggerWriteHandle`）に `run_delete`（`run_insert` の `DELETE` 版。成功時に対象表を書いた表へ記録し、遅延 FK の確定対象にする）と
`with_read_source`（外側の write txn を読み取り専用の源として渡す。raw な `WriteTransaction` は出さない）を足し、文種ゲートを広げた。

| 文 | 扱い |
| -- | ---- |
| `DELETE`（単一行 `WHERE id = n`・述語形。`WHERE` のサブクエリを含む） | 実行。SQL `DELETE` と同じ束縛・実行関数を通す。台帳は記録せず（D10）、影響行数・走査行数の上限は通常と同じ。対象表の DELETE トリガは入れ子で発火し、深さ上限 `54001`。実行前に書き込みの試行を数える（`EXCEPTION` の fail-open 防止） |
| 表を読む `SELECT`（`Select`〔`USING PLAN` なし〕・集計・広域取得・JOIN・集合演算。単純なビューは解析段で基表へ展開される） | 実行。外側の write txn が読み取り源なので、同じ文の先の行・同じ Tx の先の文の未 commit の変更が見える。RLS・束縛・上限は通常の読み取りと同じ実行本体を共有する（キャッシュは使わない） |
| `DELETE ... RETURNING`・`DELETE ... USING`・データ変更 CTE・一時表・SCHEMA 修飾の対象・`USING PLAN` 付き `SELECT`・評価後射影形ビュー・`EXPLAIN` 等 | `0A000`（許可リストに無い形。`FOR UPDATE`・`USING PLAN` 付きの `SELECT` は `CREATE FUNCTION` の時点でも拒否される） |

テナント境界: `DELETE` の行キーは常に呼び出しテナントの `PolicyContext` から作られ、`SELECT` も `ctx` 付きの共通実行本体を通るため、
他テナントの行は読めず消せない。権限は派生セッション（発火元の主体の写し）のロールで判定され（`42501`）、広がらない。

### 自己変更のガード（実行モデル D6 の暫定。`trigger::row_loop`）

外側の `INSERT`／`UPDATE`／`DELETE` が行ごとに BEFORE ROW を呼んでいる間（候補の確定後から行ループの終わりまで）、
その表への本体の `DELETE` は固定文言の `0A000` で拒否する（未処理の候補行が消えて内部エラーになる、処理中の行が復活する、書いた行が
消えて後続の検査・AFTER ROW のキューと不整合になる、を防ぐ）。別表を経由して元の表へ戻る連鎖も拒否される。
BEFORE STATEMENT・ループ後の AFTER ROW・AFTER STATEMENT・別表への `DELETE` は許可する。PostgreSQL は行単位の検出で `27000` を返すが、
`ErrorClass` に対応する variant が無く（追加は公開 enum の破壊的変更）、行単位の検出は後続とする。差の一覧は
`docs/design/trigger-update-delete.md` の「PostgreSQL との差」。

### 既知の差・対象外（Issue #3187）

- 同じ表の行ループ中の本体 `DELETE` は `0A000`（BEFORE INSERT で同じ表の既存行を消す「置換」パターンを含む）
- `DELETE ... RETURNING`・`USING`・データ変更 CTE・一時表・SCHEMA 修飾の対象のトリガ本体での対応（受け皿の Issue は無い。要対応事項）
- 本体 `UPDATE` は #3186、wire 経由の E2E は #3185、RLS・台帳・crash の網羅的な再検証は #3188 で実施済み（[trigger-ledger-consistency.md](trigger-ledger-consistency.md)）

## Issue #3190 追記（行トリガの `WHEN` の評価経路）

TABLE-45・SQL-68 ポインタ。`CREATE TRIGGER ... WHEN (<条件>)` の評価は新しい評価器を作らず、このサブセットの
条件評価（`CorePlHost::eval_cond`）を使う。`core/trigger_when.rs` が保存済みの条件テキストを
`BEGIN IF (<条件>) THEN RETURN NEW; END IF; RETURN NULL; END`（DELETE は `RETURN OLD`）へ合成し、
`run_trigger_with_handle` を `may_write: false` で呼ぶ。`TriggerOutcome::Proceed` が TRUE、`Skip` が
FALSE・NULL。三値論理・数値の規則・NEW／OLD の束縛は通常のトリガ本体と同一。条件の形は条件式の節
（`IF`・`WHILE` と同じ）に従い、`IS DISTINCT FROM` など評価できない形は発火時に `0A000`。

## Issue #4228 追記（トリガ本体のビュー書き込み。TABLE-43・TABLE-45・SQL-68・SQL-80・RLS-10 ポインタ）

自動更新可能なビューへの `INSERT`・`UPDATE`・`DELETE` を本体で受理する。影響行数・基表の行・外側の文のコマンドタグは
ビューへの直接の文と同じ。autocommit と明示 Tx（DDL の前後・COMMIT・ROLLBACK）で同じ結果になる。

### 経路（D1）

- `run_tokens_trigger` に `ViewInsert`／`ViewUpdate`／`ViewDelete` の腕を足し、書き込みの試行を数えてから
  `execute_trigger_view_*` へ流す。
- 書き換えと指紋は `run_view_write`（セッション経路と同じ枠。writer 指定で試行 1 回）が担い、書き換え後の基表形を
  既存の `execute_trigger_insert`／`update`／`delete` へ渡す。窓口の記録（遅延 FK）・台帳 D10・`#` の拒否・
  `RETURNING`／`ON CONFLICT` の拒否・D6 の行ループガード・入れ子の発火は、基表名に対して既存の関数がそのまま担う。
- `WITH CHECK OPTION` の述語と指紋照合は `run_view_write` が張る `ViewWriteScope` が窓口の書き込みへ運ぶ。
- 採らなかった案: (a) セッション用の `execute_view_*` を直接呼ぶ（窓口の記録・D10・本体ガードを迂回する）、
  (b) `ViewWriteScope` を張らずに基表の関数へ渡す（`WITH CHECK OPTION` を黙って外す fail-open）。

### 閉じる形（D2）

| 形 | 扱い |
| -- | ---- |
| 自動更新できないビュー・`WITH CHECK OPTION` 違反・述語のサブクエリ・`id` 以外の NOT NULL 違反 | ビューへの直接の文と同じコード（`55000`・`44000`・`42601`・`23502`）。外側の文ごと取り消される |
| INSTEAD OF トリガを持つビュー | 固定文言の `0A000`（入れ子の INSTEAD OF の発火は未対応。受け皿の Issue は起票せず、対応しない。理由: 本体が参照できるビューは `public` のものだけで、`public` の表・ビューへはトリガを作れないため実際には到達しない。多重防御として判定を残す） |
| SCHEMA 修飾のビュー・SCHEMA 配下の基表 | `0A000`（本体の既存規則。定義時の検証で拒否される場合がある） |
| `RETURNING`・`ON CONFLICT`・疑似列 `id` の省略・`USING OPERATION_ID`・`PARTITIONED` | `0A000` |
| 基表の BEFORE／AFTER トリガ | 発火する（通過証を引き継ぐ。深さ上限 `54001`） |

### DDL を積んだ Tx（D3）

- 本体の解析は重ね見の区間を開かず確定済みカタログを読むため、セッション経路の検査済みの印を持てない。代わりに、重ね見の
  `Overlay.body_view_writes` に「この Tx の状態で本体のビュー書き込みを受理してよいか」を文の入口で記録する。
- 規則は、名前を消す DDL（`removed`）・SCHEMA の DDL・SCHEMA 配下の関係の DROP・保護対象 DDL の印のどれも無い
  ときだけ真。セッション経路が受理する状態より狭い側に固定する（fail-closed）。偽のとき本体のビュー書き込みは
  `this statement is not supported after DDL inside a transaction block yet` の `0A000`。
- 重ね見を張る入口は簡易クエリの通常の文だけが真にしうる。拡張クエリ・COPY の確定などの入口は偽（閉じる側）。
  重ね見が無い（autocommit・DDL なしの Tx）ときは制約なし。
- 本体の基表書き込み（`PathSnap::Writer`）も同じ重ね見に立つ。

### 権限・テナント（D4）

- 権限は派生セッションのロール（発火元の写し）で、解析段のゲートがビューに対するビットを判定する（セッション経路と
  同じ主体・同じビット）。`SECURITY DEFINER` は従来どおり `0A000`。
- INSTEAD OF の判定・ビュー定義・基表スキーマは呼び出しテナントの scope と同じ write txn から引く。新しい固定文言は
  ビュー名・基表名・他テナントの情報を含めない。

### 既知の差

- 同じ Tx で作ったビューは、本体の解析が確定済みカタログを見るため `42P01` になる（閉じる側）。
- 本体の単独形の `nextval`・`setval`・`lastval` は受理済み（#3763。下の追記）。

### Issue #3763 追記: 本体の nextval・setval

- 経路: `x := nextval(..)`・`SELECT nextval(..) INTO x`・`PERFORM nextval/setval(..)` はトップレベルと同じ `sql::sequence_fn::execute_in_txn` を通る。関数・`DO` は `classify` が書き込みとして受理し、トリガ関数は `TriggerWriteHandle::run_sequence_write` 経由で外側の write txn へ書く。
- 永続化: 窓口が「採番状態を書いた」印を持ち、外側の文の write txn の確定判定は「表を書いた、または採番状態を書いた」で決める（遅延 FK の対象は表名の集合のまま）。INSTEAD OF の本体も同じ印を返す。
- 受理済み（#4211）: VOLATILE 関数の本体の式位置（`x := nextval('s') + 1` 等）と `currval` は SELECT と同じ畳み込みで受理する（`sequence-namespace-and-ledger.md`「Issue #4211 実装記録」）。
- 受理済み（#4363）: 整数型（smallint・integer・bigint）の変数を値に使う `setval`（第 3 引数の boolean 変数を含む）。numeric・浮動小数・text の変数は PG と同じ `42883`、NULL 変数・定数式・`EXECUTE ... USING` の `$n` は #4587 で受理した（`sequence-namespace-and-ledger.md`「Issue #4587 実装記録」）。
- 閉じたまま: `IMMUTABLE`／`STABLE` 関数（書き込み扱い。PG は STABLE でも許す既知の差）、`Ledgered` 構成（`23502`。式位置の `nextval` も単独形と同じく書き込みとして実行前に拒否し、`currval` は対象外。トップレベルの `SELECT` は operation_id を付けられず従来から単独形・式位置とも受理）、トリガ本体の `EXCEPTION` による捕捉（`0A000`）、DDL 済みで閉じる状態の Tx のトリガ本体（`0A000`）。
- PG17 の実機照合: 未実施（未検証）。

## Issue #3630 追記（`%TYPE`・`%ROWTYPE` の権限。SQL-68・SQL-40・RLS-12 ポインタ）

### 契約

- 参照先の表・列の SELECT 権限は検査しない。型（列名・列型）だけを引き、行は読まない。
- 修飾名（`スキーマ.表.列%TYPE`・`スキーマ.表%ROWTYPE`）は SCHEMA の USAGE を検査し、無ければ `42501`。表の有無（`42P01`）より先に判定する。
- 宣言が通っても、本体で表を読む文は通常どおり SELECT 権限で拒否される。
- 他テナントの実在する SCHEMA の表・存在しない SCHEMA・存在しない表は、束縛ロールでも未束縛でも同じ `42P01`・同じ固定文言。束縛ロールの USAGE の拒否は自テナントの SCHEMA にだけ起き、他テナントの SCHEMA の存在を `42501` で漏らさない。素の `SELECT` は `3F000` だが、この経路は `42P01` に寄せる。

### 根拠（PG17）

- `pl_comp.c` の `plpgsql_parse_cwordtype`・`plpgsql_parse_cwordrowtype` は `RangeVarGetRelid` で関係を解決し、表の ACL 検査（`pg_class_aclcheck` 等）を呼ばない。
- `namespace.c` の `RangeVarGetRelidExtended` は修飾名のとき `LookupExplicitNamespace`（`object_aclcheck` の `ACL_USAGE`）を呼ぶ。
- 単語 1 つの `%ROWTYPE` は `plpgsql_parse_wordrowtype` → `RelnameGetRelid`（search_path）。
- SQL 水準の `%TYPE` の `parse_type.c` の `LookupTypeNameExtended` も表の権限を見ない（補足）。
- 実機照合: 未実施（未検証）。

実装位置は `core::plpgsql_host` の `typed_relation_schema`・`resolve_type`。`42501` 以外はすべて `42P01` へ写す（fail-closed）。

### 既知の差

- 裸の `表%ROWTYPE`・`表.列%TYPE` は `search_path` 上の自テナントの SCHEMA を引かない（`public` の表だけを引く）。PG17 は USAGE のある SCHEMA の表を引く。USAGE の有無によらず `42P01` で、権限の緩みではない。固定は下のテスト。本 Issue の対象外（挙動の変更をしない）で、fail-closed 側の差のため現状は対応しない。広げる場合は別 Issue で扱う（Issue 起票はオーナー承認後）。

### テスト

`crates/engine/src/core/plpgsql_type_privilege_tests.rs`（束縛・非 DDL のロールで実行）。

| テスト | 固定する性質 |
| ------ | ------------ |
| `percent_type_and_rowtype_do_not_require_table_select` | SELECT 権限が無くても宣言が通り、本体の読み取りは `42501` |
| `qualified_percent_type_requires_schema_usage` | 修飾名は USAGE が無ければ表の有無より先に `42501`。付与・取り消しで切り替わる |
| `bare_percent_rowtype_does_not_resolve_through_tenant_schema_on_search_path` | 裸の名前の既知の差 |
| `percent_type_on_other_tenant_schema_is_indistinguishable_from_missing` | 他テナント・不在の区別が `42P01`・同文言 |

- 対象外: 挙動の変更。明示 Tx は範囲外で、autocommit の `DO` のみ固定。

## Issue #3637 追記（変数と列の衝突 `42702` と権限ゲートの順序。SQL-68・RLS-10 のポインタ）

ステータス: **承認済み（Accepted。オーナー判断 2026-12-13）**。推奨案 (B) を採り、#3636 の列単位の規則は付与ゼロの閾値へ統一する。production 実装済み（#4293）。再現結果の表は実装後の期待値。

### 現状と再現結果

変数と列の衝突検査（`CorePlHost::check_conflicts`）は、式・条件・埋め込み SQL の評価で、文の権限ゲートより先に走る。
参照先の表に付与を持たないロールでも、変数名が実在列と一致するかが SQLSTATE の差（`42702` と `42501`）で分かる。
最上位の SQL は、付与が 1 つも無ければ列の解決によらず `42501`（`column-level-privilege.md` の C5）で、PL/pgSQL の経路だけが食い違う。
再現テストは `crates/engine/tests/sql_t40_up/sql3637_plpgsql_conflict_privilege_order.rs`（実装後の期待値の固定）。

| 経路・形 | 付与なし | 列単位 `SELECT (n)` | 表単位 `SELECT`（陽性対照） |
| -------- | -------- | ------------------- | --------------------------- |
| `DO`・埋め込み SQL、変数 = 実在列 `m` | `42501` | `42702` | `42702` |
| 同、変数 = 別名 `zz` | `42501`（`m` と同一） | 成功 | 成功 |
| ルーチン呼び出し（`SELECT s.f()`）の本体 | `DO` と同じ | 同じ | 同じ |
| トリガ本体（`m`／`zz`） | `42501`／`42501`（同一） | `42702`／成功 | `42702`／成功 |
| 評価されない枝（`true OR (SELECT ..)`） | `m`・`zz` とも成功 | 未検証 | 未検証 |
| 最上位 `SELECT m／zz FROM docs`（基線） | どちらも同一の `42501` | `m` は `42501`、`zz` は `42703`（C5(c)） | 未検証 |

- 式の括弧付き副問い合わせ（`x := (SELECT ..)`）は、この表層では埋め込み SQL の構文として受理されず `42601`、条件内の副問い合わせは評価すると条件形の制限で拒否される。そのため再現は埋め込み SQL と、評価されない枝の副問い合わせで固定した。
- 付与なしの列は修正前は `m` が `42702`・`zz` が `42501`（短絡の形は `m` だけ `42702`）で、これが #3637 の再現だった。

### 候補の比較

Issue #3594 の試行で分かった制約: (1) 評価時の葉ごとのゲートに任せると、短絡で評価されない副問い合わせの衝突がゲートより先に出る、(2) 式全体を先にゲートへ通すと、評価されない枝の値に依存する解析エラーで成功していたコードが失敗する、(3) 値依存のエラーを先行ゲートで無視すると、式全体の衝突の印が別のオペランドの評価時に `42702` として出る。

| 候補 | 制約 1〜3 | C5 との整合 | 規模 |
| ---- | --------- | ----------- | ---- |
| (A) 衝突を参照先ごとに持ち、その参照の評価時にゲートの後で返す | すべて避けられる | 整合 | 葉の評価・条件の分割・埋め込み SQL の実行へ印を運ぶ改修が広く、2h 粒度に収まらない |
| (B) 権限の無い参照では衝突を判定しない（**推奨**） | すべて避けられる（事前ゲートを持たない） | 整合（付与ゼロは `42501`） | `check_conflicts_uncached` の判定の追加が中心 |
| (C) PG17 と同じ差として受容 | 該当なし | 付与ゼロの開示を確定させ、C5 と食い違う | 実装なし |

(C) は、`%TYPE` の解決が SELECT 権限を要求しない経路（#3630）で同じ情報が得られることを根拠にしうるが、承認なしでは確定しない。

### 推奨案 (B) の判定規則

- 参照先の表 R について、主体が R への付与を 1 つも持たない（表単位・列単位とも。PUBLIC と INHERIT の閉包を含む）とき、R の列では衝突を判定しない。変数は値で置換する。現在ロール未束縛・運用者権限の主体は従来どおり判定する。
- 所有者は ACL の付与行を持たないが、権限ゲートが読む表権限（`catalog/privilege.rs` の `relation_grants_in_txn`）は、現在ロールの閉包内に所有者がいれば表単位の全権限を加える。そのため所有者は「付与を持つ」側に入り、衝突は従来どおり判定する（付与ゼロとは数えない）。
- 付与を 1 つでも持つ主体は従来どおり `42702`。
- 性質: 付与ゼロの主体は、R を参照するどの文も権限ゲートで `42501` になる。置換した文が成功に化けることは無い（fail-closed）。短絡で評価されない場合は衝突の有無によらず応答が同じ。事前ゲートを持たず、値依存の解析エラーを新しく誘発しない。付与ゼロの表では式全体の印を作らない。
- 付与を持つ主体に開示されるのは、C5(c) で最上位からも分かる範囲に限る。例外はSELECT を含まない付与だけの主体（DELETE・TRUNCATE・INSERT・UPDATE・REFERENCES など）で、「既知の差」に記す。

### #3636 の規則との統一（付与ゼロへ統一。オーナー判断 2026-12-13）

Issue #3636（PR #4287）は式の最上位の `FROM` に限り、衝突列への SELECT を持たない主体には衝突を判定しない。部分的な付与の主体で `42702` が成功（変数の解釈）に変わる。これを書き込む文へ広げると、書き込み権限だけの主体で `WHERE` が定数化し、書き込む行が変わりうる（fail-open）。推奨は付与ゼロの閾値への統一。列単位の規則を残すなら、読み取りだけの文（式・`SELECT`・`PERFORM`・`FOR` の問い合わせ）に限る。

### 実装上の不変条件

- 付与は、その文の権限ゲートと同じ読み取り源から引く（トリガは write txn、明示 Tx は `BEGIN` 時点のスナップショット、改名を積んだ Tx は write txn。#3636 の `conflict_acl_source` と同じ）。
- 読み取り源が固定されない経路（autocommit の Latest）では、判定を省いた表を含む結果を `conflict_checked` に残さない。途中の GRANT の後の実行で衝突を落とさないため。
- ACL の読み取りの失敗・中断は伝播する。表の不在は従来どおり飛ばす。

### 既知の差

- PG17 は名前解決の段で、権限によらず `42702` を返す。(B) では付与ゼロの主体は `42501`（評価された場合）または成功（短絡）になる。PG17 の実機照合は未実施（未検証）。
- SELECT を含まない付与だけの主体（DELETE・TRUNCATE・INSERT・UPDATE・REFERENCES など）には、(B) でも `42702` で列の有無が分かる。最上位からは分からないが、`%TYPE`（#3630）からは分かる。
- `%TYPE`・`%ROWTYPE` の経路は #3630 の範囲。
- BEGIN 後に別セッションが追加した列は、付与を持つ主体には `42702` になる（スキーマは最新、ACL はスナップショット）。開示は C5(c) の範囲。
- キャッシュ規則（Latest では判定を省いた結果を記録しない）は結合テストで固定していない（未検証。コードの規則のみ）。

### 実装 Issue（#4293。#3306 の子。実装済み）

実装位置は `privilege_gate::read::relation_grant_absence` と `CorePlHost::check_conflicts_uncached`。
ACL 源に無い表（BEGIN 後に作られた表）も判定しない。Latest 源で判定を省いたときは `conflict_checked` に記録しない。
次の 2 段を 1 本の Issue で行った。

1. `check_conflicts_uncached` に付与ゼロの判定を入れる（ACL 源の共有とキャッシュの規則を含む）。再現テストの付与なしの期待値を「衝突の有無で応答が同じ」へ更新し、トリガ経路を固定する。
2. #3636 の列単位の規則を付与ゼロの閾値へ置き換える。

### OWASP 観点

| 観点 | 考慮 |
| ---- | ---- |
| アクセス制御の不備 | (B) は付与ゼロの主体に C5 の不変条件を PL/pgSQL にも及ぼし、権限を緩めない |
| 情報漏えい（存在オラクル） | 現状の開示（同一テナント内・付与ゼロのロール）をテストで記録した |
| 不安全な設計 | 書き込む文での列単位の判定省略は fail-open になるため採らない |
