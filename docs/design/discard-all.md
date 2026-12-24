# `DISCARD ALL` によるセッション状態の一括初期化（Issue #3545）

- ステータス: **Accepted（実装既定値）**
- 対応: Issue #3545・親 #3338 の Q5
- ポインタ: WIRE-27・TASK-348
- 関連: [sql-cursor-with-hold.md](sql-cursor-with-hold.md)（持ち越したカーソルとプーラーの利用条件）

## 背景

接続を使い回すプーラー（PgBouncer の `server_reset_query` など）は、利用者を切り替えるときに 1 文でセッションを初期化する。
本 DB は `DISCARD` を受理せず、`CLOSE ALL` だけではカーソル以外の状態が残るため、プーラーを使う構成では接続の破棄が既定だった。
`sql-cursor-with-hold.md` の Q5 と代替案で、カーソルだけを閉じる部分実装は却下済みで、セッション全体の初期化・Tx 内の拒否・
held 登録簿の解放を本 Issue でまとめて扱うと決めている。

## PG17 の挙動（一次情報）

- 文書: [DISCARD](https://www.postgresql.org/docs/17/sql-discard.html)。`DISCARD ALL` は `CLOSE ALL`・`SET SESSION AUTHORIZATION DEFAULT`・
  `RESET ALL`・`DEALLOCATE ALL`・`UNLISTEN *`・`SELECT pg_advisory_unlock_all()`・`DISCARD PLANS`／`TEMP`／`SEQUENCES` と同等。
  トランザクションブロックの中では実行できない（`PreventInTransactionBlock`）
- ソース: REL_17_STABLE の `src/backend/commands/discard.c`（`DiscardAll` は先頭で `PreventInTransactionBlock(isTopLevel, "DISCARD ALL")`、
  続けて portal の全破棄・`session_authorization` の既定化・`ResetAllOptions`・`DropAllPreparedStatements`（名前付きの準備済み文）・
  `Async_UnlistenAll`・advisory lock の全解放・プランキャッシュ・一時表・採番キャッシュの初期化）。判定の本体は `access/transam/xact.c` の
  `PreventInTransactionBlock`（Tx ブロック・複数文・パイプライン内を拒否）
- 実測（postgres:17.11、`scripts/pg17_compare/discard_all/`）

| 文脈 | PG17 |
| ---- | ---- |
| Idle の単一文 | 成功。タグ `DISCARD ALL` |
| 明示 Tx（READ ONLY を含む） | `25001`（Tx は失敗状態へ） |
| 失敗済みの Tx | `25P02` |
| 複数文の簡易クエリ（先頭・末尾とも） | `25001`（先行する文は実行される） |
| 拡張クエリで先行する Execute がある同じ Sync サイクル | `25001`（パイプライン内） |
| 拡張クエリで先頭の Execute | 成功 |
| `DISCARD PLANS`／`SEQUENCES`／`TEMP`／`TEMPORARY` | 成功（`TEMP` は Tx の中でも成功） |
| `DISCARD`・`DISCARD FOO`・`DISCARD ALL FOO` | `42601` |

## 決定

### D1. 受理する形

| 入力 | 扱い |
| ---- | ---- |
| `DISCARD ALL`（末尾の単一 `;` 可） | 受理。タグは `DISCARD ALL` |
| `DISCARD PLANS`／`SEQUENCES`／`TEMP`／`TEMPORARY` | `0A000`（固定文言）。状態は変えない |
| `DISCARD`・未知語・`ALL` の後の余分な字句 | `42601` |

個別形を受理しない理由: プーラーの既定のリセット文は `DISCARD ALL` だけであり、`DISCARD TEMP` は PG17 では Tx の中でも実行できる。
一時表の行ストアが ROLLBACK で巻き戻らないことと合わせた別の設計判断になるため、本 Issue では受理しない。

### D2. 実行できる文脈

| 文脈 | 扱い |
| ---- | ---- |
| Idle の単一文 | 実行する |
| 明示 Tx・暗黙 Tx（Sync 区間）・失敗済み Tx | `25001`・`25P02`（Tx は PG17 と同じく失敗状態へ。状態は変えない） |
| 2 文以上の簡易クエリ | 分割の段階で `25001`。メッセージ内の文を 1 つも実行しない（`MultiStatementError::DiscardAllInMultiStatement`） |
| 拡張クエリで同じ Sync サイクルに先行する Execute がある（先行文が `COMMIT`・`ROLLBACK` でも） | `25001`（engine を呼ばない） |
| Tx 文脈の無い入口（`execute_sql_in_session`・HTTP の DDL・`dump_restore`） | `0A000`（held 登録簿と準備済み文へ届かないため成功を装わない） |
| PL/pgSQL の本体（`DO`・関数・トリガ） | 従来どおり拒否 |

スナップショットで DISCARD 前の状態を復活させない（P0）: 簡易クエリのメッセージ単位の復元・暗黙 Tx の復元・Sync 区間の巻き戻しは、
DISCARD 前のロール・設定を戻しうる。そこで `DISCARD ALL` は Tx の中・複数文・先行 Execute のある区間では実行させない。
多重の防御として、wire 層は `DISCARD ALL` の Execute の成功直後に Sync 区間の巻き戻し先を初期化後のセッションへ差し替える。

### D3. 初期化の範囲

PG17 の同等文の並びと、本 DB の状態の対応は次のとおり。

| 状態 | 扱い | 担う層 |
| ---- | ---- | ------ |
| 持ち越したカーソル（held 登録簿）・直近の取得の記録 | 閉じる・消す | engine（`SessionTransaction`） |
| 名前付きの準備済み文 | 消す | wire |
| portal（名前付き・無名） | 閉じる | wire |
| 無名の準備済み文 | 残す（PG17 も残す。Execute 時の再検査と世代の照合で守られる） | wire |
| 現在ロール（`SET ROLE`） | セッションのロールへ戻す | engine |
| `search_mode`・`hnsw.*`・`SET SESSION CHARACTERISTICS` の既定 | 未設定へ | engine |
| TimeZone・`row_security`・`statement_timeout` | 起動時の値へ（`default()` ではない） | engine |
| `search_path` | 既定へ。世代は進める | engine |
| 一時表（カタログと行ストア） | 全部削除。世代は進め、OID の払い出し器は維持する | engine |
| `currval`／`lastval` | 空の状態へ置き換える（採番自体は永続で戻らない） | engine |
| UDF レジストリ | セッション内で作った宣言的 UDF・ルーチンを消す。カタログ由来（永続）とホストが Rust API で登録した WASM は残す | engine |
| `copy_target_pin` | 消す | engine |
| DDL 権限・運用者相当の権限・`session_user`・`session_role_id`・解決テナント・各 reset 値 | 残す（認証時の束縛。SQL から変える経路を作らない。PG の `SET SESSION AUTHORIZATION DEFAULT` が認証済みの主体へ戻すのと同じ） | engine |
| カーソル識別子の採番・通知済みの TimeZone の記録 | 残す（単調増加の値と通知済みの記録） | engine |
| LISTEN・advisory lock・プランキャッシュ | 該当なし（未対応、またはセッション単位のキャッシュが無い） | — |

- 漏れを型で防ぐ: `SessionState::discard_all_reset` は全フィールドを `let Self { .. } = self` で分解する。フィールドを足すとコンパイルエラーになり、初期化の要否を決める必要がある
- 原子性: `discard_all_reset` は元のセッションを変えず、失敗しうる手順（`search_path` の世代の採番・一時表の行の削除）をすべて済ませてから新しいセッションを返す。
  engine は戻り値で差し替えた後に held 登録簿を閉じる。失敗は固定文言の `XX000`
- 一時カタログを `default()` へ戻さない理由: 世代・OID を巻き戻すと、前に作った準備済み文の陳腐化の検出が通らなくなる（fail-open）

### D4. engine から wire への合図

`SessionTransaction` に成功時だけ立つ印（`take_discard_all`）を置く。`post_auth_loop` は各要求の処理の前に印を消費し、真なら
名前付きの準備済み文・portal を破棄する。簡易・拡張クエリのどちらから実行されても同じ入口を通る（区間の巻き戻し先は D2 のとおり Execute の直後に差し替える）。
`DISCARD ALL` を実行した portal 自身も次の要求の前に閉じる（PG17 は実行中の portal を残す）。

### D5. 公開 API の変更（BREAKING CHANGE）

`ParsedSql::DiscardAll`・`SqlOutcome::DiscardAll`・`SqlSurfaceError::DiscardAllInTransaction`・`MultiStatementError::DiscardAllInMultiStatement`
（後ろ 3 つは `#[non_exhaustive]` ではない）を追加し、`SessionTransaction::take_discard_all` を足した。

## PG17 との差と実測

実測は `scripts/pg17_compare.sh scripts/pg17_compare/discard_all`（postgres:17.11）。Tx 内・失敗済み Tx・READ ONLY・拡張クエリの
パイプライン（先行 Execute あり・なし。同じサイクルで `BEGIN`・`COMMIT` の後・`SET` の後も含む）・初期化後の `SHOW`／一時表／`currval` は PG17 と一致した。差は次のとおり。

| 形 | PG17 | 本 DB | 扱い |
| -- | ---- | ----- | ---- |
| 個別形（`PLANS`／`SEQUENCES`／`TEMP`／`TEMPORARY`） | 成功 | `0A000` | 意図した差（D1） |
| 複数文メッセージ | 先行する文を実行し、`DISCARD ALL` で `25001` | 何も実行せず `25001` | 意図した差（スナップショットの復活を防ぐ。D2） |
| 実行した portal | 次の要求まで残す | 次の要求の前に閉じる | 意図した差 |
| 拡張クエリのパイプライン内の拒否の文言 | `DISCARD ALL cannot be executed within a pipeline` | 明示 Tx と同じ固定文言（SQLSTATE は同じ） | 意図した差 |
| 削除済みの準備済み文への Bind | `26000` | `08P01` | 既存の差（本 Issue の対象外） |
| `SHOW TimeZone` の既定 | `Etc/UTC` | `UTC` | 既存の差 |
| 失敗した `currval` の応答の列定義 | 列定義を先に返す | エラーのみ | 既存の差 |

## 代替案（却下）

| 案 | 却下の理由 |
| -- | ---------- |
| `SessionState::default()` で戻す | 認証時の束縛（ロール・テナント・DDL 権限）と起動時の reset 値が消える。一時カタログの世代・OID が巻き戻り、陳腐化の検出が通らなくなる |
| 無名の準備済み文も消す | PG17 は残す。拡張クエリの `DISCARD ALL` 自身が無名の文のとき再 Bind できなくなる。無名の文は Execute 時の再検査で守られる |
| Tx の中でも実行する | 巻き戻しで DISCARD 前の状態が復活する経路ができる（P0） |
| `RESET ALL`・`DEALLOCATE ALL` を同時に受理する | 範囲が広がる。受け皿は別 Issue |

## 判断記録

| 項目 | 内容 |
| ---- | ---- |
| 判断 | D1〜D5。SQLSTATE は PG17 の実測に揃え、差は上の表に記録した |
| 依存・`unsafe` | 変更なし |

## 対象外

- `RESET ALL`・`DEALLOCATE ALL`（現状は `42601`）。受け皿の open Issue は無い
- `DISCARD PLANS`／`SEQUENCES`／`TEMP` の個別形の受理
- 実行中の portal を残す PG17 の細部の一致（差として記録）
