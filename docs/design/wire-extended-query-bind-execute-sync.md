# 拡張クエリプロトコル Bind／Execute／Sync（Issue #934・TASK-71・WIRE-11）

## ステータス

Implemented（本 Issue の範囲。`$n` パラメータ束縛・型 OID 推論は
WIRE-12・#935、Sync 区間の暗黙トランザクションは実装済み（#4321。「実装記録（#4321）」節。設計は #4320・RECOVER-12・SQL-31）。
ReadyForQuery の状態バイト（#943・WIRE-19）は PR #1041 レビュー指摘対応で
Sync（`extended_query::handle_sync`）へ結線済み）。結果 format
code のバイナリエンコード（WIRE-14・#936・PR #998）は本 Issue でマージ後に
結線済み——「対象ファイル」「スコープ外・申し送り」節参照。

## 背景

先行の #933 で Parse（'P'）・Describe（'D' の statement 対象）を受理できるように
なった一方、Bind（'B'）・Execute（'E'）・Sync（'S'）・Close（'C'）・
Flush（'H'）と、Describe の portal 対象（種別 'P'）は `0A000`＋切断のまま
だった（`docs/design/wire-extended-query-parse-describe.md` 参照）。
psycopg 3 の既定 Cursor・node pg・JDBC・psql の `\bind` 等、拡張プロトコル
を既定で使うクライアントは最初のクエリで失敗していた。

本 Issue で Bind／Execute／Sync／Close／Flush を実装し、エラーが起きても
その Sync まで後続メッセージを破棄して `ReadyForQuery` を返し接続を維持す
る（同期回復）契約へ揃えた。

## 受理範囲

| メッセージ | 挙動 |
| --- | --- |
| Bind（'B'） | 対象 statement を `describe_parsed_in_session` で確定し portal を保持する。結果 format code を [`result_encoder::ResultFormats::resolve`]／[`validate_binary_formats`] で列ごとに解決・事前検査する（WIRE-14）。パラメータ数不一致・format code 個数不正は `08P01`、パラメータ側の binary 指定・結果側の非対応型指定は `0A000` |
| Describe（'D' 種別 P） | portal の `RowDescription`／`NoData`（`ParameterDescription` は返さない） |
| Execute（'E'） | portal を実行し、`max_rows` に応じて分割送出する（`PortalSuspended`／`CommandComplete`） |
| Sync（'S'） | エラー後の同期回復モードを解除し、`ReadyForQuery` を返す。portal は `Idle`／`Failed` では全破棄、明示トランザクション中（`InTransaction`）は同世代で Bind した名前付き portal のみ保持し無名は破棄する（PR #1013 codex P1・Issue #1174） |
| Close（'C'） | statement／portal を解放（未存在名も成功）。statement の Close は派生 portal も閉じる（PostgreSQL のプロトコル文書のとおり。PG17 の実装は閉じない。[discard-all.md](discard-all.md)「PG17 との差」） |
| Flush（'H'） | 出力を flush するのみ（`ReadyForQuery` は送らない） |

## エラー後の同期回復（ignore-till-sync）

- **回復可能**: Parse／Bind／Describe／Execute／Close／Flush の処理中に、
  メッセージ境界が確定した**後**に判明したエラー（body の構造不正・SQL 検証
  エラー・実行エラー・保持上限超過・未定義 statement／portal 等）。
  `respond_error_and_await_sync` が ErrorResponse を送出し、
  `ExtendedQueryState::ignore_till_sync` を立てる。接続は維持する。
- **回復不能**: フレーム自体が壊れている（`framing::read_length_prefixed_body`
  自体が `FrameError` を返す）場合。`respond_error_and_close` が有界
  lingering close で切断する（WIRE-4・WIRE-10 の既存契約のまま）。
- `ignore_till_sync == true` の間、`handshake::post_auth_loop` は
  Sync（'S'）・Terminate（'X'）以外のメッセージについて、長さフィールドの
  みを検証して本文を読み捨て、一切応答しない（PostgreSQL と同じく 'Q'
  （簡易クエリ）も破棄する）。読み捨ては `framing::discard_body`（`io::copy`
  ＋`io::sink()`）で全量を確保しない。COPY・FunctionCall・未知の型バイトは
  破棄対象にせず、従来どおり `protocol_dispatch::reject_and_close`（fail-
  closed。フレームの意味を持たない可能性がある入力を安全側で拒否する）。
  `'X'`（Terminate）も通常分岐と同じく length=4・body 厳密に空であることを
  検証してから終了する（PR #1013 レビュー指摘・codex P1: 検証を素通りする
  経路があると、長さフィールド欠落・不正長・余剰 body を持つ malformed
  Terminate が「エラー後」という条件だけで正規の Terminate として受理されて
  しまう）。
- Sync 到達で `ignore_till_sync` を解除し、portal を整理してから
  `ReadyForQuery`（状態バイトは `SessionTransaction::status()`
  から `'I'`／`'T'`／`'E'` へ写像。WIRE-19・#943・PR #1041 レビュー指摘対応で
  結線済み）を返す。

## portal のライフサイクル

- `Portal` は `source_statement`（派生元 statement 名。Close(Statement) が
  連動して閉じるために使う。`DEALLOCATE ALL` より前に作った portal は、名前付きの文の
  Close では閉じない。#4575）・`body`（`Empty` または Bind 時点でクローンした
  `ParsedSql`。後から statement が再 Parse されても portal の実行対象は
  変わらない——PostgreSQL の「bind snapshots the plan」と同じ）・`columns`
  （Bind 時点で `describe_parsed_in_session` から求めた結果列。portal の
  Describe と Execute の結果列整合ガードの双方に使う）・`state`
  （`Ready`／`Suspended`／`Done`／`Failed`）を持つ。
- `Failed` は「この portal への Execute 実行を試みたが失敗した」終端状態で、
  `engine::execute_parsed_in_session` を呼ぶ**前**に立て、成功した場合のみ
  `Done`／`Suspended` へ上書きする。実行呼び出し自体が失敗する経路・
  呼び出し成功後の後処理（結果列整合検査・行エンコード・中断バイト上限
  判定・応答フレーム送出）が失敗する経路のいずれも、以降の再 Execute で
  実行を再試行して副作用を重複させることを防ぐ（PR #1013 レビュー指摘・
  Medium「Failed Execute leaves portal runnable」。以前は
  実行呼び出し成功後にのみ `Failed` へ倒していたため、呼び出し自体が
  失敗した場合は portal が `Ready` のまま残っていた）。`Failed` への
  再 Execute は `08P01`（`ProtocolViolation`）で拒否し、実行し直すには
  新しい Bind で portal を作り直す必要がある。
- 書き込み系文（`INSERT`/`UPDATE`/`DELETE`/`TRUNCATE` 等）の Execute で、
  `engine::execute_parsed_in_session` が `Ok` を返した（＝`RECOVER-5`
  「commit 成功境界」契約により commit が既に成功している）後に発生した
  失敗（結果列整合検査・`DataRow` エンコード・中断バイト上限判定・応答
  フレーム送出のいずれか）は、通常の失敗と区別するため `ErrorResponse` に
  ERR-5・`RECOVER-5` (3) の `state=may_be_committed` `D`（detail）フィールド
  を付ける（PR #1013 レビュー指摘・codex P1。既存の
  `error_response::encode_with_detail`／`MAY_BE_COMMITTED_DETAIL`——panic
  経由の緊急応答〔TASK-97・RECOVER-6〕専用だった——を通常の `Err` 経路にも
  拡張適用したもの。新規 SQLSTATE は追加しない。中断保持継続（2 回目以降の
  Execute）でも `PortalRows::committed` にこの区別を引き継ぐ）。
- 名前付き portal は `MAX_PORTALS_PER_SESSION`（64。実装既定値）まで、無名
  （`""`）は件数にカウントせず黙って置換する（`PreparedStatementStore` と
  同型の設計）。名前の重複は `08P01`、長すぎる名前・件数超過は `54000`。
- Execute は portal の状態に応じて振る舞う。
  - `Ready`: 実行し（下記「Execute と応答整形の共有」参照）、結果を
    `Suspended`（残り行あり）または `Done`（完了。副作用を持つ
    `CommandComplete` タグを保持）へ遷移させる。
  - `Suspended`: **再実行せず**保持済みフレームの続きから送出する。
  - `Done`: **副作用を再実行せず**保持済みタグで `CommandComplete` のみ返す
    （実装既定値。件数はそのタグに固定されたまま）。
  - `Empty`（空クエリの Bind）: 状態を持たず常に `EmptyQueryResponse` を返す
    （副作用がないため冪等）。
- `max_rows <= 0` は全行を返す（PostgreSQL と同じ）。`max_rows > 0` は先頭
  `max_rows` 行を送出し、残りがあれば `PortalSuspended`（'s'）を返す前に、
  保持し続ける残り行の合計バイト数を判定する（`MAX_SUSPENDED_PORTAL_BYTES_
  PER_SESSION`。1 行も送る前に判定し、超過は `54000`。この上限は portal
  単体ではなくセッション（接続）全体で合算して適用する——[`PortalStore::
  total_suspended_bytes_excluding`]。PR #1013 レビュー指摘・P0）。
  送出予定分は結果セット全体を先にメモリへエンコードして保持するのではなく
  1 行ずつエンコード→送出する（`max_rows<=0`／非常に大きい `max_rows` でも
  送出予定分のメモリ使用量が結果セット規模に応じて無制限に膨らまない。
  PR #1013 レビュー指摘・P0）。分割送出時の `CommandComplete` の件数は
  「その回の Execute で送った行数」（PostgreSQL 17 の `PortalRun` と同じ。
  pquery.c の `qc->nprocessed = nprocessed`）。`max_rows` ちょうどで残りが尽きた
  回も `PortalSuspended` で終え、次の Execute が 0 行と `SELECT 0` を返す
  （`PortalRunSelect` の `atEnd` は `nprocessed < count` のときだけ立つ）。
  Issue #1798 で PR #1013 の「累計件数」から是正した。
- Sync は、`Idle`／`Failed` では名前付き・無名を問わず全 portal を破棄する
  （PR #1013 レビュー指摘・codex P1）。明示トランザクション中は、同じ
  トランザクション世代で Bind した名前付き portal だけを Sync を越えて保持し
  （WIRE-11・Issue #1174。JDBC 等の `max_rows` 分割取得の継続に必要）、無名
  portal は破棄する。保持した portal は `COMMIT`／`ROLLBACK`／abort／期限切れ
  でトランザクションが終わった時点（次メッセージ処理の先頭）で失効する。
  `Idle` 中に Bind し同一サイクルで `BEGIN` した portal は保守側に倒して
  破棄する（PostgreSQL 17 は `Idle` の区間を 1 つの暗黙 Tx として扱い、区間内の
  `BEGIN` で Tx を継続する〔実測は「PG17 との差」節〕。portal の寿命そのものは
  未照合）。同一 Sync サイクル内
  での `COMMIT` 後の挙動（`Done` portal の完了タグ再送）は変えない。名前付き
  prepared statement〔`PreparedStatementStore`〕は Sync を越えて残る。
- 失敗した Tx の中では、破棄済みの portal を含め、見つからない portal の Describe(Portal) は `25P02`（#4571。PG17 との差は [sql-cursor-with-hold.md](sql-cursor-with-hold.md)「PG17 との差」）。
- 失敗した Tx の Describe(Statement) は、結果列を持てば `25P02`、持たなければ `NoData`（例外: Parse の時点で Describe できなかった主体には `25P02` のことがある）。空文の Bind は `25P02`（#4583。[sql-cursor-with-hold.md](sql-cursor-with-hold.md)「実装記録（#4583）」）。
- 失敗した Tx の中の生きている portal の Describe(Portal) は、結果列を持てば `25P02`、持たなければ `NoData`（#4574。[sql-cursor-with-hold.md](sql-cursor-with-hold.md)「実装記録（#4574）」）。

## Execute と応答整形の共有（第 2 の実行器を作らない）

`crates/wire-server/src/simple_query.rs` から次の 2 つを `pub(crate)` で切り
出し、簡易クエリ（`run_statement`）と Execute（`extended_query::
execute_portal`）の双方から使う。**簡易クエリの応答バイト列は完全に不変**
（`respond_query_result_matches_*`・`wire1_simple_query`・
`wire16_multi_statement`・`wire_returning` 等の既存テストが green のまま
固定）。

1. **`execute_with_emergency_registration(stream, f)`**: 旧 `run_statement`
   の「outcome を決定する区間」（`_emergency_registration` の登録ブロックと
   `#[cfg(feature = "fault-injection")] maybe_panic_after_commit`）を、
   クロージャを受け取る形にしたもの。`run_statement` は
   `|| engine.execute_sql_in_session(..)`、Execute は
   `|| engine.execute_parsed_in_session(ctx, session, &parsed)` を渡す。
   登録位置と panic 注入点の位置関係（TASK-97・RECOVER-6）は変えない。
2. **`map_outcome(outcome) -> OutcomeResponse`**: `SqlOutcome` から応答の形
   （`OutcomeResponse::Rows { result, shape: TagShape }` /
   `OutcomeResponse::Command { tag }`）への写像を 1 か所に集約する。
   `TagShape::Dynamic`（`SELECT n`。実際に送出した行数から組み立てる）・
   `Fixed`（`EXPLAIN`。件数を持たない）・`FixedTag`（`INSERT 0 n`・
   `RETURNING` の `rows_affected`。分割送出の影響を受けない固定値）の 3 種
   で、簡易クエリ（常に全行を 1 回で送る。`sent = result.rows.len()`）と
   Execute（`max_rows` ごとに `sent` が変わりうる）のタグ組み立て規則の違い
   を吸収する。

Execute はさらに、実行結果の `result.columns` が Bind 時点で確定した
`portal.columns` と一致するかを検証する（`0A000`。PostgreSQL の「cached
plan must not change result type」に相当する fail-closed ガード。本実装で
は再 Parse が portal の実行対象を変えない設計のため構造的に到達しにくいが、
将来の拡張に対する防御として残す）。

自動コミットは Execute ごとに行う（現行の簡易クエリ 1 文と同じ）。同じ
Sync バッチ内で後続のメッセージが失敗しても、先に commit 済みの Execute は
巻き戻らない。PostgreSQL 17 との差は「PG17 との差（Sync 単位の暗黙 Tx）」節に
実測で記録した。

## SQLSTATE 写像

| 事象 | wire_code |
| --- | --- |
| 未定義 statement／portal への参照・名前付き statement／portal の重複作成・`Failed` 状態の portal への再 Execute（失敗した Tx の Describe(Portal)・Execute を除く。これらは `25P02`） | `08P01`（`ProtocolViolation`） |
| Bind のパラメータ数不一致・format code 個数不正 | `08P01` |
| 結果 format code の個数不正・値不正（0/1 以外） | `08P01`（`ResultFormats::resolve`） |
| Bind のパラメータ format code が binary 指定で対象スロットが text 系以外（WIRE-12・#1171）・結果 format code が非対応型の列を binary 指定（WIRE-14。`VECTOR`／`Computed{ty: None}`。`id`・`NUMERIC` は Issue #2442 でバイナリ対応済み。TABLE-13・Issue #886 の `BOOLEAN`／`BYTEA` も同様） | `0A000`（`FeatureNotSupported`） |
| Execute の結果列不整合（cached plan must not change result type 相当） | `0A000` |
| 件数・名前長・保持バイト上限超過 | `54000`（`PayloadTooLarge`） |
| body の構造不正（NUL 終端欠落・余剰バイト・負の件数・非 UTF-8・種別バイト不正） | `08P01` |
| SQL 検証失敗・実行時エラー | `SqlSurfaceError::error_class()`（簡易クエリと同一） |

**申し送り（spec リポ側の課題）**: PostgreSQL の `26000`（undefined cursor）・
`34000`（invalid cursor name）・`42P03`（duplicate cursor）相当の分類が
`ErrorClass`（閉じた 16 分類）に無いため、`08P01` へ寄せている。

## write-through の理由（RECOVER-5）

先行の #933 と同じくメッセージごとに即時書き出す write-through 方式を採る
（PostgreSQL プロトコル上バックエンドは任意時点で応答してよい）。Execute は
`ResponseBoundaryGuard`（RECOVER-5 (3)）・緊急応答登録（RECOVER-6）を、
簡易クエリと同じ「commit から応答送出完了までの区間をメッセージ内に閉じる」
位置関係で適用する（`ResponseBoundaryGuard` は `handle_execute` が Execute
（'E'）メッセージ 1 通の処理全体を覆う形で保持する。PR #1013 レビュー
指摘（High）: 当初の実装ではこのガードが欠落しており、commit 成功後に
panic すると緊急応答〔TASK-97・RECOVER-6〕が発火しない fail-open な穴が
あった）。Sync までまとめて応答をバッファリングする最適化は、この境界を
曖昧にしうるため見送り、将来 Issue の候補として記録するに留める。

## 対象ファイル

- `crates/wire-server/src/extended_query.rs`: `ExtendedQueryState`
  （`statements`／`portals`／`ignore_till_sync`）・`PortalStore`／`Portal`
  （`result_formats: Vec<result_encoder::FormatCode>` を含む——Bind が確定
  した結果 format code を Describe(Portal)／Execute の双方が参照する）を
  新設し、Bind／Execute／Close の body デコーダ、`handle_bind`／
  `handle_execute`／`handle_sync`／`handle_close`／`handle_flush`、
  Describe の portal 対象対応を追加。`respond_error_and_close`（フレーム
  違反用）と `respond_error_and_await_sync`（同期回復用）を分離。
- `crates/wire-server/src/handshake.rs`: `post_auth_loop` に 'B'／'E'／'S'／
  'C'／'H' のアームを追加し、ループ先頭で `ignore_till_sync` 中の破棄を
  振り分ける。引数を `PreparedStatementStore` から `ExtendedQueryState` へ
  変更。
- `crates/wire-server/src/simple_query.rs`:
  `execute_with_emergency_registration`・`map_outcome`／`OutcomeResponse`／
  `TagShape` を `pub(crate)` で切り出し（挙動・バイト列は不変）。
- `crates/wire-server/src/result_encoder.rs`: `encode_bind_complete`（'2'）・
  `encode_close_complete`（'3'）・`encode_portal_suspended`（'s'）を追加
  （いずれも固定 5 バイト）。結果 format code のエンコード基盤
  （`FormatCode`／`ResultFormats`／`validate_binary_formats`／
  `encode_row_description_with_formats`／
  `encode_data_row_into_with_formats`。WIRE-14・#936・PR #998）は本 Issue
  では変更せず、`handle_bind`／Describe(Portal)／Execute から呼ぶだけ。
- `crates/wire-server/src/framing.rs`: `discard_body`（有界な読み捨て）を
  追加。
- `crates/wire-server/src/limits.rs`: `MAX_PORTALS_PER_SESSION`（64）・
  `MAX_SUSPENDED_PORTAL_BYTES_PER_SESSION`（16 MiB）を追加（いずれも本リポ
  の実装既定値）。

## 検証

- `crates/wire-server/src/extended_query.rs`（`#[cfg(test)]`）: Bind／
  Execute／Close の body デコーダの境界値（負の件数・切り詰め・余剰バイト・
  値長 -1／-2 等）、`PreparedStatementStore`／`PortalStore` の件数・名前長・
  無名置換・派生 portal 一括削除、`validate_format_codes` の境界。
- `crates/wire-server/tests/wire11_bind_execute_sync.rs`（新規）: SELECT の
  正常系（簡易クエリ応答とバイト単位一致）・`max_rows` による分割送出（再
  実行なし）・`INSERT ... USING OPERATION_ID` の可視性と衝突検知
  （`23505`／`22023`）・Sync による多様なエラーからの回復（許可リスト外
  SQL・未存在テーブル・未定義 statement／portal・実行時エラー）・エラー後
  Sync 前の 'Q' 破棄・portal のライフサイクル（無名／名前付き／Close／
  派生 portal 一括 Close／未存在名の Close）・Flush の無応答性と非空
  body の Sync／Flush の切断・portal 件数／名前長上限・結果 format code
  の解決／事前検査（`TEXT` 列への binary 指定は成功し `RowDescription`／
  `DataRow` に反映される・非対応型〔#934 当時は `id` 等。現在は `VECTOR` 等〕への binary 指定は `0A000`・
  個数／値不正は `08P01`）・テナント境界（RLS-7）・`engine: None` 経路の
  後方互換・簡易クエリ応答の不変性を固定。PR #1013 レビュー指摘対応で
  `malformed_terminate_during_ignore_till_sync_is_rejected_not_silently_closed`
  （`ignore_till_sync` 中の malformed Terminate が `08P01` で拒否されること）・
  `failed_execute_marks_named_portal_failed_and_rejects_reexecute`
  （実行呼び出し自体が失敗した named portal への再 Execute が `PortalFailed`
  で拒否されること）・
  `post_commit_suspended_bytes_overflow_carries_may_be_committed_detail`
  （commit 成功後の中断バイト上限超過が `state=may_be_committed` detail 付き
  で返り、行は実際にコミット済みであること）を追加。
- `crates/wire-server/tests/wire11_parse_describe.rs`: Parse／Describe の
  エラー系テストを `_and_closes` から `_and_recovers`（Sync で同期回復し
  簡易クエリが通ることを確認）へ更新。portal 対象の Describe は本 Issue で
  受理されるようになったため、未定義 portal への Describe が `08P01`＋
  同期回復になることを固定するテストへ差し替え。
- 既存 `wire1_simple_query.rs`・`wire16_multi_statement.rs`・
  `wire_returning.rs`・`wire_emergency_response.rs`・
  `wire_extended_query.rs`（`engine: None` の WIRE-8 契約）はすべて無変更の
  まま green。

## PG17 との差（Sync 単位の暗黙 Tx。Issue #4318・WIRE-11・RECOVER-12 のポインタ）

`Idle`（明示 Tx の外）で 1 回の Sync の区間に Execute を複数並べたときの挙動を、使い捨ての
`postgres:17` と本実装の両方で実測した。

### 環境

| 項目 | 値 |
| ---- | -- |
| イメージ | `postgres:17.11`（ID `sha256:ff87138949ad9a46f32ff23bd6852b52ce024a13dffe9b4087be98292cdd3b4f`） |
| `version()` | `PostgreSQL 17.11 (Debian 17.11-1.pgdg13+2) on x86_64-pc-linux-gnu, compiled by gcc (Debian 14.2.0-19) 14.2.0, 64-bit` |
| 本実装 | 照合時点の main `f679acd97` に本 Issue の差分（ハーネスのみ）を載せたもの |
| docker | 29.10.2 |
| 隔離 | 使い捨てコンテナ・使い捨て DB・実行ごとの乱数パスワード（`scripts/pg17_compare.sh` の既存の後始末） |
| 再現性 | 2 回流し、両側の記録（5 件 × 2 側）が回をまたいで完全一致 |

### 手順

```bash
scripts/pg17_compare.sh scripts/pg17_compare/extended_sync
```

- ハーネスを拡張した。`Q2 <sql>` は別接続から読み取る。`H` は Flush を送り、その時点の応答を読む（拡張命令 1 通につき完了 1 つで止まり、ErrorResponse で止まる）。
- 「Flush を送らない Sync の前」の別接続の読み取りは、主側の Execute の処理との順序が決まらないため測らない。Flush の後なら決定的に読めるので、(b) は Flush の後で測る。
- 別接続は読み取りだけに使う（書き込みが主接続の行ロックと衝突すると受信タイムアウトまで待つため）。
- シナリオ: `scripts/pg17_compare/extended_sync/*.scn`。表のテーブルはシナリオごとに作り直す。

### 結果

形は `P ins INSERT ... VALUES ($1, $2)` の Execute を `B`・`E` で並べた区間。「別接続」は `Q2`。

| 形 | PG17（実測） | 本実装（実測） | 扱い |
| -- | ------------ | -------------- | ---- |
| (a) 既存行と衝突する INSERT が 2 つ目で `23505` | Sync の後、同じ接続・別接続とも 1 つ目の行は無い（区間全体が巻き戻る）。ReadyForQuery は `I` | 1 つ目の行は残る（同じ接続・別接続とも）。ReadyForQuery は `I` | 差。#4320・#4321 |
| (a) 2 つ目が `22012`（0 除算） | 同上（行なし） | 1 つ目の行が残る | 差。#4320・#4321 |
| (b) 全部成功。Flush の後（Sync の前）に別接続から読む | 見えない（1 つ目の後も 2 つ目の後も 0 行）。Sync の後に 2 行見える | Flush の後に即座に見える（1 行・2 行）。Sync の後も同じ | 差。#4320・#4321 |
| (c) 先に成功した Execute の後に Parse が失敗（`42601`・`42P01`） | Sync の後、先の行は無い | 先の行が残る | 差。#4320・#4321 |
| (c) 同じく Bind が失敗（パラメータ数の不一致 `08P01`・整数への不正な文字列 `22P02`） | Sync の後、先の行は無い | 先の行が残る | 差。#4320・#4321 |
| (d) INSERT → `BEGIN` の Execute → INSERT | 区間の後の ReadyForQuery は `T`。2 行は同じ接続からだけ見え、別接続は 0 行。`ROLLBACK` で 2 行とも消える | ReadyForQuery は `T`（一致）。BEGIN の前の行は別接続からも見える。`ROLLBACK` で BEGIN の後の行だけ消え、前の行が残る | 差。#4320・#4321 |
| (d) INSERT → `COMMIT` の Execute → 衝突する INSERT | `COMMIT` が成功（`COMMIT` タグ）。後の失敗の後の ReadyForQuery は `I`。1 つ目の行は確定している | `COMMIT` は Tx が無いので `25P01`、区間はそこで止まる。1 つ目の行は残る | 差（`COMMIT` の可否）。#4320・#4321 |
| (d) 読み取りだけの区間（SELECT の Execute 2 つ） | 行・タグとも一致。ReadyForQuery は `I` | 一致 | 差なし |
| (d) INSERT の直後に同じ区間で SELECT の Execute | 区間内で 1 つ目の書き込みが読める。別接続からは Sync の後に見える | 一致 | 差なし |
| (d) 書き込み → 読み取り → 衝突する INSERT | 区間内の読み取りは自分の書き込みを読む。最後の失敗で全体が巻き戻る（既存の 1 行だけ残る） | 区間内の読み取りは一致。1 つ目の行が残る | 差。#4320・#4321 |
| (e) Sync の後の ReadyForQuery の状態 | 成功・失敗とも `I`。区間に `BEGIN` を含むと `T` | 同じ（`I`・`T`）。ただし Execute の結果は上記の通り異なる | 差なし（状態バイトは一致） |

- Tx の境界の差は、PG17 が Sync を暗黙 Tx の区切りとして扱う（区間が 1 つの Tx で、最初のエラーで全体が巻き戻る。区間内の `COMMIT` はその Tx を確定する）のに対し、本実装は Execute ごとに自動コミットすることから生じる。
- この表の「差」の行はいずれも受け皿がある。現状の固定は #4319、設計は下の「Sync 区間の暗黙トランザクション」節（#4320）、実装は #4321。
- 現状の固定（#4321 の前）だった `wire11_idle_sync_autocommit.rs` は、#4321 で `wire11_idle_sync_implicit_txn.rs` へ改め、新しい挙動を固定した。上表は #4321 の前の実測で、再照合は「実装記録（#4321）」節。
- SQLSTATE は全形で一致した（`23505`・`22012`・`42601`・`42P01`・`08P01`・`22P02`）。写像の差は出ていない。
- `COMMIT` の可否は本実装が Tx の外の `COMMIT` を `25P01` で拒むことによる（簡易クエリでも同じ）。
  この差は #4540 で解消した（「実装記録（#4540）」節）。
- 未照合: portal の寿命（Sync を越える保持・失効）。明示 Tx の中の Sync の扱い。

## Sync 区間の暗黙トランザクション（設計。Issue #4320・WIRE-11・RECOVER-5・RECOVER-6・RECOVER-12・SQL-31・SQL-46 のポインタ）

### 位置づけ

- 親 #3672 の推奨案 C（段階的に進める）の段階 2（設計）。オーナーが承認したのは「推奨案 C の採用」と「新しい上限を作らず、明示 Tx の既存の上限を使い回せるかを確かめ、確かめられなければ実装に入らない」という条件まで。以下の各項目は設計案で、「決定」は本記録での決定、「暫定」は照合・オーナー確認が済むまでの仮置きを指す。
- 本記録はドキュメントのみで、コードは変えない。実装は #4321〜#4325（末尾の対応表）。
- 前提: 段階 1 の照合（#4318。上の「PG17 との差」節）と現状の固定（#4319）。

### 上限の使い回しの確認（ゲート判定: 使い回せる）

起源（`TxnOrigin`）に依存しない次の部品は、暗黙の `Active` にそのまま効く。新しい上限・フラグは要らない。

| 部品 | 役割 |
| ---- | ---- |
| `SessionTransaction::check_statement_limits` | 文数・持続時間の超過を `54000` にする |
| `remaining_duration` | `handshake::read_next_frame_header` が受信待ちを切り詰め、`framing::FrameDeadlineGuard` がフレーム受信の期限に使う |
| `with_duration_limit` | 書き込みの占有を持つ Tx の文を、確認点で打ち切る |
| `commit_implicit` 内の持続時間の検査 | commit 時の超過を拒む |

- `transaction-limits-cli.md` の D7 は、暗黙 Tx（WIRE-16）にも同じ CLI 値（`--max-transaction-*`）が効くと既に決めている。
- 塞ぐ穴が 1 つある。`release_if_expired` は暗黙の `Active` を abort して `Idle` へ戻すだけで、`54000` を後で報告する印（明示 Tx の `Failed { expired }` 相当）を残さず、`handshake::post_auth_loop` も戻り値を見ない。区間 Tx が期限切れで消えた後、同じ区間の次の Execute が自動コミットで実行され、区間の原子性が壊れる（fail-open）。明示 Tx の `fail` は wire 層が `ignore_till_sync` を立てるので後続を捨てられるが、期限切れの経路だけがこれを経ない。穴は下の「生存印」で塞ぐ。
- 判定: 生存印を設ければ明示 Tx の上限で区間を抑えられる。よって実装に進む。覆る場合（上限で区間を抑えられない根拠が見つかった場合）は #4321 以降に着手せず、#3672 に理由を記録して段階 1 の固定の状態で止める。

### 決定

| 項目 | 内容 | 区分 |
| ---- | ---- | ---- |
| 開始点と writer | 区間 Tx は区間で最初の書き込み Execute で始める。書き込みは DML・ロック句・`COPY FROM`・Tx 内で受理される DDL・`CREATE FUNCTION` で、分類は `classify_statement` の `Write` に合わせる。既存の `TxnOrigin::Implicit`（開始時に writer を取る。#2401）をそのまま使う。読み取りだけの区間は Tx も writer も持たない。最初の書き込みより前の読み取りは今の自動コミットの読み取り（1 メッセージ 1 つの点）のまま。PG17 の READ COMMITTED も文ごとにスナップショットを取るため、見える結果は同じ | 決定 |
| `SessionState` の写し | 2 段で戻す（#4554）。全体は区間 Tx の開始の直前の写しへ、設定（`SET`／`RESET` で変わる値）は区間の開始時点へ戻す。Tx の開始前に自動コミットされた DDL・一時表・`CREATE FUNCTION` は戻さない（永続側の状態と食い違わせないため） | 決定 |
| 上限 | `TransactionLimits` の値をそのまま使う。持続時間は区間 Tx の開始（最初の書き込み）から数える。writer の保持は明示 Tx と同じく `max_duration` 以下。超過は `54000`・既存の固定英語で、区間全体を rollback する | 決定 |
| 生存印 | wire 層（`ExtendedQueryState`）は「この区間で Tx を開始した」ことを覚える。次の要求（Execute に限らず Sync を含む）で印があるのに `is_implicit_active()` が偽なら、区間全体が rollback 済みとして ErrorResponse（期限切れは `54000`、それ以外は `XX000`）を返し `ignore_till_sync` を立てる。Sync では ErrorResponse の後に `ReadyForQuery('I')` を返し、エラーなしの `I` で rollback を隠さない。簡易クエリの「各文の後に `is_implicit_active` を確かめる」と同じ防御。印は次の時点で解除する。Sync の終了時（commit 後・失敗後とも）。区間が `BEGIN` で明示 Tx に昇格した時点。区間内の `COMMIT`・`ROLLBACK` の完了時（昇格の有無によらない）。wire 層が ErrorResponse を返して区間 Tx を rollback した時点（文のエラー・Parse／Bind の失敗・`0A000`・`25001` など、`ignore_till_sync` を立てる `fail` の経路）。報告済みの rollback では印が残らないので、続く Sync は追加の ErrorResponse を返さず `ReadyForQuery('I')` で後始末する。印が検査で効くのは、エラーを報告しないまま区間 Tx が消えた場合（期限切れの `release_if_expired` など）だけになる。印を engine 側（明示 Tx の `expired` と同形）に置くか wire 側に置くかは #4321・#4322 が選ぶ。不変条件は固定 | 決定（置き場は実装で選ぶ） |
| 切断 | Sync を待つ間の切断は `SessionTransaction` の drop で abort し、writer を解放する | 決定 |
| Sync の順序 | (1) `ignore_till_sync` を解除、(2) 生存印があり区間 Tx が失われていれば（報告済みの rollback では印は解除済み）「生存印」の ErrorResponse と `ReadyForQuery('I')` を返して終え、生きていれば `commit_implicit`、(3) その後の `status()` で portal の整理（`retain_named_for_generation`／`clear_all`）と状態バイトを決める。`status()` は暗黙の `Active` を `InTransaction` に写すため、commit は (3) より前でなければならない | 決定 |
| ReadyForQuery・portal | commit 後・失敗で rollback した後とも `I`。区間 Tx の portal は Sync で全部破棄する（WIRE-11）。区間が明示 Tx に昇格した場合は `T` で、名前付き portal の保持は今の WIRE-11 の規則のまま。Flush は出力を flush するだけで commit しない | 決定 |
| commit の失敗・緊急応答 | Sync での commit は、`ResponseBoundaryGuard` と緊急応答の登録（`execute_with_emergency_registration` と同じもの）の内側で 1 回だけ行う。fault-injection の注入点も Sync の commit に置く（RECOVER-5・RECOVER-6）。区間内の Execute は `was_active_before_execution` が真で `is_write_statement` が偽になり、各 Execute の commit 境界は消える。commit の失敗（遅延 FK・storage を含む）は、先行する CommandComplete の後に ErrorResponse と `ReadyForQuery('I')` を返す（区間全体が rollback 済み。PG17 と同じ形）。文言は既存の固定英語で他テナントの状態を含めない。commit 後の応答書き込みの失敗は「書き込みは確定したが応答はエラー」（既存の契約） | 決定案（RECOVER-5 の単位は spec 側の確認事項） |
| 台帳・crash | `operation_id` の台帳は区間 Tx の共有 write txn に記録し、commit で一括確定、rollback と crash で一括して消える。区間の途中・Sync の commit の直前・直後のどこで kill しても全部あるか全部無いか。区間内の重複は `25000` で区間全体を rollback（明示 Tx と同じ）。commit 済みの区間の再送は、各書き込み文で台帳照合を行制約の検査より先に行う既存の規則で二重適用しない（「savepoint 巻き戻しと冪等台帳」節と同じ扱い。#4324 が実装前に整合を確かめる）。試験は既存の crash-test 系（`make crash-test-txn-kill-points` と同じ系統）に段を足し、新しい必須チェック名は作らない | 決定案 |
| スナップショットの単位 | 区間 Tx の開始前は #4302・#4308 の「1 メッセージ内で 1 つの点」を使う。開始後は `open_autocommit_read_point` が `Idle` 以外で空の点を返すので Tx の読み取り源が使われる。区間全体を 1 つの点に揃えない（PG17 の READ COMMITTED と一致し、#4302 が DoS を理由に採らなかったメッセージをまたぐ保持になるため）。#4302・#4308 の固定は変えない見込みで、必要になれば #4321 で更新する | 決定 |
| テナント境界 | Sync を送らないクライアントが writer を握れる範囲は明示 Tx の既存の性質と同じ。持続時間・文数の上限、受信の期限、期限での解放、切断での abort が効き、読み取りだけなら writer を取らない。他者が受ける `55P03` は writer の使用状況だけで決まり、既存の契約を超える情報を含まない。応答の文言は固定英語で他テナントの行の有無・量に依存しない。区間の rollback は他テナントの行と RLS の判定を変えない | 決定（#4325 で固定済み。下の「実装記録（#4325）」） |

### 段階 1 の各行の処分

| 段階 1 の行 | 処分 |
| ----------- | ---- |
| (a) 2 つ目が `23505`・`22012` | 揃える（区間全体を rollback） |
| (b) Flush の後に別接続から見える | 揃える（Sync で確定） |
| (c) Parse・Bind の失敗 | 揃える。失敗に伴う `ignore_till_sync` の `fail` で区間 Tx を abort する |
| (d) INSERT → `BEGIN` → INSERT | 揃える。区間 Tx を明示 Tx へ昇格させる（engine に昇格の操作を足し、今の `begin_with_modes` の `XX000` を置き換える。#4321）。簡易クエリの昇格は `wire-multi-statement.md` が対象外としており変えない |
| (d) INSERT → `COMMIT` → 衝突する INSERT | 揃える。区間 Tx が生きていれば `COMMIT` で確定して `COMMIT` タグを返し、その後は Tx の無い状態から続ける |
| (d) 書き込み → 読み取り → 衝突 | 揃える |

### 自動コミットでしか受理されない文

- Idle では受理されるが `Active` では `0A000` になる形がある（一時表の `DROP TABLE`・一部の `ALTER TABLE`・SCHEMA 配下の関係の DDL・DDL の後に来る特定の文）。分割実行の DML と `CANCEL PARTITIONED DML` は Tx 内で `25001`（RECOVER-12）。拡張クエリでは後続の Execute を事前に知れず、区間を無条件に Tx で包むと Execute が 1 つの通常の区間でも後退するため、`wire-multi-statement.md` の「既存経路を包み直さない」原則に反する。
- 区間 Tx がまだ無いときは、今と同じく自動コミットで単独に実行する（区間の原子性の外。暫定）。判定は実行前の分類（engine 側の述語。無ければ #4321 で足す）。PG17 のパイプライン先頭の扱いの照合は #4321。
- 区間 Tx が始まった後に来たときは今の `Active` の拒否（`0A000`・`25001`）を返し、区間全体を rollback して `ignore_till_sync` を立てる（fail-closed）。受理を広げる受け皿は #3533。

### 照合していない形（推測で揃えない。申し送り）

- 区間 Tx が始まる前の `COMMIT`・`ROLLBACK`: PG17 と同じ警告つきの成功（#4540 で確定。「実装記録（#4540）」節）。
- 区間内の `ROLLBACK`（Tx が生きているとき）: 区間 Tx を破棄して `ROLLBACK` タグを返す（暫定）。
- `COPY FROM STDIN`: 書き込みとして区間 Tx を始めるか生きている区間 Tx に積む（`commit_copy_in_txn` の入口）。COPY 中のエラーは区間全体を rollback する。`COPY TO` は読み取り。「拡張クエリは暗黙 Tx を持たない」前提のコメントの更新は #4321（暫定）。
- 区間 Tx が生きている間の簡易クエリ（'Q'）: fail-closed の仮置きとして `0A000` で区間全体を rollback する。PG17 の照合は #4321（暫定）。
- portal の Sync をまたぐ寿命: 未照合。WIRE-11 の既存の契約に従う。

### 採らなかった案

| 案 | 理由 |
| -- | ---- |
| 最初の Execute で開始し writer を遅延取得 | `BEGIN` を送らないクライアントにも登録済みスナップショットと `40001` の判定が及ぶ。PG17 の READ COMMITTED は `40001` にならない |
| 最初の Execute で開始し writer を即時取得 | 読み取りだけの区間でも writer を握る |
| 区間を常に Tx で包む | 自動コミットでしか受理されない文が単独の区間でも後退する |
| 区間全体で 1 つの読み取りの点 | PG17 と不一致。メッセージをまたぐ保持になる |

### spec 側の確認事項

- RECOVER-5 の応答の一意性を Sync 区間へ当てはめる単位（CommandComplete の後に commit の失敗の ErrorResponse が来る形を許すか）。
- RECOVER-12 の台帳の区間単位の扱いを Sync 区間の暗黙 Tx に広げる追記の要否。

### 実装 Issue との対応

| 設計の項目 | 実装 Issue |
| ---------- | ---------- |
| 開始点・writer・Sync の順序・portal・制御文・COPY・DDL・スナップショット・段階 1 の固定の更新と `tracked:` の除去 | #4321 |
| 上限・期限切れの生存印・切断 | #4322 |
| commit の失敗・緊急応答・応答の一意性 | #4323 |
| 台帳・crash 耐性 | #4324 |
| テナント境界・`55P03` の情報量 | #4325 |

## 実装記録（#4321）

### 実装の形

| 項目 | 内容 |
| ---- | ---- |
| engine | `ActiveTxn` に範囲 `ImplicitScope { Message, SyncSection }` を追加。`begin_sync_section`（`EngineCore::begin_sync_section_transaction`）は Tx の開始直前の写しを `session_at_begin` に持つ。`SyncSection` だけが `COMMIT`（確定）・`ROLLBACK`（Tx の開始直前へ戻す）・`BEGIN`（writer を保持したまま明示 Tx へ昇格）を受理する。`Message` の範囲は従来どおり `XX000` |
| 期限切れの印 | `release_if_expired` が暗黙 Tx を破棄したとき engine の `implicit_expired` を立て、`take_implicit_expired` が 1 回だけ真を返す。区間の印本体は wire の `ExtendedQueryState::section`（`tx_start`） |
| 開始点 | `EngineCore::sync_section_starts_with`。DML・行ロック句つき `SELECT`・利用者定義の SQL／PL/pgSQL 関数を呼ぶ `SELECT`（「実装記録（#4569）」）が区間 Tx を開始する。`SKIP LOCKED` で writer を取れなければ Tx を作らず単独の自動コミット（空結果の契約） |
| Sync | `handle_sync` は `ResponseBoundaryGuard` と `execute_with_emergency_registration` の内側で `commit_implicit` を 1 回行い、`await_sync_commit` の後に portal を整理して `ReadyForQuery` を書く（状態バイトは commit の後） |
| 失敗 | `ignore_till_sync` を立てた失敗は区間 Tx を abort し、セッションを区間開始時点へ戻す（戻し方は「実装記録（#4554）」）。Tx が報告なしに失われた場合は次の要求で `54000`（期限切れ）または `XX000` を返し、同期回復へ入る |
| 簡易クエリ | 区間 Tx が生きている間の 'Q' は `0A000` で区間全体を rollback し `ReadyForQuery('I')` |

### PG17 の再照合

`scripts/pg17_compare.sh scripts/pg17_compare/extended_sync`（イメージ `postgres:17.11`）。段階 1 の 5 シナリオは全て一致（`SAME`）。追加した `section_extras.scn`（区間先頭の `COMMIT`・`ROLLBACK`、区間内の `ROLLBACK`、書き込みの後の `BEGIN READ ONLY`、区間内の `DECLARE`）の結果:

| 形 | 結果 |
| -- | ---- |
| 区間内の `ROLLBACK`（Tx が生きている） | 一致 |
| 書き込みの後の `BEGIN READ ONLY` | 一致（昇格後の書き込みは `25006`。writer は commit まで保持） |
| 区間内の `DECLARE`（`WITHOUT HOLD`） | 一致（`25P01` で区間全体を rollback）。`WITH HOLD` は区間 Tx 内で宣言し Sync の commit 後へ持ち越す |
| 区間先頭の `COMMIT`・`ROLLBACK`（Tx の外） | #4321 の時点は差（本実装は `25P01`）。#4540 で一致 |

### 意図的な差・暫定

- DDL・一時表向けの文・分割実行 DML・`COPY` は区間 Tx を開始せず、単独の自動コミットで実行する（暫定。区間の原子性の外）。区間 Tx が始まった後に来た場合は Tx 内の既存の扱い（拒否は `0A000`・`25001`）で区間全体を rollback する。受理を広げるのは #3533。生きている区間 Tx の中の `COPY` は Tx に積む。
- 上限の適用・期限切れ・切断の wire テストの固定は #4322、台帳と crash は #4324（下の「実装記録（#4324）」。commit 失敗の固定と fault-injection の注入点は #4323 で実装済み。下の「実装記録（#4323）」）、越境と `55P03` の情報量は #4325（下の「実装記録（#4325）」で実装済み）。

### テスト

`wire_proto/wire11_idle_sync_implicit_txn.rs`（巻き戻し・Flush の可視性・`BEGIN` 昇格・区間内 `COMMIT`／`ROLLBACK`・自分の書き込みの読み取り・portal の破棄・'Q' の拒否）、`tests/wire4321_sync_section_writer.rs`（writer の保持範囲・失敗での解放・期限切れの報告）、engine の `sql::transaction` の単体テスト。

## 実装記録（#4322）

Sync 区間の暗黙 Tx に、明示 Tx と同じ上限を掛け、切断で巻き戻すことをテストで固定した（WIRE-11・SQL-46 のポインタ）。

| 項目 | 内容 |
| ---- | ---- |
| 上限 | 区間専用の設定は無い。`EngineCore::with_transaction_limits` の値（CLI の `--max-transaction-*` を `resolve` した値）を明示 Tx と共有する |
| 文数 | 区間 Tx を開始した書き込みを 1 文目と数える。上限 N なら N 個目の Execute まで成功し N+1 個目で `54000`。区間全体を巻き戻して writer を解放し、Sync は `Z('I')` |
| 持続時間 | 無通信でも受信の期限で暗黙 Tx を破棄して writer を解放する。次の要求（Sync を含む）が `54000` を 1 回返し、`Z('I')` で終わる |
| 文言 | engine の `sql::transaction::transaction_limit_exceeded_error` を明示 Tx と区間で共有し、wire 側の二重定義は廃止した |
| 切断 | ソケットの close・`X`（Sync なし）で `post_auth_loop` が戻り、`SessionTransaction` の drop で redb の write Tx が abort される。commit されず、別接続の書き込みが進む |

テスト: `wire4322_sync_section_limits.rs`（時間依存のため単独）・`wire_cli/transaction_limits_parity.rs`（文数）・`wire4321_sync_section_writer.rs`（巻き戻しの確認を alice の新しい接続へ是正）。

## 実装記録（#4323）

Sync での commit の失敗と緊急応答を固定した（WIRE-11・RECOVER-5・RECOVER-6 のポインタ）。

- 注入点: `execute_with_emergency_registration_as(stream, inject, f)` を足し、区間 Tx の途中の Execute（`txn.is_sync_section_active()` が真）は `inject = false` で呼ぶ。登録は常に行う。区間内の `INSERT` は commit 前なので、従来は commit 前に arm を消費して緊急応答なしに abort していた。注入は `handle_sync` の commit 成功直後（登録の内側）の `maybe_panic_after_sync_section_commit` だけで行う。簡易クエリの `ImplicitIntermediate` と同じ扱い。
- commit 失敗の応答形: 先行する CommandComplete の後に ErrorResponse（遅延 FK 違反は `23503`・固定文言 `foreign key constraint violation`・`D` なし）、続いて `ReadyForQuery('I')`。区間の変更は全部消え、writer は解放される。他テナントの親行の存在・値は応答に出ない。
- 範囲外: 明示 Tx 中の `INSERT` で注入が commit 前に発火する点は本 Issue では変えていない（テスト専用 feature の精度の問題）。
- テスト: `tests/wire_fault_injection_cli.rs`（`armed_post_commit_panic_fires_once_after_the_sync_section_commit`。束ねない）、`wire_proto/wire11_idle_sync_implicit_txn.rs`（`idle_sync_commit_failure_*` の 2 本）、`fault_injection` の単体テスト。

## 実装記録（#4324）

### 整合の確認

- `seen_operation_ids` の照合は Tx の起源・範囲によらず状態が `Active` なら効く。区間内の重複は `25000` で区間全体を rollback する。
- 台帳照合は行制約より先に走る（書き込み経路の共有コード）。commit 済みの区間の再送は台帳由来の `23505`（`M` は固定文言）で拒否され、後続の Execute は無視される。

### crash 段（`scripts/crash_test_txn_kill_points.sh` の段 D）

- 実 wire-server を kill する（区間の開始・commit は wire 層にしかないため）。クライアントは `crash_test_backup_restore_client.py` の `ss-*`。
- 点: `in-section`（1 文目の応答後）・`before-commit`（全 Execute の応答後・Sync 前）・`after-commit`（Sync の `ReadyForQuery('I')` 後）。
- 期待: 前 2 点は区間の変更が無く、再送は 1 回だけ適用される。`after-commit` は全部あり、再送は台帳由来の `23505` で行数は不変。各 `operation_id` は単独の区間の再送でも台帳由来で拒否される。
- 3 点を各セットで観測し再送の検査も完了していなければ失敗にする。判定関数の負の対照（`ss-self-check`）を先に実行する。
- 覆わない点: redb の commit の内部（決定的な同期点に本番コードの変更が要る）。

### テスト

- `wire11_sync_section_ledger.rs`: 再送の拒否・後続文の台帳ヒットでの全 rollback・区間内の重複（`25000`）・行制約失敗後の再送・Sync 前の切断・内容違いの同一 ID（`22023`）・テナントごとの台帳。
- `wire_fault_injection_cli.rs`: commit 直後・応答前の abort の後の再送が台帳で拒否される。
- CI の構成・必須チェック名は変えない（既存の `crash-test-cross-table` ジョブの step 内）。

## 実装記録（#4325）

本番コードの変更なし。決定表の「テナント境界」行をテストで固定した（WIRE-11・SQL-31・SQL-46・RLS-9 のポインタ）。

### 固定した性質

- 区間の途中の失敗（`22012`・`23505`・`42601`）・区間内の `ROLLBACK`・文数の上限（`54000`）・持続時間の上限（`54000`）・切断（ソケットの close・Sync なしの Terminate）の観測結果は、他テナントの行の有無・量で変わらない。
- 比べ方は応答メッセージの列全体（種類・ErrorResponse の全フィールド・CommandComplete の文字列・ReadyForQuery の状態バイト）で、期待値は絶対値。
- 他テナントの区間が writer を握る間に返る `55P03` は、明示 Tx が握るときと同じ応答列で、holder の種類・テナント・行の量・waiter の形（自動コミットの INSERT・`FOR UPDATE NOWAIT`・自分の区間の書き込み）によらない。holder の Sync の応答は、競合があっても無いときと同じ。
- 区間の rollback の後、他テナントの全行は変わらず、観測者には自分の行だけが見える。失敗した同じ接続で続けて流した読み取りの区間でも同じ。区間の途中に他テナントが読んでも未確定の行は見えない。

### 状態の行列

- 観測者は alice・bob・carol の各 1 人。他の 2 テナントの確定済みの行は 0 行・各 2 行・各 64 行の 3 状態。観測者の基準行は全状態で同じ。他テナントの行の `operation_id` は観測者の区間と同じ文字列で、台帳がテナントごとであることも同時に確かめる。
- 組ごとに新しいサーバーと DB を起動する。

### 切断の観測

- 切断した本人には応答が無い。そこで「他テナントの次の書き込みが期限内に通る」「観測者の新しい接続の行が基準行だけ」「他テナントの行が変わらない（書いた分だけ増える）」を観測とする。

### テスト

- `wire_proto/wire11_sync_section_tenant_isolation.rs`（時間に依存しない。束ねる）
- `wire4325_sync_section_tenant_writer.rs`（`55P03`・持続時間・切断。待機と期限に依存するため単独）

## 実装記録（#4540）

Tx の外の `COMMIT`・`ROLLBACK` を、PG17 と同じ警告（`WARNING`・`25P01`）つきの成功にした（SQL-31・
SQL-69・ERR-6・WIRE-11・WIRE-19 ポインタ、TASK-355）。従来の `25P01` のエラーに依存するクライアントには
破壊的変更になる。区間の先頭に置いても区間は止まらず、後の文が実行される。

### 成功にする前に塞いだ経路

| 経路 | 扱い |
| ---- | ---- |
| 報告なしに失われた区間 Tx への `COMMIT`・`ROLLBACK` | 実行の前に生存を検査し、`54000`／`XX000` を返す（従来は engine の `25P01` が最後の歯止めだった） |
| 区間 Tx に載らない文（DDL・`COPY`・`DECLARE ... WITH HOLD`・宣言的 UDF／WASM 関数の呼び出し等）の後の `ROLLBACK` | 取り消せないため `25P01` のエラーのまま。効果が無いと確認できる文（読み取り・`SET`／`RESET`・Tx 制御）だけを許可し、判定できない文は効果ありに倒す。`COMMIT` は確定済みの結果と一致するため成功 |
| Tx を開始していない区間の `SET` → `ROLLBACK` | セッションを区間の写しへ戻す（`SET ROLE`・`search_path` を含む）。`COMMIT` はそのまま残し、区間を終える |
| `nextval`／`setval` の後の `ROLLBACK`（簡易・拡張） | シーケンスの前進は `ROLLBACK` の取り消し対象ではないため、警告つきの成功（値は戻さない） |
| `Sync` を送る前に割り込んだ簡易クエリの `ROLLBACK` | Tx 未開始の区間の写しと効果の記録を、その 1 通にだけ引き継ぐ。取り消せない効果があれば `25P01`、無ければ区間の写しへ戻す。区間 Tx が生きていれば従来どおり `0A000` |
| 簡易クエリの `SET ...; ROLLBACK` | 同じメッセージの直近の境界の状態へ戻してから実行する。同じ範囲に `DECLARE` が成功していれば `25P01` |

### PG17 の照合

`scripts/pg17_compare.sh scripts/pg17_compare/extended_sync`（イメージ `postgres:17.11`）の 7 シナリオが
全て一致した（`SAME`）。追加した `txn_outside_block.scn` は簡易クエリの警告の水準・SQLSTATE・文言と、
`SET` の後の `COMMIT`・`ROLLBACK` の結果と、
`nextval` の後の `ROLLBACK`（簡易・拡張。値が戻らないこと）を照合する。ハーネスは拡張クエリの NoticeResponse を記録しないため、
拡張側の警告の中身は `wire_proto/sql4540_commit_outside_txn.rs` で固定した。

### 残る差

- `AND CHAIN` は `0A000`（PG17 は Tx の外で `25P01`）。対応しない（オーナー判断で Issue #4540 の対象外。
  従来のエラーのまま変えない）。
- 区間 Tx に載らない文（DDL・`COPY`）の後の `ROLLBACK` は `25P01` のエラー。受け皿は #3533。
- 書き込みをするユーザー定義関数を呼ぶ `SELECT` は区間 Tx に載せる（実装済み。「実装記録（#4569）」節）。
- `DECLARE ... WITH HOLD` の後の `ROLLBACK` は `25P01` のエラー。対応しない（カーソルが残るため、
  破棄できたように見せない fail-closed の扱い）。
- 簡易クエリの `<書き込み>; ROLLBACK` は `0A000`。対応しない（書き込みの配置の既存の契約を変えない）。
- 生きている区間 Tx の `COMMIT`・`ROLLBACK` は警告を出さない（PG17 は出す）。対応しない（Issue #4540 の
  受入基準が、生きている区間 Tx の扱いを変えないとしている）。
- 生きている区間 Tx の `ROLLBACK` では、区間 Tx の開始より前に自動コミットされた効果と `SET` は戻らない。
  対応しない（巻き戻し先を Tx 開始の直前とする #4321 の設計を変えない）。後の文の失敗で `SET` を戻すのは
  実装済み（「実装記録（#4554）」節）。
- 簡易クエリの `COMMIT; <文>` は Tx の外でも `0A000` のままで、メッセージ全体を実行しない
  （1 メッセージの commit は高々 1 回という不変条件のため）。受け皿は #3534（F23）。PG17.11 は `SET ...; COMMIT; ROLLBACK`
  などを警告つきで受理し、`COMMIT` より前の `SET` とカーソルは残る。

## 実装記録（#4554）

同じ区間（簡易クエリの 1 通・拡張クエリの Sync まで）の後の文が失敗したら、区間内の `SET`／`RESET` を
区間の開始前へ戻す（SQL-71・TASK-356・WIRE-11・WIRE-16 ポインタ）。成功すれば残る。簡易クエリの 1 通の中の
失敗は従来から同じで、変更は拡張クエリの区間と、そこへ割り込んだ簡易クエリ。

| 項目 | 内容 |
| ---- | ---- |
| 戻す設定 | 取得モード・`TimeZone`・`search_path`（世代と組）・`row_security`・`statement_timeout`・`hnsw.*`・現在ロール・`SESSION CHARACTERISTICS` の既定（`SessionState::restore_settings_from`） |
| 戻さないもの | 関数・一時表・シーケンスの状態・認証時の束縛・DDL 権限・reset 値。自動コミット済みの効果と食い違わせない |
| 順序 | 区間 Tx があれば Tx の開始直前の写しへ全体を戻し、次に設定だけを区間の開始時点へ戻す |
| 区間の途中の `COMMIT`／`ROLLBACK` | そこで区間が終わる。後の文は新しい区間になり、失敗時はその制御文の直後の設定へ戻る |
| 対象の失敗 | Parse・Bind・Describe・Execute・COPY の失敗、期限切れ、区間 Tx 中の `'Q'` の拒否、Sync の commit の失敗 |
| commit 後の失敗 | Sync の同期レプリケーション未確認は commit 済みのため戻さない。Execute の自動コミット後に応答だけが失敗した場合は設定だけが戻る |
| `DISCARD ALL` | Execute の成功直後に区間を終える（#4575）。後の失敗で前のロール・設定へ戻らない |

戻したロールの権限は現在のカタログで判定するため、区間の途中で取り消された権限は使えない。
`TimeZone` の ParameterStatus は、失敗した区間では送らない。

### PG17 の照合

`scripts/pg17_compare.sh scripts/pg17_compare/extended_sync`（`postgres:17`〔17.12〕と `postgres:17.11`）の
9 シナリオ中 7 件が両方で一致した。追加した 2 件の差は次のとおり（中身は 17.12 の記録で確認した）。

| 形 | PG17 | 本実装 |
| -- | ---- | ------ |
| `set_reverted_on_failure.scn` の `TimeZone` の初期値の表記 | `Etc/UTC`（コンテナの設定） | `UTC` |
| 同、区間内の `CREATE TEMP TABLE` の後の失敗 | 表は残らない | 表は残る（自動コミット。#3533） |
| `SET; BEGIN; <失敗>` の後の `ROLLBACK` | `SET` も戻る | `SET` は残る |
| `SET; INSERT; ROLLBACK` | `SET` も戻る | `SET` は残る |

下 2 行（`set_reverted_control_forms.scn`）は区間の途中の Tx 制御文をまたぐ形で、対応しない。
`BEGIN` の形は、昇格した明示 Tx の `ROLLBACK` が `BEGIN` の時点へ戻す設計を変えないため。`INSERT; ROLLBACK` の形の
理由は「実装記録（#4540）」のとおり。同じシナリオの `COMMIT; SET b; <失敗>`・`ROLLBACK; SET b; <失敗>`
（前の Sync から続く Tx の `COMMIT` を含む）は PG17 と一致する。

### Sync の前に割り込んだ簡易クエリ

Tx を開始していない区間へ割り込んだ簡易クエリの文が失敗したら、区間の `SET`／`RESET` も区間の開始前へ
戻す（`simple_query.rs::revert_carried_settings`。戻す範囲は上の表と同じで、`ReadyForQuery` より先に戻す）。
単一文・`COPY`・分割と位置検証の拒否・逐次実行・暗黙 Tx（開始の失敗を含む）・`ROLLBACK` の `25P01` が対象。
成功（空の本文を含む）すれば `SET` は確定し、後の失敗でも戻らない。メッセージ内で Tx の状態を変えた文より後の失敗は
その境界までしか戻さず、割り込んだ `BEGIN` は明示 Tx の契約のまま。区間 Tx が生きていれば従来どおり `0A000`。
暗黙 Tx の commit 後に同期レプリケーションの確認だけが取れない場合は、commit 済みのため戻さない。
単一文・逐次実行の自動コミットの後に応答だけが失敗した場合は、上の表の Execute と同じく設定だけが戻る。

ハーネスは拡張命令に `Sync` を足すため使えず、`postgres:17.11` へ生の wire メッセージを送る使い捨ての
スクリプトで照合した（`P/B/E(SET)` → `Q` → `Sync` → `SHOW`）。

| 割り込んだ `Q` | PG17 | 本実装 |
| -------------- | ---- | ------ |
| 失敗（構文・実行・`COPY`・複数文の途中） | `SET` は戻る | 一致 |
| 成功・空の本文（後で別の区間が失敗しても） | `SET` は残る | 一致 |
| `ROLLBACK`、`ROLLBACK; <失敗>` | `SET` は戻る | 一致 |
| `E(DISCARD ALL)` → `Q(失敗)` | 初期化後のまま | 一致 |
| `BEGIN` の後に `ROLLBACK` | `SET` は戻る | `SET` は残る（明示 Tx の契約） |
| `COMMIT; <失敗>` | `SET` は残る | 戻る（`0A000` でメッセージ全体を実行しない。#3534） |
| `DISCARD ALL` | `25001` で区間全体が失敗 | 一致（#4575。区間 Tx が生きている場合も `25001`） |

### 制御文の形で変わった挙動

- Tx を開始していない区間の `ROLLBACK` が `25P01` で拒否された場合も、失敗した区間として `SET` を戻す
  （従来は残った）。`SKIP LOCKED` で writer を取れなかった行ロックの文の後の `ROLLBACK` もこの形で、
  `25P01` になる点は従来と同じ。

## PG17 との差（`42703` の段。Issue #4574・#4583）

存在しない列を指す文は、PG17 が Parse で `42703` を返す。本実装は ParseComplete を返し、後の段で `42703` を返す。
**揃えない**（#4583 の決定）。`postgres:17.11`（`sha256:ff87138949ad`）と照合した（2026-12-24 と 2026-12-29）。
シナリオは `scripts/pg17_compare/with_hold/failed_txn_live_portal.scn` の (19)〜(23) と
`scripts/pg17_compare/undefined_column_stage/stages.scn`。本実装の段は
`crates/wire-server/tests/wire_proto/wire11_failed_txn_describe_statement.rs` が固定する。

| 文の形 | PG17 | 本実装 |
| ------ | ---- | ------ |
| `SELECT` の結果列・`WHERE` の列（`= 1`・`= $1`・`> $1`） | Parse | Bind |
| `INSERT ... RETURNING`・`UPDATE ... RETURNING`・`DELETE ... RETURNING` の列 | Parse | Bind |
| `INSERT` の列指定（`$n` の有無）・`UPDATE` の `SET` 句 | Parse | Execute（Bind は成功し、Describe は `NoData`） |
| `UPDATE`・`DELETE`（`RETURNING` なし）の `WHERE` の列（`$n` の有無） | Parse | Execute（同上） |

揃えない理由:

1. **権限**: 拡張クエリの Parse は SCHEMA の USAGE を検査しない（[schema-tenant-namespace.md](schema-tenant-namespace.md)。
   表の SELECT 権限があれば Parse を通り、Bind・Describe で `42501`）。このまま Parse で `42703` を返すと、列の有無が
   USAGE の検査より先に分かる。
2. **読み取りの時点**: Parse の列の導出は、Bind と読み取り源が違う形がある（writer 取得前の `BEGIN` 時点のスナップショット、
   DDL 済みの Tx の重ね見）。Parse はその失敗を捨てており、そのまま返すと正しい文を誤って拒否しうる。
3. **網羅**: `INSERT` の列指定と `UPDATE` の `SET` の列は Execute で検証する。Parse に揃えるには第 2 の束縛器が要る。
4. **効果**: Bind・Execute の再検証は残るため、変わるのはエラーの段だけになる。どの形も行を書く前に失敗し、SQLSTATE は同じ。

## 実装記録（#4569）

利用者定義の `LANGUAGE sql|plpgsql` 関数を呼ぶ `SELECT` を、区間の暗黙 Tx に載せた（SQL-71・WIRE-11・RLS-9
ポインタ）。後の文の失敗・`ROLLBACK` で関数の書き込みが残らない。

### 開始判定

- 対象は `FROM` なし `SELECT`（`WHERE` 内の呼び出しを含む）と、`FROM` の集合返却関数。名前の解決は実行段と同じ
  セッションのレジストリを使う。
- 揮発性では絞らない。登録済みルーチンの呼び出しはすべて載せる（`STABLE`／`IMMUTABLE` も自動コミットで writer を取る）。
- `nextval`／`currval` だけの文は載せない（後の `ROLLBACK` は警告つきの成功で値は戻らない、という #4540 の契約を保つ）。
- 組み込みの `generate_series`・宣言的 UDF・WASM 関数・未登録の名前は載せない。
- 組み込みの `generate_series` は、自動コミットでも読み取り経路で評価し writer を待たない。同名の利用者定義関数が
  あれば利用者の関数として扱う。

### 変わる挙動

- 呼び出しの後は Sync まで writer を保持し、区間 Tx の文数・持続時間の上限が効く。
- 同じ区間の後続の文は Tx の中の扱いになる（DML で始まる区間と同じ）。
- Sync の前に割り込んだ簡易クエリは `0A000` で区間全体を rollback する。
- 区間内の `ROLLBACK` は区間 Tx の `ROLLBACK` になり、書き込みを破棄して成功する（`25P01` のエラーではない）。
- 公開 API: `EngineCore::sync_section_starts_with` はセッションを引数に取る。

### PG17 の照合

`scripts/pg17_compare.sh scripts/pg17_compare/extended_sync`（イメージ `postgres:17.11`）。追加した
`function_writes.scn`（3 形 × 後続の Parse の失敗・Execute の失敗・成功・`ROLLBACK`。`FROM` の集合返却は
`LANGUAGE sql`）は一致した。既存の 9 シナリオは 7 件が一致し、`set_reverted_*.scn` の 2 件は「実装記録（#4554）」に
記録した差のまま。ハーネスは拡張クエリの NoticeResponse を記録しないため、`ROLLBACK` の警告の有無は照合対象外
（生きている区間 Tx の `ROLLBACK` は警告を出さない。#4540 の「残る差」）。

### 残る差

- `DO` と、実際に書き込む `EXPLAIN ANALYZE <DML>` は区間 Tx を始めず、単独で自動コミットする（受け皿の Issue は
  未起票）。
- DDL・`COPY` は従来どおり（受け皿は #3533）。

### テスト

`wire_proto/sql4569_sync_section_function_writes.rs`（原子性・`ROLLBACK`・3 テナント・EXECUTE 権限・行セキュリティ）、
`tests/wire4321_sync_section_writer.rs`（writer を待つ文と保持する文）、engine の `core::routine_call` の単体テスト。

## スコープ外・申し送り

- （実装済み: Issue #1171）`$n` の束縛と `ParameterDescription` の型 OID 推論
  （WIRE-12）。Bind の値数は文の要求数と一致しなければ `08P01`。パラメータ側の
  binary は text 系スロットのみ受理し（UTF-8 バイト恒等）、それ以外は `0A000`
  （詳細は `docs/design/wire-extended-query-param-binding.md`）。
- 暗黙トランザクションブロック（Sync までの複数 Execute を 1 トランザクショ
  ンにまとめる挙動）は #4321 で実装済み（「実装記録（#4321）」節）。
- CancelRequest。
- パラメータ付きクエリを含む実クライアント（psycopg 3／node pg／psql）での
  拡張プロトコル層 B 検証は #935 以降。パラメータなしのシナリオは本 Issue
  の任意範囲だが、層 A（`wire11_bind_execute_sync.rs`）で十分に受理範囲を
  固定できたため見送った。
