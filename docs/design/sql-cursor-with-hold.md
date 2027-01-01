# WITH HOLD カーソルの寿命・メモリ上限・可視性・解放（Issue #3338）

- ステータス: **Accepted**（本 ADR を含む PR #3544 のマージ〔2026-11-22〕による）。判断事項 Q1〜Q6 と、PR #3544 の
  レビューで加わった規則（D4 の再検査・D6 の拒否・参照先の定義の照合）は、オーナーが 2026-11-21 に決定した
  （「決定（オーナー、2026-11-21）」節）。security-auditor の監査の指摘は反映済み。マージ前は「マージをもって Accepted とし、
  それまで実装 Issue（#3339 の子 #3340・#3341）は着手しない」としていた（当時の経緯）
- 対応: Issue #3338（親 #3306）。実装: #3339（子 #3340・#3341）
- ポインタ: `docs/spec/04-behavior/wire-protocol.md` WIRE-27 (6)・WIRE-15、`docs/spec/05-tasks.md` TASK-347・TASK-348。
  関連: SQL-31（明示トランザクション）・SQL-69 (5)（savepoint とカーソル）・RLS-7（暗黙適用）・SQL-40（権限検査）・
  ERR-6（エラー分類）。spec 本文は転記しない（[spec-confidentiality](../../.claude/rules/spec-confidentiality.md)）
- 前提: [sql-cursor.md](sql-cursor.md)（カーソルの全体設計）・[explicit-transaction.md](explicit-transaction.md)
  （トランザクションの状態機械）
- 本記録は設計判断だけを扱い、コードは変えない。コードはシンボル名で指し、行番号は書かない

## 背景

（ADR 起票時の状態。#4408 で開放済み）`DECLARE <name> CURSOR WITH HOLD FOR ...` は構文としては読めるが、固定文言の `0A000` で拒否していた
（`sql::cursor::validate_declare_tokens`。判定順は [sql-cursor.md](sql-cursor.md) §4）。カーソルの実体
（`sql::cursor::CursorRegistry`）は `sql::transaction::ActiveTxn` のフィールドで、トランザクションが終わると
`ActiveTxn` ごと drop される。この構造のおかげで、次の 3 点が追加コードなしで成り立っている。

1. **解放の漏れが無い**: `COMMIT`・`ROLLBACK`・`fail`・期限切れ・接続断のどれでも、カーソルは構造上残らない
2. **保持時間に上限がある**: カーソルの寿命はトランザクションの持続時間の上限（`TransactionLimits::max_duration`。
   既定 20 秒）以下になる
3. **古さに上限がある**: 返す行は、宣言してから最長でもトランザクションの持続時間の上限までの間に確定した状態に限られる

`WITH HOLD` はカーソルをトランザクションの外へ持ち越すため、この 3 点を崩す。実装の前に、寿命・メモリ・
可視性・解放の規則を決めておく必要がある。

## 現状（設計の根拠）

この表は ADR 起票時の状態を示す。`WITH HOLD` の `0A000` と `CLOSE ALL` の拒否は #4408 で外した（実装記録を参照）。

| 事項 | 現状 |
| ---- | ---- |
| 構文 | `validate_declare_tokens` が `parse_declare_hold` で `WITH HOLD`／`WITHOUT HOLD` を読み、内側 SELECT の構造検証の後で `WITH HOLD` を `0A000` にする。`WITHOUT HOLD` は受理して何もしない |
| 登録簿 | `CursorRegistry`（名前 → `OpenCursor`。確定済み `QueryResult`・位置・`SCROLL` 指定・概算バイト数・個体識別子 `id`）。`ActiveTxn::cursors` に埋め込まれる |
| 個体識別子 | `CursorRegistry::next_id` は `ActiveTxn` ごとに 0 から始まる。savepoint は `next_id` を高水位として記録し、`ROLLBACK TO` は `close_declared_since` で高水位以上の id のカーソルを閉じる（SQL-69 (5)） |
| 上限 | `MAX_CURSORS_PER_SESSION`（16 本）と `MAX_CURSOR_BYTES_PER_SESSION`（16 MiB）。超過はどちらも `54000`。本数は内側 SELECT の実行前に、バイト数は生成中（`remaining_bytes` を生成予算に渡す）と登録時に判定する |
| 行集合の確定 | `DECLARE` の時点で内側 SELECT を 1 回だけ実行し、参照セッション自身の `PolicyContext` で RLS を暗黙適用した行を確定する（`EngineCore::execute_cursor_in_active_txn`）。`FETCH`／`MOVE` は読み取り源に触れない |
| 読み取り源 | `SessionTransaction::read_source` の三分岐（`BEGIN` 時点のスナップショット／共有 write txn／確定状態）。write txn から読んだ場合、行集合は自トランザクションの未 commit の変更を含む |
| Tx 外の文 | トランザクション文脈を持たない入口では、`DECLARE` は `25P01`、`FETCH`／`MOVE`／`CLOSE` は `34000` に固定している（`core.rs` の `ParsedSql::Cursor` の分岐） |
| relation の同一性 | `catalog::privilege::RelationIdentity`／`relation_identity_closure_in_txn`（Issue #1967）。ビュー・matview の定義のバイト列を保持し、再帰的に辿るのはビューの入れ子（`base_relation` と本文の参照名）だけで、matview は保持するが基底表までは辿らない。表は種別だけ、不在は `Missing` で表す。portal の Bind 時に取り、Execute で照合して食い違えば `0A000`。`IdentityScope`（Issue #3574）で範囲を分け、portal は従来どおりビューだけを再帰的に辿り（matview は定義を保持するが、その下は辿らない）、`HeldCursor` はビューに加えて matview の `base_relations` も再帰的に辿り、到達した表を格納バイト列で表す |
| relation の識別 | 表・ビュー・matview はキー（裸の名前、または SCHEMA 配下の内部キー `#<schema_id>.<name>`）だけで引き、作成ごとの識別子（内部 ID）を持たない。権限の判定（`privilege_gate::read`）・ACL・所有者もキーで引く。内部 ID の採番カウンタは SCHEMA・SEQUENCE・ポリシー・関数・ロール・トリガにだけある（`SCHEMA_ID_COUNTER_TABLE`・`POLICY_ID_COUNTER_TABLE` など） |
| 一時表とカーソル | 一時表を含む `DECLARE` は一時表の振り分けの対象外で `0A000`（[temp-table.md](temp-table.md)・[sql-cursor.md](sql-cursor.md)） |
| 表の世代 | `catalog::TABLE_GENERATION_TABLE`（`bump_table_generation_in_txn`）。表の DDL と行の書き込みの commit ごとに、全テナント共通で進む。ビューは世代を持たず、置換・削除で進まない（`create_or_replace_view_checked`・`drop_view_in_txn`） |
| `CLOSE ALL` | 拒否（`validate_close_tokens`）。`ALL` はカーソル名としても拒否済み（`validate_cursor_name`） |
| `DISCARD` | 文として未対応（どの文種別にも当たらず拒否される） |
| wire の portal 束縛 | `wire-server::extended_query::CursorBinding`（Tx 世代と `cursor_id`）。中断（`Suspended`）portal の再開時に `active_generation()` と `cursor_id` の両方が一致しなければ `34000`。`active_generation()` は `Active` の間だけ `Some` |
| セッションの状態 | `sql::mode::SessionState` は `BEGIN`／`SAVEPOINT` で複製され、`ROLLBACK`／`ROLLBACK TO` で巻き戻る。`SessionTransaction` の `generation`・`reported_time_zone` は巻き戻らない接続単位の値 |
| 接続の無通信 | `limits::READ_TIMEOUT`（既定 30 秒。`--read-timeout-secs` で 1〜600 秒）を超えて要求が来なければ接続を閉じる（WIRE-5） |

## PostgreSQL 17 の挙動（一次情報）

出典は PostgreSQL 17 の文書（[DECLARE](https://www.postgresql.org/docs/17/sql-declare.html)・
[CLOSE](https://www.postgresql.org/docs/17/sql-close.html)・[DISCARD](https://www.postgresql.org/docs/17/sql-discard.html)・
[ROLLBACK TO SAVEPOINT](https://www.postgresql.org/docs/17/sql-rollback-to.html)）と、REL_17_STABLE の
`src/backend/utils/mmgr/portalmem.c` のコメント（`PreCommit_Portals`・`AtAbort_Portals`・`AtCleanup_Portals`・
`AtSubCleanup_Portals`・`PortalHashTableDeleteAll`）。

| 事項 | PG17 |
| ---- | ---- |
| COMMIT 後 | 宣言したトランザクションが commit に成功すれば、同じセッションの後続のトランザクションでも使える。行は commit 時に一時領域へ実体化される |
| 宣言した Tx の abort | カーソルは破棄される（`ROLLBACK` での暗黙のクローズ） |
| 前の Tx から持ち越したカーソル | 後の Tx が abort しても何もしない（残る） |
| 解放 | 明示の `CLOSE`、またはセッションの終了まで残る |
| `CLOSE ALL` | 開いている全カーソルを閉じる（PG の拡張） |
| `DISCARD ALL` | `CLOSE ALL` を含むセッションの全状態の初期化（ロール・設定・準備済み文・一時表・採番状態ほか）。トランザクションブロックの中では実行できない |
| Tx ブロックの外の `DECLARE` | `WITH HOLD` なしはエラー（明記）。`WITH HOLD` は受理される（文書に直接の明記は無い。17.11 の実測で確認） |
| savepoint | savepoint の中で開いたカーソルは `ROLLBACK TO` で閉じる。`FETCH`／`MOVE` による位置の移動と `CLOSE` は巻き戻らない。実行が Tx を abort させたカーソルは以後使えない |
| 行ロック句 | `WITH HOLD` は `FOR UPDATE`／`FOR SHARE` と併用できない |

上の表の外の挙動（`DISCARD ALL` を Tx ブロック内で発行したときの SQLSTATE、`WITH HOLD` と行ロック句の併用の
SQLSTATE、後の Tx の `ROLLBACK` の後の持ち越しカーソルの位置・`CLOSE`、持ち越しカーソルの `FETCH` が失敗した後の扱い、
`Failed` の中の `COMMIT`）は文書に明記が無いため、17.11 の実機で確かめた。結果は下の「PG17 との差」節を参照
（`DISCARD ALL` は #3545、他は #4559 で実測）。

## 決定

決定は本 DB の実装の構造に沿って D1〜D8 に分ける（所有の構造 → Tx の終わり方 → 文の振り分け → 行と読み手の束縛 →
課金 → 失敗した取得 → wire 層 → エラー契約）。

### D1. 所有の構造（2 層の登録簿）

- **Tx 登録簿**は従来どおり `ActiveTxn::cursors` に置く。`WITH HOLD` の有無に関わらず、宣言したカーソルはまずここへ入る。
  `OpenCursor` に `hold: bool` と、D4 の読み手の束縛（宣言時のロール）を加える
- **held 登録簿**（持ち越したカーソルの置き場）は `SessionTransaction` のフィールドに置く。`SessionState` には置かない。
  `SessionState` は `BEGIN` で複製され `ROLLBACK` で巻き戻るため、置くと行集合（最大 16 MiB）を Tx ごとに複製し、
  `ROLLBACK` で位置の移動や `CLOSE` まで巻き戻してしまう（PG17 はどちらも巻き戻さない）
- 持ち越しは、commit 成功の直後に Tx 登録簿から `hold` のエントリを取り出し、held 登録簿へ **移動**する
  （`QueryResult` を複製しない。失敗し得ない操作にする）。残りのエントリは `ActiveTxn` と一緒に drop される
- この形にすると、新しく書く解放のコードは「commit 成功時の移動」1 か所だけになる。失敗・abort・期限切れ・接続断の
  経路は従来どおり drop に任せるので、移動を書き忘れた経路はカーソルを失うだけで外へは漏らさない（fail-closed）
- **名前空間は 1 つ**: Tx 登録簿と held 登録簿を通して名前は一意にする。held 登録簿にある名前での再 `DECLARE` は、
  既存の重複と同じ `22000`
- **個体識別子は接続単位で単調増加**にする。`next_id` を `CursorRegistry` から `SessionTransaction` へ移し、
  宣言のたびに接続全体で払い出す。現行は Tx ごとに 0 から払い出すため、`Idle` の portal 束縛（D7）では世代で区別できず、
  前の Tx から持ち越したカーソルと、後の Tx で `CLOSE` の後に同名で再宣言したカーソルの id が衝突しうる
  （savepoint の高水位は Tx 登録簿にしか作用しないので、held 登録簿には影響しない）
- held 登録簿のカーソルは確定済みの `QueryResult` だけを持ち、redb の `ReadTransaction`・write txn・writer の permit を持たない
  （持ち越した後は、MVCC のページ解放を妨げず、単一ライタも塞がない）
- `WITHOUT HOLD`（指定なしを含む）のカーソルは、従来どおり `ActiveTxn` と一緒に消える（WIRE-15 の契約を変えない）

### D2. Tx の終わり方ごとの扱い

- 行集合は `DECLARE` の時点で確定済みであり、**COMMIT は行集合を再評価せず、そのまま引き継ぐだけ**とする。
  PG17 は commit 時に残りの行を実体化するが、本 DB の行集合はもともと `DECLARE` の時点で確定している
  （INSENSITIVE）ため、返す行の集合は同じになる
- held 登録簿へ移すのは、`commit_active` が成功を返した後に限る（明示 Tx の `SessionTransaction::commit`。
  暗黙 Tx〔複数文メッセージ〕の中で `DECLARE` が実行される経路がある場合は `commit_implicit` も同じ。経路の有無は #3340 で確かめる）。
  write txn から読んだ行集合は未 commit の変更を含むため、commit が確定していない行を外へ出さないための規則である
- 持ち越した後は、トランザクションの持続時間の上限（`max_duration`）は掛からない（PG17 と同じ。時間の扱いは D5 と Q2）

| Tx の終わり方・出来事 | その Tx で宣言した `WITH HOLD` | 前の Tx から持ち越したカーソル |
| --------------------- | ------------------------------ | ------------------------------ |
| `COMMIT` 成功（明示・暗黙） | held 登録簿へ移す（例外は下の「未送信の行を残した portal と COMMIT」・D6） | 残る（例外は同じ節・D6） |
| `COMMIT` 成功の後、同期確認の失敗などで `state=may_be_committed` のエラーを返し、接続は続く場合 | 移したまま残す（commit は確定済み。PG17 と同じ。例外は下の節・D6） | 残る（例外は同じ節・D6）。暗黙 Tx の最後の文の `FETCH`／`MOVE` で動かした個体は、応答が届かないため D6 で閉じる |
| `COMMIT` 成功の後、応答の書き込みに失敗して接続が終わる場合 | 接続の終了の行と同じく `SessionTransaction` の drop で消える | 同左 |
| `COMMIT` 失敗（遅延 `FOREIGN KEY` の `23503`・commit 自体の失敗・持続時間の上限超過の `54000`） | 移さず `ActiveTxn` と一緒に破棄 | 残る（例外は下の節・D6） |
| `Failed` の中の `COMMIT` | 現行どおりエラーを返して状態を変えない（`Failed`／`FailedRecoverable` のまま）。後の `ROLLBACK` で破棄。応答は `25P02`（期限切れを未通知なら優先順位の行 1 の `54000`）で、`COMMIT` 自体は portal を破棄しない（保持行を残した portal は、後の Sync の `clear_all` や `ROLLBACK` の後の失効など D6 の経路で破棄され、そのとき束縛した個体を閉じる）。`FailedRecoverable` から `ROLLBACK TO` で `Active` に戻り commit に成功すれば、その時点で残っているものを持ち越す（PG17 との差。下の表） | 残る |
| `ROLLBACK`（`Active`／`Failed`） | 破棄（PG17 と同じ） | 残る。位置の移動と `CLOSE` は巻き戻さない（中断 portal が保持行を手放した個体は D6 で閉じる） |
| `ROLLBACK TO SAVEPOINT` | savepoint より後に宣言したものは閉じる（既存の `close_declared_since`） | 残る。位置は巻き戻さない（中断 portal が保持行を手放した個体は D6 で閉じる） |
| 持続時間の上限超過（`release_if_expired`） | その場で `ActiveTxn` ごと破棄（`Failed` へ遷移し、`FailedRecoverable` からの遷移でも破棄） | 残る（中断 portal が保持行を手放した個体は、`COMMIT` の行と同じく D6 で閉じる） |
| 復帰できない文のエラー（`fail` で `Failed`。巻き戻せる savepoint が無い・内部エラー・直列化失敗） | その場で `ActiveTxn` ごと破棄 | 残る（中断 portal が保持行を手放した個体は、`COMMIT` の行と同じく D6 で閉じる） |
| 復帰できる文のエラー（`fail` で `FailedRecoverable`） | 保持する。以後は `ROLLBACK`（破棄）・`ROLLBACK TO`（savepoint より後のものだけ閉じる）の行に従う | 残る（中断 portal が保持行を手放した個体は、`COMMIT` の行と同じく D6 で閉じる） |
| 暗黙 Tx の失敗（`abort_if_implicit`） | その場で破棄 | 残る（取得結果を返せなかったもの、中断 portal が保持行を手放したものは D6 で閉じる） |
| `CLOSE <name>` | 閉じる | 閉じる（その場で held 登録簿から外す。後の `ROLLBACK` で戻らない） |
| `CLOSE ALL` | 閉じる | 閉じる（D3。#3340 で `WITH HOLD` と同時に入れる） |
| `DISCARD ALL`（Tx の外だけ） | — | 閉じる（Q5・#3545。実装されるまでは、カーソルに限って `CLOSE ALL` で閉じられる。カーソル以外の状態は消えない） |
| 接続の終了（切断・`READ_TIMEOUT`・サーバーの終了） | `SessionTransaction` の drop で消える（D5） | 同左 |

#### FETCH／MOVE／CLOSE の応答の優先順位

持ち越したカーソルへの `FETCH`／`MOVE`／`CLOSE`（と Describe・Execute による再開）の応答は、次の 1 つの表だけで決める。
複数の条件が同時に成立する場合は、表の上の行を先に適用する。D3・D4・D6・D7・D8 の SQLSTATE は、この順序の中での結果であり、
別の順序を定めない。2026-11-23 にオーナーが優先順位を 1 か所で定める方針を承認し、2026-12-13 にオーナーが Issue #3631 のコメントで
次の 3 点を決定した（失敗済みの Tx の Describe(Portal) は `25P02`・`COMMIT` の直後で Sync の前の `FETCH`／`MOVE` は `34000`・
D4 と D7 は Tx 登録簿の個体を再検査しない側に揃える）。状態の検査（行 1・2）を構文の判定（行 3）より先に置くのは、
[explicit-transaction.md](explicit-transaction.md) の parse 前判定の契約に従う本 DB の順序である。メッセージ本体の構造検証（`08P01`）は
表の外で、どの行より先に行う。エラーの文言にカーソル名・件数・他の状態を含めない方針は、全ての行で変えない。

| 順 | 条件 | 応答 | 失敗の種類・カーソルの扱い |
| -- | ---- | ---- | -------------------------- |
| 1 | `release_if_expired` が Tx を `Failed` にした後の、期限切れをまだ通知していない最初の文（`ROLLBACK` 以外。`COMMIT` と、復帰できない `Failed` での `ROLLBACK TO` を含む） | `54000`（1 回だけ。通知した後は行 2） | 位置を動かさない。その Tx の Tx 登録簿は破棄済みで、持ち越したカーソルは残る |
| 2 | 失敗済みの Tx（`Failed`／`FailedRecoverable`）の文。対象外は `ROLLBACK` と、`FailedRecoverable` での `ROLLBACK TO` | `25P02` | 拒否された文は個体に触れない。portal の後始末による閉鎖はこの表の外（D6） |
| 3 | 構文・件数の拒否（parse 時の判定） | `42601`／`22000` | 位置を動かさず、閉じない |
| 4 | 文数・持続時間の上限（`check_and_register_statement`）。Tx の中の文だけが対象で、Tx の外の文は数えない（D3） | `54000` | 復帰できない `Failed`（`fail_unrecoverable`）。行 1 とは別の行。持ち越したカーソルは残り、その Tx の `WITH HOLD` は破棄される（D2 の「復帰できない文のエラー」の行） |
| 5 | 個体が無い（名前の不在・ロールの不一致・閉鎖の後・#3628 の `PolicyContext` や主体の不一致） | `34000`（区別しない固定文言） | 閉じない。ただし中断 portal の再開で保持行を捨てる場合は、束縛した個体を閉じる（D4・D7） |
| 6 | D4 の再検査（定義の照合の `55000` → 権限の `42501` → 可視性の `55000`）。held 登録簿の個体だけが対象で、`FETCH`／`MOVE`・Describe・再開に限る | `55000`／`42501` | 閉じる。明示 Tx では文の失敗として `fail_for` に従う |
| 7 | 個体はあるが受け付けられない状態（`FETCH`／`MOVE`）。行の中の順は、保持行を残した portal がある間の別の取得の `55000` → 後退走査の `55000` → `ALL` の行数上限の `54000`。最後の `54000` は `FETCH` だけで、`MOVE` は対象外（`CursorRegistry::move_cursor`） | `55000`・`54000` | 閉じない（D6）。`ALL` の `54000` は `fail_for` に従い、savepoint があれば `FailedRecoverable` になる |
| 8 | 位置を進めた後に応答を生成できない・届けられない（中断 portal のバイト上限の `54000`・送出の失敗。D6 の経路） | `54000` など | wire 層の `txn.fail()`（explicit-transaction.md の網羅表の「応答のエンコード失敗」）。応答を作った個体だけを `cursor_id` で閉じる（D6） |

- `57014`（取り消し）は表に置かない。`sql::cursor`・`sql::cursor_recheck` に中断の直接の確認点が無いためである。D4 の再検査が
  呼ぶ関数の中の確認点の有無は #3340 で確かめ、見つかれば行 6 と行 7 の間に置く
- 行 6 は行 7 より先に適用する（`REVOKE` と保持行が重なった `FETCH` は、`42501` で個体を閉じる）。保持行の `55000` は、行 1〜6 を
  通った後の判定である
- 行 2 は文の応答と位置の変更の有無を決める。失敗済みの Tx での Execute に伴う portal の `Failed` 化と保持行の破棄、およびそれに
  伴う束縛した個体の閉鎖（D6・D7）は portal の後始末であり、この表に依らず行う。閉じるのは保持行を捨てる `Suspended` の portal に
  限り、`Ready`・`Done` の portal の拒否では閉じない
- 3〜7 のエラーは、明示 Tx では文の失敗として D2 の `fail` の行に従う
- 適用範囲（SQL 文）: `CLOSE <name>` は行 1〜5 を適用し、成功すれば閉じる（保持行があっても拒否しない。D6）。`CLOSE ALL` は行 1〜4 を
  適用し、通れば両登録簿の全件を閉じる。行 6 以降は `FETCH`／`MOVE` と再開だけに掛かる（行 6 は Describe にも掛かる）
- 適用範囲（拡張クエリのメッセージ）: 失敗済みの Tx での応答は次のとおり

  | メッセージ | 失敗済みの Tx での応答 |
  | ---------- | ---------------------- |
  | （共通） | 先行するメッセージがエラーになった場合、Sync までの後続は読み捨てる。portal の後始末は Sync などの別経路で行う（D6）。`08P01` はメッセージ層の検査で、この表の SQLSTATE ではない |
  | Parse・Bind | Parse は `ROLLBACK`・`ROLLBACK TO SAVEPOINT`（`FailedRecoverable` で受理）・空文字列、Bind は `ROLLBACK`・`ROLLBACK TO SAVEPOINT` を受理する（空文の Bind は `25P02`。#4583）。それ以外は、構造検証の後、解析・個体の照会より前に行 1・2 |
  | Describe(Portal) | 結果列を持つ portal は `25P02` で拒否し、持たない portal は `NoData` を返す（#4574。PG17 の実測と同じ）。再検査・照会をせず、個体を閉じず、列情報を返さない。期限切れの未通知の `54000` は消費せず `25P02` 固定にする（Describe の副作用なしの契約を保つ）。Sync を越えた名前付き portal は、この応答より前に破棄される。失敗済みの Tx では、見つからない portal の Describe も `25P02` にする（#4571） |
  | Describe(Statement) | 結果列を持つ文は `25P02` で拒否し、持たない文は `ParameterDescription` と `NoData` を返す（#4583。PG17 の実測と同じ。下の「決定（Describe(Statement)）」）。例外: Parse の時点で Describe できなかった主体には、結果列を持たない文でも `25P02` を返すことがある（「実装記録（#4583）」）。登録簿を引かず、再検査・照会をせず、`54000` は消費しない |
  | Execute | 未実行の `ROLLBACK`・`ROLLBACK TO SAVEPOINT`（`FailedRecoverable` で受理）の portal と空 portal 以外は行 1・2 で、portal を `Failed` にする。保持行を捨てる `Suspended` の portal だけは、束縛した個体も閉じる（後始末） |
  | Close・Sync・Flush | 受理する。破棄に伴う閉鎖は D6 に従う |

  Describe(Portal) を `25P02` で拒否する根拠は 2 つある。再検査をせずに Bind 時の列を返すと、`REVOKE` の後に列情報を返す fail-open になる。
  再検査をすると、副作用なしの契約と D4 の閉鎖がぶつかる。拒否ならどちらも起きない。
  対象を Tx 登録簿の個体と `FETCH` 以外へ広げた根拠は、#4574 の方針と PG17 の実測（「実装記録（#4574）」）。

**決定（Describe(Statement)。旧「未決事項」）**: 失敗済みの Tx で、`FETCH` の文が held 登録簿の個体を指す場合の Describe(Statement) は、
Portal と同じ `25P02`（fail-closed・副作用なし）で確定する（オーナーの決定、2026-12-22。#4502）。実装済みの挙動そのままで、コードの変更は無い。
この場合には Portal と同じ衝突があった（D7 は D4 の再検査を掛けるが、explicit-transaction.md は副作用なしで受理すると定める）。2026-12-13 の
決定は Portal だけを名指ししていたため、実装は候補として先行していた。失敗済みの Tx の `FETCH` の Describe(Statement) を `25P02` にする挙動は
engine に #4407 以前からあり（Execute と同じ扱い）、#4407 は wire の早期ゲートで照会・再検査より前に同じ結果へ固定した。失敗済みの Tx では
held 登録簿と Tx 登録簿を判別できないため、held の個体だけへの限定はできない。挙動を持つ箇所は 3 つ:
wire の `describe_statement_rejected_while_failed`（Statement の腕の早期ゲート）、engine の `describe_parsed_in_txn_unscrubbed_at` の
`Failed` の判定（多層防御）、試験（`wire27_with_hold_portal_binding.rs` の `failed_tx_describe_statement_*`・
`wire27_with_hold_failed_describe_expiry.rs`）。
Issue #4583 で、この早期ゲートの対象を `FETCH` から結果列を持つ文の全体へ広げた（engine の `PreparedSql::returns_rows` の静的な分類）。
結果列を持たない文は、照会せずに `ParameterDescription` と `NoData` を返す（Parse の時点で Describe できなかった主体への例外を含め、「実装記録（#4583）」）。

#### 未送信の行を残した portal と COMMIT

表の `COMMIT` の行には例外がある。保持行を残して中断（`Suspended`）した `FETCH` の portal が保持行を未送信のまま捨てた時に、
束縛した個体は D6 の不変条件で閉じる。再開して全行を送信し終えた正常完了は含まず、その後は上の表の寿命規則に従う。閉鎖の条件は D6 の不変条件（保持行を未送信のまま捨てる遷移）だけで、`COMMIT` の結果そのものは条件にしない。
したがって、Tx が続く拒否（`Failed` の中の `COMMIT`）は、それだけでは閉じない。

**`COMMIT` の直後で Sync の前の `FETCH`／`MOVE` は `34000`**（オーナーの決定、2026-12-13）。対象は、保持行を残した中断 portal に束縛した
`WITH HOLD` の個体で、その Tx で宣言したものも前の Tx から持ち越したものも含む。Tx が終わった後の最初のメッセージの前に保持行を捨て、
D6 で個体を閉じるため、後続の取得は優先順位の行 5 に入る。portal は 2 種類に分けて扱う。

- (a) Sync を越えた名前付きの portal: メッセージの先頭の `purge_expired_portals` が破棄する（既存の挙動）
- (b) 同じ Sync サイクルで Bind した portal（`survived_sync == false`）: `discard_retained_outside_generation` の対象外で、今の実装は Sync まで保持行を
  残すため、そのままでは行 7 の `55000` になる。`34000` を返すため、Tx の終了後の最初のメッセージの前に保持行を捨てる（実装記録（#4409））

実現の形は、「Tx の終了後の最初のメッセージの前に、世代が終わった `Suspended` の portal の保持行を捨てる（または束縛した個体を閉じる）。
その要求は D6 の 1 か所（`PortalStore` の側）から出す」という不変条件だけを定め、具体の関数は #3340 が決める。`WITHOUT HOLD` の portal の
同一 Sync サイクル内の既存挙動への影響の確認も #3340 の観点とする。未受信の行を飛ばさない点で `34000` と `55000` に fail-closed としての差は無く、
テストでは `34000` に固定する。

- 閉鎖は `cursor_id` で個体を引き、Tx 登録簿と held 登録簿の両方に効く（D6「閉鎖の対象は `WITH HOLD` の個体全体」）。したがって、
  結果は portal の破棄と登録簿の移動の順序に依らない
  - 破棄が移動より前（その Tx で宣言した個体）: Tx 登録簿の個体を閉じる。閉じた個体は移さない
  - 破棄が移動より後（その Tx で宣言した個体）: held 登録簿の個体を閉じる
  - 前の Tx から持ち越した個体は初めから held 登録簿にあるので、破棄の時に held 登録簿から閉じる
- 閉鎖の要求は、D6 の不変条件の 1 か所（`PortalStore` の側）だけから出す。順序ごとに別の経路を作らない
- 対象外: `WITHOUT HOLD` の個体と、保持行を残していない portal（`Ready`・`Done`・`Failed`）に束縛した個体。後者は、portal の破棄に
  伴う追加の閉鎖が無いだけで、個体の生存は上の表に従う

### D3. 文の振り分け（どの登録簿を引くか）

- `Idle`（明示 Tx の外）の `FETCH`／`MOVE`／`CLOSE` は held 登録簿を引く。現行の「Tx 文脈の無い入口では一律 `34000`」は、
  held 登録簿に名前が無い場合の応答として残す。読み取り源には触れないので、スナップショットや writer は要らない
- 明示 Tx の `Active` の中（暗黙 Tx の中でカーソルの文が実行される経路があればそこも）では、Tx 登録簿の次に held 登録簿を引く
- `Failed` の中では、持ち越したカーソルへの文も既存の parse 前判定で `25P02` にする（PG17 と同じ。期限切れを未通知の最初の文は `54000`。優先順位の行 1・2）
- `CLOSE ALL` を受理し、Tx 登録簿と held 登録簿の全カーソルを閉じる。D4 のロールの束縛に関わらず全て閉じ、タグは
  `CLOSE CURSOR` で件数を返さない。`ALL` はカーソル名として既に拒否済み（`validate_cursor_name`）なので曖昧さは生じない。
  **#3340 の受け入れ条件に含め、`WITH HOLD` の受理と同時に出す**。`DISCARD ALL` が無い間、持ち越したカーソルを 1 文で
  消す手段は `CLOSE ALL` だけになるため。`CLOSE ALL` が消すのはカーソルだけで、セッションの初期化の代わりにはならない
- **プーラーの利用条件**: `CLOSE ALL` はプーラーのリセット文（セッションの初期化）の代わりとして案内しない。`ROLLBACK` と
  `CLOSE ALL` が成功しても、確定したロールの設定・セッション変数・準備済み文・一時表などは残り、次の利用者が前の利用者の状態を
  引き継ぎうる（「代替案」で `DISCARD ALL` の部分実装を退けた理由と同じ）。利用者向けの文書（#3340）には次の条件を書く
  - `CLOSE ALL` は、プーラーが既に行っているセッションの初期化に**足す**手順とする。接続を次の利用者へ渡す前に、(1) Tx の中なら
    `ROLLBACK` を先に完了し（`Failed` の中の `CLOSE ALL` は `25P02` で拒否され、`ROLLBACK` の後も前の Tx から持ち越した
    カーソルは残るため）、(2) 既存の初期化の手順を行い、(3) `CLOSE ALL` の成功（`CLOSE CURSOR`）を確かめる
  - どれかが失敗した接続、または前の利用者が使った状態のうち初期化を保証できないもの（本 DB に初期化の手段が無い状態、
    初期化の成否を確かめられない状態）が残りうる接続は、再利用せずに破棄する。`DISCARD ALL`（#3545）が入るまでは、利用者を
    切り替えるときに接続を破棄する運用を安全側の既定とする
  - 清掃が不完全な接続が同じロールの次の利用者へ渡ると、D4 のロールの照合を通って前の利用者の行が返る。この条件は運用の前提で
    あり、DB 側では保証しない
- `WITHOUT HOLD`（指定なしを含む）の Tx 外の `DECLARE` は、従来どおり `25P01`
- `WITH HOLD` の Tx 外の `DECLARE` は受理する（Q1 で決定。PG17 の文書は `WITH HOLD` なしを Tx ブロックの外で
  エラーにすると明記している。`WITH HOLD` は文書に直接の明記が無いが、17.11 の実測で受理を確認した）。1 文だけの
  暗黙の読み取りとして確定状態（`TxnReadSource::Committed` に相当）を 1 つの読み取りスナップショットで読み（D4「宣言時の
  スナップショット」）、その場で held 登録簿へ入れる。
  課金（D5）・RLS と読み手の束縛（D4）・権限検査（SQL-40）は Tx 内と同じ判定点を通す
- 文数・持続時間の上限（`check_and_register_statement`）は、Tx の中で発行した文だけに掛かる（Tx 外の `FETCH` は数えない）。超過は優先順位の行 4

### D4. 行集合の確定と読み手の束縛

#### テナント

- 返す行は、**宣言したセッションのテナントの文脈で `DECLARE` の時点に確定した行だけ**とする。RLS は `DECLARE` の内側 SELECT で
  参照セッション自身の `PolicyContext` により暗黙適用済みで（RLS-7）、COMMIT も `FETCH` も行を足さない・入れ替えない。
  確定する行は持ち越さない `SELECT` と同じで、自テナントの行と、許された他テナントの `Public` 行を含み、他テナントの
  非 public の行を含まない（[fixed-tenant-boundary.md](fixed-tenant-boundary.md) の可視性の契約）
- テナントは接続の認証時に固定され、SQL から変えられない（[fixed-tenant-boundary.md](fixed-tenant-boundary.md)）。
  held 登録簿は接続単位の値なので、他の接続から名前を引く経路が無い。他セッションのカーソル名は不在と同じ `34000` で、
  文言にカーソル名や所有の有無を含めない（[sql-cursor.md](sql-cursor.md) §3 の契約を held 登録簿にも適用する）
- 持ち越した後に元の行の `UPDATE`・`DELETE`・`TRUNCATE` があっても、返す行は宣言時の行集合のまま（再実行しない。INSENSITIVE）。
  これらは行の内容の変化で、宣言時に見えなかった行（他テナントの非 public の行を含む）を足す方向には働かない
- 権限・参照先の定義・可視性の前提が変わったことは、下の「権限・定義・可視性の再検査」で検知してカーソルを閉じる
  （行を残したまま読ませ続けない）

#### 権限・定義・可視性の再検査（採用。オーナーが 2026-11-21 に承認）

持ち越したカーソルへの `FETCH`／`MOVE`／Describe／中断 portal の再開のたびに、宣言時の認可・参照先の定義・可視性の前提が
まだ成り立つかを検査する。ロールの照合（下の節）を通った後に行う。

- **権限の再検査**: 宣言時に SQL-40 の検査（`sql::privilege_gate` の `read` による参照先の収集と `check`）へ渡した要求
  （relation のキー〔裸の名前、または SCHEMA 配下の内部キー `#<schema_id>.<name>`〕・要求した列・必要な権限）をカーソルに
  記録しておき、同じ判定をもう一度行う。relation は作成ごとの内部 ID を持たず、権限の判定もキーで引く（「現状」の表）。
  同じキーでの作り直しの検知は、下の「定義の再検査」の作成ごとの識別子が受け持つ。判定は宣言時と同じ関数を
  通すので、ロールのメンバーシップによる継承、スキーマの `USAGE`、列単位の付与、所有者の変更も宣言時と同じ規則で反映される。
  権限について relation ごとの変更回数のような別の仕組みは作らない（権限に効く依存を漏れなく数え上げる必要が無くなる）
- **切替先ロールの再検査**: `current_role_id` が `session_role_id` と異なる（`SET ROLE` 中の）場合は、`session_role_id` が
  `current_role_id` へ引き続き切り替えられることも、`SET ROLE` の認可（`role_ddl::execute_set_role` の認可の段）と同じ判定で
  再検査する。メンバーシップが取り消されていれば、切替先ロールに `SELECT` 権限が残っていても固定文言の `42501` で閉じる
  （ロール ID の照合と ACL の再検査だけでは、切り替える資格の失効を検知できないため）
- **定義の再検査**（P0 の対応。オーナーが 2026-11-21 に決定）: 内側 SELECT が名指しした relation（ビューは展開前の名前）を
  起点に、展開に使った全 relation（入れ子のビュー・matview・終端の基底表）の定義の指紋を宣言時に記録し、照合のたびに計算し
  直して比べる。1 つでも違えば前提の崩れとしてカーソルを閉じる。`CREATE OR REPLACE VIEW` でビューの絞り込みを強めても、
  ビューの `SELECT` 権限と基底表のポリシーが同じなら、権限と可視性の再検査は通る。照合しないと、置換前の定義でだけ見えて
  いた行を返し続ける
  - 材料は既存のものを使い、第 2 の判定系を作らない（作成ごとの識別子だけは新設する。次の項）。閉包の本体は 1 つで、辿る範囲だけを
    `catalog::privilege::IdentityScope` で切り替える（Issue #3574）。カーソルの指紋の入口は
    `relation_definition_fingerprint_in_txn`（版・実表の定義を添える）で、その材料の閉包を `IdentityScope::HeldCursor` の
    `held_cursor_definition_identity_in_txn` で取る（`ReadSource` を取るので宣言と同じ読み取り源で取れる）。ビューは
    `base_relation` と、作成時と同じ構造検証が返す本文の参照の和集合を、matview は `MaterializedViewDef::base_relations` と
    本文の参照の和集合を、それぞれ再帰的に辿る（入れ子の matview・ビューを経て基底表まで届く）。到達した表は `RelationIdentity::TableSchema`、すなわち `CATALOG_TABLE` の格納バイト列
    （`replace_fingerprint` が表について使う材料と同じ）で表すので、基底表の `ALTER TABLE` も 1 つの関数で検知する。不在は
    `RelationIdentity::Missing`。件数（`MAX_IDENTITY_RELATIONS`）・バイト（`MAX_IDENTITY_BYTES`）の上限と重複の打ち切りは
    portal と共通で、超過は `54000`。閉包が `CorruptSchema` で拒否するのは、依存先を列挙できない定義だけ（復号・字句解析・構造検証に
    失敗する本文、読めない定義、依存関係の循環）。閉包はカタログ照会（`TableLookup`）をせず（例外なし。本文の構造検証と参照名の抽出がカタログに依存しない）、表定義は復号・列の束縛をせず `CATALOG_TABLE` の格納バイト列として読んで材料にする。構造検証が LATERAL の保留（左側の列の束縛が要る相関 `LATERAL`・`unnest`）を返す通常ビュー本文は、左側の列の束縛だけを依存先の列挙用のモード（`DependenciesOnly`。列集合を引けない左側 relation への参照を書かれた綴りのまま束縛し、実行形は組まない）へ切り離し、作成時と同じパーサー（派生表ゲート・許可形状の検査）で本文全体を解析して依存先を列挙する。入口はルックアップを受け取らず、カタログを読まない（作成後の `ADD COLUMN` で同名の列が増えても拒否しない）。外側の `LIMIT`（または集計）を持たないなど作成時の許可形状に通らない本文・構文が壊れた本文は、依存先を列挙できず `CorruptSchema` にする（非 LATERAL の JOIN 本文と同じ）。集計項目の `FILTER` 内の副問い合わせは、実行側（`sql::subquery`）が述語の用途ごとに内側の形を受理するかを決める純粋な判定（`inner_statement_shape_accepted`。単一表の走査と、スカラー比較の集計だけを受理）を、実行側と指紋の依存先の列挙が共有し、受理した形だけを列挙する。共有する検査は、ウィンドウ関数・投影位置のサブクエリ・`LIMIT 0`・値用途の投影列数（`SELECT *` を除く）・スカラー用途の集計項目数と、用途ごとの文の形（走査・集計）。ただし相関参照の可否・内側の表の有無・列の束縛と式の型・`SELECT *` の列数・`LIMIT` の上限（設定値）はカタログまたは設定値に依存するため、指紋（カタログを引かない）では判定しない。相関 `EXISTS`（実行時は `SELECT` が `42601`）・内側が不在の表（同 `42P01`）・式の型の不一致（同 `42804`）などは、指紋は作れて依存先を多めに集める（漏れにはならない）。`SELECT` のときは実行時のエラーになる。受理しない本文（JOIN・派生表・値のみ・`unnest`・内側の `GROUP BY`・`IN`／`EXISTS`／量化比較の内側の集計。作成は受理されるが `SELECT` は `42601` で失敗する）は、依存先を確定できないため固定エラー（`0A000`）で拒否する。これは意図的な拒否で、拒否する形は実行時の `SELECT` が `42601` で失敗する（宣言の内側の `SELECT` も、matview 経由の実体化も同じ `SELECT` で失敗する）ため、成功しうる宣言を指紋が拒否することはない。依存先の実在・別名・列数・`CHECK OPTION`・表定義の
    復号可否・依存先一覧と本文の食い違いといった意味の妥当性は見ない（不在は `Missing` として材料に入る）。
    **見逃しが出ない理由**: 材料は到達した全 relation の格納バイト列全体と版で、宣言後の変更（定義の置換・基底表の変更・基底の
    `DROP`〔`Missing` への変化〕）はバイト列か版の差として現れる。意味の妥当性は宣言時の `SELECT` が同じスナップショットで確かめて
    おり、matview の下のビューの本文は `DECLARE` では評価されない（matview は保存済みの行を読む）。照合時は宣言時と同じ関数で指紋を
    取り直して比べるだけで、意味の再判定をしない。#3340 の呼び出し元は、閉包の `Err` と指紋の不一致のどちらも `55000` とカーソル閉鎖に
    結び付ける。**対象外**: 保存済み定義の意味的な破損の検出は閉包の責務ではない。コード上、`CATALOG_TABLE` を書くのは `catalog.rs` の
    DDL の経路だけで、行の書き込みの経路（`tenant.rs`）は触れない（行の書き込みで指紋が変わらないことは #3574 の `EngineCore`
    経由のテストで固定した。持ち越したカーソルでの E2E の固定は #3340）
  - **作成ごとの識別子（#3581 の版が受け持つ。#3340 の残作業は照合への結線）**: 閉包が保持する定義のバイト列（ビュー・matview の定義、表の格納バイト列）だけを比べると、参照先を `DROP` してから同じキー・
    同じ定義で作り直した場合に、消失も入れ替わりも検知できない。この穴は、作成時に新しい版を払い出して指紋に添える #3581 で塞いだ（下の「定義を元へ戻した場合」の項）。版を比べない場合は、新しい relation に同じ読み取り権限とポリシーが付いていれば、権限と
    可視性の再検査も通り、消えた relation から取った行を返し続ける（以下は版を比較しない場合の説明で、実装済みの指紋では作り直しで
    版が変わり不一致になるため、#3340 の結線後はカーソルを閉じる〔`55000`〕）。relation には作成ごとに変わる識別子が当初コードに無かった（「現状」の
    表）ため、次の形で新設し、指紋に含める（版の管理と指紋の取得は #3581 で実装済み）
    - 表・ビュー・matview の作成（`CREATE`・`CREATE TABLE AS`・`CREATE MATERIALIZED VIEW`・SCHEMA の要素としての作成を含む）の
      write txn の中で、既存の内部 ID の採番（`SCHEMA_ID_COUNTER_TABLE`・`POLICY_ID_COUNTER_TABLE` と同じ形の、1 行だけの単調
      カウンタ。再利用しない）から値を払い出し、relation のキーに対応づけて保存する。`DROP` で消し、同じキーで作り直せば必ず
      新しい値になる。名前の変更・`SET SCHEMA` はキーが変わるため、記録したキーが解決できなくなって閉じる。
      定義を書き換える DDL でも値を進める（下の「定義を元へ戻した場合」の項。Issue #3581）
    - 行の書き込みでは値を変えない（`table_generation` と違い、DML で進まない）
    - 導入前から在る relation は値を持たない。値なしは「識別子 0」として扱い、作り直した relation は 1 以上の値を持つため、
      導入前の relation の作り直しも検知できる。値の読み取りに失敗した場合は「変化なし」に倒さず、前提の崩れとして閉じる
  - **定義を元へ戻した場合（Issue #3581。採用。オーナーが 2026-11-23 に承認。版の管理と指紋の取得は #3581 で実装済み。持ち越しカーソルの `FETCH` での照合は #3340（PR #3591）で結線済み。ビヘイビアは WIRE-27 のポインタ）**: 宣言の後に
    `CREATE OR REPLACE VIEW` で定義を置き換え、次の `FETCH` までに元の定義へ戻すと、定義のバイト列も作成ごとの識別子も
    宣言時と同じになり、識別子を作成時にだけ更新する方式では上の照合は通る（ABA）。基底表の `ALTER TABLE` を戻した場合も、`CATALOG_TABLE` の格納バイト列が
    宣言時と同じに戻る。これを**検知する側（案 a）に倒す**。案 a を採用し、他の案は不採用とする。
    - 理由: fail-closed 側であり、宣言時の単一スナップショットで塞いだ「置換の後に定義を戻すと照合が通る」競合と同じ形の穴を、
      宣言後の時間軸でも塞ぐ。行集合は宣言時に確定済みなので、元へ戻した後に返す行は宣言時と同じである。それでも、前提が
      一度崩れた事実を見逃す挙動を意図して作らない（却下した案 b は「代替案」節）
    - 形: 作成ごとの識別子を、relation のキーごとの「定義の版」に広げる。全体で 1 つの単調カウンタ（1 始まり・`checked_add`・
      再利用しない）から払い出し、作成と、定義を書き換える DDL（`CREATE OR REPLACE VIEW`・各種 `ALTER TABLE`・`CATALOG_TABLE`
      を書き換える索引・制約の DDL・改名に伴う依存ビュー本文の書き換え）のたびに新しい値を保存する。同一内容の置換でも
      進める（単純で fail-closed）。`DROP` で行を消す。改名・`SET SCHEMA` は旧キーの行を消して新キーで払い出す
    - 進めないもの: 行の書き込み（`INSERT`・`UPDATE`・`DELETE`・`TRUNCATE`・`MERGE`・id 省略の採番）、matview の `REFRESH`
      （`REFRESH`・実体の書き込み・`WITH NO DATA` は定義の格納バイト列の `populated` のバイトだけを差し替え、再符号化しない。旧形式の列定義〔NOT NULL の VECTOR 列の旧フラグ〕を持つ matview でも指紋は変わらない）。権限の付与・剥奪・所有者・RLS と、別のカタログだけを更新する索引操作（`CREATE INDEX`・条件つき `CREATE UNIQUE INDEX`・matview の索引）は定義の格納バイト列と別の表にあり、指紋を変えない。条件の無い `CREATE UNIQUE INDEX` は表の定義（`CATALOG_TABLE`）を更新して版を進めるため、指紋が変わる（表の定義の変更として失効にする）
      （行の内容の変化であり定義の変化ではない）、他テナントの書き込み。他テナントの SCHEMA の DDL は別のキーなので、自テナントの
      relation の値は変わらない
    - 兼用: #3340 はこの版を作成ごとの識別子として兼用してよい（第 2 のカウンタを作らない）。最終的な可否は #3340 の実装で確定する。準備済み文の Bind の内側と、明示 Tx の `BEGIN` 時点と最新の比較も、この版を同じ形で使う（Issue #3576。`schema-tenant-namespace.md`「同じ名前の作り直し」）。いずれも portal の同一性の等価には版を加えない方針は変えない
    - 導入前の relation・読み取り失敗: 作成ごとの識別子と同じ規則にする。値なしは 0、読み取りの失敗は「変化なし」に倒さず
      前提の崩れとして閉じる
    - テナント境界: 値は利用者へ一切返さない（エラー文言・`EXPLAIN`・カタログ照会のいずれにも出さない）。カウンタは他テナントの
      DDL でも進むが、照合は自分が解決したキーの値だけを比べるため、他テナントの活動の有無は推せない
    - 実装の範囲: 版の払い出し・保存・削除・読み取りと、同一性に版を添えた指紋の取得
      （`privilege::relation_definition_fingerprint_in_txn`。版 1 つぶん 8 バイトを `MAX_IDENTITY_BYTES` へ算入し、超過・
      読み取りの失敗は `Err`）は Issue #3581 で実装し、ビューの置換と復元・基底表の `ALTER TABLE` と復元で指紋が食い違うことを
      engine の単体テストで固定した。`WITH HOLD` は現状 `0A000` で held 登録簿が無く、持ち越しカーソルの `FETCH` が存在しないため、
      戻した後の `FETCH` が `55000` で閉じることの結線と結合テストは #3340（held 登録簿・定義の再検査）の受け入れ条件として残す。
      既存の portal の同一性（`RelationIdentity`）の等価判定には版を加えない（索引・制約の DDL で既存 portal が新たに失効しないため）
  - 起点の名前は、`prepared_relation_identity_in_txn` と同じく `search_path::resolved_relation_ref_names` と解析が解決した
    名前の和にする。#1967 の portal の検査は権限を強制しないセッションで省くが、こちらは行集合の前提なので常に行う
  - **宣言時のスナップショット**: relation の解決、ビューの展開（`validate_declare_inner`）、権限と可視性の判定、定義の指紋の
    取得、行の生成は、**すべて 1 つの読み取り源**で行う（`merge_exec` が束縛と同じスナップショットから
    `view_write_fingerprint_in_read_txn` を取るのと同じ形）。`BEGIN` 時点のスナップショット・共有 write txn の経路は既にそうなる。
    確定状態を読む経路（`TxnReadSource::Committed`・Tx の外の `DECLARE`）は、現行は検証を `Storage` の照会（照会ごとの読み取り）
    で行い、行の生成で別に `begin_read_txn` を開く。#3340 では `DECLARE` の入口で読み取り Tx を 1 つ開き、検証
    （`ViewWriteSnapshot::over`）・判定・指紋・生成のすべてへ渡す。指紋を検証の前後どちらで取っても、別々の読み取りでは、
    取得の後に置換され別の定義で行が作られ、その後に定義が元へ戻ると照合が通る競合が残るため

  - `table_generation`（`bump_table_generation_in_txn`）は使わない。ビューの定義の変更では進まないため P0 の置換を見逃し、
    行の書き込みでは全テナント共通に進むため、自分の `DELETE` や他テナントの書き込みでもカーソルが閉じ、他テナントの
    書き込みの有無を観測できてしまう
  - 指紋の保持量は既存の上限（`MAX_IDENTITY_RELATIONS`・`MAX_IDENTITY_BYTES`）で抑え、超過は既存の `identity_lookup_error` と
    同じ `54000` で `DECLARE` を失敗させる（D8）。保持量は D5 の課金に含める
  - **一時表**: 一時表を含む `DECLARE` は現行どおり `0A000` で拒否し（「現状」の表）、`WITH HOLD` でも受理しない。一時表の定義は
    `SessionState` の一時カタログにあり、`ROLLBACK` で巻き戻るため、確定済みカタログの照合（上の材料）では変化を検知できない。
    一時表を受理する場合は、一時カタログの側の識別子を照合に足すことを前提とする（#3340 の範囲外。受理しないことを試験で
    固定する）。照合は記録したキーで行い、持ち越した後に同名の一時表を作っても照合先は永続の relation のまま変わらない
    （行は宣言時に永続の relation から確定済みで、一時表の行は混ざらない）
- **可視性の再検査**: 宣言時に内側 SELECT へ適用した行セキュリティの前提の指紋を記録し、同じ指紋を計算し直して比べる。
  指紋は参照した relation ごとに、利用者ポリシーを適用するかの判定（`sql::policy_applicability` の結果）とその入力
  （行セキュリティの `ENABLE`／`FORCE`、宣言したロールが所有者か、`BYPASSRLS` を持つか、`row_security` の値）、適用した
  利用者ポリシーの集合とその定義から作る。判定は宣言時と同じ `policy_applicability` を通す（第 2 の判定系を作らない）。
  所有者や `BYPASSRLS` で利用者ポリシーを外して宣言した後に、`FORCE` の設定・所有者の変更・`BYPASSRLS` の剥奪で外れなく
  なった場合も指紋が変わる。行を絞り直すことはしない（INSENSITIVE を保つ）
- **可視性の再検査の元に戻す変更と所有者の継承（#4503。この Issue の実装上の判断）**: 指紋に版 2 つと所有者の継承を足した。
  - **状態の版**: 行セキュリティの `ENABLE`／`FORCE` のビットが実際に変わるたびに進む。冪等な再指定では進めない。判定が `Skip` の表でも指紋に含める（`ENABLE` → `DISABLE` の往復を見逃さない）
  - **ポリシーの版**: 読み取りの可視性に効く変更（`SELECT`／`ALL` の作成・削除、`PERMISSIVE`／`RESTRICTIVE`・`USING`・`TO` の変更）で進む。`WITH CHECK` だけの変更・書き込み専用ポリシー・改名では進めない。判定が `Apply` の表だけ指紋に含める
  - 版は `(表のキー, テナント)` ごとに持ち、relation の版は流用しない（共有 `public` 表で他テナントの変更が自テナントのカーソルを閉じ、活動の有無が漏れるため）。`table_generation` も使わない。保持量は表ごとに固定 16 バイトで、既存の `MAX_IDENTITY_BYTES` に収める
  - 権限が変更回数の仕組みを持たないのに可視性だけ持つ理由: 版を進める書き込み元は、行セキュリティの状態の `ALTER TABLE` とポリシーの DDL に限られ、数え上げられる。作り直したポリシーは別の個体として扱う（relation の作り直しと同じ）
  - 受け入れる過剰な閉鎖: 判定が `Apply` の表で、他のロール向けの `SELECT`／`ALL` ポリシーを作成・削除・変更しても `55000` で閉じる（fail-closed 側）
  - 版を持たない間接の入力（ロールのメンバーシップによる `TO` の適用の可否・所有者の A → B → A・`USING` が参照する関数の定義）は、権限と同じく最終状態で照合する
  - 所有者の継承: `is_owner`（直接の所有者）は残し、`inherits_owner`（INHERIT の閉包で所有者に届くか。権限側の所有者の暗黙権限と同じ規則）を別の項目として足した。宣言時と再検査時で同じ読み取り源から 1 回の閉包を引く。ロールを外すと `55000` で閉じる
  - `decide` へは所有者を渡さないまま（読み取り側も常に偽）。所有者による免除を結線するときは、読み取り側と再検査の両方が `InheritedOwnership` を同じ読み取り源で使うこと
- **照合の基準**: どれも呼び出し元の Tx のスナップショットではなく、**照合の時点の確定済みカタログ**で行う
  （`BEGIN` 時点のスナップショットを読む明示 Tx の中でも、他の接続が確定させた `REVOKE`・ビューの置換を見逃さない）。
  呼び出し元の Tx が未 commit の権限・定義・ポリシーの変更を持つ場合は、その Tx の見え方でも判定し、両方を満たすときだけ
  通す（厳しい側に倒す）
  - **操作ごとに 1 つの読み取り源**: 確定済みカタログの読み取り Tx は、操作（`FETCH`／`MOVE`／Describe／中断 portal の再開）の入口で
    **1 回だけ**開き、定義・切替先ロール・権限・可視性の全段へ引数で渡す。段の内側で読み取り Tx を開かない。段ごとに別の読み取りを
    使うと、ビューの定義を狭める置換と `SELECT` の付与が同じ commit で確定したとき、定義の照合は commit 前、権限の判定は commit 後を読み、
    どの確定状態でも許されなかった組で照合が通って保持行を返す（P0）。確定状態ごとの結果は、`REVOKE` の確定後が `42501`、定義を
    狭める置換と付与が同じ commit で確定した後が `55000`（どちらもカーソルを閉じる）。呼び出し元の Tx が未 commit の変更を持つ
    場合は同じコアをその Tx の読み取り源でもう 1 回通す。照合できなかった場合（読み取りの失敗・上限超過）は「変化なし」に倒さず
    `55000` で閉じる。実装は `sql::cursor_recheck`（Issue #3573。結線は #3340）
- **テナントの範囲**: 判定は宣言したセッションのテナントの文脈で行う。ACL・利用者ポリシー・所有者はテナントごとに持つため、
  他テナントの `GRANT`／`REVOKE`・ポリシーの変更は判定の結果を変えない。定義の指紋は、宣言したセッションが解決した名前
  （`public` の共有の定義か、自テナントの SCHEMA の内部キー。[schema-tenant-namespace.md](schema-tenant-namespace.md)）から
  辿るため、他テナントの SCHEMA の定義の変更では変わらない。`public` の共有の定義の変更は全テナントに同じく見える DDL で、
  テナントごとの状態を表さない。行の書き込みでは指紋が変わらない。他テナントの DDL・書き込みの有無は、この経路から推せない
- **参照先が無い**: 記録した relation が `DROP` などで解決できない（同一性が `Missing` になる）場合は、前提が崩れたものとして
  扱う（「変化なし」に倒さない）。解決は権限の再検査より先に行い、解決できなければ `privilege_gate` を呼ばずに `55000` とする。既存の
  `privilege_gate::read`（`evaluate_in_txn`）は、解析時に実在を確かめた relation が消えていれば `undefined_table`（`42P01`）を
  返すが、持ち越したカーソルでは参照先の消失も前提の崩れとして `55000` に揃えるため、先に解決する
- **受容した観測の差（オーナーの決定、2026-11-25）**: 内部の判定と外部のエラーコードを分けて書く。
  - **内部の判定順とカーソルを閉じる条件（安全性）**: 定義 → 権限 → 可視性の順で照合し、どの段で失敗しても、行は返さずカーソルを
    閉じる。定義 → 権限の順は、記録した要求が定義の変更で古くなることへの対応（先に閉じる）に必要で、順を入れ替えると古い要求で
    権限を判定する。権限だけを先に判定するか定義の判定を省くと、置換の見逃し・古い要求での判定という P0 の穴を作る。この順は変えない
  - **外部のエラーコードの写像（エラー契約）**: 内部の失敗は `HeldCursorInvalidated` が持ち、`into_error` が固定文言の `42501`
    （権限の失効）と `55000`（前提の変化）へ写す。この 2 つを区別して返す判断をここで受容する。区別を残す理由は、`42501` が
    「このロールの権限が無い」、`55000` が「カーソルの前提そのものが変わった」という、利用者が取るべき対処（権限の付与を求める／
    `DECLARE` し直す）が異なる別の事象を表すことと、PostgreSQL の SQLSTATE の意味に沿うこと。この PR は写像を変えない
  - **`55000` は原因を特定しない**: `55000` は参照先の定義が変わった場合だけでなく、定義が同じでも次の場合に返る（実装は
    `HeldCursorInvalidated::PremiseChanged`）。確定済みの読み取り Tx を開けない・カタログの読み取りに失敗した・上限を超えた、
    切替先ロールの到達判定の探索が上限を超えた・権限の照合に必要な ACL を読めなかった（照合不能は「変化なし」に倒さず閉じる）、
    可視性の指紋が変わった、など。したがって `55000` だけでは、定義が変わったとは言えない
  - **受容した観測の差**: 定義の変更が応答の差を生むのは、次の条件がすべて重なるときに限る。(1) 権限を失ったロールが、(2) 同じ
    テナントの同じセッションで、(3) 宣言したロールのまま操作し、(4) 読み取りの失敗・上限超過・可視性の変化などの別の原因が無い。
    このとき定義が同じなら権限の段で `42501`、定義が変わっていれば定義の段で先に `55000` になる。この差から知れるのは「（他の原因が
    無いなら）参照先の定義が変わった事実」だけで、行の内容・他テナントの存在・定義の中身は漏れない（カーソルは宣言したロールだけが
    操作でき、他のロールは `34000` で区別されない）。受容の理由: 定義が変わったカーソルは、権限の有無によらずどの順でも閉じる
    （結果は常に拒否）。差を無くすには、写像を 1 種類に揃えるか判定順を変える必要がある。後者は上の P0 の穴を作り、前者は対処の
    違う 2 つの事象を区別できなくする
- **ビューの展開先の権限**: 再検査は、宣言時のゲートと同じ判定（`evaluate_in_txn`）を通すので、外側の文が直接名指した relation の権限と、その SCHEMA の `USAGE` に加えて、ビューの本文が読む表・ビューへの、その時点のビューの所有者の権限も判定する（Issue #4693。[privilege-check-paths.md](privilege-check-paths.md)「ビューの本文の権限」）。所有者が権限を失えば、利用者が権限を失ったときと同じ `42501` で閉じる。利用者自身に展開先の権限は求めない。展開先の SCHEMA の `USAGE` は、利用者にも所有者にも求めない（[role-privilege-model.md](role-privilege-model.md) の K11）
- **宣言時の行可視性のコンテキストと要求の記録（#3628 の判断。実装は #3591）**: カーソルは宣言時の `PolicyContext`（テナントと許可
  可視性）と、権限ゲートが ACL を引く主体だったか（`needs_acl_lookup`）を記録する。操作時の `PolicyContext`・主体が宣言時と
  一致しなければ、読み取り Tx を開く前に、ロールの不一致と同じ `34000` で拒否する（カーソルは残し、行は返さない。許可可視性が
  狭まった場合を含む）。宣言時に検査するもの・記録するもの・再検査するものは同じ集合で、名前解決・SCHEMA の `USAGE`・`SELECT` の検査はすべて宣言と同じ読み取り源で行い、通ったときだけ記録する（`USAGE` が無い SCHEMA の relation は、宣言そのものを `42501` で拒否する）。宣言時の権限の要求の記録は、ACL を引く主体では起点と解析が確認した名前のそれぞれに `SELECT` の要求を
  含むことを要し、欠けた記録は宣言時に拒否する（`REVOKE` 後も空の要求で再検査が通る経路を作らない）。SCHEMA の `USAGE` の再検査は、
  利用者が書いた名前（起点とゲートが評価したトークン由来の名前）から導き、ビューの展開先は含めない。この項は判定順を変えない
- **結果**: 権限の再検査が通らなければ固定文言の `42501`、参照先が解決できない・定義の指紋が一致しない・可視性の指紋が
  一致しなければ固定文言の `55000`（object_not_in_prerequisite_state。3 つは同じ文言で区別しない）を返し、**どれもそのカーソルを
  閉じる**（以後その名前は `34000`）。後退走査の拒否の `55000`（`cursor can only scan forward`）とは文言で区別し、そちらは
  カーソルを残す（D6）
- **定義の変化を `55000` にする理由**: 参照先の消失（`DROP`）と定義の置換は同じ同一性の照合で検出され、消失は上のとおり
  `55000` にしている。#1967 の portal の失効は `0A000`（PG17 の `cached plan must not change result type` に倣う）だが、portal は
  Bind し直せば回復するのに対し、カーソルは閉じて再 `DECLARE` が要る（オブジェクトが前提を満たさない状態で、`55000` の意味に
  当たる）。PG17 は持ち越したカーソルを定義の変更で失効させないため、揃える先の SQLSTATE は PG17 に無い（「PG17 との差」節）
- **判定順**: 名前とロールの照合（`34000`。閉じない）→ 記録した relation の解決と定義の照合（`55000`。閉じる）→ 切替先ロールと
  権限の再検査（`42501`。閉じる）→ 可視性の再検査（`55000`。閉じる）→ 既存の判定（未送信行の残る個体への操作の `55000`、
  後退走査の `55000`、`ALL` の `54000` など。閉じない）。定義が変わっていれば、記録した権限の要求（宣言時の展開から作った
  relation と列）自体が古いため、権限の判定より先に閉じる。他の拒否との順序は、優先順位の表（D2）の行に従う
- Tx 登録簿のカーソル（`WITH HOLD` の個体を含む。宣言した Tx の中）には掛けない（既存の契約。寿命が Tx の持続時間の上限以下のため）。
  COMMIT の時点では検査せず、持ち越した後の操作のたびに検査する。受け入れる残りの隙は、宣言した Tx の中で、別のセッションの
  `REVOKE` の後、その Tx の終わり（最長で持続時間の上限）まで読めることで、`WITHOUT HOLD` の既存の契約と同じであり、ロールの照合が
  held 登録簿だけに掛かることとも揃う（オーナーの決定、2026-12-13）
- 権限の変化が広げる方向（`GRANT` の追加など）なら、権限の再検査は通る。可視性の指紋はポリシーの追加・削除のどちらでも変わり、
  向きを区別せずに閉じる（fail-closed）

#### ロール（Q3 で案 A に決定）

- **各カーソルに宣言時の `current_role_id` と `session_role_id`（`SessionState` のアクセサ）を記録する**。持ち越したカーソルへの
  `FETCH`／`MOVE`／`CLOSE <name>`／Describe の時点で、現在の値がどちらか一方でも記録と一致しなければ、**不在と同じ `34000`
  の固定文言**で拒否する（`42501` にしないのは、カーソルの存在を知らせないため）。位置は変えず、カーソルは残す（中断 portal の再開を拒む場合だけは、保持行を捨てるため個体を閉じる。D6・D7）。元のロールへ
  戻れば（`RESET ROLE` など）再び使える。`CLOSE ALL` はロールに関わらず全て閉じる（D3）
- `SET SESSION AUTHORIZATION` は現状受理する経路が無く、`session_role_id` は認証層だけが束縛する。記録に含めておくのは、
  将来受理したときに照合を足し忘れないため
- 照合は held 登録簿のカーソルに掛ける。宣言した Tx の中のカーソル（Tx 登録簿）は、既存の契約どおり `DECLARE` 後のロール変更の
  影響を受けない（[role-privilege-model.md](role-privilege-model.md) §12。SQL-40）。宣言した Tx の中で `SET ROLE` してから
  COMMIT したカーソルは、宣言時のロールで記録しているため、持ち越した後は宣言時のロールに戻るまで `34000` になる
- 理由: Tx 内のカーソルが `DECLARE` 後のロール変更の影響を受けないのは、寿命が Tx の持続時間の上限（既定 20 秒）以下だからで、
  寿命に上限の無い持ち越しカーソルには同じ理屈が成り立たない。照合しないと、高いロールで確定した行を、`SET ROLE` で権限を
  落とした後も同じ接続で読み続けられる（ロールを利用者ごとに切り替えて 1 つの接続を共有する使い方で問題になる）
- 残る観測: 照合で隠れたカーソルと同じ名前の `DECLARE` は `22000`、隠れたカーソルの課金で上限に達すれば `54000` になり、
  名前の存在や保持量の多寡は同じ接続から推せる。行の中身は出ない。これも無くすなら下の案 B

| 案 | 権限を落とした後の読み取り | 隠れたカーソルの存在の観測 | 元のロールへ戻った後 | PG17 との互換 | 実装 |
| -- | -------------------------- | -------------------------- | -------------------- | ------------- | ---- |
| **A（採用。Q3）**: 宣言時のロールを記録し、不一致は `34000` | できない | 名前の衝突（`22000`）・上限（`54000`）から推せる | 使える | 差（PG17 は返す） | 記録 2 値と照合 1 か所 |
| B: `SET ROLE`／`RESET ROLE`（将来は `SET SESSION AUTHORIZATION` も）でロールが実際に変わったら held 登録簿を全て閉じる | できない | 推せない（閉じているため） | 使えない（閉じている） | 差（PG17 は残す） | ロール変更の経路ごとに閉じる処理。閉じるのは巻き戻らないため、後で `ROLLBACK` された `SET ROLE` でも閉じたまま |
| C: 見え方を変えない（PG17 どおり） | できる | — | 使える | 一致 | 追加なし |

### D5. 課金（本数・概算バイト）と常駐の見積り

- 1 本あたりの行数は、従来どおり `DECLARE` の時点で結果行数の上限の中に収まる（[limit-omitted-result-cap.md](limit-omitted-result-cap.md) D5）。
  持ち越しで行数は増えない
- **上限は Tx 登録簿と held 登録簿の合算**で、既存の 16 本・16 MiB をそのまま使う（新しい定数を作らない。
  合算にしないと、持ち越すたびに上限が実質 2 倍・3 倍になる）。`ensure_capacity_for_declare`（本数）と
  `remaining_bytes`（生成予算）は両方の登録簿の合計で判定する
- **課金に含めるもの**: カーソル 1 本の課金は、行集合の概算（`estimate_result_bytes`）に、D4 の再検査のための記録
  （定義の指紋〔relation のキー・作成ごとの識別子・定義のバイト列〕、権限の要求、可視性の指紋）の保持バイト数を足したものにする。
  指紋 1 本の大きさは `MAX_IDENTITY_BYTES`（定義のバイト列の合計 256 KiB）と `MAX_IDENTITY_RELATIONS`（1024 relation）で
  抑え、超過は `DECLARE` の `54000`。定義の版（D4）は relation ごとに固定 8 バイトで、`MAX_IDENTITY_BYTES` の合計と本項の課金に
  足す（最大 8 KiB。relation 数は `MAX_IDENTITY_RELATIONS` で抑える）。記録は行集合の生成より前に取るため、`remaining_bytes` から差し引いてから生成予算に渡す
  （記録だけで残容量を超えれば、行を生成せずに `54000`）
- **超過は `DECLARE` の時点の `54000`** とし、判定点と文言は既存と同じにする。行は `DECLARE` の時点で確定し課金済みなので、
  COMMIT 時に新しく課金するものは無い。このため **上限超過で COMMIT が失敗することも、COMMIT でカーソルが黙って閉じることも無い**
- 明示 Tx の中の `DECLARE` の `54000` は、既存の文の失敗と同じく Tx を `Failed`（巻き戻せる savepoint があれば
  `FailedRecoverable`）にする。これは COMMIT の判定とは別の、文の失敗の扱いで、同じ Tx を COMMIT まで進めるには
  `ROLLBACK TO SAVEPOINT` で `Active` へ戻す（D2 の表の `Failed` の中の `COMMIT` の行）
- **16 MiB は実メモリの厳密な上限ではない**: 課金は `estimate_result_bytes` の概算で、行ごとに `size_of::<ResultRow>()`、
  セルごとに `size_of::<Cell>()` と中身を数える（#4535。「実装記録（#4535）」）。確保単位・`Vec` の余剰容量・列メタデータ・
  アロケータの余白は含まない。`BIT` はテキスト展開後のビット数で課金するため、パック済みの常駐量より大きい。
  **#3340 の受け入れ条件で、代表的な列型の組み合わせについて、保持中の常駐量と応答の生成時のピークを分けて実測し、概算との
  係数を記録する**
  （実測と係数は下の「実測（#4411）」）
- 課金値の合計の上限は、接続あたり 16 MiB × 同時接続数（既定 64・ハード上限 256）で最大 4 GiB。これは課金値の上限であって
  常駐量の上限ではなく、常駐量とピークの見積りは実測の係数（補正後は「再計測（#4535）」）で行う。中断 portal の上限
  （`MAX_SUSPENDED_PORTAL_BYTES_PER_SESSION`）とは別枠のまま。一時表（[temp-table.md](temp-table.md) の総バイト数の上限）と
  同じく接続単位の上限で抑え、プロセス全体の上限は当面設けない。
  係数の実測後に Q2 で再判断する
  （再判断は 2026-12-22。#4502 ではプロセス全体の合計の上限を採るとしたが、同日 #4536 で改め、入れないと決定した。
  「決定」節の「合計の上限の再判断」）
- **時間**: 無通信の接続は `limits::READ_TIMEOUT`（既定 30 秒）で閉じられる。この値は `--read-timeout-secs` で最大 600 秒
  （`limits::MAX_READ_TIMEOUT_SECS`）まで延ばせるため、無通信のまま保持できる時間は設定次第で最大 10 分になる。
  要求を送り続ける接続では、カーソルをいつまでも保持できる（PG17 と同じ。Q2。保持時間の上限は設けないと 2026-12-22 に再判断した）
- **切断時の破棄（コードで確認）**: 接続ごとに `server::accept_loop_with_limiter`（`crates/wire-server/src/server.rs`）が
  `std::thread::spawn` でスレッドを起こし、`handshake::handle_connection_with_session_limits` を呼ぶ。`SessionState`
  （`let mut session`）と `SessionTransaction`（`let mut txn = engine.map(|e| e.new_session_transaction())`）は、この接続ハンドラ
  （`crates/wire-server/src/handshake.rs`）のローカル変数で、読み取りタイムアウトや切断で `Err` が返るとハンドラを抜けて drop される
  （同所のコメントは、未 commit の write txn の abort もこの drop に依ると明記している）。held 登録簿を `SessionTransaction` に
  置けば同じ drop で消える。コードを読んでの確認であり、#3340 の層 B テストで切断・タイムアウト後の解放を固定する

### D5 の実測（#4411）: 持ち越したカーソルの常駐量と応答の生成時のピーク

#### 測り方

- 手段: 手動ベンチ `crates/wire-server/benches/held_cursor_memory_bench.rs`（`--features bench-internals`・`harness = false`・CI へは配線しない）。
  Linux の `/proc/self/status` の `VmRSS`・`VmHWM` を読む。`FETCH` の前に `/proc/self/clear_refs` へ `5` を書いて `VmHWM` を現在の RSS へ戻す
  （戻ったと確認できなければ `unavailable` とし、数値を出さない）。依存の追加も `unsafe` も無い
- 経路: in-process のループバックサーバーへ生 TCP で接続し、簡易クエリで `BEGIN; DECLARE ... WITH HOLD ...; COMMIT` と
  `FETCH ALL FROM <name>` を流す（実運用と同じ wire の入口。応答は `ResponseBuffer` の 1 MiB ごとの flush を経る）。
  計測区間のクライアントは 64 KiB の再利用バッファで読み捨て、行ごとの確保をしない
- 1 データ点 = 新しいプロセス 1 つ。表の作成とデータの投入は別の投入プロセスで行って終了させ、投入の確保が計測プロセスの allocator へ残らないようにした
- 2 つを分けて測る
  - **保持中の常駐量**: 同じ宣言を 2 本持ち越し、1 本目の後の RSS を R1a、2 本目の後を R1b、`DECLARE` の前（小さな読み取りの後）を R0 とする。
    1 本目の増分 = R1a − R0、**定常の 1 本あたり = R1b − R1a**。1 本目は allocator の成長・一時領域の残り・redb のページキャッシュを含むので、
    係数は定常の値で読む
  - **応答の生成時のピーク**: R1b で `VmHWM` を戻し、`FETCH ALL FROM` の 1 本目を受信し終えた時点の `VmHWM` − R1b
- 課金値: 測定の後に、同じ宣言を in-process の txn 経路（wire と同じ `execute_sql_in_txn`）で 2 本行い、
  `SessionTransaction::cursor_charged_bytes`（`bench-internals` 限定・バイト合計だけを返す）の held 側を 2 で割る
- 子には `MALLOC_MMAP_THRESHOLD_=1048576` を渡す。渡さないと、認証の Argon2id の大きな確保が解放後に heap へ残り（約 20 MiB）、
  カーソルの確保がそこへ収まって定常の常駐量が過小に出た（`P1` で 1 MiB 未満）。この設定は本番の既定ではない
- 回数: 各プロファイル 5 回（`BENCH_HELD_CURSOR_ROUNDS`）の中央値。5 回の最小〜最大の幅は 1 MiB 未満（定常の常駐量は全プロファイルで 5 回とも同値）
- 環境: 12th Gen Intel Core i5-12400・Linux 7.0.0-48-generic・glibc 2.43 の malloc（システムの allocator）・rustc 1.100.0・release・2026-12-17。
  専有環境ではない（他の作業と同居）

#### プロファイルと選んだ理由

補正前の課金値の式（現 `estimate_cell_value_bytes`）は値の長さの概算で、`Cell` 1 個の大きさ（64 バイト）・`ResultRow`（40 バイト）・確保単位を含まない。
このため、係数が大きく振れると見込まれる軸（セル数が多く 1 セルが小さい／1 セルが大きい／パック済みの型）を代表させた。

| プロファイル | 内容 | 見込み |
| ------------ | ---- | ------ |
| P1 | `BIGINT`・`INTEGER`・`DOUBLE PRECISION`・`TIMESTAMP` 各 4 列（`id` と合わせて 17 列） | セルが小さく、係数は大きい |
| P2 | 短い `TEXT`（13 文字）8 列 | 同上（`String` の確保が加わる） |
| P3 | 1 KiB の `TEXT` 1 列 | 中身が支配的で 1 に近い（対照） |
| P4 | `BIT(4096)` 1 列 | 概算はビット数、実体はパック済みで 1 未満 |
| P5 | `NULL` ばかり（201 列のうち 1 列だけ値を持つ） | セルが `Cell` 1 個分を占め、概算は 1 バイト。**最悪の係数の候補** |
| P6 | `VECTOR(128)` | 本 DB の主用途。1 に近い |

行数は「宣言が `54000` にならない範囲」で選んだ。`DECLARE` の内側の `SELECT` は、課金値とは別に行ごとの構造体の大きさ
（列数 × 64 バイト + 40 バイト）と中身を 16 MiB の残りに対して数えるため（`sql/scan.rs` の `per_row_struct_bytes`）、
セルが小さく列の多いプロファイルは課金値が 16 MiB に届く前に拒否される。結果の行数の上限は `ResultLimits::new(100_000)` に引き上げて測った（既定は 10,000）。

#### 結果

係数 = 実測 ÷ 課金値（1 本あたり）。MiB は 2^20 バイト。

| プロファイル | 行数 | 列数 | 課金値 | 構造体の下限 | 定常の常駐量 | 係数 | 1 本目の増分 | 係数 | ピーク増分 | 係数 |
| ------------ | ---: | ---: | -----: | -----------: | -----------: | ---: | -----------: | ---: | ---------: | ---: |
| P1 固定長の数値 | 6,500 | 17 | 0.95 | 6.99 | 7.11 | 7.52 | 9.18 | 9.71 | 8.58 | 9.08 |
| P2 短い文字列 | 10,000 | 9 | 1.83 | 5.87 | 8.48 | 4.62 | 11.39 | 6.21 | 9.82 | 5.36 |
| P3 長い文字列 | 6,000 | 2 | 6.04 | 0.96 | 7.01 | 1.16 | 16.12 | 2.67 | 8.57 | 1.42 |
| P4 `BIT(4096)` | 1,750 | 2 | 6.89 | 0.28 | 1.20 | 0.17 | 3.15 | 0.46 | 2.84 | 0.41 |
| P5 `NULL` 主体 | 600 | 201 | 0.16 | 7.38 | 7.46 | 47.75 | 8.60 | 55.00 | 7.64 | 48.85 |
| P6 `VECTOR(128)` | 11,000 | 2 | 5.71 | 1.76 | 7.47 | 1.31 | 14.77 | 2.59 | 8.95 | 1.57 |

- 構造体の下限 = 行数 ×（`size_of::<ResultRow>()` + 列数 × `size_of::<Cell>()`）。中身（文字列・ベクトル・パック済みのビット）は含まない。
  定常の常駐量は「構造体の下限 + 中身」と P1・P3・P5・P6 で 0.1〜0.2 MiB 以内に合う（P3 は 0.96 + 課金値の中身 ≒ 7.0）。実測が構造から読めることの確認に使った
- ピーク増分は、定常の常駐量の 1.0〜1.2 倍（`FETCH` が行を複製するため）。P4 だけは 2.4 倍で、パック済みのビットを `FETCH` がテキストへ展開するため。wire のエンコードの上乗せは 1 MiB の応答バッファの範囲に収まる
- 同じ表の最悪側を 16 本まで広げた点（P5 の 900 行 × 16 本、5 回）: 課金値は 1 本 0.22 MiB（合計 3.6 MiB。接続の上限 16 MiB の 22%）、
  持ち越した後の増分は 179 MiB（R0 → 16 本目の後）、定常の 1 本あたり 11.15 MiB（係数 50.1）、`FETCH ALL` のピーク増分は 11.5 MiB

#### 読み取れること

- 課金値の係数は列型で 0.17〜50 に振れる。1 未満はパック済みの型（`BIT`）だけで、セルが小さく列の多い行は 5〜50 倍になる。
  中身が支配的な行（長い文字列・ベクトル）は 1.2〜1.3 倍
- 上限の側が課金値でなく生成予算で決まる: 係数が大きい行でも、1 本の `DECLARE` の構造体は生成予算（16 MiB から保持中の課金値を引いた残り）で止まる。
  ただし生成予算は**保持中の課金値**しか引かないので、課金値が小さい行（P5）は 16 本とも 16 MiB 近くを使える。**接続あたりの常駐量は
  課金値の 16 MiB でなく、最悪で 16 本 × 約 16 MiB ≒ 250 MiB 前後**になりうる（上の 179 MiB は 1 本 11 MiB の点の実測で、250 MiB は 16 MiB 近くまで寄せた場合の外挿。未実測）
- 1 本目の増分は定常より大きい（P3 で 16.1 対 7.0）。allocator が一時領域を保持するため。他の接続の確保に再利用される余地があるが、RSS としては見える

#### 限界

- RSS はページ粒度（4 KiB）で、allocator の保持・断片化を含む。確保バイトの厳密な計測ではない。カウンティング allocator は `unsafe` が要るため採らなかった（要承認）
- 定常の常駐量は 1 接続・1 スレッドの値。複数接続の arena の断片化は測っていない（扱いはこの節の末尾）
- 1 本目の増分には redb のページキャッシュが混ざる。`BENCH_HELD_CURSOR_WARMUP=count`（表全体を走査する集計を先に流す）は、走査の一時領域が残って
  後の確保に再利用され、常駐量が過小に出たので既定にしなかった
- 中断 portal の保持行（`MAX_SUSPENDED_PORTAL_BYTES_PER_SESSION`）は別枠の予算なので測っていない
- 課金値を 16 MiB 近くまで寄せた点は P3・P4・P6 の 2 本合計だけ（12〜14 MiB）。P1・P2・P5 は生成予算が先に効くため 16 MiB に届かない（上の読み取り）
- 手元の 1 環境の値で、`MALLOC_MMAP_THRESHOLD_` を渡した設定。本番の allocator の状態（認証後の保持など）では、常駐量はこれより小さく出うる
- 未実施の 2 項目（課金値を 16 MiB 近くまで寄せた行・複数接続の arena の断片化）は、#4502 では測らない。課金式の補正の Issue（#4535）で、
  補正後の式の検証として測る。補正で課金値と常駐量の関係が変わるため、補正前の式で測っても決定に効かない
  （下の「再計測（#4535）」で測った）

#### 再計測（#4535）: 課金式の補正後

上の #4411 の表は補正前の式の値。補正後の式で同じベンチを測り直した。

- 環境: 12th Gen Intel Core i5-12400・Linux 7.0.0-48-generic・glibc 2.43 の malloc・rustc 1.100.0・release・2026-12-22。
  専有環境ではない（他の作業と同居）。`MALLOC_MMAP_THRESHOLD_` の扱いと 5 回の中央値は #4411 と同じ
- MiB は 2^20 バイト。係数 = 実測 ÷ 課金値

| プロファイル | 行数 | 課金値 | 定常の常駐量 | 係数（#4411 → 今回） | 1 本目の増分 | 係数 | ピーク増分 | 係数 |
| ------------ | ---: | -----: | -----------: | -------------------: | -----------: | ---: | ---------: | ---: |
| P1 固定長の数値 | 6,500 | 7.00 | 7.11 | 7.52 → 1.02 | 9.49 | 1.36 | 8.58 | 1.23 |
| P2 短い文字列 | 10,000 | 6.87 | 8.48 | 4.62 → 1.23 | 11.64 | 1.69 | 9.75 | 1.42 |
| P3 長い文字列 | 6,000 | 6.82 | 7.01 | 1.16 → 1.03 | 16.43 | 2.41 | 8.50 | 1.25 |
| P4 `BIT(4096)` | 1,750 | 7.12 | 1.20 | 0.17 → 0.17 | 3.40 | 0.48 | 2.72 | 0.38 |
| P5 `NULL` 主体 | 600 | 7.41 | 7.46 | 47.75 → 1.01 | 8.85 | 1.19 | 7.57 | 1.02 |
| P6 `VECTOR(128)` | 11,000 | 7.13 | 7.48 | 1.31 → 1.05 | 15.09 | 2.11 | 8.94 | 1.25 |

課金値を 16 MiB の手前まで寄せた点（2 本の合計が約 15.9 MiB。`BENCH_HELD_CURSOR_ROWS`）:

| プロファイル | 行数 | 課金値（1 本） | 定常の常駐量 | 係数 | ピーク増分 | 係数 |
| ------------ | ---: | -------------: | -----------: | ---: | ---------: | ---: |
| P1 | 7,400 | 7.96 | 8.09 | 1.02 | 9.57 | 1.20 |
| P3 | 7,000 | 7.96 | 8.18 | 1.03 | 10.05 | 1.26 |
| P5 | 645 | 7.96 | 8.02 | 1.01 | 8.26 | 1.04 |
| P6 | 12,300 | 7.98 | 8.36 | 1.05 | 9.80 | 1.23 |

16 本まで広げた点（P5）:

- #4411 の 900 行 × 16 本は、2 本目の `DECLARE` が生成中に `54000`（`scan result exceeds capacity`）になり、持ち越せない
- 75 行 × 16 本（課金値は 1 本 0.95・合計 15.15）: 定常の 1 本あたり 0.97（係数 1.03）、R0 から 16 本目の後までの増分は約 16.9
  （#4411 の 900 行の点は 179）、`FETCH ALL` のピーク増分は 0.93

複数接続（`BENCH_HELD_CURSOR_CONNECTIONS`。各接続が既定の行数で 2 本ずつ持ち越す。値は接続あたりの RSS 増分。括弧内は課金値に対する係数）:

| プロファイル | 課金値（接続あたり） | 2 接続 | 4 接続 | 16 接続 |
| ------------ | -------------------: | -----: | -----: | ------: |
| P1 | 13.99 | 15.43（1.10） | 14.86（1.06） | 14.40（1.03） |
| P2 | 13.74 | 18.59（1.35） | 17.81（1.30） | 17.20（1.25） |
| P3 | 13.64 | 18.75（1.37） | 16.40（1.20） | 14.65（1.07） |
| P4 | 14.24 | 3.57（0.25） | 2.97（0.21） | 2.56（0.18） |
| P5 | 14.82 | 15.76（1.06） | 15.41（1.04） | 15.16（1.02） |
| P6 | 14.27 | 18.74（1.31） | 16.88（1.18） | 15.46（1.08） |

読み取れること:

- パック済みの `BIT` を除き、定常の常駐量は課金値の 1.0〜1.25 倍になった。短い文字列が大きいのは、`String` ごとの確保単位を数えないため
- 接続あたりの RSS 増分は各接続の allocator の成長を含み、2 接続で最大 1.37 倍だった。接続を増やすと係数は下がった（測った 16 接続までで、arena の断片化で増える傾向は出ていない）
- `NULL` 主体の行を 16 本持つ場合の常駐量は、接続あたりの課金値の上限とほぼ同じ大きさに収まる
- 1 本目の増分（allocator の成長を含む）と応答の生成時のピークは、課金値とは別に上乗せされる

限界は #4411 と同じ（RSS のページ粒度・1 環境・`MALLOC_MMAP_THRESHOLD_` を渡した設定）。17 接続以上は測っていない。

### Q2 の再判断の材料（#4411。2026-12-22 に再判断済み）

Q2（保持時間・プロセス全体の常駐量の上限）の再判断の材料。#4411 の時点の実測と選択肢を置く。採否は「決定」節の「Q2 の再判断」に記録した。

| 項目 | 値 |
| ---- | -- |
| 課金値の上限（全接続） | 16 MiB × 64 = 1 GiB（既定）、16 MiB × 256 = 4 GiB（ハード上限） |
| 課金値の係数（定常） | 0.17（`BIT`）〜 1.2（長い文字列）〜 7.5（固定長の数値）〜 50（`NULL` 主体） |
| 接続あたりの常駐量（実測） | 代表的な行（係数 1.2〜1.3）で 20 MiB 前後、`NULL` 主体の 16 本で 179 MiB |
| 接続あたりの常駐量（最悪の外挿） | 16 本 × 約 16 MiB ≒ 250 MiB 前後（課金値は 4 MiB 未満のまま） |
| プロセス全体の常駐量（外挿） | 250 MiB × 64 ≒ 16 GiB（既定の同時接続）、× 256 ≒ 64 GiB（ハード上限）。接続数 × 接続あたりの掛け算で、同時に最悪の行を持つ接続がそろった場合 |
| 応答の生成時のピーク | 1 本の `FETCH ALL` で定常の常駐量の 1.0〜1.2 倍（`BIT` は 2.4 倍。最大で約 12 MiB）。同時に `FETCH ALL` する接続数に比例 |

- 課金値の上限（1〜4 GiB）は、常駐量の上限として使えない。係数が最大で約 50 倍になりうるうえ、生成予算が保持中の課金値しか引かないため、
  課金値が小さい行は 16 本とも大きく持てる
- 選択肢（Q2 の「決定」節の候補に加えて、実測から出た 1 件を足す）
  1. 上限を設けない（現状）。接続数の上限だけで抑える。最悪の外挿が数十 GiB になるため、メモリの小さい環境では OOM になりうる
  2. 持ち越したカーソルの無操作の時間の上限。保持時間は抑えるが、要求を送り続ける接続の常駐量は抑えられず、上の最悪値は変わらない
  3. プロセス全体の合計の上限（超過は `DECLARE` の `54000`）。常駐量の見積り（課金値でなく構造体を含む値）で数える必要がある
  4. 課金式の補正（実測から出た選択肢）。`estimate_cell_bytes` が 1 セルあたり `size_of::<Cell>()` 以上を課金するようにすれば、
     接続あたり 16 MiB が常駐量の上限にほぼ一致し（係数が 1 前後になる）、3 の合計の上限も課金値のままで足りる。
     既存の課金値の上限（16 MiB）の意味が変わり、`DECLARE` が拒否される行数が減る点は互換性の判断が要る
- 実測から見た推奨（#4411 の時点の案）: 1 だけでは足りない。4 を先に入れて課金値を常駐量に近づけ、そのうえで 3 を課金値の合計で設けるのが、
  追加の見積りの式を持たずに済む。2 は 3 の代わりにならない。
- 採否（オーナーの決定、2026-12-22）: 1 は採らない。2 は設けない。3 と 4 は採り、4 を先に入れる（実装は 4 が #4535、3 が #4536）。
  理由は「決定」節の「Q2 の再判断」
  （2026-12-22 に #4536 で改め、3 は採らない。「決定」節の「合計の上限の再判断」）

### D6. 失敗した取得の扱い

持ち越したカーソルの `FETCH`／`MOVE` の失敗と、応答を届けられない場合を次のように扱う。

- 以下の応答の順序は D2 の「FETCH／MOVE／CLOSE の応答の優先順位」に従う（行番号で参照する）
- **位置を動かす前の拒否**（優先順位の行 3・5・7。`34000`・未送信行の残る個体への操作の `55000`・後退走査の `55000`・`ALL` の `54000`・構文と件数の
  `42601`／`22000`）: 位置は変わらないので、
  カーソルは使える状態で残す。Tx 内カーソルの `ROLLBACK TO` 後の扱い（[sql-cursor.md](sql-cursor.md) 「PG17 との意図した差」の
  最終行）と同じ既存の契約に揃えたものである。後退走査の `55000` は PG17 との差である（PG17 はそのカーソルを以後使えなくする。#4559 の実測）。
  未送信行の残る個体への操作の PG17 との比較は「PG17 との差」の表を参照
- **再検査による閉鎖**（行 6。D4 の `42501` と、定義・可視性の前提の崩れの `55000`）: 位置を動かす前に判定するが、カーソルを閉じる。同じ `55000` でも
  後退走査の拒否とは文言と扱いが違う
- **応答を届けられない場合は、その応答を作った個体を閉じる**（行 8）: 現行の `CursorRegistry::fetch` は送出の確定を待たずに位置を進め、
  応答が届かなければ Tx が `Failed` になるか接続が切れて登録簿ごと消えることを前提にしている。持ち越したカーソルは Tx と一緒に
  消えないため、位置だけ進んで応答（行・`MOVE n`）が届かないと、次の `FETCH` が未受信の行を飛ばす。そこで、位置を進めた操作の
  応答を送らずに捨てる経路では、**束縛した `cursor_id` の個体だけ**を閉じる（以後 `34000`。名前ではなく id で閉じ、同名の別個体に
  影響させない）。位置を戻す案は、エンジンの位置の巻き戻しを wire 層から呼ぶ経路を新たに作るため採らない。対象の経路は次のとおり
  - wire 層の応答の生成・送出の失敗（中断 portal のバイト上限の `54000` など）
  - 暗黙 Tx の最後の文（`simple_query::run_statement_as` の `ImplicitFinal`）が持ち越したカーソルへの `FETCH`／`MOVE` で、その後の
    `commit_implicit` が失敗した場合。`ImplicitFinal` は文の実行の後、結果を返す前に commit する
  - 同じく `ImplicitFinal` の commit は成功したが、同期確認の失敗などで成功の応答が `state=may_be_committed` のエラーへ差し替わった場合
  - 中断（`Suspended`）した `FETCH` portal の保持行を送らずに捨てる場合（D7）。**不変条件**: `PortalState::Suspended` の保持行を
    手放す遷移（`PortalState::Failed` などへの状態の上書きと、portal の削除・置換の両方）は、先に束縛した `cursor_id` を回収し、
    その個体を閉じるよう engine へ求める。#3340 ではこれを `PortalStore` の側の 1 か所に集め、経路ごとの書き忘れを作らない。
    main の時点で当たる経路は次のとおりで、経路を足すときも同じ 1 か所を通す
    - `handle_execute` の先行判定: Tx が `Failed` のとき、免除されない portal を `PortalState::Failed` へ倒して `25P02` を返す
      （再開時の束縛の照合より前に行われる）
    - 再開時の束縛の照合の失敗で `PortalState::Failed` にする
    - `handle_sync` の `PortalStore::clear_all`（`Idle`・`Failed`・世代不明の Sync）と、明示 Tx 中の Sync の
      `retain_named_for_generation`（無名 portal と、Bind 時の世代が違う portal を落とす）
    - メッセージごとの先頭の `purge_expired_portals`（`discard_retained_outside_generation`。Tx の終了後の失効）
    - Close(Portal) の `PortalStore::remove` と、Close(Statement) の `remove_all_for_statement`
    - 新しい Bind による無名 portal の置換（`PortalStore::insert`。名前付き portal の同名の Bind は `DuplicateName` で拒否され、
      置き換わらない）と、簡易クエリの前の無名 portal の破棄（`discard_unnamed_for_simple_query` の `remove_anonymous`）

    前の Tx から持ち越した個体は、後の Tx が `Failed` になっても `ROLLBACK` しても残る（D2）。閉鎖を省くと、`ROLLBACK` の後の
    `FETCH` が未受信の行を飛ばす（または未送信行の印が残って取得を拒否され続ける）。このため閉鎖は Tx の状態に関わらず効かせる
    （`Failed` の中でも held 登録簿から外し、後の `ROLLBACK` で戻らない。`FailedRecoverable` の Tx 登録簿にある `WITH HOLD` の
    個体も閉じる）
- **応答を届け終えた操作は対象外**: 暗黙 Tx の途中の文（`ImplicitIntermediate`）は後続の文や commit より先に結果を送るため、
  その後に commit が失敗しても、その `FETCH`／`MOVE` で動いたカーソルは閉じない（D2 のとおり残る）。明示 Tx の中の `FETCH` も
  文ごとに応答を返してから `COMMIT` を受けるため、`COMMIT` の失敗では閉じない
- **閉鎖の対象は `WITH HOLD` の個体全体**: 上の閉鎖は held 登録簿の個体に加え、Tx 登録簿にある `WITH HOLD` の個体にも掛ける。
  宣言した Tx の中で中断した `FETCH` portal を捨ててから `COMMIT` すると、未送信行の分まで進んだ位置が D2 で持ち越されるため。
  `WITHOUT HOLD` の個体は Tx と一緒に消えるので、従来どおり扱う。この閉鎖の対象（`WITH HOLD` の個体全体）は、D4 の再検査の対象（held 登録簿の個体だけ）とは別の規則である
- **`ROLLBACK TO` で Tx が続く場合は `WITHOUT HOLD` も閉じる（Issue #4504）**: 応答を届けられなかった取得（位置を進めた後の失敗）が動かした個体と、
  失敗中の Tx（`FailedRecoverable` を含む）で保持行を未送信のまま捨てた portal が束縛した個体は、hold を問わず閉じる。`ROLLBACK TO` で Tx が続くと
  `WITHOUT HOLD` の個体も残り、位置だけが進んだまま再利用されて行を飛ばすため。以後は `34000`。`Active` の間にクライアントが自分から捨てる経路
  （Close(Portal)・無名 portal の置換・簡易クエリの前の破棄）は従来どおり `WITHOUT HOLD` を閉じない。位置を動かす前の拒否は個体を使い続けられる。
  応答を届けられなかった取得の閉鎖は、簡易クエリと拡張クエリが同じ `close_moved` を使う（#4558）
- **未送信行の残る個体への別の操作は拒否する（採用。オーナーが 2026-11-21 に承認）**: `WITH HOLD` の個体に束縛した中断 portal が
  保持行を残している間は、同じ個体への別の `FETCH`／`MOVE`（別 portal・簡易クエリを含む）を、後退走査の拒否とは別の固定文言の
  `55000` で拒否し、位置を変えない。中断 portal を捨てた後の個体は上の規則で閉じるため、後続の取得が未送信の範囲を飛ばした
  結果を返すことは無い。`CLOSE <name>`・`CLOSE ALL` は拒否せず個体を閉じ、中断 portal の再開は `cursor_id` の照合（D7）で拒否する
- **簡易クエリと無名 portal の順序**: `55000` で拒否するのは、操作の時点で残っている portal が保持行を持つ場合に限る。簡易クエリは
  文を実行する前に無名 portal を捨てる（`handshake` の `'Q'` の処理が、文の内容に関わらず `discard_unnamed_for_simple_query` を
  呼ぶ）ため、無名 portal の保持行は簡易クエリの `FETCH`／`MOVE` の時点で既に捨てられ、個体は上の規則で閉じている。したがって
  無名 portal の中断の後の簡易クエリの `FETCH`／`MOVE` は `34000`（閉じた後の不在）になり、`55000` になるのは名前付き portal が
  保持行を残している場合だけになる（`FETCH` 以外の簡易クエリでも、無名 portal の破棄で同じく閉じる）。破棄 → 閉鎖 → 文の実行の
  順序は、既存の `'Q'` の処理のまま変えない
- 接続が切れる場合は従来どおり登録簿ごと消える

### D7. wire 層（拡張クエリ・Describe・状態バイト）

- **portal 束縛**: 持ち越したカーソルの `FETCH` から作った portal も、中断（`Suspended`）からの再開時に照合する。
  `CursorBinding` の世代を `Option<u64>` として束縛時の `active_generation()` をそのまま記録し、再開時は
  「世代が束縛時と一致し、かつ `cursor_id` が一致する」ときだけ送出する。`Idle` で作った portal は世代が `None` 同士で
  一致するため、`CLOSE`・同名の再宣言は `cursor_id`（D1 で接続単位に一意）で弾く。現行は `Idle` では束縛を作らない
  （`active_generation()` が `None` なので束縛が `None` になり、照合の対象外になる）ため、#3340 でこの穴を塞ぐ。
  D4 のロールの照合と再検査も再開時に行う。再開を拒む場合は保持行を送らずに捨てるので、ロールの不一致（`34000`）でも、
  束縛した個体を閉じる（D6。保持行を捨てたまま残すと、`RESET ROLE` の後の `FETCH` が未送信の行を飛ばすため）
- **最初の Execute の照合（Issue #3575）**: `FETCH` の portal は、Bind で列を求めた時点の個体と世代を記録する
  （`Fetch` 以外は `None`）。最初の Execute（`Ready`）でも、エンジンで `FETCH` を実行して位置を動かす前に照合する。
  不一致（`CLOSE` ＋ 同名・同じ結果列の再宣言、Tx の張り直し、`FETCH` なのに記録が無い場合）は `34000` で、portal を `Failed`
  にして Tx を中断し、位置は動かさない。判定順は個体の照合が先で、ロールの照合・権限の再検査はその後。持ち越したカーソルは、
  #3340 で世代を `Option<u64>` にした後、同じ照合で扱う
- portal 自体の寿命は変えない。portal は PG17 と同じく保持の対象ではなく、Tx の終了・Sync で既存の規則どおり破棄する
  （`purge_expired_portals`）。持ち越すのはカーソルの行集合と位置だけ。持ち越したカーソルに束縛した中断 portal を、保持行を
  残したまま破棄・置換・`Failed` へ上書きする場合（D6 の不変条件の各経路。`Failed` の Tx での Execute と Sync を含む）は、
  束縛した個体を閉じる（D6）
- **応答の失敗**: D6 の「応答を届けられない場合」の各経路で、wire 層は束縛した `cursor_id` のカーソルを閉じるよう engine へ求める
  （名前ではなく id で閉じ、同名の別個体を閉じない）。簡易クエリ・拡張クエリの両方の経路が対象
- **Describe(Statement)**: `describe_parsed_in_txn` の `FETCH` の結果列は、Tx 登録簿の次に held 登録簿を引く。`Idle` でも返す
  （D4 の照合を通す）。失敗済みの Tx では `25P02` で拒否する（D2 の「決定（Describe(Statement)）」。オーナーの決定、2026-12-22）
- **Describe(Portal)**: 現行の `handle_describe_body` は、Portal を指定されるとエンジンへ問い合わせずに Bind 時の
  `portal.columns` を返す。このままでは `SET ROLE`・`REVOKE`・ビューの置換の後も列情報が返り、失効したカーソルも閉じない。
  #3340 では次のようにする
  - `FETCH` の portal は、Bind で列を作る時点で引いたカーソルの個体（`cursor_id`）と世代を記録する（現行は Execute の成功時にだけ
    `CursorBinding` を作り、Bind 時は `cursor_binding: None`）
  - Describe(Portal) は列情報を返す前に engine へ照会し、記録した個体が在ること（`CLOSE`・同名の再宣言の後は `34000`）、D4 の
    ロールの照合（`34000`。閉じない）と権限・定義・可視性の再検査（`42501`／`55000`。閉じる）を、`FETCH` と同じ判定順で行う。
    通ったときだけ `portal.columns` を返す
  - Describe は行を送らず位置も動かさないため、保持行は捨てない（ロールの不一致で閉じない点は `FETCH`／`MOVE` と同じ。
    中断 portal の再開の拒否とは違う）。Tx 登録簿の個体（`WITH HOLD` を含む）は再検査の対象外（D4）。失敗済みの Tx では、結果列を持つ portal の Describe を再検査も照会もせず `25P02` で拒否する（D2 の優先順位。持ち越したカーソルの `FETCH` の portal はオーナーの決定、2026-12-13。それ以外は #4574）
- **状態バイト**: 持ち越したカーソルがあっても、Tx の外の `ReadyForQuery` は `I`（PG17 と同じ）

### D8. エラー契約（追加・変更分）

| 事象 | `wire_code` | 備考 |
| ---- | ----------- | ---- |
| `WITH HOLD` の受理 | 成功（`DECLARE CURSOR`） | 現行の `0A000` を外す。`BINARY` の `0A000` は変えない |
| `CLOSE ALL` | 成功（`CLOSE CURSOR`） | 現行の拒否を外す（D3） |
| 合算の本数・バイト数の超過 | `54000` | `DECLARE` の時点だけで判定する。COMMIT は上限で失敗しない |
| held 登録簿と同名の `DECLARE` | `22000` | 既存の重複と同じ |
| 名前が無い・宣言時のロールと不一致 | `34000` | 既存と同じ固定文言。両者を区別しない（D4） |
| 権限の再検査（切替先ロールを含む）が通らない | `42501` | 固定文言。カーソルを閉じる（D4） |
| 未送信行の残る `WITH HOLD` の個体への別の `FETCH`／`MOVE` | `55000` | 後退走査の拒否・前提の崩れとは別の固定文言。カーソルは残す（D6） |
| 参照先が解決できない・参照先の定義（基底表・ビュー・matview）が宣言時から変わった・可視性の前提が崩れた | `55000` | 後退走査の拒否とは別の固定文言（3 つは同じ文言）。カーソルを閉じる（D4。定義の変化は PG17 との差） |
| 定義の指紋の上限（`MAX_IDENTITY_RELATIONS`・`MAX_IDENTITY_BYTES`）の超過 | `54000` | `DECLARE` の時点。既存の `identity_lookup_error` と同じ。カーソルは作らない（D4・D5） |
| Describe(Portal) で記録した個体が無い・ロールが不一致 | `34000` | `FETCH` と同じ固定文言。閉じない（D7） |
| 最初の Execute で、記録した個体と名前の指す個体が違う | `34000` | 固定文言。位置を変えない（D7） |
| 一時表を含む `DECLARE ... WITH HOLD` | `0A000` | 現行の一時表を含む `DECLARE` の拒否のまま（D4） |
| `Failed` の中の持ち越しカーソルへの文 | `25P02` | 既存の parse 前判定。期限切れを未通知の最初の文は `54000`（行 1） |
| 文数・持続時間の上限（Tx の中の文） | `54000` | 復帰できない `Failed`。行 4（D2） |
| 失敗済みの Tx の Describe(Portal)（結果列を持つ portal） | `25P02` | 閉じない。再検査・照会をしない（D2・D7）。破棄済みで見つからない portal も `25P02`（#4571） |
| 失敗済みの Tx の Describe(Statement)（`FETCH`） | `25P02` | 登録簿を引かない。再検査・照会をしない（D2。オーナーの決定、2026-12-22。#4583 で結果列を持つ文の全体へ広げた） |
| `COMMIT` の直後で Sync の前の `FETCH`／`MOVE` | `34000` | 保持行を残した中断 portal の個体は D6 で閉じた後の不在（D2） |
| `WITHOUT HOLD` の Tx 外の `DECLARE` | `25P01` | 変更なし |
| `WITH HOLD` の Tx 外の `DECLARE` | 成功（Q1） | 1 文だけの暗黙の読み取りで確定する（D3） |
| `WITH HOLD` と行ロック句 | `42601` | カーソルの行ロック句は既に `42601`（`sql38_row_lock_clause.rs`）。PG17 は `0A000`（#4559 の実測） |
| `DISCARD ALL`（未実装の間） | 現行どおり拒否 | Q5。実装は #3545 |

- 文言は英語の固定文言で、カーソル名・件数・他の状態を含めない（既存の方針）
- 同時に複数の条件が成立する場合の応答は、D2 の優先順位の表に従う

## 代替案（却下）

| 案 | 却下の理由 |
| -- | ---------- |
| 登録簿を 1 つにまとめて `SessionTransaction` へ移し、各経路で `hold` 以外を明示的に消す | 解放が「全ての終了経路で消すコードを書く」形になり、1 経路の書き忘れで `WITHOUT HOLD` のカーソルが Tx の後に残る（fail-open）。D1 の 2 層なら新しい経路は commit 成功時の移動だけで、書き忘れはカーソルを失う側に倒れる |
| held 登録簿を `SessionState` に置く | `BEGIN` ごとに行集合を複製し、`ROLLBACK` で位置と `CLOSE` まで巻き戻す（PG17 と食い違う）。D1 参照 |
| COMMIT 時に上限を判定し、超過したら COMMIT を失敗させる | カーソルの都合で書き込みまで取り消すことになる。行は `DECLARE` で課金済みなので、判定点を増やす必要が無い |
| COMMIT 時に上限を超えた分のカーソルを黙って閉じる | 利用者に知らされずにカーソルが消え、後の `FETCH` が `34000` になる。原因が分からない失敗を作る |
| held 用に別枠の上限（例: 持ち越し専用の 16 MiB）を設ける | 接続あたりの常駐量の上限が実質 2 倍になる。既存の「接続あたり 16 MiB」の説明が成り立たなくなる |
| COMMIT 時に行集合を取り直す（PG17 の実体化の時点に合わせる） | `DECLARE` の時点で確定する契約（WIRE-15）を崩し、同じ Tx の後続の書き込みが混ざる |
| 再検査の段ごとに別の読み取りで照合する | 狭める置換と付与が同じ commit で確定したとき、段ごとに読む確定状態がずれ、どの確定状態でも許されなかった組で通って保持行を返す。D4 のとおり、操作の入口で開いた 1 つの読み取り源を全段へ渡す |
| `FETCH` のたびに権限・ポリシーを再評価し、外れた行を除く | 再実行無しでは行を絞り直せない（INSENSITIVE を崩す）。読み手の制約は D4 のロールの照合（行ではなくカーソル単位）で掛ける |
| ロールの不一致を `42501` で拒否する | 隠したいカーソルの存在を知らせる。`34000`（不在と同じ）にする（D4） |
| 権限・ポリシーの変更があっても返し続ける（PG17 どおり） | 寿命に上限の無い持ち越しカーソルでは、`REVOKE` の後も同じロールで行を読み続けられる（D4） |
| 権限の検知に relation ごとの変更回数（世代）を新設し、進んでいたら閉じる | 権限に効く依存（ロールのメンバーシップ・スキーマの `USAGE`・列単位の付与）を漏れなく数え上げる必要があり、漏れが fail-open になる。テナントごとの ACL を 1 つの回数で数えると他テナントの DDL で閉じ、その有無も漏れる。宣言時と同じ判定関数で再検査する（D4） |
| 定義の検知に既存の `table_generation` を使う | ビューの定義の変更では進まず、P0 の置換（`CREATE OR REPLACE VIEW`）を見逃す。行の書き込みでも全テナント共通に進むため、自分の `DELETE` や他テナントの書き込みでも閉じ、他テナントの書き込みの有無を観測できる。#1967 の relation の同一性と表の定義のバイト列を使う（D4） |
| 作り直しの検知に `table_generation` を流用する（`DROP`→再作成で必ず進む性質を使う） | 行の書き込みでも進むため、上と同じく DML で閉じる。ビューは世代を持たないので、ビューの作り直しも検知できない。作成ごとの識別子を新設する（D4） |
| 定義を元へ戻した場合を検知せず、バイト列が一致すれば通す（案 b。Issue #3581） | 元へ戻るまでの間の置換後の定義でだけ見えた行は、行集合が宣言時に確定済みなので返らない。ただし、宣言時と照合時の間に前提が一度崩れた事実を、見逃すことを意図した挙動にしてしまう。宣言時の単一スナップショットで塞いだ競合と同じ形の穴を、宣言後に残す。版の保持は 1 relation あたり 8 バイトで済むため、検知する側（D4）に倒す |
| 指紋を確定状態の経路で検証の前（または後）に別の読み取りで取る | 取得と行の生成の間の置換、その後の定義の戻しで照合が通る競合が残る。1 つのスナップショットで全段を行う（D4） |
| 定義の変化を検知せず、PG17 どおり宣言時の行を返し続ける | ビューで公開範囲を狭めても、置換前の定義でだけ見えていた行を同じ接続から読み続けられる（P0）。寿命に上限の無い持ち越しカーソルでは許さない |
| 定義の変化を `0A000` で拒否する（#1967 の portal の失効と同じ） | portal は Bind し直せば回復するが、カーソルは閉じて再 `DECLARE` が要る。参照先の消失を既に `55000` としており、同じ照合で検出する置換だけ別の SQLSTATE にすると契約が割れる |
| 権限の検査だけ行い、利用者ポリシーの変更は見ない | ポリシーの変更は行を絞り直さないと反映できない。可視性の指紋で検知して閉じる |
| 再検査を呼び出し元の Tx のスナップショットで行う | `BEGIN` 時点のスナップショットを読む Tx では、他の接続が確定させた `REVOKE` を見逃す。確定済みカタログで行う |
| `DISCARD ALL` を「カーソルを閉じるだけ」で先に受理する | 他のセッション状態（ロール・`search_path`・一時表・採番状態など）が残り、接続を使い回すプーラーで前の利用者の状態を次の利用者へ持ち越す。部分実装は受理しない（Q5） |

## 影響

- engine: `CursorRegistry`（`hold`・宣言時のロール・id の払い出し元）、`SessionTransaction`（held 登録簿・id カウンタ・commit 成功時の
  移動・Tx 外の取得口・`CLOSE ALL`）、`core.rs`（Tx 外の `FETCH`／`MOVE`／`CLOSE` の分岐、`WITH HOLD` の `0A000` の撤去、
  ロールの照合、権限・定義・可視性の再検査、Describe）、`sql::privilege_gate`（記録した要求での再検査の入口）、
  `catalog::privilege::relation_definition_fingerprint_in_txn`（定義の照合の入口。材料の閉包は `held_cursor_definition_identity_in_txn`〔`IdentityScope::HeldCursor`〕。portal の失効判定の `relation_identity_closure_in_txn` は変えない）、
  `catalog`（relation の作成ごとの識別子の採番・保存・削除。表・ビュー・matview の作成と `DROP` の各経路）、
  `EngineCore::execute_cursor_in_active_txn`（確定状態の経路を 1 つの読み取り Tx にまとめる）、
  `simple_query`・`extended_query`（応答を届けられない場合の持ち越しカーソルの閉鎖）
- wire-server: `extended_query::CursorBinding` の世代の持ち方と照合、Bind 時の個体の記録と Describe(Portal) の照会
  （`handle_describe_body`）、応答失敗時のカーソルの閉鎖
- 既存の契約: `WITHOUT HOLD` の寿命、上限の値、`34000`・`22000`・`25P01`・`25P02` の判定点は変えない。
  [sql-cursor.md](sql-cursor.md) の「カーソルの寿命はトランザクションの寿命以下」は `WITHOUT HOLD` に限った記述になり、
  `CLOSE ALL` の拒否の記述は受理へ変わる（実装の段で同ファイルを更新する）
- 拒否を固定している既存テスト（`cursor.rs` の単体テストの `WITH HOLD`／`CLOSE ALL` の拒否、SQL 経由の同種のテスト）は、
  #3340 で受理後の挙動へ書き換える（期待値は弱めない）
- spec 側（WIRE-27 (6) のポインタ先）の更新は spec リポ側の作業として、承認後にオーナーへ申し送る

## 実装 Issue の分け方（案）

既存の #3339 の子 2 件を使い、範囲を次のように確定する（Q1〜Q6 の決定を反映済み）。

### #3340: 宣言と COMMIT 後の持ち越し

- 範囲: `WITH HOLD` の受理、D1 の 2 層の登録簿・接続単位の id、D2 の commit 成功時の移動、D3 の振り分けと **`CLOSE ALL`
  （`WITH HOLD` と同時に出す）**、D4 のロールの記録と照合（Q3 の案 A）と権限・定義・可視性の再検査・失敗時の閉鎖、D5 の合算上限、
  D6 の応答を届けられない場合の閉鎖（保持行を手放す全経路の不変条件）と未送信行の残る個体への操作の拒否、D7 の portal 束縛と
  Describe(Statement／Portal)、Tx 外の `DECLARE ... WITH HOLD`（Q1）、D4 の relation の作成ごとの識別子の新設と宣言時の単一
  スナップショット、利用者向けの文書のプーラーの利用条件（D3）
- 提供開始の条件: D4 の再検査（定義の照合を含む）と閉鎖、D6 の閉鎖が入るまで `WITH HOLD` を受理しない（ロールの照合だけで
  先に出さない）
- 受け入れ条件に足すもの: `CLOSE ALL` が持ち越したカーソルを含めて全て閉じること。保持中の常駐量と応答の生成時のピークの実測値と、概算との係数の記録（D5）。
  応答の優先順位（D2 の表の行 1〜8）を 1 か所で結線すること。同じ Sync サイクルで Bind した中断 portal を `COMMIT` の後の最初のメッセージの前に捨て、
  `FETCH`／`MOVE` が `34000` になること（D2。破棄の時点の変更を伴う）。失敗済みの Tx の Describe(Portal) を `25P02` にすること。
  Describe(Statement) の失敗済みの Tx での扱いは `25P02`（D2。起票時点では未決で、2026-12-22 に決定）。D4 の再検査が呼ぶ関数の中の中断の確認点の有無を確かめ、見つかれば行 6 と 7 の間に `57014` を置く
- テスト観点（優先順位。簡易クエリと拡張クエリの両方）
  - 表の各行の固定テスト。同時に成立する隣り合う行の組ごとに、上の行が勝つことを確かめる
  - 行 4（文数の上限）と行 1（期限切れ）の区別。行 4 の後は `ROLLBACK TO` で復帰できない
  - 行 7 の `ALL` の `54000` が savepoint の下で `FailedRecoverable` になり、`MOVE ALL` には掛からない
  - 復帰できない `Failed` での `ROLLBACK TO` が `54000`（期限切れを未通知の場合）／`25P02` で、持ち越したカーソルが残る
  - 失敗済みの Tx での Describe(Portal) が `25P02` で、個体が閉じず、`ROLLBACK` の後に同じ位置から `FETCH` できる
  - 層 B: 同じ Sync サイクルで失効した portal を `Execute` で再開した応答が `34000` で、束縛した個体が D6 で閉じる。`COMMIT` の直後で Sync の前の `FETCH`／`MOVE` が `34000`（Sync を越えた名前付きの portal と、同じ Sync サイクルの portal の両方）
  - #3628 の `PolicyContext` の不一致が行 5 に入ること
- テスト観点（層 A: engine）
  - COMMIT 後に `FETCH`・`MOVE`（`SCROLL` の逆方向を含む）が宣言時と同じ行・位置で動く
  - `WITHOUT HOLD` と指定なしは COMMIT で消える（以後 `34000`）
  - 本数・バイト数の上限は held 登録簿を含めた合算で、17 本目・16 MiB 超が `DECLARE` の時点で `54000` になる（Tx の外の
    `DECLARE ... WITH HOLD` と、明示 Tx の中の `DECLARE` の両方）
  - COMMIT で再課金しない: 上限ちょうどまで成功した `DECLARE` だけを持つ明示 Tx の `COMMIT` が成功し、持ち越した後の合計が
    宣言時の課金と一致する
  - 明示 Tx の中の `DECLARE` の `54000` は Tx を `Failed`（savepoint があれば `FailedRecoverable`）にする。失敗の前に `SAVEPOINT` を
    置き、`ROLLBACK TO SAVEPOINT` で `Active` へ戻してから `COMMIT` すると成功し、savepoint より前に宣言した `WITH HOLD` だけが
    持ち越される。savepoint なしで失敗した後の `COMMIT` は D2 の表どおりエラーで状態を変えず、後の `ROLLBACK` でその Tx の
    `WITH HOLD` は破棄される
  - held 登録簿と同名の `DECLARE` が `22000`
  - 前の Tx から持ち越したカーソルが、後の Tx の savepoint の `ROLLBACK TO` で閉じない
  - writer 取得後に宣言したカーソルの行集合（未 commit の変更を含む）が、COMMIT 成功後にだけ持ち越される
  - `SET ROLE` の後の `FETCH`／`MOVE`／`CLOSE <name>` が不在と同じ `34000` になり、`RESET ROLE` の後に同じ位置から再開できる。
    `CLOSE ALL` はロールに関わらず全て閉じる
  - 別セッションが参照先の `REVOKE`（表単位・列単位・ロールのメンバーシップ・スキーマの `USAGE`）を commit した後の
    `FETCH`／`MOVE` が `42501` になり、カーソルが閉じる（以後 `34000`）。`BEGIN` 時点のスナップショットを読む明示 Tx の中でも同じ
  - 利用者ポリシーの変更・行セキュリティの切り替え・`DROP` の後は `55000` で閉じる（`DROP` は `42501` にならない）。
    所有者として宣言した後の `FORCE ROW LEVEL SECURITY`、`BYPASSRLS` の剥奪の後も `55000` で閉じる。所有者の変更は、旧所有者に
    明示の `GRANT` で `SELECT` 権限が残る場合は `55000`、所有に由来する権限だけだった場合は `42501` で閉じる。
    行の `DELETE` だけでは閉じない
  - 別セッションが参照先のビューを `CREATE OR REPLACE VIEW` で狭めて commit した後の `FETCH`／`MOVE`／Describe が `55000` で
    閉じ、置換前の定義でだけ見えていた行を返さない（ビューの `SELECT` 権限と基底表のポリシーは変えずに確かめる）。入れ子の
    途中のビューの置換・matview の再定義・基底表の `ALTER TABLE` でも同じ。宣言した Tx の中で自分が置換してから `COMMIT` した
    場合も、持ち越した後の最初の操作で閉じる。`BEGIN` 時点のスナップショットを読む明示 Tx の中の照合でも同じ
  - 参照先の表への行の `INSERT`・`UPDATE`・`DELETE`（自テナント・他テナント）だけでは閉じない（`table_generation` を
    使わないことの固定）
  - 参照先の表・ビュー・matview を `DROP` し、同じキー・同じ定義・同じ権限とポリシーで作り直した後の `FETCH`／`MOVE`／Describe が
    `55000` で閉じる。作成ごとの識別子の導入前から在る relation の作り直しでも同じ。`CREATE OR REPLACE VIEW` の置換で識別子が
    変わらず、`ALTER TABLE`・行の書き込みで識別子が変わらない
  - 確定状態を読む `DECLARE`（Tx の外・`TxnReadSource::Committed`）の解決・展開・判定・指紋・生成が 1 つの読み取り Tx を使う
    （宣言の途中に別セッションのビューの置換を差し込む試験フックで、置換前の定義の行と置換前の指紋の組、または置換後どうしの
    組にしかならない）
  - 定義の指紋の上限の超過が `DECLARE` の `54000` になり、カーソルを作らない。指紋の保持量が D5 の合算に含まれる
  - 一時表を含む `DECLARE ... WITH HOLD` が `0A000`。持ち越した後に同名の一時表を作っても、持ち越したカーソルの行と照合は変わらない
  - 他テナントの `GRANT`／`REVOKE`・ポリシーの変更では閉じない
  - 後退走査の拒否の `55000` ではカーソルが残る
  - 順序を指定した単体試験（D2「未送信の行を残した portal と COMMIT」）: `cursor_id` による閉鎖を登録簿への移動の前後に要求したときの
    登録簿の状態を確かめる。閉鎖が移動より先なら持ち越されず以後 `34000`、移動が先なら held 登録簿の個体が閉じて以後 `34000`。保持行を残していない portal に束縛した個体と `WITHOUT HOLD` の個体は、従来どおり扱う
  - 暗黙 Tx の最後の文の `FETCH` の後に commit が失敗した場合と、commit 後に成功の応答がエラーへ差し替わった場合、その個体が閉じ、
    未受信の行を飛ばして再開しない。途中の文の `FETCH`（応答済み）で動いたカーソルは閉じない
- テスト観点（層 B: wire-server）
  - psql と同じ形（末尾 `;` 付きの単独送信）で `BEGIN` → `DECLARE ... WITH HOLD` → `COMMIT` → `FETCH` が通る。`CLOSE ALL` も同じ形で通る
  - 拡張クエリの `max_rows` で中断した `FETCH` portal の再開を、`Idle` で `CLOSE`・同名の再宣言・`SET ROLE` を挟んだ場合は `34000` で拒否する
  - Describe（Statement／Portal）が `Idle` の `FETCH` で列を返す。状態バイトは `I`
  - `FETCH` の portal を Bind した後、Describe(Portal) の前に `SET ROLE`（`34000`。閉じない）、別セッションの `REVOKE`（`42501`。
    閉じる）、ビューの置換（`55000`。閉じる）、`CLOSE` と同名の再宣言（`34000`）を挟むと、`portal.columns` を返さずにエラーになる
  - `Idle` で持ち越しカーソルの `FETCH` の応答生成が失敗した場合（中断 portal のバイト上限の超過など）、そのカーソルが閉じ、
    次の `FETCH` が受け取っていない行を飛ばして再開しない
  - `Failed`（`FailedRecoverable`）の中の `COMMIT` の後、`ROLLBACK TO` で復帰して commit に成功した場合に、savepoint より前に
    宣言した `WITH HOLD` だけが持ち越される
  - 切断と `READ_TIMEOUT` による切断の後、held 登録簿が破棄される（D5 のコード上の確認を固定する）
  - 中断した `FETCH` portal の再開を、別セッションの `REVOKE` の commit の後に行うと `42501` で、行を送らず個体を閉じる
  - `SET ROLE` で切り替えて宣言した後、ログイン主体から切替先ロールへのメンバーシップを取り消すと、切替先ロールに `SELECT`
    権限が残っていても `42501` で閉じる
  - 名前付きの中断 `FETCH` portal が保持行を残している間、同じ個体への別 portal の `FETCH`／`MOVE` と、簡易クエリの
    `FETCH`／`MOVE` が `55000` で拒否され、位置が変わらない
  - 無名の中断 `FETCH` portal の後に簡易クエリで同じ個体を `FETCH` すると、簡易クエリの前の破棄で個体が閉じて `34000` になり、
    未受信の行を飛ばした結果を返さない（D6「簡易クエリと無名 portal の順序」）
  - 宣言した Tx の中で `WITH HOLD` の個体の中断 portal を Close してから `COMMIT` すると、その個体は持ち越されず以後 `34000`
  - 名前付き portal を `max_rows=1` で中断し、Sync を越えて保持したまま簡易クエリで `COMMIT` すると、その後の `FETCH` は `34000` で、
    未受信の行を返さない
  - `max_rows=0` で完了した portal の後に `COMMIT` した場合は、持ち越したカーソルの `FETCH` が続きの行を返す
  - 前の Tx で持ち越した個体を、後続 Tx の中の `FETCH` の portal に束縛して `max_rows=1` で中断し、保持行を残したまま `COMMIT` する。
    portal の破棄の後、その個体への `FETCH` は `34000` になる
  - 名前付き portal を `max_rows=1` で中断し、`COMMIT` が確定した後に応答が `state=may_be_committed` のエラーへ差し替わって接続が続く場合、
    破棄の後の `FETCH` は `34000` を返す。同じ Tx に識別できる書き込みを入れ、別接続から永続効果が見えることも確かめる（commit の確定と、
    未確定で `ActiveTxn` ごと破棄された場合を区別する）。遅延 `FOREIGN KEY` 違反で `COMMIT` が `23503` を返した場合も同じく `34000` を返す。後者は、前の Tx で持ち越した個体を後続 Tx の中断 portal に束縛して起こす（その Tx で宣言した個体は `ActiveTxn` と一緒に破棄されるため、閉鎖の欠落を検出できない）
  - 中断した `FETCH` portal を、`SET ROLE` を挟んだ再開・`Failed` の Tx での Execute（`25P02`）・`Idle`／`Failed` の Sync・
    明示 Tx 中の Sync（無名 portal）・portal の Close・Close(Statement)・無名 portal の置換・簡易クエリの前の破棄で捨てると、
    束縛した個体が閉じ、同名で再宣言した別の個体は閉じない
  - 前の Tx から持ち越した個体の中断 portal を残したまま後の Tx を `Failed` にし、その portal への Execute・Sync・`ROLLBACK` の
    後に `FETCH` すると `34000` になる（未受信の行を飛ばして再開しない）
  - プーラーの手順（`ROLLBACK` → 既存の初期化 → `CLOSE ALL` の成功の確認）の後、同じロールで接続し直した利用者から前のカーソルが
    見えない。利用者向けの文書が `CLOSE ALL` をリセット文の代わりとして案内せず、初期化を保証できない接続の破棄を条件に書いている

### #3341: 解放と越境試験

- 範囲: D2 の各出来事での解放と、その後に登録簿が空になることの確認。D4 の越境試験。PG17 の実測による「要実測」項目の確定
- テスト観点（層 A）
  - `ROLLBACK`・COMMIT の失敗（`23503`・持続時間の上限超過）・`Failed` 後の `ROLLBACK` で、その Tx の `WITH HOLD` が破棄され、
    前の Tx から持ち越したカーソルは位置を保って残る
  - COMMIT 成功の後、`state=may_be_committed` のエラーを返して接続が続く場合は持ち越したカーソルが残り、応答の書き込みに
    失敗して接続が終わる場合は破棄される。`state=may_be_committed` の場合も、`cursor_id` による閉鎖の要求を受けた個体は閉じ、以後 `34000`
    になる（portal の破棄から閉鎖の要求までの結線は、層 B の観点で確かめる）
  - 持続時間の上限超過と復帰できない文のエラーでは、その Tx の `WITH HOLD` がその場で破棄される
  - 後の Tx の中の `CLOSE` が `ROLLBACK` で戻らない
  - `SessionTransaction` の drop（切断）で held 登録簿が空になる
- テスト観点（層 B）
  - 3 テナントの越境: 各テナントの接続で宣言・持ち越したカーソルに、他テナントの非 public の行が現れない。宣言時に許された
    他テナントの `Public` 行は、宣言時に確定した結果どおり返る（持ち越さない `SELECT` と同じ行集合。
    [fixed-tenant-boundary.md](fixed-tenant-boundary.md)）。他テナントの行を増減させても持ち越したカーソルの応答が変わらない
    （WIRE-27 (4) のポインタ先）。持ち越した後の元の行の `DELETE` の後も同じ。利用者ポリシーの変更・ビューの置換・
    `DROP TABLE` の後は、行を返さずに `55000` で閉じる。他テナント側の権限・ポリシーの変更や行の書き込みでは閉じない
  - 他の接続から同じ名前を `FETCH`／`CLOSE` すると `34000`（不在と区別できない）
  - 再接続した接続から前の接続のカーソルが見えない
- PG17 の実測（`crates/engine/tests/data/` の既存の突き合わせの形に揃える）: 下の「PG17 との差」の要実測の項目

### #3545: `DISCARD ALL`

- `DISCARD ALL` の実装（Q5）。セッションの全状態の初期化と、Tx 内の拒否、held 登録簿の解放をまとめて扱う

### 新規の候補（Q2 の再判断で起票する 2 件）

- #4535: 課金式の補正（`estimate_cell_bytes`）。補正後の式の検証として、課金値を 16 MiB 近くまで寄せた行と、複数接続の arena の断片化を測る
- #4536: プロセス全体の合計の上限。#4535 の後に、課金値の合計で数える案（超過は `DECLARE` の `54000`）。2026-12-22 に #4536 で
  入れないと決定し、実装はしない（「決定」節の「合計の上限の再判断」）
- 保持時間の上限は起票しない（設けない。「決定」節の「Q2 の再判断」）

## PG17 との差

| 形 | PG17 | 本 ADR | 扱い |
| -- | ---- | ------ | ---- |
| 実体化の時点 | commit 時 | `DECLARE` 時（COMMIT は引き継ぐだけ） | 意図した差。返す行の集合は同じ（D2） |
| ロールを変えた後の持ち越しカーソル | 見え方は変わらない（実体化した行を返す） | 不在と同じ `34000`（案 A） | Q3 の決定による意図した差 |
| 参照先の権限・ポリシーの変更の後の持ち越しカーソル | 実体化した行を返し続ける | 権限なら `42501`、可視性の前提なら `55000` で閉じる（D4） | 意図した差（寿命に上限が無いため） |
| 参照先のビューの置換・基底表の定義の変更の後の持ち越しカーソル | COMMIT 時に実体化した行を返し続ける | `55000` で閉じる（D4 の定義の再検査） | 意図した差（fail-closed。オーナーの決定 2026-11-21） |
| 中断した `FETCH` portal の保持行を残したまま `COMMIT` した後 | **差**（実測）。後の `FETCH` は成功し、portal が受け取らなかった行を飛ばした次の行を返す（拡張クエリの `COMMIT` を同じ Sync サイクルに置いても同じ） | portal が保持行を未送信のまま捨てて個体を閉じた後の新規 `FETCH` は `34000`（D2・D6）。`COMMIT` の直後で Sync の前の `FETCH`／`MOVE` も `34000` | 未受信の行を飛ばさないための差 |
| 中断した `FETCH` portal の保持行を捨てた後（Close。Tx の中・`COMMIT` の後） | **差**（実測）。カーソルは残り、受け取らなかった行を飛ばした次の行を返す | 束縛した個体を閉じる（D6。宣言した Tx の中でも）。`34000` | 未受信の行を飛ばさないための差 |
| 中断した `FETCH` portal の保持行が残る個体への別の取得 | **差**（実測）。`FETCH`／`MOVE` とも成功する | `55000` で拒否する（D6） | 未受信の行を飛ばさないための差 |
| `Failed` の中の `COMMIT` | **差**（実測）。タグは `ROLLBACK`、状態は `I` で、その Tx の `WITH HOLD` は破棄される（以後 `34000`） | `25P02` を返して `Failed` のまま。`ROLLBACK TO` で復帰すれば持ち越せる | 既存の Tx の状態機械（[explicit-transaction.md](explicit-transaction.md)）の契約を維持した結果の差 |
| 持ち越したカーソルの `FETCH` が失敗した後（後退走査の `55000`。Tx の外・中・savepoint） | **差**（実測）。そのカーソルは以後 `55000`。`ROLLBACK TO` で復帰しても使えず、その `FETCH` の失敗で Tx は再び abort する | 位置を保って使い続けられる。再検査の `42501`／`55000` と、応答を届けられない場合は閉じる | 既存の契約に揃える（D6） |
| 実行時エラー（0 除算）になる行を含むカーソル | 宣言は成功し、`FETCH` が `22012`。`ROLLBACK TO` の後は `55000` | `DECLARE` が `22012`（行を宣言時に確定するため、カーソルは作られない） | 意図した差（D2 の実体化の時点） |
| 失敗済みの Tx の Describe(Portal)（Sync を越えた名前付き portal。`FETCH`・普通の `SELECT`） | `25P02`（実測） | `25P02`（#4571。portal は破棄済み） | PG17 と一致 |
| 失敗済みの Tx の Describe(Portal)（同じ Sync サイクルで生きている、結果列を持つ portal） | `25P02`（実測） | `25P02`（#4574） | PG17 と一致 |
| 失敗済みの Tx の Describe(Portal)（同じ Sync サイクルで生きている、結果列の無い portal） | `NoData`（実測） | `NoData` | PG17 と一致 |
| 同じ Sync サイクルの無名 portal の Describe（割り込んだ簡易クエリが実行で失敗） | `NoData`（実測。簡易クエリ自身の無名 portal が残るためと推定） | `25P02`（簡易クエリが無名 portal を破棄する） | **差**（実測）。拒否側を維持 |
| 同じ Sync サイクルで回復した後の Describe（`ROLLBACK`、または savepoint の後に作った portal での `ROLLBACK TO`） | `34000`（実測） | 列情報 | **差**（実測）。回復後の契約は変えない（#4574） |
| 失敗済みの Tx の Describe(Portal)（未登録・Close 済みの名前） | `34000`（実測） | `25P02` | **差**（実測）。破棄済みの portal と区別しない（どちらも拒否） |
| 失敗済みの Tx の Describe(Portal)（Sync を越えた名前付き portal。結果列なし。`INSERT`） | `NoData`（実測） | `25P02`（Sync を越えて破棄済み） | **差**（実測）。fail-closed |
| Tx の外・正常な Tx で見つからない portal の Describe | `34000`（実測。Tx の外） | `08P01` | **差**（実測）。既存の写像（[wire-extended-query-bind-execute-sync.md](wire-extended-query-bind-execute-sync.md)） |
| 失敗済みの Tx の Describe(Statement)（`FETCH`） | `25P02`（実測） | `25P02`（D2。指す個体に依らない） | PG17 と一致 |
| 失敗済みの Tx の Describe(Statement)（結果列を持つ文・持たない文。#4583） | 持つ文は `25P02`、持たない文は `NoData`（実測） | 同じ。例外: Parse の時点で Describe できなかった主体には、持たない文でも `25P02` のことがある（「実装記録（#4583）」） | PG17 と一致（例外の形は PG17 と未実測） |
| savepoint より前に作った `FETCH` portal を、失敗 → `ROLLBACK TO` の後に再開（Sync を越えた名前付き portal） | 残りの行を返し、以後の `FETCH` も続く（`WITH HOLD`・`WITHOUT HOLD` とも） | **差**: 失敗の後の次のメッセージで portal を破棄して個体を閉じる。再開は `08P01`。Describe も `08P01`（PG17 は列情報を返す。実測） | 位置だけが進んだ個体で行を飛ばさない（Issue #4504） |
| 上限を過ぎた Tx の最初の文 | — | `54000`（1 回だけ。D2 の行 1） | 本 DB 固有の既存契約 |
| 後の Tx の `ROLLBACK` 後の位置・`CLOSE` | 巻き戻さない（実測） | 巻き戻さない | PG17 と一致 |
| Tx の外の `DECLARE`（`WITH HOLD` あり・なし） | ありは受理、なしは `25P01`（実測） | 同じ | PG17 と一致 |
| `DISCARD ALL` の Tx 内での発行 | `25001`（実測。失敗済みの Tx は `25P02`） | `25001`・`25P02`（#3545 で実装。[discard-all.md](discard-all.md)） | PG17 と一致。複数文メッセージなどの差は同文書に記録 |
| `WITH HOLD` と行ロック句（`FOR UPDATE`・`FOR SHARE`） | `0A000`（実測。`WITHOUT HOLD` との併用は受理） | `42601`（`WITH HOLD` の有無に依らず、カーソルの行ロック句は拒否） | **差**（実測）。既存の拒否を維持 |
| `CLOSE ALL` のタグ | `CLOSE CURSOR ALL`（実測） | `CLOSE CURSOR`（D3） | 意図した差 |
| 指定なしの逆方向・`42P11`・`42P03` | — | 既存の差のまま | [sql-cursor.md](sql-cursor.md) の表のとおり |

`54000`（中断 portal の保持行の上限。D2 の行 8）と `state=may_be_committed` は本 DB 固有で、PG17 に対応する形が無い。
照合のシナリオは `scripts/pg17_compare/with_hold/`。同じ Sync サイクルの形は、ドライバの `QI`（Sync を足さない簡易クエリ）と
無名の名前 `""` で表せる（#4574）。存在しない列の `42703` が出る段の差は
[wire-extended-query-bind-execute-sync.md](wire-extended-query-bind-execute-sync.md)「PG17 との差（`42703` の段）」。

## 決定（オーナー、2026-11-21）

判断事項 Q1〜Q6 は、オーナーがすべて提案どおりに決定した。

- **Q1（Tx の外の `DECLARE ... WITH HOLD`）**: 受理する（D3）。PG17 の挙動は #3341 で実測し、差があれば「PG17 との差」に記録する
- **Q2（保持時間・プロセス全体の常駐量の上限）**: 当面は設けない。#3340 で概算バイトと実メモリの係数を実測した後に再判断する
  （D5。概算と実メモリの大小は列型と値で変わり、概算 16 MiB は常駐量の上限にも下限にもならないため）。設ける場合の候補は、
  持ち越したカーソルの無操作の時間の上限（超過で閉じる）と、プロセス全体の合計の上限（超過は `DECLARE` の `54000`）（2026-12-22 に再判断。下の「Q2 の再判断」と「合計の上限の再判断」）
- **Q3（ロールを変えた後の読み取り）**: **案 A** を採る。宣言時の `current_role_id`・`session_role_id` を記録し、持ち越した後に
  一致しなければ不在と同じ `34000` で拒否する（D4）。名前の衝突・上限から隠れたカーソルの存在を推せる余地は残る（D4「残る観測」）
- **Q4（`CLOSE ALL`）**: 受理し、#3340 に含めて `WITH HOLD` と同時に出す（D3）
- **Q5（`DISCARD ALL`）**: セッションの全状態の初期化を伴う別 Issue（#3545）で扱い、それまでは現行どおり拒否する。#3341 の解放の契機からは
  外す（部分実装は却下。「代替案」節）。**`DISCARD ALL` が入るまでは、プーラーを使う構成では持ち越したカーソルを `CLOSE ALL` で
  明示的に消す必要がある**。ただし `CLOSE ALL` はプーラーのリセット文（セッションの初期化）の代わりにはならず、既存の初期化に
  足す手順とする。`ROLLBACK` を先に完了し、既存の初期化と `CLOSE ALL` の成功を確かめてから再利用し、どれかが失敗した接続と、
  初期化を保証できない状態が残りうる接続は破棄する（D3「プーラーの利用条件」）
- **Q6（上限の値）**: 16 本・16 MiB を据え置く。[sql-cursor.md](sql-cursor.md) の対象外の「上限の既定値の確定」と、Q2 の係数の
  実測と合わせて見直す

PR #3544 のレビューで加わった規則も、オーナーが同日に決定した（Issue #3338 のコメント）。

- **D4 の再検査**: 持ち越したカーソルを使うたびに、`DECLARE` と同じ権限と RLS の検査をやり直す。採用する
- **D6 の拒否**: 送り終えていない行がある間、そのカーソルへの別の `FETCH`／`MOVE` を `55000` で拒否する。採用する
- **参照先の定義の変化**: ビューを含む参照先の relation の定義が `DECLARE` の後に変わったら、持ち越したカーソルへの操作を
  拒否する（fail-closed）。D4 の定義の再検査で `55000` を返してカーソルを閉じる。PG17 は COMMIT の時点で行を固めて古い行を
  返し続けるため、PG17 との差として記録する

### Q2 の再判断（オーナー、2026-12-22。#4502）

上の Q2 の「当面は設けない」を、#4411 の実測（D5）を受けて次のとおり再判断した。補正と合計の上限は決定のみで、この時点では未実装（補正は #4535 で実装した。「実装記録（#4535）」。合計の上限は同日 #4536 で改めた。下の小節）。

- **課金式の補正（`estimate_cell_bytes`）**: 採る。理由: 課金値の係数は列型と値で最大約 50 倍に振れ、接続あたり 16 MiB の課金値の上限が
  常駐量の上限にならない。課金値を常駐量に近づける。`DECLARE` が拒否される行数が減る互換性の差は受け入れる。実装は #4535
- **プロセス全体の合計の上限**: 採る。補正の後に、課金値の合計で数え、超過は `DECLARE` の `54000` にする。理由: 接続数の上限だけでは
  最悪の外挿が数十 GiB になる。補正の後なら、別の見積りの式を持たずに済む。実装は #4536
  （2026-12-22 に #4536 で改め、入れない。下の「合計の上限の再判断」）
  - 共有の枠にすると、他テナントの保持量が自テナントの `DECLARE` の成否に現れ、1 テナントが枠を使い切ると他テナントの `DECLARE` が
    失敗する。枠の分け方（共有・静的な分割・入れない）と値は、この時点では未決（2026-12-22 に #4536 で「入れない」と決定）
- **保持時間の上限**: 設けない。理由: 要求を送り続ける接続の常駐量を抑えられず、合計の上限の代わりにならない

### 合計の上限の再判断（オーナー、2026-12-22。#4536）

順序は、#4502（補正と合計の上限を採る）→ #4535 の補正と再計測 → 本小節の判断（Issue #4536）で、いずれも 2026-12-22。
この判断で上の「プロセス全体の合計の上限: 採る」を改め、**プロセス全体の合計の上限は入れない**。理由:

- 補正後の定常の常駐量は、パック済みの `BIT` を除いて課金値の 1.0〜1.25 倍（D5「再計測（#4535）」）。接続単位の上限 16 MiB
  （`MAX_CURSOR_BYTES_PER_SESSION`）× 同時接続数で、定常の合計は既定の 64 接続（`MAX_CONNECTIONS`）で約 1.25 GiB、
  `--max-connections` のハード上限の 256 接続（`MAX_MAX_CONNECTIONS`）で約 5 GiB に有界
  （概算。1 本目の増分と `FETCH` の応答の生成時のピークは別に上乗せされる。17 接続以上は未計測で、外挿）。
  接続数を既定より増やすのは運用者の明示の設定なので、約 5 GiB も受け入れる
- 全接続で共有する枠は、1 テナントが使い切ると他テナントの `DECLARE` が失敗し、他テナントの保持量が成否に現れる。入れないことで
  この経路を作らない
- 接続ごとの静的な分割は、接続単位の上限を下げるのと実質同じなので採らない

再び検討する条件は、接続単位の上限か `--max-connections` のハード上限を引き上げるとき（ハード上限の範囲内の設定の変更は当たらない）。

## 実装記録（#4399: 2 層の登録簿と COMMIT 時の移動。受理は閉じたまま）

- 構造: `SessionTransaction` が held 登録簿（`held_cursors`）と接続単位の id（`next_cursor_id`）を持つ。id は `checked_add` で払い出し、Tx 登録簿と held 登録簿で共有して再利用しない。`CursorRegistry` は id を持たず、呼び出し元が渡す
- 移動: `commit`・`commit_implicit` が `commit_active` の `Ok` の後だけ `move_held_into` を呼ぶ。`commit_active` が永続側の commit の後に `Err`（一時表の確定・`ON COMMIT`）を返す場合は移さない。カーソルは失われるが外へ漏れず、fail-closed になる
- 暗黙 Tx: 書き込みが最後の文以外にある複数文メッセージの `DECLARE` は暗黙の `Active` の中で走るため、`commit_implicit` も移動の対象にした。書き込みを含まない複数文は文ごとに `Idle` の経路を通る
- 振り分け: `Active` の `FETCH`／`MOVE`／`CLOSE` は Tx 登録簿に名前があればそちら、無ければ held 登録簿を引く（`34000` を受けてから回さないので `55000`・`54000` を握りつぶさない）。`Idle` は held 登録簿だけ。Tx 外の `DECLARE ... WITH HOLD` は確定状態で行を確定して held 登録簿へ入れる
- 本数・バイト数の上限の合算は #4400 で実装（次の節）
- 受理の入口: 当時は `#[doc(hidden)]` の `EngineCore::accept_with_hold_cursors_for_tests` だけで開けた（既定は `0A000`）。#4408 で取り除いた
- `cursor_id`・`cursor_columns`（wire の portal 束縛）は #4405 まで Tx 登録簿だけを見る。held 登録簿の個体への拡張クエリの `FETCH` は `34000` のまま（fail-closed）

## 実装記録（#4400: 本数・バイト数の上限の合算）

- 判定: `CursorRegistry` の本数（`ensure_capacity_for_declare`）・残容量（`remaining_bytes`）・登録時の検査（`declare_with_hold`）が、相手側の登録簿を `Option<&CursorRegistry>` で受け取り、自登録簿との合計で判定する。同名の `22000` も相手側を見る。`Active` は Tx 登録簿に held 登録簿を、`Idle` は held 登録簿だけ（相手なし）を渡す
- 定数・文言・判定点は変えない（`MAX_CURSORS_PER_SESSION`・`MAX_CURSOR_BYTES_PER_SESSION`。`DECLARE` の時点で `54000`）。足し算は `saturating_add`
- COMMIT: `move_held_into` は課金を移すだけで新しく課金しない。上限ちょうどまで宣言できた Tx は `COMMIT` が成功し、カーソルを黙って閉じない
- `54000` の後: `SAVEPOINT` があれば `ROLLBACK TO SAVEPOINT` で戻れ、続く `COMMIT` は savepoint より前の `WITH HOLD` だけを持ち越す。無ければ `COMMIT` は `25P02` で状態を変えず、`ROLLBACK` で Tx 内の `WITH HOLD` は破棄され、前の Tx から持ち越した個体は残る
- テスト: `cursor.rs` の単体、`sql_cursor_with_hold`（engine。簡易形の末尾 `;` を含む）、`wire15_cursor` の wire27（簡易クエリ）。受理は閉じたまま（試験用の入口で開ける）

## 実装記録（#4401: 宣言時の記録と課金）

- 宣言: `WITH HOLD` の `DECLARE` は、行を生成するのと同じ読み取り源 1 つで「記録つきの権限ゲート → `capture_premise_in_txn` → 行の生成」を順に行い、記録を `OpenCursor` へ持たせる（`WITHOUT HOLD` は従来どおり記録を取らない）。起点は解析が実在を確認した直接参照名
- 課金（D5）: カーソル 1 本の課金は「行の概算 + 記録の保持量」。記録の保持量は行の生成より前に残容量から差し引く（`rows_budget_after_premise`）。記録だけで残容量を超えれば行を生成せず `54000`。課金は `bytes` に含めるので、合算上限・COMMIT の移動（再課金なし）・`CLOSE`・savepoint の巻き戻しは変更なしで記録の分も扱う
- 指紋の件数・バイトの上限超過は `54000` で `DECLARE` が失敗し、カーソルを作らない。起点の消失は `55000`
- 残る隙: `Committed` 枝の検証（`validate_declare_inner`）は読み取り Tx を開く前の照会のまま。参照先が消えれば `55000`／`42501` で拒否する側に倒れる。#4403 で塞いだ
- 受理は閉じたまま（試験用の入口で開ける）。照合側の結線は #4402

## 実装記録（#4402: FETCH・MOVE ごとの再検査と閉鎖）

- 結線点: `EngineCore::recheck_held_cursor_before_motion` を、Tx 外・明示 Tx 内の `FETCH`／`MOVE` の 4 アームが登録簿の操作の直前に呼ぶ。`CLOSE`・`DECLARE` には掛けない
- 登録簿の判別: `cursor_registry_for` と同じ規則（Tx 登録簿に名前があればそちら）。Tx 登録簿の個体（`WITH HOLD` を含む）と不在は素通しで、後段の登録簿が `34000` を返す。記録の有無では判別しない
- 順序: 不在の `34000` → `check_caller`（`34000`・閉じない）→ 定義 `55000` → 権限 `42501` → 可視性 `55000`（閉じる）→ 登録簿の `fetch`／`move_cursor`（後退走査 `55000`・`ALL` の `54000`・閉じない）。失敗時は登録簿に入らず位置は動かない
- 読み取り源: `recheck_at_operation` が操作ごとに確定済みの読み取り Tx を 1 本開く（`BEGIN` スナップショットは使わない）。writer があれば `write_txn()` も渡し、両方が通るときだけ通す。ただし同じ Tx で DDL を積んだ後の `FETCH`／`MOVE` は従来どおり `0A000`（再検査より前）
- 閉鎖: held 登録簿からだけ外し、課金も差し引く。`ROLLBACK`／`ROLLBACK TO` で戻らない。記録の無い held 個体は fail-closed で `55000` で閉じる
- `57014`: 再検査の呼び出し先に名前付きの確認点は無い（単体テストで通過した確認点の一覧が空であることを固定）。`*_sweep_*` 系は削除・改名側の走査で、読み取り経路にはない。名前なしの確認点は記録に出ないため、呼び出しグラフでも読み取り経路に無いことを確かめた。万一 `Interrupted` が返れば各段の写像で `55000` の閉鎖に倒れる（fail-closed）。優先順位表への配置は #4410
- `BYPASSRLS` の剥奪: `ALTER ROLE ... BYPASSRLS` は `42501` で拒否され、`PolicyActor::from_session` の `bypass_rls` は常に `false`。宣言時と操作時が同じ値になるため、SQL から剥奪による `55000` は作れない（結合テストで前提を固定）。属性を付与できるようにするときは、`visibility_actor` が読み取り判定と同じ読み取り源から実属性を取り、可視性の指紋（`VisibilityPrint` が `bypass_rls` を比較に含む）で照合させること。受け皿の Issue は無く、オーナーの判断事項
- 受理は閉じたまま（試験用の入口で開ける）
- 対象外: `CLOSE` の照合・優先順位表の 1 か所化・`ALL` の `54000` との隣接（#4410）、Describe・portal の再開（#4405）、宣言の読み取り Tx 化（#4403）、`CLOSE ALL`（#4406）、網羅試験（#3341）

## 実装記録（#4403: 宣言の単一の読み取り Tx と一時表の拒否）

- 変更点: `declare_cursor_rows` は、確定状態を読む経路（Tx 外・writer 取得済みで dirty も DDL も無い明示 Tx）で入口に読み取り Tx を 1 本だけ開き、検証（`validate_declare_inner`・ビューの展開を含む）・権限ゲート・前提の記録・行の生成へ同じ Tx を渡す。`BeginSnapshot`・`Writer` 枝は従来どおり 1 つの読み取り源を使う
- 試験フック: `#[cfg(test)]` のスレッドローカル（`core/declare_stage_hook.rs`）で、`Entered`・`ReadSourceOpened`・`Validated`・`PremiseCaptured` の各段に別セッションのビュー置換を差し込む。結果の組は「置換前の行と指紋」か「置換後の行と指紋」だけになる（単体試験 `core/with_hold_declare_snapshot_tests.rs`）。Tx 内の `Committed` 枝は writer の permit を持つ宣言側と DDL が衝突するため差し込み試験を置かず、Tx 外と同じ実装を共有する
- parse 段の名前解決（search_path・修飾名から内部キー `#<schema_id>.<name>` への変換）は単一の読み取り Tx の外に残す。キーは再利用されず、参照先が消えれば同じ読み取り Tx の中で `42P01`／`55000` で拒否され、作り直されれば行と指紋（定義の版を含む）が新しい側で揃う
- 一時表: 一時表を含む `DECLARE ... WITH HOLD` は `route_temp_statement` 経由で `0A000`（`feature not supported: this statement is not supported on temporary tables`）。`pg_temp.` 修飾は `0A000`（`feature not supported: relations in this schema are not supported`）。カーソルは作られない。持ち越した後に同名の一時表を作っても、再検査は永続の relation の定義で照合するため、行・位置・閉鎖は変わらない。試験: `tests/sql_named/sql_cursor_with_hold_temp.rs`
- 受理は閉じたまま（試験用の入口で開ける）
- 対象外: Describe・portal の再開（#4405）、`CLOSE ALL`（#4406）、網羅試験（#3341）、本番での受理の開放（#4408）。一時表を含む WITH HOLD の受理は D4 の一時表の項で範囲外

## 実装記録（#4404: 中断 portal の保持行を手放す経路での個体の閉鎖）

- 入口: wire の `extended_query.rs` に portal の状態遷移の唯一の入口 `set_state` と、捨てる経路の入口 `release_portal` を置く。保持行（空でない `Suspended` の frames）を持つ portal を `Failed`・削除・置換・失効で手放すとき、束縛した `cursor_id` の閉鎖を `RetainedCursorSink`（`SessionTransaction` が実装）へ要求する。`max_rows` ちょうどで frames が空の `Suspended` は未送信の行が無いので閉じない
- 対象経路: `Failed` の Tx の Execute・Sync（`clear_all`・`retain_named_for_generation`）・Tx 終了後の失効・Close(Portal／Statement)・無名 portal の置換と簡易クエリ前の破棄・再開時の照合の失敗・再開の送出ループの失敗。`Done` への遷移は閉じない
- 構造の試験: `.state` の代入が `set_state` だけであること、`PortalStore` の変更系が `release_portal` を通ることをソースの形で固定する
- 印: `SessionTransaction::set_cursor_rows_pending` が `WITH HOLD` の個体に未送信行の印を付け外しする。印のある間の別の取得は `55000`（`CursorPendingInSuspendedPortal`。固定文言）。判定は不在の `34000` の後・後退走査の判定の前。`CLOSE` は印を見ない。印は COMMIT の移動を越えて残る
- 応答を届けられなかった取得: `take_cursor_motion` が直近の成功した `FETCH`／`MOVE` の個体 id を返し、拡張クエリの最初の Execute と簡易クエリ `run_statement_as` が、応答の失敗・暗黙 Tx の commit 失敗・`may_be_committed` への差し替えで、その個体だけを id で閉じる
- `55000` の後は明示 Tx が失敗し、次のメッセージ先頭の失効（purge）が名前付き portal を捨てて個体を閉じる（既存の失効規則のまま）
- 受理は閉じたまま（試験用の入口で開ける）。試験: `tests/wire_proto/wire27_with_hold_portal_release.rs`・`tests/sql_named/sql_cursor_with_hold_abandon.rs`・`extended_query.rs` の単体試験
- 対象外: 同じ Sync サイクルの portal の失効（#4409）、held の個体の portal への束縛・Describe・再開時の再検査（#4405）、優先順位表の 1 か所での結線（#4410）、`CLOSE ALL`（#4406）、受理の開放（#4408）、網羅試験（#3341）。簡易クエリの暗黙 Tx の commit 失敗・差し替えの閉鎖は engine 実装の経路を単体では固定しておらず、結合試験は未整備（#3341 で扱う）

## 実装記録（#4405: FETCH の portal の束縛・Describe・最初の Execute・再開での個体の照合と再検査）

- engine: `cursor_id`・`cursor_columns` は held 登録簿も引く（`Active` は Tx 登録簿 → held、`Idle` は held。`Failed` は `None`）。held の列の照会は宣言時のロールと一致しなければ `None`（`ctx` を取らない多層防御）。`cursor_identity` が id と `hold` を返す
- engine の公開入口: `check_cursor_caller_in_txn`（行 5 のみ。読み取り専用で閉じない）、`recheck_cursor_before_use_in_txn`（個体の照合 `34000` → ロール → D4 の再検査。`42501`／`55000` で held 登録簿から閉じ、ロールの不一致は閉じない。Tx 登録簿の個体は再検査しない）
- wire の `CursorBinding` は `Idle` の束縛を表すため世代を `Option` にし、Bind 時の `hold` を持つ。Bind は存在を漏らさないよう行 5（ロールと `ctx`）だけを照合する（D4 の再検査は掛けない）
- Describe(Statement) は held の個体に行 5 → 6 を掛ける。Describe(Portal) は、Bind 時に `WITH HOLD` の個体へ束縛した `FETCH` portal だけ、個体の照合と再検査の後に列を返す。`WITHOUT HOLD` の portal の Describe は従来のまま（PG17 との整合を変えない）。Describe の失敗は従来の Describe のエラーと同じく Tx の状態を変えない
- 同じ Sync サイクルで Tx 登録簿の `WITH HOLD` の個体へ束縛して `COMMIT` した後の Describe(Portal) は、世代が一致せず `34000`（fail-closed）
- 再開は、世代と id の照合 → engine の公開入口 → 既存の読み取り権限ゲートの順。どれで拒否しても portal を `Failed` へ倒し、保持行を持つ portal は束縛した個体を閉じる（ロールの不一致でも閉じる）
- 失敗済みの Tx は新しい照合・再検査・閉鎖を行わない（Describe の `25P02` は #4407）
- 受理は閉じたまま。試験: `tests/wire_proto/wire27_with_hold_portal_binding.rs`・`wire15_cursor_portal_binding.rs`（`WITH HOLD` の節）・`tests/sql_named/sql_cursor_with_hold_recheck.rs`
- 対象外: 失敗済み Tx の Describe（#4407）、受理の開放（#4408）、網羅試験・3 テナントの越境試験・PG17 の実測（#3341）

## 実装記録（#4406: `CLOSE ALL`）

- 構造: `CursorStatement::CloseAll`（公開 enum への variant 追加。BREAKING CHANGE）・`validate_close_tokens(tokens, accept_close_all)`・`CursorRegistry::close_all`（本数と課金を 0 に戻す）・`SessionTransaction::close_all_cursors`（`Active` は両登録簿、`Idle` は held 登録簿。それ以外の状態は `internal_error` で閉じない）。タグは `SqlOutcome::CloseCursor` で件数は返さない
- 受理の入口: `WITH HOLD` と同じ `with_hold_cursors_accepted`（試験用の入口 `accept_with_hold_cursors_for_tests`）で開く。当時の既定は `42601`。D3 が両者の同時の開放を定めているため新しいフラグは作らず、#4408 が入口を取り除いて同時に開いた
- ロールの照合も D4 の再検査も掛けない（ロールに関わらず全て閉じる）。`ROLLBACK`・`ROLLBACK TO` で戻らない
- 優先順位の行 1〜4 は既存の parse 前の判定で効く（`Failed` は `25P02`・期限切れの最初の文は `54000`・文数と持続時間の上限）。カーソルは閉じない
- Tx 文脈の無い入口（`dump_restore` の SQL 実行・HTTP の DDL）は `Close` と同じ固定の `34000`。登録簿が見えないため、成功を装わない
- `search_path` の除外（`temp_route.rs`）と権限ゲート（`NotApplicable`）は `Close` と同じ
- 引用付きの `CLOSE "ALL"`: 字句解析後は `Ident` で区別できず、`CLOSE ALL` と同じに読む（意図した差。PG17 は `ALL` という名前のカーソルだけを閉じ、無ければ `34000`。2026-12-24 に `postgres:17.11` で実測）。区別するには lexer の変更が要り、他の文種へ波及するため行わない。試験で固定
- 試験: `tests/sql_named/sql_cursor_close_all.rs`・`tests/sql4406_close_all_txn_expiry.rs`（実時間に依存するため単独）・`tests/wire_proto/wire15_cursor.rs`（タグ）・`sql/cursor.rs` の単体試験
- 対象外: 本番での受理の開放（#4408）、`CLOSE <name>` のロールの照合・優先順位の 1 か所での結線（#4410）、プーラー向けの文書（#4412）、`DISCARD ALL`（#3545）、網羅試験・PG17 の実測（#3341）

## 実装記録（#4407: 失敗済みの Tx の Describe）

- 判別: Bind 時に held 登録簿の個体へ束縛したかを `CursorBinding.in_held_registry` に記録する（`SessionTransaction::cursor_in_held_registry`）。失敗済みの Tx では登録簿を引けず、`hold` は Tx 登録簿の `WITH HOLD` も含むため、これらでは判別できない
- Describe(Portal): 失敗済みの Tx で、held 登録簿の束縛の `FETCH` と、束縛を欠く `FETCH`（fail-closed）を `25P02` で拒否する。照会・再検査・閉鎖・portal の状態変更をせず、`take_failed_error` を呼ばない（`54000` を消費しない）。Tx 登録簿の束縛・`FETCH` 以外は従来どおり受理する
- Describe(Statement): 失敗済みの Tx の `FETCH` を、照会より前に `25P02` で拒否する（候補。直す箇所は D2 の未決事項）。2026-12-22 に `25P02` で確定（#4502）
- 生きた portal が失敗済みの Tx に残る経路: Sync を挟まずに Bind した名前付き portal の後に、簡易クエリのエラーまたは期限切れで失敗した場合
- 試験: `tests/wire_proto/wire27_with_hold_portal_binding.rs`（`failed_tx_*`・簡易クエリと拡張クエリの両方で `ROLLBACK` 後に同じ位置から再開）・`tests/wire27_with_hold_failed_describe_expiry.rs`（実時間に依存するため単独）
- 受理は当時閉じたまま（#4408 で開放）
- 対象外: PG17 の実測（#3341）、本番での受理の開放（#4408）、優先順位の結線（#4410）

## 実装記録（#4408: 受理の開放）

- 変更: 試験用の入口 `accept_with_hold_cursors_for_tests` とフラグ `with_hold_cursors_accepted` を取り除いた（BREAKING CHANGE）。`validate_declare_tokens`・`validate_close_tokens` は引数を持たず、`WITH HOLD` と `CLOSE ALL` を常に受理する。CLI・環境変数・feature で閉じ直す経路は作らない
- 既定で受理する形: Tx の外・中の `DECLARE ... WITH HOLD`（末尾 `;` 付きの単独送信を含む）と COMMIT 後の `FETCH`、`CLOSE ALL`
- 拒否のまま固定した形: `BINARY`（`0A000`。`WITH HOLD` との併用も）、一時表を含む宣言（`0A000`）、行ロック句つき（`42601`。`DECLARE` の内側は行ロックの解析対象外で、構造検証の段で拒否）。Tx 文脈の無い入口の `DECLARE` は `25P01`・`CLOSE ALL` は `34000` のまま
- 試験: `tests/sql_named/sql_cursor_with_hold.rs`・`sql_cursor_close_all.rs`・`sql_cursor_pg17_parity.rs`・`sql_cursor.rs`、`sql/cursor.rs` の単体、`tests/wire_proto/wire15_cursor.rs`
- 対象外: 応答の優先順位の結線と同じ Sync サイクルの portal の破棄（#4409・#4410）、常駐量の実測とプーラー向けの文書（#4411・#4412）、網羅試験・越境試験・PG17 の実測（#3341）、`DISCARD ALL`（#3545）

## 実装記録（#4409: 同じ Sync サイクルの中断 portal の保持行の破棄）

- 入口: `PortalStore::expire_unsent_rows_of_ended_txn`。`purge_expired_portals` が、Sync を越えた portal の既存の失効の後に `in_transaction_generation()` を渡して呼ぶ（呼び出しは `post_auth_loop` の先頭の 1 か所のまま）
- 対象: `survived_sync == false`・`WITH HOLD` 束縛・保持行あり・束縛時の世代が現在の Tx の世代と異なる portal。`set_state` で新しい終端状態 `PortalState::Expired` へ移し、個体の閉鎖は `set_state` が行う（portal は消さない）
- 判定に `active_generation` を使わない理由: 復帰できるエラーの間は `None` になり、`ROLLBACK TO` で再開できる portal まで捨てるため。`Idle` で束縛した portal は終わった Tx が無いので対象外
- Execute: `Expired` の portal は束縛の照合に依らず `34000` で拒否し `Failed` へ移す（`UnknownPortal`・`PortalFailed` の `08P01` にしない）。2 回目は既存どおり `PortalFailed`
- `WITHOUT HOLD` と `FETCH` 以外の portal: 対象外で挙動は変わらない（`wire15_cursor_portal_binding` の既存試験が無変更で通ることで確認）
- 対応しない: 同じ `'Q'` の中の `COMMIT; FETCH ...` は `55000` のまま。パージはメッセージの先頭でしか走らず、`55000` は位置を動かさないので未受信の行を飛ばさない（fail-closed）
- 試験: `extended_query.rs` の単体と構造試験、`tests/wire_proto/wire27_with_hold_portal_release.rs`。`state=may_be_committed` 経路と遅延 FK の `23503` の結合試験は未整備（#3341 で扱う）
- 対象外: 優先順位の 1 か所での結線（#4410）、網羅試験・越境試験・PG17 の実測（#3341）

### 実装記録（#4410）

- 結線点: `crates/engine/src/core/cursor_precedence.rs`。行 5（個体の照合）→ 表の外の `0A000`（DDL 後の版照合）→ 行 6（D4 の再検査）→ 行 7（登録簿）を `EngineCore::apply_cursor_precedence` が表の順に適用する。SQL の `FETCH`／`MOVE`／`CLOSE <name>`／`CLOSE ALL` と wire の確認（`check_cursor_operation_in_txn`: Bind・Describe(Statement／Portal)・再開）はここだけを通る
- 適用範囲（`CursorOperation::last_row`）: `CLOSE ALL` は行 4、`CLOSE <name>`・Bind は行 5、Describe は行 6、`FETCH`／`MOVE`・再開は行 7（再開は自分の portal なので行 7 は対象外）
- 行 1〜4・8 の判定箇所（`PrecedenceRow` の doc にも記す）: 行 1・2 は SQL の parse 前判定・wire の先頭の `Failed` ゲート、行 3 は parse、行 4 は `execute_parsed_in_txn_inner` の `check_and_register_statement`、行 8 は wire の応答経路（`close_moved`・`set_state`）。再開は新しい文ではないので行 4 は掛けない
- 表の外の既存ゲート: `0A000` は行 5 の後・行 6 の前（`CLOSE` には掛けない）。#1967 の読み取り権限ゲートは最初の Execute では engine の実行の前に走るが、`FETCH` の portal は表を参照せず判定が通る前提で位置を動かさない。再開では行 6 の後
- 削除した公開関数（BREAKING）: `EngineCore::check_cursor_caller_in_txn`・`recheck_cursor_before_use_in_txn`。置き換え先は `check_cursor_operation_in_txn(ctx, session, txn, CursorCheck, &CursorTarget)`
- 最初の Execute の順序の是正: wire の事前の照合・再検査をやめ、`BoundCursorScope` で portal の束縛の期待値を engine の `FETCH` へ渡す。行 4 の `54000` が個体の入れ替わり・`REVOKE`・ロールの不一致より先に効き、個体は閉じない。束縛が無い `FETCH` は従来どおり `34000`
- 記録の無い held 個体: Bind は `55000` で閉じない。`CLOSE` は素通しで閉じる。それ以外は行 6 の `55000` で閉じる（`Active` の `FETCH`／`MOVE` の扱いを `Idle` と揃えた）
- `57014`: 再検査の呼び出し先に確認点が無い（#4402）ため置かない。見つかれば行 6 と行 7 の間へ足す
- 行 7 の `ALL` の `54000` は、SQL では `DECLARE` の時点で行集合が `max_result_rows` で切られ到達できない。`#[cfg(test)]` のフックで `FETCH` の上限だけを下げ、engine の単体で固定した（savepoint があれば復帰でき、`MOVE ALL` は対象外）
- テスト: `core/cursor_precedence.rs`（構造・適用範囲・行 7）、`tests/sql_named/sql_cursor_precedence.rs`、`tests/sql4410_cursor_precedence_expiry.rs`、`tests/wire_proto/wire27_cursor_precedence.rs`、`extended_query.rs` の構造試験
- 対象外: 解放の各出来事の網羅試験・越境試験・PG17 の実測（#3341）。Describe(Statement) の失敗済み Tx の扱いは未決のまま挙動を変えない（2026-12-22 に確定。#4502）

## 実装記録（#4411: 持ち越したカーソルの常駐量と応答の生成時のピークの実測）

- 追加: 手動ベンチ `held_cursor_memory_bench`（`crates/wire-server/benches/`。`harness = false`・`test = false`・`required-features = ["bench-internals"]`）。
  wire-server の `[features]` に `bench-internals = ["engine/bench-internals"]` を足した（転送だけで依存は増えない）。既定ビルドではベンチもアクセサも現れない
- engine: `SessionTransaction::cursor_charged_bytes`（`bench-internals` 限定・読み取り専用）。返すのは Tx 登録簿と held 登録簿の課金済みバイト数の合計だけで、
  行・テナント・カーソル名は返さない。RLS・権限・fail-closed の経路には触れない
- production の挙動・上限（16 本・16 MiB・結果行数・応答バッファ 1 MiB）は変えていない
- 結果: 上の「D5 の実測（#4411）」と「Q2 の再判断の材料」。Q2 の決定は変えず、プロセス全体の上限の要否はオーナーへ報告する（2026-12-22 に再判断。#4502）
- 対象外: プロセス全体の常駐量・保持時間の上限の実装と課金式の補正（オーナーの Q2 の再判断待ち。要と判断されたら承認を経て起票する。「新規の候補」節）。2026-12-22 に再判断した（#4502）

## 実装記録（#4412: プーラーの利用条件の利用者向け文書）

- `README.md` の「持ち越したカーソル（WITH HOLD）とコネクションプーラーの利用条件」に、D3 の利用条件（`ROLLBACK` 先行 → 既存の初期化 → `CLOSE ALL` の成功確認・失敗した接続の破棄・`DISCARD ALL`（#3545）まで接続を破棄する既定）を書いた。`CLOSE ALL` はリセット文の代わりにしない
- 試験 `tests/wire_proto/wire27_with_hold_pooler_reset.rs`: 手順の後の `34000`、`Failed` の中の `CLOSE ALL` が `25P02`・`ROLLBACK` では持ち越しが残ること、`CLOSE ALL` を欠く対照、同じロールの新規接続からの `34000`
- エンジン・wire の挙動の変更なし。対象外: `DISCARD ALL`（#3545）・網羅試験・PG17 の実測（#3341）

## 実装記録（#3341: 解放の契機と越境の試験）

- 本番コードは変えていない。解放の仕組み（#4399〜#4412）を、層 A（engine）と層 B（wire）の試験で固定した。
- 層 A
  - `sql_cursor_with_hold_release.rs`: D2 の `ROLLBACK`・`Failed` の後の `ROLLBACK`・復帰できる／できない文のエラー・`CLOSE` の非巻き戻し・上限超過は解放の契機でないこと・暗黙 Tx の最後の文の id による閉鎖（D6）。
  - `sql_cursor_with_hold_recheck_sql.rs`: D4 の列単位 `REVOKE`・SCHEMA `USAGE`・`FORCE`・所有者の変更・自／他テナントのポリシー変更・行の書き込み、行 5 > 行 6・行 6 > 行 7・行 6 は `CLOSE` に掛からないこと。
  - `sql3341_with_hold_release_expiry.rs`（単独）: 持続時間の超過の後の `COMMIT`／`ROLLBACK` で、その Tx の個体だけが解放され、持ち越し済みの個体の位置と超過前の `CLOSE` が保たれること。
- 層 B
  - `wire27_with_hold_tenant_boundary.rs`: 3 テナントに `Public`・`Private` を混在させ、持ち越し個体の結果が持ち越さない `SELECT` と一致すること（他テナントの `Private` は 0 件、`Public` は宣言時のまま）、他テナントの書き込みで変わらないこと、別接続・再接続は不在名と同じ `34000` であること。
  - `wire27_cursor_precedence.rs` への追記: 行 6 は `CLOSE` に掛からない、行 5 > 行 6（`SET ROLE`）。
  - `wire27_with_hold_disconnect_release.rs`（単独）: 切断と `READ_TIMEOUT` の後に、途中の Tx の writer と held 登録簿が解放されること。
- SQL から到達できず固定していないもの: matview の再定義（`DECLARE` が matview を読めない。`cursor_recheck/tests.rs` の単体で固定済み）。
- 先行 PR から #3341 へ回された試験のうち、本節の時点で未実装だったものの後の扱い
  - 行 8（中断 portal の保持行の上限）・名前付き portal を中断した後の `may_be_committed`・`Failed` の経路・遅延 FK・版の導入前の relation: #4559 で固定
  - 簡易クエリのエンコード失敗・`drop` の観測点: wire から作れない・観測できない（#4559 の節）
  - 保持量の合算の観測: #4573 で固定

## 実装記録（#3545: `DISCARD ALL`）

- `DISCARD ALL` でセッションの状態をまとめて初期化する（held 登録簿・名前付きの準備済み文・ロール・設定・一時表・採番状態ほか）。Tx の中・複数文・先行 Execute のある Sync 区間は `25001`、個別形は `0A000`。範囲・PG17 との差・実測は [discard-all.md](discard-all.md)
- 上の「現状」の表と「Q5」の記述は起票時点の記録で、書き換えていない。`DISCARD ALL` が入ったため、プーラーの利用条件は `DISCARD ALL` を使う手順に更新した（`README.md`）
- 試験: `tests/sql_named/sql_discard_all.rs`・`tests/wire_proto/wire27_discard_all.rs`。照合: `scripts/pg17_compare/discard_all`

## 実装記録（#4503: 元に戻す変更と所有者の INHERIT）

- 版の表は `row_security_state_revision`・`row_security_policy_revision`・カウンタ `row_security_revision_counter`（`catalog/visibility_revision.rs`）。表の `DROP`・改名の掃除・移送は `row_security` の既存の掃除に束ねた（名前付きの中断点は足していない）
- 所有者の継承は `catalog/privilege/owner.rs` の `InheritedOwnership`。`is_owner_in_txn`（DDL の所有者検査）は変えていない
- 試験: `cursor_recheck/tests.rs`・`visibility_revision/tests.rs`（単体）、`tests/sql_named/sql_cursor_with_hold_recheck_sql.rs`（SQL 経由。他テナントは `tb_bob` で確認）
- 対象外: `BYPASSRLS` を読み取りの判定へ効かせること（付与できないため宣言時と操作時が同じ値。結線時は #4402 の注記に従う）。権限側（`relation_grants_in_txn`）を同じ型へ寄せる整理（挙動を変えないため本 Issue では行わない）

## 実装記録（#4504: 中断 portal の再開・失敗からの復帰で行を飛ばさない）

- 入口: engine に `SessionTransaction::close_cursor_by_id`（hold を問わず id で閉じる。`close_abandoned_cursor` の意味は変えない）。wire は `close_moved`（応答を届けられなかった取得）と、`Failed` の Tx の `RetainedCursorSink::close_abandoned` がこれを使う。再開の失敗は `abandon_resumed_portal`（個体を閉じて portal を `Failed` へ倒す）に束ねた
- 再現した形: 最初の Execute の応答の失敗（保持バイト上限の `54000`）の後の `ROLLBACK TO`、中断が成功した後に別メッセージの失敗で Tx が `FailedRecoverable` になり Sync が portal を捨てた後の `ROLLBACK TO`。どちらも修正前は飛ばした位置から行を返した
- 再開の送出ループの失敗は wire からは届かない（失敗後は `ignore_till_sync` で Sync まで読み捨て、Sync で Tx が `Failed`／`Idle` のため `clear_all` が portal を捨てる）。関数単位では欠けた行から再開しうるため、多層防御として `FETCH` 以外の portal も `Failed` へ倒す
- 試験: `tests/wire_proto/wire15_cursor_portal_binding.rs`・`tests/sql_named/sql_cursor_with_hold_abandon.rs`・`cursor.rs` と `extended_query.rs` の単体試験
- 簡易クエリ側の同じ閉鎖は #4558 で対応した。対象外: PG17 の実測。受け皿は #4559

## 実装記録（#4558: 簡易クエリの閉鎖を拡張クエリと一本化）

- 簡易クエリの閉鎖を `close_moved` へ置き換え、応答を届けられなかった取得が動かした個体を hold を問わず id で閉じる
- 簡易クエリの応答のエンコード失敗は復帰不可（`XX000`）で、`ROLLBACK TO` も `25P02` になる。`WITHOUT HOLD` の行飛ばしは現行の経路からは届かず、この変更は多層防御
- 修正前に落ちたのは閉鎖の関数を直接呼ぶ単体テスト（`simple_query.rs`）。エンコード失敗を注入して実経路を通すテストは修正前でも通る
- 対象外: `may_be_committed` などの結合テストと PG17 の実測（#4559）

## 実装記録（#4502: 未決事項の決定の反映）

- Describe(Statement) の `25P02` と Q2 の再判断（2026-12-22）を本 ADR へ反映した。文書とコメントだけの変更で、挙動と試験の変更は無い
- Describe(Statement) は実装済み（#4407）の挙動で確定した。課金式の補正（#4535）と合計の上限（#4536）は未実装（補正はその後 #4535 で実装した。合計の上限は #4536 で入れないと決定した）

## 実装記録（#4535: 課金式の補正）

- 式（`crates/engine/src/sql/cursor.rs`）: 行は `size_of::<ResultRow>()` + セルの合計、セルは `size_of::<Cell>()` + 中身
  （`join::cell_payload_bytes` で数える。JOIN の生成予算と同じで、scan とは一部の型で差がある。`BIT` は展開後のビット数）。`id`・`score` は `ResultRow` に含むので、
  従来の固定 16 は足さない。どの型でも従来の値を下回らない
- 上限（16 本・16 MiB）・SQLSTATE・文言・判定点は変えていない。互換性の差は、値が小さく列の多い行で `DECLARE` の `54000` が早まること
- 従来の式は `estimate_cell_value_bytes`・`estimate_result_value_bytes` に改名して残し、カーソル以外の数値は変えていない

| 箇所 | 決定と理由 |
| ---- | ---------- |
| `cursor.rs` の `declare_with_hold` | 補正する（対象） |
| `sql/sequence_scan.rs` の `charge_row`・`merge`、`core/routine_call.rs` の走査結果の合計 | 波及しない。`Cell` の構造体を加算済みか、走査側が検査済み |
| `sql/subquery.rs`（スカラー投影の統合・相関スカラー集計の表・述語の表） | 波及しない。構造体を別に数えているか、外側を scan が検査済み |
| `sql/scan.rs` の式の投影、`join`・`set_op`・`window`・`recursive_eval` | 変えない。構造体を別に計上済み |
| `sql/udf_call.rs` の `estimated_cell_bytes`、`sql/group_by.rs` の固定分 | 変えない。通常の `SELECT`・集計の上限に効く |
| `wire-server` の中断 portal の保持上限 | 変えない。別の予算 |

- 生成予算との差: `GROUP BY` は 1 セル 8 バイトで数えるため、生成を通り登録で `54000` になる形がある。`NUMERIC` は課金が十進表記の
  長さを足すが、scan の列の直接投影は 0 で数えるため同じ形になりうる。いずれも登録されない（安全側）
- 数えないもの: allocator の確保単位・`Vec` の余剰容量・列メタデータ
- テスト: `cursor.rs` の単体テスト、`tests/sql_named/sql_cursor_with_hold.rs`（`NULL` 主体の持ち越しと 3 テナントの非観測）。
  `GROUP BY` の登録時の拒否は、登録時の境界の単体テストで代える
- 実測: 「再計測（#4535）」。プロセス全体の合計の上限（#4536）は、この実測を受けて入れないと決定した

## 実装記録（#4536: 合計の上限を設けない決定の反映）

- プロセス全体の合計の上限を入れない決定（2026-12-22）を本 ADR へ反映した。文書だけの変更で、挙動と試験の変更は無い
- 決定と理由は「決定」節の「合計の上限の再判断」

## 実装記録（#4559: 残りの結合テストと PG17 の実測）

- 本番コードは変えていない。結合テストと照合シナリオの追加だけ
- 試験の対応
  - `wire27_cursor_precedence_expiry.rs`（単独）: 期限切れの後の Parse・Bind・Execute の `54000`（1 回）→ `25P02`、中断 portal を残した期限切れ
  - `wire_proto/wire27_with_hold_abandon_paths.rs`: 名前付き portal を中断した後の `may_be_committed` と遅延 FK の `23503`、`Failed` の 3 経路（Execute・Sync・`ROLLBACK`）と savepoint、複数文の暗黙 Tx の commit 失敗と差し替え、行 8
  - `sql_named/sql_cursor_with_hold_pre_revision.rs`: 定義の版の表を持たない DB での定義の再検査。コミット境界の許可リストの検査は `crates/engine/src` だけを走査するため、この試験の追加で項目は増えない。他テナントの非 public の行を読み先の `tb` に置き、返る値を照合する
  - 3 テナントの fixture は `tests/common/with_hold_world.rs`。受信した全バイトに他テナントの非 public の印とテナント名が無いことを確かめる。残ったカーソルは末尾まで読んで全行を照合し、`big` にも他テナントの非 public の行を置く
- 照合環境: `postgres:17.11`（`sha256:ff87138949ad`）。wire-server の製品コードは `a6780a3b2` と同じ。シナリオは `scripts/pg17_compare/with_hold/`
- wire から作れない形と理由
  - 簡易クエリの応答のエンコード失敗: 正しい入力から起こせない（`simple_query.rs` の単体で固定）
  - 再開の送出ループの失敗: 多層防御の経路で届かない（単体で固定）
  - matview の再定義: `DECLARE` が matview を読めない
  - `BYPASSRLS` の剥奪: SQL から付与できない
  - 行 7 の `ALL` の `54000`: SQL では `DECLARE` の時点で切られる
  - 登録簿の drop の直接観測・保持量の合算: wire に観測点が無い（切断の解放は `wire27_with_hold_disconnect_release.rs`。保持量の合算は engine の入口から #4573 が固定）
- 観測した別件（#4570 で修正）: 同期レプリケーションの確認が取れないと、OID の予約の commit が確認待ちの対象になり、何も確定していない複数文の簡易クエリが `state=may_be_committed` と状態バイト `T` を返していた。試験の回避策（予約を先に済ませる）は外した（`wire-multi-statement.md`「実装記録（#4570）」）

## 実装記録（#4571: 失敗済みの Tx の見つからない portal の Describe）

- 失敗済みの Tx では、見つからない portal の Describe(Portal) を `25P02` にする（`handle_describe_body`。Execute と同じく portal の有無より状態を先に見る）。本体の構造検証の `08P01` はそれより先。`take_failed_error` は呼ばない（`54000` を消費しない）
- portal の破棄の時点は変えない。`ROLLBACK`・`ROLLBACK TO` の後は `08P01` のまま
- 対象は、Sync を越えて破棄された portal、Sync で破棄された無名 portal、未登録・Close 済みの名前。区別しない
- 採らなかった案: (1) `Failed` の間は portal の破棄を遅らせる（保持行が延び、#4504 で塞いだ行飛ばしが再び開く）。(2) 破棄した名前を覚えて `25P02` と `08P01` を分ける（世代・Close・再 Bind・`ROLLBACK TO` の追跡が要り、得られるのは拒否どうしの区別だけ）
- 照合環境: `postgres:17.11`（`sha256:ff87138949ad`）。`scripts/pg17_compare/with_hold/failed_txn.scn` の (6)〜(12)。無名 portal と、Sync を挟まない簡易クエリは未実測（ドライバで表せない）
- 試験: `wire_proto/wire11_portal_txn_lifetime.rs`・`wire_proto/wire27_with_hold_portal_binding.rs`・`wire27_with_hold_failed_describe_expiry.rs`・`wire27_cursor_precedence_expiry.rs`
- 対象外: 同じ Sync サイクルで生きている portal のうち、Tx 登録簿の個体の `FETCH` と `FETCH` 以外の Describe は、従来どおり受理する（D2。PG17 は未実測）。`ROLLBACK TO` の後の再開は意図した差のまま

## 実装記録（#4573: 再検査の記録の課金を SQL 経由で固定）

- 本番コードは変えていない。`tests/sql_named/sql_cursor_with_hold_premise_budget.rs` を追加しただけ
- 観測の方法: `execute_sql_in_txn` の `DECLARE` の `54000`。行の課金を上限の手前に固定し、記録の量はビュー本文の長さだけで変える。すべての `54000` に、記録を小さくした対照か記録を持たない対照を置く
- 試験の対応
  - `record_size_alone_decides_whether_a_hold_declare_fits`: 行集合が同じで記録の量だけが違う 2 つの `WITH HOLD` の成否が分かれ、失敗した宣言は登録も課金も残さない
  - `record_bytes_stay_charged_across_commit_until_close`: 記録の分は Tx 登録簿にある間も持ち越した後も数えられ、`CLOSE` で空く
  - `records_of_both_registries_are_summed`: 2 つの登録簿の記録は合算で判定される
- 本数の合算は `sql_cursor_with_hold.rs` が固定済みで、追加していない
- 変異の確認（一時的に入れて新しい 3 件を実行し、戻した）
  - `premise_charge_bytes` が常に 0（記録の課金を外す）: 3 件とも失敗
  - `declare_with_hold` の登録時だけ記録を 0: 合算の 2 件が失敗。1 件目は行の生成前の差し引きが `54000` を返すので通る
  - `rows_budget_after_premise` が差し引かない: 3 件とも通る。登録時の判定が同じ `54000` を返し、行を生成する前に止めるかどうかは `wire_code` では区別できない

## 実装記録（#4574: 同じ Sync サイクルで生きている portal の Describe）

- 判定は `describe_portal_rejected_while_failed` の 1 条件。失敗済みの Tx では、結果列を持つ portal を `25P02` にし、持たない portal は `NoData`。文の種類と登録簿の区別は使わない
- 応答は固定文言で、列・カーソル名を含まない。照会・再検査・閉鎖をせず、`take_failed_error` を呼ばない。本体の構造検証の `08P01` はそれより先
- `CursorBinding::in_held_registry` は読み手が無くなったので削除した。engine の公開 API は変えない
- **挙動の変更**: Tx 登録簿の個体の `FETCH` と `FETCH` 以外の行を返す portal は、受理から `25P02` に変わる
- 照合環境: 2026-12-24、`postgres:17.11`（`sha256:ff87138949ad`。PostgreSQL 17.11）。`scripts/pg17_compare/with_hold/failed_txn_live_portal.scn` を 2 回流して一致

| 形（同じ Sync サイクル。割り込んだ簡易クエリで失敗） | PG17 | 修正前 | 修正後 |
| -- | -- | -- | -- |
| `SELECT`・1 行で中断した `SELECT`・`INSERT ... RETURNING`・`EXPLAIN`・`SHOW search_path` | `25P02` | 列情報 | `25P02` |
| Tx 内で宣言した `WITHOUT HOLD`・`WITH HOLD` の `FETCH` | `25P02` | 列情報 | `25P02` |
| 前の Tx から持ち越した `WITH HOLD` の `FETCH` | `25P02` | `25P02` | `25P02` |
| 実行の失敗（`23505`）の後の名前付き `SELECT` | `25P02` | 列情報 | `25P02` |
| `INSERT`（`RETURNING` なし）・`MOVE`・コメントだけの文・失敗の後に Bind した `ROLLBACK` | `NoData` | `NoData` | `NoData` |
| 無名 portal の `SELECT`（解析の失敗） | `25P02` | `25P02` | `25P02` |
| 無名 portal の `SELECT`（実行の失敗） | `NoData` | `25P02` | `25P02`（差。拒否側を維持） |
| 回復後: `ROLLBACK TO`（savepoint の前に作った portal） | 列情報 | 列情報 | 列情報 |
| 回復後: `ROLLBACK`、`ROLLBACK TO`（savepoint の後に作った portal） | `34000` | 列情報 | 列情報（差。契約を変えない） |

- 試験: `wire_proto/wire11_portal_txn_lifetime.rs`・`wire_proto/wire27_with_hold_portal_binding.rs`・`wire27_with_hold_failed_describe_expiry.rs`、単体は `extended_query.rs`
- 対象外:
  - Describe(Statement) の `FETCH` 以外は失敗済みの Tx でも受理する（#4583 で、結果列を持つ文を `25P02` に変えた。下の「実装記録（#4583）」）
  - 拡張クエリの Parse は `;` だけの文を `42601` にする（PG17 は空の文として受理する。実測）

## 実装記録（#4583: 失敗済みの Tx の Describe(Statement) と空文の Bind）

- Describe(Statement) は、文を引いた直後に状態を見て応答を決める。結果列を持つ文は固定文言の `25P02`、持たない文は
  公告 OID の `ParameterDescription` と `NoData`。照会・再解決・権限の再検査・列の導出へ進まない（`DROP`・`REVOKE` の後も
  応答が変わらない）。`take_failed_error` は呼ばない
- 例外: 対象は `Parameterized` で保持する文（`$n` を持つ文と、Parse 時の畳み込みがセッション TimeZone を読んだ文）。
  公告 OID は表の列型に由来するため、Parse の時点で Describe が成功した主体（現在ロール）にだけ受理して返す。
  それ以外は `25P02`（`$n` が無く公告 OID が空の文も同じ判定）。Parse の時点で正常時と同じ Describe の判定を 1 回掛けて結果を文に残し、失敗した Tx では照会しない
  （SCHEMA の USAGE が無いロールへ型を返さない。SQL-40・RLS-12 ポインタ。このロールの形の PG17 との照合は未実測）。
  Parse の後の `GRANT`・`REVOKE` は、失敗した Tx の応答に反映しない
- 「結果列を持つ文か」は engine の `PreparedSql::returns_rows`（構文形だけの網羅 `match`）で決める。Describe の
  `Some`／`None` との一致は `core/returns_rows_tests.rs` が固定する
- 空文の Bind は `25P02`（期限切れの未通知があれば `54000` を 1 回）。空文の Parse と、失敗前に Bind した空の portal の
  Describe・Execute は変えない
- 本体の構造検証の `08P01` と、未登録の文の名前の `08P01` が先なのは変えない（PG17 の未登録の名前は `26000`）
- **挙動の変更**: 失敗した Tx で受理していた Describe(Statement) と空文の Bind が `25P02` になる
- 照合環境: 2026-12-29、`postgres:17.11`（`sha256:ff87138949ad`）。`scripts/pg17_compare/failed_txn/` の 2 本は修正後に一致。
  `with_hold/` の記録は、本変更の前後で本 DB 側の出力が同一（新しい差は無い）

| 形（失敗済みの Tx。文は Describe の場合 Tx の外で Parse 済み） | PG17 | 修正前 | 修正後 |
| -- | -- | -- | -- |
| Describe: `SELECT`（`$n` の有無）・`INSERT`／`UPDATE`／`DELETE ... RETURNING`・`EXPLAIN`・`SHOW` | `25P02` | 列情報 | `25P02` |
| Describe: `FETCH` | `25P02` | `25P02` | `25P02` |
| Describe: `INSERT`・`UPDATE`・`DELETE`（`RETURNING` なし）・`SET`・`SAVEPOINT`・`ROLLBACK`・`COMMIT`・`MOVE`・DDL・コメントだけの文 | `NoData` | `NoData` | `NoData` |
| 空文の Parse（失敗の後） | 受理 | 受理 | 受理 |
| 空文の Bind（Parse は失敗の後・前） | `25P02` | 受理 | `25P02` |
| 回復後（`ROLLBACK`・`ROLLBACK TO`）の Describe・Bind・Execute | 成功 | 成功 | 成功 |

- 試験: `wire_proto/wire11_failed_txn_describe_statement.rs`・`wire27_cursor_precedence_expiry.rs`・
  `wire27_with_hold_failed_describe_expiry.rs`

## 判断記録

| 項目 | 内容 |
| ---- | ---- |
| 判断 | Q1〜Q6 はすべて提案どおり（Q3 は案 A）。PR レビューで加わった D4 の再検査・D6 の拒否・参照先の定義の照合も採用。D1〜D8 は上の決定を前提とする |
| security-auditor の監査 | P1 3 件（プーラーでの持ち越しカーソルの消去手段・ロールを落とした後の読み取り・COMMIT 成功後の応答失敗）と P2 の指摘を本 ADR に反映済み |
| PR レビューでの追加 | PR #3544 のレビュー指摘で、D4「権限と可視性の再検査」（参照先の権限・ポリシーの変更で持ち越しカーソルを閉じる）、D3「プーラーの利用条件」、D6 の「応答を届けられない場合は閉じる」規則と未送信行の残る個体への操作の拒否、D2 の表の細分化を加えた。その後の巡で、D4 の定義の再検査（ビューの置換で持ち越した行を読み続けられる P0 への対応）、D6 の保持行を手放す全経路の不変条件と簡易クエリの順序を加えた。続く巡で、relation の作成ごとの識別子の新設、宣言時の単一スナップショット、Describe(Portal) の照会、プーラーの利用条件の書き直し（`CLOSE ALL` を初期化の代わりにしない）、一時表の扱い、指紋の課金を加えた。D4 の再検査・D6 の拒否・定義の照合は、オーナーが採用を決定した |
| #3573 での追記 | PR #3544 のレビュー指摘（P0）への対応として、D4「照合の基準」へ、操作ごとに入口で開いた 1 つの読み取り源を全段へ渡すことを追記した。代替案へ「段ごとに別の読み取り」を追加 |
| 受容した差（#3591） | 権限を失ったロールが `42501`／`55000` の差から、同じテナント内で参照先の定義が変わった事実を知れることを、D4 の判定順を保つ代わりに受容した。オーナーの決定は 2026-11-25（D4 の「受容した観測の差」） |
| #3631 での追記（2026-12-13） | オーナーが Issue #3631 のコメントで推奨案を採用した。意見が分かれた 3 点は、失敗済みの Tx の Describe(Portal) は `25P02`、`COMMIT` の直後で Sync の前の `FETCH`／`MOVE` は `34000`、D4 と D7 は Tx 登録簿の個体を再検査しない側に揃える。同じ Sync サイクルの portal の `34000` は #3340 での破棄の時点の変更を要する。Describe(Statement) は未決（オーナーの承認なし。2026-12-22 に決定。#4502） |
| 判断日 | 2026-11-21（Q1〜Q6、PR レビューで加わった規則） |
| 閉包の範囲（Issue #3574） | 共有の関数を広げず `IdentityScope` 引数で範囲を分けた。portal は matview の保存済みの行を読み Bind 時に基底表の本文を展開しないため、基底表まで辿っても誤失効と Bind 時の新たな `54000` が増えるだけで得るものが無い。#1967 の挙動は変えない（既存の失効テストが通ることで確認） |
| 承認 | 本 ADR を含む PR のマージをもって Accepted とする |
| #4503 での追記 | 元に戻す変更は版で検知して閉じる側に倒す。所有者の継承は別の項目として足し、判定へは渡さない（この Issue の実装上の判断） |
| #4502 での追記（2026-12-22） | オーナーが、失敗済みの Tx の Describe(Statement)（`FETCH`）は `25P02` で確定し、Q2 は課金式の補正と合計の上限を採り、保持時間の上限を設けないと決定した（Issue #4502 のコメント） |
| #4536 での追記（2026-12-22） | オーナーが、#4535 の実測を受けて #4502 の決定を改め、プロセス全体の合計の上限は入れないと決定した（Issue #4536） |

## 対象外

- NoSQL 表層のカーソル（カーソルを持たない。[sql-cursor.md](sql-cursor.md) の対象外のまま）
- portal 自体の保持（PG17 の保持の対象もカーソルだけ）
- 持ち越したカーソルの行集合の永続化（再起動・crash を越えて残すこと。PG17 もセッションの終了で消える）
- `pg_cursors` 相当のカタログ（システムカタログの ADR 側で扱う）
