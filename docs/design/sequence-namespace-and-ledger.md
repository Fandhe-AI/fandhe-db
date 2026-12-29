# ADR: SEQUENCE の名前空間・採番永続化・台帳保存方式（Issue #1687）

- ステータス: Accepted（設計記録。後続 #1688〜#1692 で実装する）
- 対応 Issue: #1687（親 #1686。後続 #1688・#1689・#1690・#1691・#1692）
- 関連ポインタ: `docs/spec/04-behavior/data-model.md`（TABLE-12・TABLE-23・TABLE-24・
  TABLE-27・TABLE-36・TABLE-37）・`docs/spec/04-behavior/recovery.md`（RECOVER-1・
  RECOVER-10・RECOVER-11・RECOVER-12・RECOVER-14・RECOVER-15）・SQL-21・SQL-48・
  NOSQL-22・TASK-242。spec 本文は転記しない。契約は spec を正とし、本書では再掲しない
  （[spec-confidentiality](../../.claude/rules/spec-confidentiality.md)）
- 関連コード: `crates/engine/src/catalog.rs`（`CATALOG_TABLE`・`VIEWS_TABLE`・
  `INDEX_CATALOG_TABLE`・`ENUM_TYPES_TABLE`・`ColumnDefault`）・`catalog/dependency.rs`・
  `recovery/ledger.rs`・`recovery/content_hash.rs`・`recovery/partitioned_job.rs`・
  `sql/transaction.rs`・`storage.rs`・`sql/udf_call.rs`・`tenant.rs`・
  `crates/wire-server/src/ddl_permission_opt.rs`
- 検証コード: なし（本 Issue は設計記録のみ。コードは変更しない）

## 1. 背景・目的

SEQUENCE と `nextval`／`currval`／`setval`／`lastval`（親 #1686）の実装前に、次の 4 点を
実装設計として固め、後続 sub-issue の判断の揺れをなくす。

1. 名前空間をカタログのキーへどう写すか
2. `nextval` の永続化と、ROLLBACK で戻らないことの両立
3. 台帳への保存形式（`content_hash` の対象と再送時の応答）
4. 採番値のキャッシュとクラッシュ復旧の関係

なお、親 #1686 と本 Issue 起票時の台帳保存の文言は、兄弟 #1692 とその spec ポインタ
（TABLE-24 (3)・RECOVER-10・RECOVER-11）の立場へ統一する（D1）。

## 2. 公開コードの現状（設計の前提）

| 事実 | 所在 |
| ---- | ---- |
| カタログは名前をキーにした平らな redb テーブルで、テナントもスキーマも持たない。表・ビュー・索引は relation の名前空間を共有し、作成時は複数テーブルを同じ write txn で確認する（衝突は `42P07`）。ENUM 型は別の名前空間 | `catalog.rs` |
| 台帳のキーは `(tenant_id, table_name, operation_id)`。照合はハッシュのみで、一致は `23505`、不一致は `22023`（keep-first）。行の書き込みと同じ txn で永続化する（RECOVER-12） | `ledger.rs` |
| 揮発性の式を含む INSERT 系は、構文形をハッシュする別ドメインの `OpTag`（14〜16）を実装済み。省略列へ適用した DEFAULT は内容照合ハッシュの材料から除外され、旧・列の種別バイト `2`（揮発性 DEFAULT の適用）は退役済みで再利用しない | `content_hash.rs`・[now-evaluated-value-ledger.md](now-evaluated-value-ledger.md) |
| 明示トランザクションはセッションごとに共有 `redb::WriteTransaction` を 1 本持ち、ROLLBACK／接続断で drop する。redb は単一ライター | `sql/transaction.rs`・`storage.rs` |
| DDL は `--ddl-allowed-users` で許可したユーザーだけが実行でき、既定では全 DDL が `42501` | `ddl_permission_opt.rs` |
| SCHEMA（#1711）は未着手。`operation_id` の任意化（#1701）は #1704 で engine 既定を任意モード（`LedgerMode::Optional`）へ移し済み（`--require-operation-id` で従来の必須へ戻せる） | Issue・[operation-id-optional.md](operation-id-optional.md) |

## 3. 決定

### D1. 台帳には採番値を保存しない

- 台帳値のレイアウトは変えない。新しい台帳版も新しい `OpTag` も追加しない
- 再送時の応答と状態遷移の契約は再掲しない。TABLE-24 (3) と `docs/spec/04-behavior/` の該当ビヘイビアに従う（ポインタのみ）
- 経緯: 親・本 Issue の「台帳に保存」という文言は #1692 の立場へ統一した

### D2. `content_hash` の対象は採番前の構文形

- `nextval`・`currval`・`setval`・`lastval` は既存の `Expr::Call`（式タグ 3、名前は小文字化）のままハッシュする
- 時刻関数の先例（[now-evaluated-value-ledger.md](now-evaluated-value-ledger.md)）に倣い、
  `INSERT VALUES` 内の `nextval` は定数へ畳み込まない。`nextval` を含む INSERT・バッチ INSERT・
  UPSERT は既存の `InsertExpr`／`InsertBatchExpr`／`UpsertExpr` に乗せる
- `DEFAULT nextval('s')`（将来の SERIAL・IDENTITY を含む）は、`ColumnDefault` に新 variant と
  新しいカタログタグを足す。ただし省略列へ適用した DEFAULT は既存方針
  （[not-null-default.md](not-null-default.md) の「Issue #1629 追記」）どおり内容照合ハッシュの
  材料から除外し、送られた文に書かれた列だけでハッシュする。退役済みの列の種別バイト `2` は
  再利用しない。DEFAULT 変更後に同じ `operation_id`・同じ INSERT を再送しても、内容不一致にならず
  `23505`（再実行しない）になる。未知のカタログタグは既存どおり fail-closed
- `nextval` を含まない文のハッシュは既存とバイト単位で同一に保つ。golden テストの不変を
  #1690・#1692 の必須条件とする
- 述語形 UPDATE の `SET c = nextval(...)` は既存の構文形ハッシュにそのまま乗る

### D3. 名前空間とカタログのキー設計

- **定義テーブル** `SEQUENCES_TABLE`（redb の別テーブル）
  - キーはスキーマ修飾した名前。#1711 の前は `public` のみで、`public.s` と非修飾名を同じキーへ正規化する
  - 値は版バイト付きの定義 blob。安定した内部 ID（作成時に採番する `u64`）・型・increment・
    min・max・start・cache・cycle・owned_by を持つ。キーの形は #1711 の方式に合わせる
- **relation 名前空間への参加**: SEQUENCE も表・ビュー・索引と同じ名前空間に属する。
  CREATE TABLE／VIEW／INDEX／SEQUENCE はいずれも関連テーブルを同じ write txn で確認し、衝突は `42P07`。
  既存の作成経路へ照合先を足す作業は #1688 の範囲とする
- **状態テーブル** `SEQUENCE_STATE_TABLE`
  - キーは `(tenant_id, sequence_id)`、値は版バイト付きの状態（永続化済み高水位と is_called）
  - `tenant_id` を先頭に置き、テナント単位の range 走査で完結させる（契約は TABLE-24 (2) のポインタ）
- **名前ではなく内部 ID をキーにする理由**: RENAME（#1689）で状態を書き換えずに済み、
  同名で作り直しても古い状態を拾わない
- **DROP 時の状態削除**: 状態キーは `(tenant_id, sequence_id)` の順なので、`sequence_id` の prefix range では
  全テナント分を消せない。DROP は定義の削除と同じ write txn で状態テーブルを全走査し、キー後半の
  `sequence_id` が一致する行を削除する（採用。DROP は低頻度の DDL であり、走査は DDL 許可ユーザーの
  操作に限られる）。メモリ上のアロケータの該当エントリも commit 後に破棄する。テナント列挙による個別削除は
  テナント一覧の整合に依存するため、逆引き索引は書き込み経路を増やすため、それぞれ採らない。
  走査コストが問題になった場合の逆引き索引への切替は #1688 の実測で判断する
- **`public`**: 共有範囲は TABLE-27 (2) のポインタに従う。他テナントの対象や存在しない名前は
  同じ `42P01` 経路で応答し、存在情報を分岐させない
- 件数の上限は `MAX_LIST_TABLES` を流用し、名前には `validate_identifier` をかける

### D4. 永続化・ROLLBACK・クラッシュ復旧

- **論点**: 共有 write txn の中で状態を永続化すると ROLLBACK で状態も戻る（契約は TABLE-24 (1) のポインタ）。
  redb は単一ライターで、txn の中から別 txn を開くと自身とデッドロックする
- **採用案: プロセス内アロケータ＋永続化済み高水位**
  - `(tenant_id, sequence_id)` ごとに Mutex で守った単調カウンタを持ち、払い出しは常にメモリから行う
  - 永続化済み高水位を超える払い出しが必要になったら、現在の write txn（autocommit の txn か明示
    トランザクションの共有 txn）の中で、高水位を `CACHE` の幅ぶん先へ進めて書く
  - commit した行に含まれる値は同じ txn で高水位に覆われる（クラッシュ復旧の契約は TABLE-24 (4)・
    RECOVER 系ポインタ）
- **保証範囲**: クラッシュ後の採番値に関する契約は TABLE-24 (4) と RECOVER 系ポインタを参照する
  （本書では再掲しない）。後続実装は spec の契約のみを前提とする
- **補強 txn の要否**: ROLLBACK 後に高水位だけを書く短い write txn を補強として発行するかは、
  #1692 で「採用しない」と確定した（[§11.2](#112-補強-txn-の不採用)。自動運転下の判断で、人間の確認が要る）。
  この部分は spec の契約とは分けて扱う
- **`SELECT nextval(...)`** も write txn を必要とする文として扱い、autocommit で高水位を永続化する
- **`CACHE` の意味**: セッションごとの事前確保（PostgreSQL と同じ。セッション終了で残りは欠番）を推奨する。
  テナント×SEQUENCE 共有アロケータの永続化刻み幅とする案もある。二方式では、複数セッションが交互に
  採番したときにセッションから見える値の列が変わる（例: CACHE 10 で A・B・A の順に呼ぶと、セッション別確保では
  A は 1、2、共有カウンタでは A は 1、3）。採否は、この観測可能な差も含めて #1690 で確定する
- **却下案**: (b) txn 内で永続化し ROLLBACK で戻す（PostgreSQL との差が出る）・
  (c) 別の redb DB へ即時永続化する（カタログとの整合と孤児回収が複雑になり構成が二重化する）
- **分割実行 DML**（`partitioned_job.rs`）: 部分ごとに commit した行の値は各部分の txn で高水位に覆われる。
  再開時は永続化済み高水位から続け、ジョブ記録の版は変えない

### D5. `operation_id` を省略した書き込み

- 省略時の再送動作の契約は RECOVER-1・TABLE-24 (3) を参照する（本書では再掲しない）。
  engine 既定は #1704 で任意モード（`LedgerWrite::Omitted`）になっており、SEQUENCE の採番もこの前提で扱う。
  `--require-operation-id` を指定した構成では従来どおり省略を拒否する

### D6. セッション状態

- `currval` 用に `(sequence_id → 直近値)` のマップを、`lastval` 用に「最後に `nextval` が成功した
  `sequence_id`」をセッション状態として持つ（`lastval` はこの ID でマップを引く）。未呼び出し時のエラー契約は
  再掲せず、TABLE-24 のポインタに従う
- `lastval` の対象 SEQUENCE が DROP された場合の動作は TABLE-24 のポインタに従う（再掲しない）。
  実装側は古い ID を参照せず、マップの該当エントリも参照時に破棄する（fail-closed）
- 名前から ID を解決して照合し、DROP 後に古い ID を参照しない。他テナントの ID は解決段階で見えない

### D7. 数値契約

- 内部値は `i64`、計算は `checked_*` とする。上限・下限到達時、`setval`・ALTER の範囲外の数値・エラー契約は
  再掲せず、TABLE-24 のポインタと #1689・#1691 の受け入れ条件に従う
- `AS smallint/integer` の範囲は定義時に検証する。`CACHE` の幅には上限を設ける

### D8. 受理範囲と fail-closed

- 最初に受理するのは #1688 の START／INCREMENT／MINVALUE／MAXVALUE／CYCLE
- CACHE・SQL の OWNED BY・AS・（IDENTITY は #1695 で着地。§13）・
  `DROP SEQUENCE ... CASCADE`（TABLE-37）・`IF [NOT] EXISTS`（TABLE-36）・TEMP SEQUENCE は、
  受理する sub-issue が明記されるまで `0A000`／`42601` で fail-closed とする
- DDL は既存の `--ddl-allowed-users` のゲートに従い、既定拒否を維持する
- `TRUNCATE ... RESTART IDENTITY`（SQL-48 (3)）は Issue #1645 で受理した。所有者を定義 blob（版 3）に格納でき、
  戻す対象は所有 SEQUENCE の自テナントの採番だけ。SERIAL の結線は #1694 で着地した（§12）。SQL の `OWNED BY` は
  引き続き `0A000`。詳細は [truncate-multi-table.md](truncate-multi-table.md) の「Issue #1645 追記」

### D9. 変更ログとレプリカ

- RECOVER-14・RECOVER-15 は未実装。「採番済みの値が記録対象になる」というポインタのみ残し、設計は対象外とする。変更ログの設計は [change-log-pitr.md](change-log-pitr.md)。

## 4. 後続 sub-issue の前提

| Issue | 前提とする決定 |
| ----- | -------------- |
| #1688 | D3（定義／状態の 2 テーブル分離・内部 ID・relation 名前空間への参加・`42P01` 一本化）・D8 |
| #1689 | D3（RENAME は定義テーブルのみ書き換え）・D7（`22023`）。RESTART は状態と高水位を書き換えるが台帳は変えない（D1） |
| #1690 | D2（構文形ハッシュと `ColumnDefault` 新 variant）・D4（アロケータと高水位）・D6・D7 |
| #1691 | D4（`setval` は高水位も更新する）・D6（`lastval`）・D7（数値契約） |
| #1692 | D1・D2（golden 不変）・D4（クラッシュ注入での検証。契約は TABLE-24 (4)。既存 crash-test の流儀）・D5 |

外部依存: #1711（D3 のキーの形）。D5 の前提となる #1704（`operation_id` の任意化）は着地済み。

## 5. 対象外

- SCHEMA の実装（#1711）
- 一時表と TEMP SEQUENCE
- IDENTITY（TABLE-23 (8)・TABLE-24 の後続。SERIAL は #1694、IDENTITY は #1695 で着地。§13）
- 変更ログとレプリカ（RECOVER-14／15）
- NoSQL の returning（NOSQL-22）

## 6. セキュリティ上の不変条件

- 状態キー先頭の `tenant_id` と `42P01` 一本化により、他テナントの存在・採番量を漏らさない
- 未知の格納版・カタログタグは拒否する（fail-closed）。依存は追加しない
- SEQUENCE 名は `validate_identifier` で検証した識別子のみを使い、SQL／プラン文字列へ連結しない

## 7. Issue #1688 実装記録（カタログと CREATE／DROP SEQUENCE）

D3・D8 を実装した。コードは `catalog/sequence.rs`（Storage 水準）と `sql::allowlist`・`sql::ddl`（SQL 表層）にある。

### 7.1 格納

| テーブル | キー | 値 |
| -------- | ---- | -- |
| `sequences`（定義） | `(schema, name)`。#1711 より前の schema は `public` 固定。組み立ては `sequence_key` の 1 箇所 | 固定長 blob（版 1・内部 ID・型タグ・increment・min・max・start・cache〔1 固定〕・cycle・owned_by〔なし固定〕） |
| `sequence_state`（採番状態） | `(tenant_id, sequence_id)` | 本 Issue では書き込み経路なし。形式は #1690 が決める |
| `sequence_id_counter` | 固定キー 1 行 | 単調カウンタ。1 始まり・`checked_add`・再利用しない |

- decode は未知の版・型タグ・長さ不一致・cycle の不正値・範囲不変条件違反を `CorruptSchema` にする（fail-closed）
- 定義数の上限は `MAX_LIST_TABLES`（超過は `54000`）
- 公開 API（`core_api.snapshot`）を変えないため、エラーは既存の `CatalogError` variant を流用した。`Storage::create_sequence`／`drop_sequence` は `pub(crate)`

### 7.2 relation 名前空間

`index_name_exists_in_txn` を呼ぶ全箇所（表・ビュー・索引・matview の作成、`ALTER TABLE ... RENAME TO`、FK の参照先、`DROP TABLE`／`VIEW`／`INDEX`／`MATERIALIZED VIEW`、`CREATE INDEX` の対象）に SEQUENCE の照合を併記した。衝突は `42P07`、種別違いは `42809`。ENUM 型と一時表は別の名前空間のまま。

### 7.3 構文と意味検証

- 受理: `CREATE SEQUENCE <name>` に `START [WITH]`・`INCREMENT [BY]`・`MINVALUE`／`NO MINVALUE`・`MAXVALUE`／`NO MAXVALUE`・`CYCLE`／`NO CYCLE` を任意順。`DROP SEQUENCE <name> [RESTRICT]`
- `0A000`: `IF [NOT] EXISTS`・`AS`・`CACHE`・`OWNED BY`・`TEMP`／`UNLOGGED`・修飾名・`CASCADE`・複数名。修飾名は表も未対応のため、SEQUENCE だけ先に受理すると不整合になる。#1717 で入れる
- `42601`: 同種オプションの重複（`MINVALUE` と `NO MINVALUE` の組を含む）・小数・指数・未知のトークン。`22003`: i64 の範囲外
- `22023`: `INCREMENT 0`・`MINVALUE >= MAXVALUE`・`START` が範囲外。既定値は昇順が `1`〜`i64::MAX`・`START = MINVALUE`、降順が `i64::MIN`〜`-1`・`START = MAXVALUE`
- 権限ゲートは構文検証の後・カタログ照会の前に置く。権限の無い主体には、対象の有無を問わず `42501`

### 7.4 DROP

同一 write txn で、依存 DEFAULT の検査 → 定義の削除 → 全テナント分の状態行の削除（`retain` の走査削除）を行う。

- 状態テーブルが未作成なら何もせず、テーブルを作らない
- 依存検査は `column_default_references_sequence`（ワイルドカードなしの網羅 match）を呼ぶフックだけで、現時点では常に偽。`ColumnDefault` に SEQUENCE を参照する variant を足す #1690 でコンパイルエラーになり、判定の書き漏れを防ぐ。2BP01 の正例のテストは #1690 で追加する
- 走査コストの実測: 1 万テナント × 2 SEQUENCE（状態 2 万行）で、片方の DROP が約 1.5 ms（最適化ビルドのテスト。`catalog::sequence::tests::drop_scan_cost_measurement`）。DDL の頻度と許可ユーザーの限定を考えると十分小さいため、全走査を維持し、`sequence_id` の逆引き索引は作らない

### 7.5 受け入れ条件「他テナントの SEQUENCE が見えない」の範囲

Issue #1711 より前の定義は全テナント共有の `public` に属するため（D3）、本 Issue が保証するのは次の範囲に限る。

- 状態行のキー先頭が `tenant_id` で、あるテナントのキーから他テナントの状態行を読めない
- DROP は全テナントの状態行を定義の削除と同じ txn で消し、内部 ID を再利用しないため、同名で作り直しても古い状態を拾わない
- 未知の名前の `42P01` はテナントによらず同一の応答で、文言にテナント情報を含めない

**既知の残課題**: 他テナントのスキーマに属する SEQUENCE を名前で解決できないことの完全な実現は、#1711（tenant 所有のスキーマ）と #1717（SEQUENCE の修飾名）に属する。`sequence_key` が差し替え点。

## 8. Issue #1690 実装記録（nextval と currval）

親 #1686。ポインタ: TABLE-24 (1)〜(5)・ERR-6・RECOVER-10・RECOVER-11。

### 8.1 採番は書き込み txn の中で、台帳照合の後に行う

束縛段（`bind_insert_row`・`fill_omitted_columns`）は値を作らず、該当列に仮値 `Null` を置いて印（`VolatileColumn::Sequence`／`DefaultSequence`）だけを運ぶ。`tenant` の INSERT 系書き込みが `ledger::record_in_txn` の後に、書き込み txn 内で名前を解決して払い出し、行のエンコードと制約検査より前に値を差し込む。

- 同じ `operation_id` の再送は台帳照合で `23505` になるため、値を消費しない（TABLE-24 (3)）
- 束縛から書き込みまでの間に `DROP SEQUENCE` が挟まっても、書き込み txn 内の解決で古い ID へ書かない。未知の名前はテナントによらず同一の `42P01`
- 評価順は行は文の順、行の中は列順。同じ行の `VALUES (nextval('s'), currval('s'))` の `currval` は直前の値を返す
- 内容照合ハッシュは構文形（関数名と SEQUENCE 名）だけを使う（種別バイト `1`）。省略列へ適用した `DEFAULT nextval` は材料から除外する（時刻 DEFAULT と同じ）。印を持たない文のハッシュはバイト単位で不変

### 8.2 アロケータと永続化

`catalog::sequence::SequenceAllocator`（`Storage` が 1 つ所有）が `(tenant_id, sequence_id)` ごとの現在値（`last_value`・`is_called`）をプロセス内に持つ。

- 払い出しは初回が START、以降は `checked_add(increment)`。範囲外は CYCLE なら反対側の端へ折り返し、NO CYCLE なら `2200H`（現在値は進めない）
- 払い出した時点で、同じ write txn の `sequence_state` へ現在値を書く。状態値は `[版 1][last_value i64 LE][is_called]` の 10 バイト固定で、未知の版・長さ不一致・`is_called` の不正値は `CorruptSchema`
- メモリに無いときは永続化済みの状態行から種を作り、無ければ START・未呼び出しから始める
- ROLLBACK は永続値だけを戻し、メモリ上の現在値は戻さない。同じプロセスでは同じ値を再び払い出さない（欠番は許容。TABLE-24 (1)）。明示トランザクションは単一ライタを保持するので、commit 済みの行に入った値は必ず同じ txn が永続化した現在値で覆われる（TABLE-24 (4)）
- `DROP SEQUENCE` は commit 成功後に全テナント分のメモリ上の現在値を捨てる
- 保持件数（アロケータ・セッション）は上限つきで、超過は `54000`。ロックの毒化は `XX000`
- ROLLBACK 後にクラッシュした場合の再払い出しを補強 txn で防ぐ設計は #1692 で不採用と確定し（[§11.2](#112-補強-txn-の不採用)）、クラッシュ注入による検証は #1692 で追加した（[§11.4](#114-crash-試験のオラクル)）

### 8.3 CACHE の扱い（D4 が #1690 に割り当てた判断）

CACHE は引き続き `0A000` で、内部の値は 1 固定のまま。永続化の刻み幅は 1（払い出しのたびに書く）なので、共有カウンタとセッション別確保の観測差は生じない。方式の確定は、CACHE を受理する Issue で行う。

### 8.4 セッションの currval と RETURNING

- `currval` 用の状態は `SessionState` が `Arc<Mutex<..>>` で持つ。BEGIN 時のコピーは `Arc` を共有するので、ROLLBACK で `SessionState` を巻き戻しても保持される（PostgreSQL と同じ）。未呼び出しは `55000`
- 書き込み区間の文脈（アロケータとセッション状態）は `sql::sequence_scope::SequenceScope`（スレッドローカルの RAII。`core.rs` の INSERT 入口が autocommit・明示トランザクションの双方で開く）で `WriteTarget::InTxn` まで運ぶ。スコープが無い `Autocommit` は `Storage` のアロケータだけを使う（NoSQL の `DEFAULT nextval`。`currval` は `0A000`）。明示トランザクションでスコープが無ければ `0A000`
- `RETURNING` は書き込み前に列型の代表値でバイト予算を検査し、書き込み後にスコープへ記録された払い出し値で投影し直す。記録が無い列は内部不整合として拒否する（黙って 0 にしない）

### 8.5 DEFAULT

- `ColumnDefault::Sequence(名前)`（カタログタグ `q`）。整数 3 型（SMALLINT・INTEGER・BIGINT）の列だけが受理する。範囲外は採番時に `22003`（値は消費済み）
- CREATE TABLE と `ALTER COLUMN SET DEFAULT` は、永続化と同じ write txn で SEQUENCE の存在を確認する（無ければ `42P01`）。`ADD COLUMN`（既存行を埋め戻す。Issue #3731）も同じ確認を通す。FK の `SET DEFAULT`・COPY・ファイル形 INSERT・UPSERT は `0A000`
- 一時表（TABLE-44）はセッション専用の別 DB で永続 SEQUENCE を解決できないため、`CREATE TEMP TABLE ... DEFAULT nextval` と一時表への `INSERT ... nextval` は `0A000` で明示的に拒否する（`42P01` へ化けさせない）。一時コアの実行区間は外側の採番文脈を外す（`SequenceScope::suspend`）
- `DROP SEQUENCE` の依存検査（`column_default_references_sequence`）は `DEFAULT nextval` を参照として数え、`2BP01` を返す（#1688 が先送りした正例）

### 8.6 受理する構文と対象外

- 受理: INSERT の `VALUES` 要素と列 DEFAULT の単独形 `nextval('<名前>')`・`currval('<名前>')`（`currval` は VALUES のみ）。名前は文字列リテラル（regclass 相当）で、大文字小文字は保持する
- `0A000`: 修飾名・引用付きの名前（#1717）、SELECT 投影・WHERE・UPDATE SET・ビュー本文などの式位置（書き込み txn を伴う読み取り文の経路が無い。#1691 の `lastval` と合わせて判断する）、UPSERT・COPY・ファイル形 INSERT・分割実行、DEFAULT の `currval`
- 合成式（`nextval('s') + 1` 等）は単独形にならず従来の定数式経路で拒否される。`nextval`／`currval` は UDF 名として予約する
- `ALTER SEQUENCE` の commit 後の `SequenceAllocator::evict`（当該 SEQUENCE の現在値を全テナント分破棄）は `RESTART` を含むときだけ行う。それ以外のオプション変更（INCREMENT・MIN・MAX・CYCLE 等）は現在値を保持する。破棄すると ROLLBACK 済みで消費された値を再払い出ししうるため。破棄は commit 直後に writer permit を保持したまま行う

## 9. Issue #1689 実装記録（ALTER SEQUENCE）

### 9.1 構文と検査順

- 受理: `RESTART [[WITH] n]`・`START [WITH]`・`INCREMENT [BY]`・`MINVALUE`／`NO MINVALUE`・`MAXVALUE`／`NO MAXVALUE`・`CYCLE`／`NO CYCLE` の任意順（1 個以上）と、単独の `RENAME TO <新名>`。タグは `ALTER SEQUENCE`（RENAME も同じ）
- `42601`: オプションなし・同種の重複・`RENAME TO` と他オプションの併用・小数・未知のトークン。`22003`: i64 の範囲外
- `0A000`: `IF EXISTS`・`AS`・`CACHE`・`OWNED BY`・`SET SCHEMA`・`OWNER TO`・`SET LOGGED`／`UNLOGGED`・修飾名。明示トランザクション内の `ALTER SEQUENCE`（`RESTART` なし）・`RENAME TO` は Issue #3315 で共有 write txn に積まれる。`RESTART` も Issue #3554 で受理した: カタログ（定義の `restart_value` と全テナント分の状態行の削除）だけを Tx に積み、採番器のメモリ上の現在値は COMMIT 成功の直後・writer permit の保持中に捨てる（`SessionTransaction::mark_sequence_restarted`・`commit_active`。autocommit と同じ順序。ROLLBACK・`ROLLBACK TO` では捨てない。generation は残す）。同じ Tx の RESTART の後の `nextval`・`setval` は Issue #3702 で受理した（RESTART 済みの ID は共有メモリを読まず write txn 単位の Tx カーソルで採番し、COMMIT が状態行へ書き戻す。`explicit-transaction.md`「#3702 の実装記録」）。RESTART の無いオプション変更・`RENAME TO` の後は `removed` の門で `0A000`（受け皿 #3693）、RESTART の後のオプション変更は Tx カーソル（無ければ状態行）から現在値を読んで範囲を検査する。内部 ID の再利用による古いカーソルの引き継ぎは、ID の払い出し時にカーソルを捨てて防ぐ（`explicit-transaction.md`「#3315 の実装記録」）
- `22023` の検査順（PostgreSQL 17 の `init_params` と同じ）: `INCREMENT` ≠ 0 → MIN／MAX の決定（`NO MINVALUE`／`NO MAXVALUE` は変更後の INCREMENT の符号から既定値を再導出。未指定は現行値を維持）→ MIN < MAX → START ∈ [MIN, MAX]（START を指定しなくても現行値を常に検査）→ RESTART 値（値なしは START）または現在値 ∈ [MIN, MAX]。文言は値を含まない固定文言
- 判定の順序: 構文 → DDL 権限（`42501`。対象の有無を問わない）→ 名前の解決（`42P01`／`42809`）→ RENAME 先の衝突（`42P07`。同名も）→ 範囲（`22023`）

### 9.2 決定

- **定義 blob v2**: v1 の末尾に `restart_value`（i64）を足す。意味は「状態行を持たないテナントの last_value（`is_called = false`）」。CREATE 時は START、RESTART で更新する。v1 は `restart_value = start` として読み、書き込みは常に v2。`restart_value` が範囲外の blob は `CorruptSchema`
- **RESTART は全テナントへ作用する**: 定義の `restart_value` の更新と、全テナント分の状態行の削除を同一 txn で行う（DROP と同じ `retain` の走査削除）。#1711 より前は定義が全テナント共有で、呼び出し元だけをリセットすると他テナントに新しい範囲の外の現在値が残りうるため。結果が他テナントの状態に依存しない（TABLE-24 (2) のポインタ）。spec が作用範囲を明示していないため自動運転下で安全側に決めた判断で、2026-11-28 にオーナーが確認した
- **範囲検査の現在値は「呼び出し元テナント＋定義の `restart_value`」に限る**: 他テナントの状態行を検査すると、他テナントの採番の進みが `22023` の有無から観測できる。新しい範囲の外に残った他テナントの現在値は、#1690 の nextval が PG の算術どおりに `2200H`（CYCLE なら折り返し）で処理する
- **RENAME は定義のキーだけを付け替える**: 内部 ID・状態行は不変（D3）。依存 DEFAULT があれば `0A000`（現状は常に偽。#1690 の `ColumnDefault` の variant が名前で SEQUENCE を保持する場合の fail-closed。`sequence_id` で保持すれば外せる）
- `CatalogError` は公開型なので variant を足さず、`catalog::sequence` の `AlterSequenceError`（範囲違反とカタログ系）で区別する

### 9.3 #1690 への申し送り

- 状態行の値の形式は #1690 が決める。呼び出し元テナントの状態行を読むフック `caller_current_value_in_txn` は、行が存在する間は形式が未確定のため `CorruptSchema` で拒否する。#1690 は状態の decode へ置き換える。置き換えを忘れても ALTER が拒否側に倒れるだけで、黙って検査が飛ぶことはない
- ALTER の commit 後の結線点 `on_sequence_altered` は空。#1690 のプロセス内アロケータ（D4）は、ここで該当 `sequence_id` のエントリを全テナント分破棄する。破棄の対象は RESTART のみで、INCREMENT・MIN・MAX・CYCLE の変更では現在値を保持する（実装は §8.6 を参照）
- 受け入れ条件「変更後の nextval が PG 17 と同じ値」は nextval の着地後に SQL 水準で検証する。期待値の表は `tests/table24_alter_sequence.rs` の冒頭にある。本 Issue では Storage 水準で格納値（`restart_value`・params・状態行の削除）を検証した
- #1689 と #1690 のどちらかが先にマージされた場合、後の側が rebase で上記を統合する

### 9.4 既知の差

- 同種オプションの重複は構文段で検出するため、未知の名前と重複が同時にあると、PG（リレーション解決が先で `42P01`）と違い `42601` が先に返る
- `ALTER TABLE <sequence> RENAME TO ...`（PG は許す）は現状の挙動のまま

## 10. Issue #1691 実装記録（setval と lastval）

### 10.1 構文と置き場

- 受理: `SELECT setval('<名>', <符号付き整数>[, TRUE|FALSE]) [AS <別名>] [;]` と `SELECT lastval() [AS <別名>] [;]` の単独形だけ。結果は 1 行 1 列の `bigint`（列名は関数名か別名）
- 専用の `ParsedSql::SequenceFunction` として受ける。`ConstSelect`（#1531）はストレージに触れない契約で、書き込み txn を伴う関数を式として評価できない。wire の `is_write_statement` は `ParsedSql::Statement` を常に「commit なし」と扱うため、`ConstSelect` に乗せると autocommit の `setval` が `committed = false` と誤分類され、RECOVER-5 の `state=may_be_committed` 契約に反する
- 検出は「先頭が `SELECT` + `setval`／`lastval` + `(`」に限り、検出後は専用の検証器だけが結論を出す（`ConstSelect` へ流さない）
- `22003`: 値が i64 の範囲外。`42601`: 小数・文字列・引数の過不足・識別子規則違反の名前。`0A000`: `NULL`・`$n`・式・キャスト・修飾名・引用付きの名前・`is_called` が `TRUE`／`FALSE` 以外・単独形以外（`FROM`・追加項目・演算子・`WHERE`・`LIMIT`・複数文）
- 式位置（`SELECT 1, setval(...)`・`WHERE`・`UPDATE SET`・`INSERT VALUES`・ビュー本文など）は許可リスト外の関数呼び出しとして `42601` で閉じ、実行されない（FROM なしの `SELECT 1, setval(...)` だけは式束縛の拒否で `0A000`。`nextval`／`currval` の式位置と同じ振り分けで、SQLSTATE も揃っている）。`CREATE FUNCTION setval` は予約名として `42723`。式束縛にも `0A000` の拒否を置いた（多層防御）
- `$n` は拡張プロトコルの Parse で `0A000`（ダミー置換より前に判定する）

### 10.2 決定

- **範囲外は `22003`**（`min_value <= n <= max_value`）。ALTER の `22023` は流用しない。文言は値・名前を含まない固定文（ERR-6 のポインタ）
- **状態は `SeqCursor { last_value: n, is_called }`**。既存の純関数 `advance` が `is_called = true` なら次は `n + increment`（範囲外は CYCLE で折り返し、NO CYCLE で `2200H`）、`false` なら次は `n` そのものを満たす。戻り値は `is_called` によらず `n`
- **作用は呼び出し元テナントの状態行 `(tenant_id, sequence_id)` だけ**（TABLE-24 (2)）。operation_id 台帳は開かない（D1。冪等で、台帳には採番値を保存しない）
- **DDL 権限ゲートはかけない**。PostgreSQL でも UPDATE 権限相当で、作用範囲が自テナントに閉じるため（全テナントへ作用する RESTART とは異なる）。自動運転下で安全側に倒した判断のため、人間の確認が要る
  （追記・Issue #2235: SEQUENCE 単位の GRANT／REVOKE の導入により、ACL で判定すべき主体〔束縛済みかつ所有者相当でない〕には `setval` が UPDATE、`lastval` が USAGE か SELECT を要求する。DDL ゲートをかけない点は変わらず、未束縛・所有者相当は従来どおり検査しない。詳細は [role-privilege-model.md](role-privilege-model.md) §14）
- **メモリ上の現在値（D4）**: アロケータはメモリを優先して読むため、`setval` が後退させうる。トランザクション内は共有 write txn へ状態行を書いた直後にメモリも更新する（ROLLBACK しても戻らず、PostgreSQL の `setval` の非トランザクション性と一致。戻るのは永続値だけ）。autocommit は `commit_and_finish` の commit 後クロージャでメモリを更新する（writer permit を保持したまま）。commit 前に更新すると、commit 失敗でメモリが永続値より後ろに下がり、払い出し済みの値を再び払い出しうる
- **`has_writes`**: `commit_active` は `has_writes == false` で write txn を破棄する。`setval` は表を書かず `mark_written` の相手がないため、`SessionTransaction::mark_sequence_written` が `has_writes` だけを立てる（`written_tables` に偽の名前を入れない）。これが無いと `BEGIN; setval; COMMIT` の永続化が落ちる
- **セッション状態（D6）**: `setval(..., true)` は `currval` を更新するが、`lastval` の対象（`last`）は変えない（PostgreSQL 17 の `do_setval` は `last_used_seq` に触れない）。`is_called = false` はどちらも更新しない。件数上限（`54000`）は commit の前に検査する
- **`lastval`**: `last` が無い、または別テナントのものは `55000`。対象の SEQUENCE の存在は**内部 ID**で確認する（RENAME は ID を保つため生き、DROP 後は同名で作り直しても別 ID なので `55000`）。消えていたらセッションの該当エントリ（`currval` と `last`）を捨てる。走査は `MAX_SEQUENCES` で有界、復号失敗は `CorruptSchema`
- 未知の名前は `42P01`、他種別は `42809`（DROP・ALTER と同じ写像。テナント非依存の同一応答）

### 10.3 対象外・申し送り

- SELECT 位置の `nextval` の単独形は #3798 で受理した（`SequenceFnKind::Nextval`）。式位置・`$n`・`currval` の単独形は #4211 で受理した。追記先（既存 Issue か新規起票か）はユーザー確認が要る
- ROLLBACK の後にクラッシュした場合の `setval` の消失（PostgreSQL は即時に永続化する）。補強 txn と同じ系統として扱い、#1692 で不採用と確定した（[§11.2](#112-補強-txn-の不採用)）
- `INSERT VALUES (lastval())`・`setval` の `$n`・`NULL` 引数（PostgreSQL は strict で `NULL` を返す）・キャスト付き引数は `0A000`／`42601`
- 修飾名（#1717）、CACHE（後続）
- テスト: `tests/table24_sequence_setval.rs`（冒頭に PG 17 の期待値表）・`catalog::sequence::setval_tests`・`sql::allowlist::sequence_function_tests`・`sql::sequence_scope::tests`・`wire_sequence_setval.rs`

## 11. Issue #1692 実装記録（採番値の operation_id 台帳）

対応ビヘイビア（ポインタのみ）: TABLE-24 (3)(4)・RECOVER-1・RECOVER-10・RECOVER-11・RECOVER-12。

### 11.1 着地済み範囲の確認

台帳との統合の中核は #1690・#1691 で満たしており、本 Issue はコードのロジックを変えず、回帰テストと crash 試験で固定した。

- 内容照合ハッシュは採番前の構文形（`HashColumnInput::ValuesSequence`、種別 1）で計算する。省略列へ適用した `DEFAULT nextval` は材料から除外する（D2）。台帳の値のレイアウトは不変（D1。新しい OpTag も版もない）
- 採番状態は commit と同じ write txn で永続化する（`SequenceAllocator::next_value_in_txn`）。commit 済みの行に入った値は、必ず同じ txn の状態行で覆われる
- 同じ op の再送は、台帳が `23505`（`DuplicateOperationId`）で拒否し、再実行も追加の採番もしない。再送は同じ値を再現しない（Issue タイトルの「同じ値を返す」は、受け入れ条件と TABLE-24 の改訂注記に従い「採番は 1 回だけ」で満たす）

### 11.2 補強 txn の不採用

ROLLBACK・文の失敗・接続断の後に、払い出し済みの採番状態だけを書く短い write txn（補強 txn）は**採用しない**。自動運転下の判断で、人間の確認が要る。

- 根拠 1: TABLE-24 (4) が求める「commit と同じ txn での永続化」は既に満たしている。補強 txn は D4 が「要追確認」とした任意の強化で、本 Issue の受け入れ条件に含まれない
- 根拠 2: txn が終わる経路は多い（`rollback`・`fail`・`release_if_expired`・暗黙 abort・`Drop`〔接続断〕・COMMIT 失敗・autocommit の文失敗）。ここへ書き込みを足すと、`Drop` 内の I/O や writer gate の再取得待ちが生じ、SEQUENCE を使わないセッションにも影響する（スコープ外の挙動変更）
- 残る事象は 1 つだけ: rolled back した txn・失敗した文で払い出した値（`RETURNING`・`currval` で観測しうる）は、直後にクラッシュすると再起動後に再払い出しされうる。commit 済みの行どうしの二重採番は起きない。§10.3 の `setval`（ROLLBACK 後のクラッシュで消失）も同じ系統

採用する場合の設計案（別 Issue で実装する。起票はユーザー承認後）:

- フック点: `core.rs` の `TxnControl::Rollback` 腕と、autocommit INSERT が採番後に失敗した経路
- 対象集合: セッションの `currval` マップ（`SessionState::sequences_handle()`。テナント込みのキー）。DROP・RESTART 済みの ID は `evict` でメモリから消えているため書かれない。書く前に `sequence_id_exists_in` でも確認する
- 処理: `Storage::set_sequence_value` と同じ `begin_write_txn` → `SequenceAllocator::persist_current_in_txn` → `commit_boundary::commit_and_finish`。値を巻き戻さない冪等な書き込み
- 残課題: 接続断（`Drop` 内で I/O しない）、writer gate の待機、sessionless 経路（NoSQL の `DEFAULT nextval`）で対象集合をどう取るか

### 11.3 テスト行列

`crates/engine/tests/table24_sequence_ledger.rs`（採番と台帳の相互作用に限る）:

| 観点 | 内容 |
| ---- | ---- |
| 再送の拒否 | VALUES・`DEFAULT`・複数行・`RETURNING` の各形で `DuplicateOperationId`（行制約由来の `IdConflict` と variant で区別）。行数・次の値は不変で、`RETURNING` の再送は値を返さない |
| 再起動 | 書き込み → 再オープン → 再送が拒否され、系列が続きの値で進む |
| 明示 txn | autocommit 済みの op を `BEGIN` 内で再送すると `23505` で txn は `Failed`。`COMMIT` 済みの op を autocommit で再送しても `23505`。同じ txn 内の同一 op は `InvalidTransactionState`（`23505` ではない） |
| 内容不一致 | SEQUENCE 名・`nextval` → `currval`・払い出し値のリテラル化・省略列の明示化は `22023`。値を消費しない |
| DEFAULT 変更後 | 省略列の DEFAULT は材料外なので、変更後の再送は不一致にならず `23505`（D2） |
| 省略・必須モード | 既定では台帳に記録せず、id まで同一の再送は `IdConflict` で欠番になる。必須モードは `23502` で値を消費しない |
| NoSQL 経路 | `bind_insert` ＋ `execute_bound_insert_in_session` で、`DEFAULT nextval` の再送は `23505`、省略は新しい値 |
| テナント境界 | 同じ op 文字列でも他テナントと衝突せず、再送が他テナントの系列を動かさない |

### 11.4 crash 試験のオラクル

`crates/engine/examples/crash_tool_sequence.rs` と `scripts/crash_test_sequence.sh`（`make crash-test-sequence`、CI の独立ジョブ `crash-test-sequence`）。`write` を SIGKILL し、再オープン後の `verify` で次を検査する。

- 行 id が 1 起点で連続し、全行の採番値が NULL でなく 1 以上
- **採番値が行 id の順に狭義単調増加**する（二重採番と、再起動後に commit 済みの値以下を払い出すことの両方を検出する）
- kill 前に確認済みの行数・採番値を下回らない
- セットの最後に `finish`: 最後の commit の再送が `DuplicateOperationId`、SEQUENCE 名を変えた同 op の文が `OperationIdContentMismatch`、続く新しい 1 行の値がちょうど `max + 1`（拒否された文が値を消費していない）
- 負の対照 `self-check`: 重複・逆順・欠落・NULL の列と、DB へ書いた重複値をオラクルが拒否する

ROLLBACK した値の再出現はオラクルにしない。`write` は数行ごとに `BEGIN` → `INSERT … nextval` → `ROLLBACK` を挟んでメモリ上の値を永続値より先行させるが、rolled back の払い出しは永続化の約束外（§11.2）で、再起動後の再払い出しは仕様どおりの事象であり失敗にしない。

### 11.5 golden の追加

`recovery::content_hash::tests::typed_insert_layouts_with_sequence_calls_are_golden` が、`nextval`／`currval` の構文形を含む単一行・バッチ・UPSERT のハッシュを hex で固定する。永続化済みの台帳エントリとの再送互換（D2）のため、定数は採取時の値のまま更新しない。既存の `typed_insert_and_upsert_layouts_without_volatile_defaults_are_golden` は不変。

### 11.6 対象外・申し送り

- 接続断（`Drop`）後のクラッシュでの再払い出し、§10.3 の `setval` の消失（§11.2）
- NoSQL 表層の `returning`（NOSQL-22）、CACHE の受理、変更ログ・レプリカ（RECOVER-14・RECOVER-15）
- 新しいジョブ `crash-test-sequence` の必須チェック登録はオーナー作業（実装側は ruleset を変更しない）

## 12. Issue #1694 実装記録（SERIAL 系型の展開）

`CREATE TABLE` の `SERIAL`／`BIGSERIAL`／`SMALLSERIAL`（別名 `SERIAL4`・`SERIAL8`・`SERIAL2`）を、基底の整数型・
`NOT NULL`・暗黙 SEQUENCE・`DEFAULT nextval('<seq>')` へ展開する（TABLE-24 のポインタ）。以下は自動運転下の判断で、
人間の確認が要る点に「要確認」と付ける。

### 12.1 決定

| 項目 | 決定 |
| ---- | ---- |
| 型名解決 | `TYPE_NAME_TABLE` に 6 行を足し、構文木は `SqlColumnTypeName::Serial(SerialKind)`。列定義だけが展開し、`to_static_column_type`・CAST・`ALTER COLUMN TYPE` は `42704`、`SERIAL[]` は `0A000`（`ADD COLUMN` は #3605 で受理）、一時表は `0A000`（暗黙 SEQUENCE を永続カタログへ作れないため） |
| 暗黙 SEQUENCE の値 | INCREMENT 1・MINVALUE 1・START 1・NO CYCLE。MAXVALUE は列型の上限（`i16`／`i32`／`i64`）なので、枯渇は列に入らない値の `22003` ではなく `2200H` になる。定義 blob の型タグは bigint 固定で、`AS` は未対応のまま（既知の差。要確認） |
| 名前 | PostgreSQL の `ChooseRelationName` 相当。`<table>_<col>_seq` を 63 バイトへ切り詰め、relation 名前空間（表・ビュー・索引・matview・SEQUENCE）と、同じ文で先に決めた名前を避けて `seq1`・`seq2` と数字を足す。試行は `MAX_SEQUENCES + 1` 回で打ち切り `54000`。書き込み txn の中で決める（`catalog::sequence::choose_implicit_sequence_name_in_txn`。#1698 の `<table>_id_seq` も再利用できる。要確認） |
| 原子性 | SEQUENCE の挿入・表の作成・所有者の設定・世代の bump を 1 つの write txn で行う（`Storage::create_table_with_implicit_sequences`）。表名の衝突・`IF NOT EXISTS`・後段の失敗では txn を破棄し、孤児 SEQUENCE を残さない。SERIAL 列の無い表は従来の `create_table` のままでバイト列も不変 |
| DROP TABLE | 所有 SEQUENCE の定義と全テナントの状態行を同じ txn で削除し、メモリ上の現在値は commit 成功後に捨てる。削除対象外の表の `DEFAULT nextval` が参照していれば、RESTRICT・CASCADE とも `2BP01`（DEFAULT は連鎖削除しない。要確認） |
| 所有者の追従 | `RENAME TO` は所有者の表名、`RENAME COLUMN` は列名を同じ txn で書き換える。`DROP COLUMN` は所有 SEQUENCE も同じ txn で削除し、メモリ上の現在値（カーソル）は commit 成功後に `SequenceAllocator::evict` で捨てる（単一アクション・複数アクションの ALTER とも。ROLLBACK 時は捨てない） |
| 列制約の併記 | `NOT NULL`・`PRIMARY KEY`・`UNIQUE`・`CHECK`・`REFERENCES` は受理。`DEFAULT`（`DEFAULT NULL`・時刻 DEFAULT を含む）は `42601`。明示値は受理（BY DEFAULT 相当）、明示 NULL は `23502` |
| 予約語 | SERIAL 系 6 語を列型キーワードに加える。`CONSTRAINT serial CHECK` の制約名と、NoSQL の `enum_type: "serial"` は拒否される。列定義では同名の ENUM があっても SERIAL として扱う（PostgreSQL と同じ。既知の差・影響。要確認） |
| 台帳・ハッシュ | 変更しない。省略列に適用した DEFAULT は内容照合ハッシュの材料から外れる（D2）。golden は不変 |
| 表示との整合 | 本リポに SHOW・information_schema 相当の表層は無い。カタログ API（`get_table_schema` の列型・`nullable`・`default_expr`、定義の所有者・パラメータ）を表示の正として検証する |
| `id` 列 | `id` は予約列名のまま。`id SERIAL` は従来どおり `42601` |

### 12.2 テスト

`crates/engine/src/sql/serial_expansion_tests.rs`（展開・テナント別採番・名前の衝突と切り詰め・DROP TABLE／DROP COLUMN・
RENAME の追従と `RESTART IDENTITY`・依存 DEFAULT の `2BP01`・原子性・再オープン・台帳の再送・拒否形・DDL 権限）、
`ddl_column_type`／`allowlist`／`catalog::sequence` の単体テスト。

### 12.3 対象外・申し送り

- IDENTITY（`GENERATED ... AS IDENTITY`・428C9）は #1695 で着地した（§13）。`id` 列の SERIAL・IDENTITY 化は #2197・#1696
- SQL の `OWNED BY` 句、`AS smallint/integer` の型タグ（`ADD COLUMN ... SERIAL` は #3605 で受理）
- 修飾名・SCHEMA の追随は #1711・#1717。`pg_get_serial_sequence` と information_schema 相当の表示
- NoSQL DDL の `serial` 型、DROP TABLE の CASCADE で依存 DEFAULT を連鎖削除すること

## 13. Issue #1695 実装記録（GENERATED ALWAYS／BY DEFAULT AS IDENTITY）

`CREATE TABLE` の列制約 `GENERATED {ALWAYS | BY DEFAULT} AS IDENTITY [(<SEQUENCE オプション>)]` を、整数型・
`NOT NULL`・列が所有する暗黙 SEQUENCE・`ColumnDefault::Identity` へ展開する（TABLE-24 のポインタ。拒否の分類は
ERR-6 の `428C9`）。以下は自動運転下の判断で、人間の確認が要る点に「要確認」と付ける。

### 13.1 決定

| 項目 | 決定 |
| ---- | ---- |
| 表現 | `ColumnDefault::Identity { sequence, kind: IdentityKind }` を新設し、カタログの `default` フィールドにタグ `a`（ALWAYS）・`b`（BY DEFAULT）を足す（本体は SEQUENCE 名の 16 進。decode 時に識別子検証。未知タグは従来どおり fail-closed）。表のカタログ版は上げない。束縛段がスキーマだけで ALWAYS を判定でき、SEQUENCE カタログを引かない。「採番する DEFAULT か」の判定は `ColumnDefault::sequence_name()` に集約した。#1698 は本表現を再利用する（要確認） |
| 暗黙 SEQUENCE | 型は列型（`SMALLINT`／`INTEGER`／`BIGINT`）から決める。既定は昇順が MINVALUE 1・MAXVALUE 型上限・START = MINVALUE、降順が MINVALUE 型下限・MAXVALUE -1・START = MAXVALUE、NO CYCLE。利用者指定が列型の範囲外なら `22023`（固定文言）。名前・所有者・原子性は SERIAL（§12）と同じで、SERIAL と IDENTITY は列の宣言順の 1 本のリスト（`ImplicitSequence`）で渡し、`seq1` の衝突番号が列順に決まる |
| 428C9 | ALWAYS 列への明示値・明示 NULL（INSERT・複数行 VALUES・ファイル形・UPSERT の挿入側。NoSQL の insert も同じ束縛を通る）と、UPDATE の SET（リテラル・式・述語形）・`DO UPDATE SET` を拒否する。判定は型の束縛より前（型不正な値も 22P02 より先に 428C9）で、スキーマだけで決まりテナントの状態に依存しない。txn・台帳の前なので SEQUENCE を進めない。BY DEFAULT は明示値を受け付け、明示 NULL は `23502` |
| COPY（要確認） | PostgreSQL の COPY FROM は IDENTITY 列（ALWAYS を含む）へ入力値をそのまま書く（`OVERRIDING SYSTEM VALUE` 相当）ため、428C9 を出さない。IDENTITY 列を省略した COPY は既存の「COPY は `DEFAULT nextval` を採番しない」に従い `0A000` のまま |
| 構文段の組み合わせ | IDENTITY と `DEFAULT`（`DEFAULT NULL` を含む。順不同）の併記・IDENTITY 句の二重指定・SERIAL 型との併用は `42601`、整数 3 型以外（配列・ENUM 候補を含む）は `22023`。IDENTITY は暗黙に `NOT NULL`。オプションの `AS`／`CACHE`／`OWNED BY`／`SEQUENCE NAME`／`RESTART` と生成列 `GENERATED ALWAYS AS (<式>) STORED` は `0A000`。生成列の設計は [generated-column.md](generated-column.md)（#3326。実装は #3327〜#3332）。オプション列の解析は `CREATE SEQUENCE` と共有ヘルパー（`parse_sequence_option_list`）にした |
| 未対応形（fail-closed） | `INSERT ... OVERRIDING {SYSTEM\|USER} VALUE`・`ALTER COLUMN ... ADD／SET GENERATED`／`DROP IDENTITY`／`RESTART`／`SET <SEQUENCE オプション>`・IDENTITY 列の `ALTER COLUMN TYPE`（暗黙 SEQUENCE の型変更が要るため。要確認）・一時表・FK の `ON DELETE／UPDATE SET DEFAULT` の対象列は `0A000`。IDENTITY 列の `SET DEFAULT`／`DROP DEFAULT`／`DROP NOT NULL` は `42601`（PostgreSQL と同じ分類。要確認） |
| 依存 | `DROP SEQUENCE`（`2BP01`）・`DROP TABLE`／`DROP COLUMN` の連動削除・RENAME の追従・`TRUNCATE ... RESTART IDENTITY` は SERIAL と同じ経路で IDENTITY 列にも効く（`column_default_references_sequence` の網羅 match に腕を足した） |
| 台帳・ハッシュ | 変更しない。省略列に適用した DEFAULT は内容照合ハッシュの材料から外れる（D2）。golden は不変 |
| `id` 列 | `id` は予約列名のまま。`id` への IDENTITY は従来どおり `42601`（#1696／#1698） |

### 13.2 テスト

`crates/engine/src/sql/identity_column_tests.rs`（展開・再オープン・オプションと列型の範囲・ALWAYS／BY DEFAULT の拒否と受理・
SEQUENCE を進めないこと・UPDATE・`OVERRIDING`・DDL の組み合わせ規則・ALTER の拒否・ライフサイクル・台帳の再送・DDL 権限・COPY・ビュー経由の書き込み）、
`allowlist`／`catalog` の単体テスト、`crates/wire-server/tests/wire_identity_column.rs`（`428C9` の SQLSTATE と BY DEFAULT の採番）、
`err4_http_projection.rs`（`428C9` → 400）。

### 13.3 対象外・申し送り

- `OVERRIDING SYSTEM／USER VALUE` の実装（内容照合ハッシュへの反映設計が要る）
- ALTER TABLE の ADD／SET GENERATED・DROP IDENTITY・RESTART・オプション変更（`ADD COLUMN ... IDENTITY` は #3605 で受理）
- IDENTITY 列の `ALTER COLUMN TYPE`（SEQUENCE の型変更）
- `INSERT ... VALUES (DEFAULT)` キーワードと INSERT … SELECT（本リポに未実装の機能のため該当なし）
- UPSERT・COPY・ファイル形 INSERT での省略 IDENTITY 列の採番（既存の `0A000` を継承）。UPSERT は省略列の採番拒否が
  `DO UPDATE SET` の束縛より先に働くため、`DO UPDATE SET` 側の 428C9 は多層防御で、SQL からは到達しない
- SEQUENCE 定義 blob の `AS smallint/integer` 型タグ（bigint 固定のまま。列型の範囲は作成時に検査する）
- information_schema・`pg_get_serial_sequence`・`attidentity` 相当の表示

## 補足（Issue #1700）: 疑似列 `id` の省略と COPY

COPY の `DEFAULT nextval` 列は引き続き `0A000`。移行済み表の疑似列 `id` の省略は、COPY・複数行
INSERT・NoSQL insert でも受理して所有 SEQUENCE から採番する（[migrated-id-identity.md](migrated-id-identity.md)
の D8・D9）。

## Issue #3553 実装記録（Tx 内の SERIAL・IDENTITY 列と D4 の関係）

- 暗黙 SEQUENCE は表と同じ共有 write txn に積む（`create_table_with_implicit_sequences_in_txn`）。メモリ上の採番値は D4 のとおり
  非トランザクション性のままで、採番のたびに状態行を同じ txn へ書く。状態行・定義・既定値は COMMIT で表と一緒に確定し、
  ROLLBACK では内部 ID のカウンタごと戻る
- `ROLLBACK TO` は、表の作成前の savepoint へ戻した場合に表・暗黙 SEQUENCE の定義・状態行をまとめて消す。作成後の savepoint
  へ戻した場合は表と SEQUENCE の定義が残り、永続の状態行だけが savepoint 時点へ戻る。メモリ上のカーソルは戻らず進んだままなので、
  戻した後の採番は、同じ Tx 内では進んだカーソルから続き、巻き戻した値は再び出ない
  （`crates/engine/tests/sql_t40_up/sql80_txn_serial_columns.rs` の `rollback_to_savepoint_taken_after_create_keeps_table_and_sequence`）
- 上の `ROLLBACK TO` の後でプロセスを開き直すと、メモリ上のカーソルは無く、永続の状態行（無ければ START）から再開するため、
  巻き戻した払い出し値が再発行され得る。固定している条件は、Tx 内で表を作り、作成後の savepoint を置き、採番してから `ROLLBACK TO` で戻し、
  同じ (テナント, SEQUENCE) で採番しないまま COMMIT して開き直す流れで、開き直し後の採番は払い出し済みの 1 から始まる
  （同ファイルの `rollback_to_savepoint_after_create_reverts_the_persisted_state_row_but_not_the_cursor`）。再発行される値は巻き戻した
  書き込みにしか入っておらず commit 済みの行どうしの二重採番にはならない（[8.2](#82-アロケータと永続化)）が、`RETURNING`・`currval` で
  一度観測した値が再び出ることはある。[11.2](#112-補強-txn-の不採用) の ROLLBACK 後のクラッシュでの再払い出しと同系統だが、
  こちらはクラッシュを要さず通常の再オープンで起きる。上記以外の流れ（COMMIT 前に別の採番が状態行を進める場合・既存 SEQUENCE の場合）は未固定
- ROLLBACK 後に残るメモリ上のカーソルは、次の払い出しで捨てられる孤児だけ（`create_sequence_in_txn_evicting`。#3315）。再利用 ID が古い
  カーソル・セッションの `currval`・`lastval` を引き継がない
- COMMIT 前に払い出した値は ROLLBACK で戻さない（PostgreSQL と同じ）。SEQUENCE ごと消えるため、作り直すと START から始まる
- crash の契約（TABLE-24 (4)）・operation_id 台帳は変えない（`make crash-test-sequence`）
- 設計記録: `explicit-transaction.md`「Tx 内の SERIAL・IDENTITY 列」

## Issue #3605 実装記録（`ALTER TABLE ... ADD COLUMN` の SERIAL・IDENTITY。TABLE-24・TABLE-5・SQL-80 のポインタ）

Tx 内の設計と判定順は [explicit-transaction.md](explicit-transaction.md) の「#3605 の実装記録」節に置く。ここでは、採番の規則と、
拒否を残す形の根拠（`intentional:` 注記の参照先）を記す。

| 項目 | 決定 |
| ---- | ---- |
| 埋め戻しの採番 | 既存行はテナントごとに START から、行キー `(tenant, rowid)` の順に振る（PostgreSQL の物理順に相当する決定的な順）。状態行はテナントの区間ごとに 1 回書く。メモリ上のカーソルは作らない（後続の `nextval` は状態行から続く）。`CYCLE` 付きの IDENTITY は折り返す |
| 暗黙 SEQUENCE の定義 | SERIAL は INCREMENT 1・MINVALUE 1・START 1・NO CYCLE・MAXVALUE は列型の上限（`CREATE TABLE` と同じ値を共有）。IDENTITY は列型の境界つきの意味検証（`22023`）。所有者は（表, 列）で、既定 ACL は適用しない（`ADD COLUMN` の暗黙 SEQUENCE の意図的な差。記録は `explicit-transaction.md` の「後続の記録（#3711）」） |
| 失敗 | 上限到達は `2200H`、行サイズ超過は `54000`、列名の重複は `42701`。いずれも commit せず txn を破棄する（列・SEQUENCE・状態行・世代のいずれも残らない） |

### 拒否を残す形（fail-closed。`intentional:` 注記の根拠）

- **採番方式以外の行識別方式の表**（NoSQL 表層が作る従来方式・移行済みの従来方式）への `ADD COLUMN ... SERIAL|IDENTITY` は、固定文言の `0A000`。
  NoSQL 表層の挿入が暗黙 SEQUENCE の既定値を採番するかを確認できていないため、安全側に倒す。オーナー決定（Issue #3712）で現状維持とし、
  受理は挿入採番の確認後に別 Issue で扱う（未起票）。記録は `explicit-transaction.md` の「#3712 の決定記録」。
- **従来方式の表への `ADD COLUMN ... DEFAULT nextval`**（Issue #3731）も同じ理由で固定文言の `0A000`。
- **`SERIAL[]`**（`ADD COLUMN` を含む）は `0A000`。PostgreSQL にも配列の SERIAL 型は無い。
- **既存列の IDENTITY の追加・変更・削除**（`ALTER COLUMN ... ADD／SET GENERATED`・`DROP IDENTITY`・`RESTART`・`SET <SEQUENCE オプション>`・
  型変更）は `0A000`。オーナー決定（Issue #3712）による意図的な拒否で、需要が出たら再起票する。受け皿の Issue は置かない
  （Tx 内の記録は `explicit-transaction.md` の「#3712 の決定記録」）。`ADD COLUMN ... IDENTITY` は #3605 で受理した。
- **既知の差**: `DROP COLUMN m, ADD COLUMN m SERIAL` の新しい暗黙 SEQUENCE の名前は `t_m_seq1`（PostgreSQL は `t_m_seq`）。

## Issue #3647 実装記録（DROP SEQUENCE の中断確認）

- `DROP SEQUENCE`（自動コミット `Storage::drop_sequence`・Tx 内 `execute_drop_sequence_in_txn`）は、本体 `drop_sequence_checked_in_txn` を呼ぶ。依存確認（所有者の走査・表の一覧・表ごとの DEFAULT 参照）・全テナント分の状態行・ACL の走査で、間引き付きの確認点が文の期限・切断を確認する。最後の書き込みの後に `drop_sequence_final`（即時）を 1 回だけ置く。
- 状態行の削除は、中断する版だけ `retain` の代わりに上限つき（256 件）のバッチ収集とカーソルで行う（`retain` の closure の中から中断できないため）。
- `DROP SCHEMA CASCADE`・`ALTER SEQUENCE RENAME`・`DROP TABLE` の所有 SEQUENCE の削除は、#3647 の時点では従来の中断しない版のままだった。Issue #3707 で、共有 write txn（Tx）の入口だけ中断する版（`drop_sequence_interruptible_in_txn`・`rename_sequence_checked_in_txn`・`drop_owned_sequences_interruptible_in_txn`）を使うようにした。自動コミットは従来どおり中断しない版（確認点を通らない）。詳細は [explicit-transaction.md](explicit-transaction.md) の「#3707 の実装記録」。
- 中断は `CatalogError::Interrupted` で、`map_sequence_error` が `57014` へ写す（Tx の持続時間超過は Tx 側の写像で `54000`）。

## Issue #3798 実装記録（`SELECT nextval('<名>')` の単独形。SQL-80・TABLE-24・TASK-349 のポインタ）

Tx 内の設計は [explicit-transaction.md](explicit-transaction.md) の「#3798 の実装記録」に置く。ここでは、拒否を残す形の根拠（`intentional:` 注記の参照先）を記す。

### 拒否を残す形（fail-closed。`intentional:` 注記の根拠）

- 単独形（`SELECT nextval('<名>') [AS <別名>]`）以外は受理しない。`FROM`・追加の選択項目・演算子・式位置（`INSERT ... VALUES (nextval(..))` の外の `SELECT` 内の式）は固定文言の `0A000`。値の消費を伴う式を読み取り文の途中で評価する経路を作らないための安全側の拒否で、PostgreSQL 17 は受理する既知の差（`FROM` なしの式位置は Issue #4211 で受理した。下記）。
- 引用付き識別子は `0A000`。`$n` は #3798 の時点では `0A000`（Parse の段で閉じ、値を消費する前に返る）だったが、`nextval`・`currval` の引数は Issue #4211 で受理した。
- 数値引数（`nextval(1)`）・引数の過不足・識別子規則違反は `42601`。
- 式位置・`$n`・`currval`・`public.` 等の修飾名の受理は Issue #4211（下記）で扱った。`FROM` つきは Issue #4280（下記）で受理した。
- PL/pgSQL 本体の単独形の `nextval`・`setval` は受理済み（#3763）。本体の式位置（VOLATILE 関数）も SELECT と同じ畳み込みで受理する。

## Issue #3762 実装記録（COPY の `DEFAULT nextval` の省略。TABLE-24・SQL-80 のポインタ）

§8.5・§8.6・§13.1・§13.3・「補足（Issue #1700）」の「COPY の `DEFAULT nextval` 省略は `0A000`」は #3762 で受理に変わった（履歴として残す）。

- **採番の位置**: 束縛段（`bind_copy_record`）は拒否せず、`DefaultSequence` の印と仮値 `Null` を運ぶ。採番は確定時の書き込み段（`assign_sequence_values`。台帳照合の後）が行の順・列の順に行う。再送の `23505` は値を消費せず、受信中は writer を持たない（#2400）。
- **文脈と ACL**: セッション入口（`commit_copy_in_txn_in_session`）は印があれば `SequenceScope::enter`（`currval`・`lastval` を更新）。セッションなしの入口（`commit_copy_in`・`commit_copy_in_txn`）はスコープが無いときだけ、`begin_copy` 時の束縛ロール（`CopyInBatch::sequence_acl_role`）を主体にしたセッションなしスコープを張る。主体を `None` に落とすと所有されない SEQUENCE の USAGE/UPDATE 検査を素通しするため。
- **バイト計上**: 受信時（`bound_insert_byte_len`）も確定時と同じく採番の印 1 つにつき 8 バイトを加える。
- **失敗時の払い出し（PG17.11 実測との既知の差）**: 払い出した値は戻さない点は PG と同じで、行は残らない。個数はエンジンが「受信段の失敗は 0 個、採番後の失敗は全行分」、PG は「読み取った行ごとに評価」のため次の差が出る。

| 失敗 | PG17 の消費 | エンジンの消費 |
| ---- | ---- | ---- |
| k 行目のデータ不正・フィールド数の違い（受信段） | 失敗行より前の行数 | 0 |
| 4 行中 3 行目の CHECK 違反 | 3 | 4 |
| UNIQUE 違反・MAXVALUE 超過・ROLLBACK | 行数分（MAXVALUE は上限まで） | 同じ |

対応しない理由: 再送で消費しない不変条件と、受信中に writer を持たない方針（§11.2。失敗経路で値を書く補強 txn は不採用）に反するため。

- **行トリガ**: 複数行 INSERT と同じく全行を採番してから行トリガを発火する。トリガ本体が同じ SEQUENCE を採番する場合、PG の行ごとの交互の順とずれうる（共通の性質。今回は直さない）。
- **一時表**: `DEFAULT nextval` は定義時に拒否され、COPY の確定入口も印があれば固定文言の `0A000` で拒否する（多層防御。`intentional:` の根拠はこの項）。
- **crash**: `make crash-test-sequence` の `*-copy` モード（1 文 3 行の全か無か・`n` の単調増加・再送 `23505`・内容違い `22023`・`max + 1`）。
- **未検証**: PG17 との照合は手動の psql 実測（上表）で、`scripts/pg17_compare.py` の COPY 指示子は未対応。

## Issue #4211 実装記録（SELECT 内の `nextval`・`currval` の式位置・`$n`・`currval` 単独形・修飾名。SQL-40・SQL-80・TABLE-24・TABLE-27 のポインタ）

- 経路: 単独形の `nextval`（`SELECT nextval(<引数>) [AS <別名>]`）は従来の `ParsedSql::SequenceFunction`。それ以外の `FROM` なし `SELECT` の中の `nextval`・`currval`（演算・キャスト・複数項目・`currval` の単独形・`nextval(NULL)`）は、ルーチン呼び出し（Issue #2218）と同じ畳み込み（`sql::routine_fold`）で評価する。呼び出しを `bigint` の型付きリテラルへ置き換え、以降の束縛・評価は既存のまま（`BoundExpr` は変えない）。呼び出しを含む文は暗黙 Tx（autocommit）または明示 Tx の共有 write txn で実行する。
- 評価順: 引数を先に・左から右、行の中は項目の左から右。解決（不在 `42P01`・他種別 `42809`）→ 権限（`nextval` は USAGE か UPDATE、`currval` は USAGE か SELECT。`42501`。解決と権限は `Run` の前に全項目で検証し、拒否時は先行項目も採番しない）→ 採番／現在値（未定義 `55000`）。`NULL` 引数は `NULL` を返し値を消費しない。上限到達 `2200H` などの途中失敗は、それまでに払い出した値を消費済みとして残す（PG と同じ非トランザクション）。ROLLBACK・`ROLLBACK TO` でも値と `currval` は戻らない。
- 修飾名: `public.<名>` は search_path を介さず public の名前、組み込み SCHEMA・`pg_temp` の修飾は SEQUENCE が無いため `42P01`、テナント SCHEMA の修飾は従来どおり解決器が内部キーへ置き換える。解決は `sql::sequence_fn::normalize_sequence_name` の 1 箇所。`setval`・INSERT の `VALUES`・列 `DEFAULT` の修飾名は変えない。
- `$n`: `SELECT` の `nextval($n)`・`currval($n)` の唯一の引数だけ受理する（`setval`・`lastval` の `$n` は従来どおり `0A000`）。公告する引数型は text（OID 25）、結果列は bigint（OID 20）。
- DDL を積んだ Tx: 呼び出しが `nextval`・`currval` だけの `SELECT` は、`SequenceFunction` と同じ条件（`removed` でなく、SCHEMA の DDL を積んでいない〔`added_only` は可〕）で受理する。
- 既知の差・制限（fail-closed。`FROM` つきで行に依存しない形の受理は #4280。`ORDER BY`・`LIMIT`・`OFFSET` と `FROM` なしの `LIMIT`・`OFFSET` は #4363、行に依存する式・条件つきの枝・`FROM` なしの `WHERE` は #4587 で受理。残る形の受け皿は #3534 の F31）:
  - `FROM` つき・行に依存する式・投影以外の位置（`WHERE`・`ORDER BY` 等）・`CASE` の分岐や `COALESCE` の第 2 引数以降・集計・`LIMIT`／`OFFSET`・サブクエリ・`INSERT ... SELECT`・CTAS・ビュー本文は固定文言の `0A000` のまま。PL/pgSQL 本体は、VOLATILE 関数の本体の式位置だけ SELECT と同じ畳み込みで受理し、STABLE／IMMUTABLE 等の書き込み禁止の関数の本体は `0A000`。受理しない形は値を消費しない。
  - 式評価器は整数を f64 で運ぶため、2^53 を超える値は、呼び出しだけを返す項目（i32 を超える値は整数リテラルとして bigint になる）以外の演算・キャストで `22003` になる（値は消費済み）。
  - 単項マイナス（`-nextval(..)`）は既存の構文段が受理しない。
  - Bind した `$n` の名前は、実行セッションの名前解決（SCHEMA 修飾・search_path）を通してから評価する。
  - `currval` は読み取り経路で writer を取らず評価する。READ ONLY の Tx でも定義・権限・セッション値の確認だけで成功する。
  - PG17 照合ハーネスでの再照合は未実施（docker 環境が無いため。値は SEQUENCE の定義から決まる絶対値で固定）。
- 対象外: PL/pgSQL 本体の式位置の STABLE/IMMUTABLE 関数での採番。`$n` の引数 OID を regclass（2205）にすることと数値（OID）引数（#3344 の範囲）。

## Issue #4280 実装記録（`SELECT ... FROM` の投影位置の `nextval`・`currval`。SQL-40・SQL-80・TABLE-24・TABLE-27 のポインタ）

- 経路: 共有の束縛器の拒否は緩めず、最上位の単一表走査（単純形ビューを畳み込んだ形を含む）の実行時だけで受理する（`sql::sequence_scan`）。投影から `nextval`・`currval` の項目を抜き取り、残りの走査と、採番項目だけの定数式に分ける。走査の結果行ごとに定数式を評価し（`routine_fold` の畳み込み。第 2 の評価器は作らない）、元の SELECT リスト上の位置へ合流する。暗黙 Tx（autocommit）または明示 Tx の上で実行する。
- 評価順: 形の検査（`0A000`）→ 全採番項目の解決・権限（`42P01`／`42809` → `42501`。走査より前。行の有無によらない）→ 残りの走査（`--max-result-rows` 超過の `54000` はここで返り消費ゼロ）→ 出力行ごと・項目の左から右に採番。`WHERE` を通った行だけが採番される。行が 0 件なら writer を取らず採番しない（`currval` は未定義でも評価されず成功）。途中の失敗（`2200H` 等）は払い出し済みの値を消費済みとして残す。ROLLBACK・`ROLLBACK TO` でも戻らない。
- 読み取り源: 走査は呼び出し元の `PolicyContext`（RLS）だけで行い、writer 未取得なら BEGIN 時点、取得済みなら write txn を読む。採番の件数は自テナントの可視行だけで決まる。
- READ ONLY Tx: `currval` だけの形は成功し、`nextval` を含む形は行が 1 件以上のとき `25006`。PL/pgSQL 本体は VOLATILE の関数だけ受理し、STABLE／IMMUTABLE は `0A000`。DDL を積んだ Tx は、走査の受理条件と式位置の採番の条件（`removed` でなく、SCHEMA の DDL を積んでいないか `added_only`）の論理積で受理する。
- Describe: 採番項目を抜き取って残りだけを束縛し、列メタを位置へ合流する（値は消費しない）。結果列は bigint（OID 20）。`$n` の名前引数は #4211 と同じ（Bind 後に再解析）。
- 既知の差（fail-closed）: PG は 0 行の結果では項目を評価しないため `42809`・`42501` を返さないが、本実装は走査前に検査するため 0 行でも返す。
- 残る拒否（#4280 の時点の一覧。現状は「Issue #4587 実装記録」。`0A000` または構文段の拒否。値は消費しない。受け皿は #3534 の F31。`ORDER BY`・`LIMIT`・`OFFSET` の併用は #4363、行に依存する式・`WITH TIES`・行ロック句は #4587 で受理）: 行に依存する式（`a + nextval(..)`）・`DISTINCT`・`WITH TIES`・窓・集計・`GROUP BY`・サブクエリ・JOIN・集合演算・評価後射影形ビュー・一時表・`WHERE` の中の呼び出し・`INSERT ... SELECT`・CTAS・ビュー本文・カーソル・`EXPLAIN`・行ロック句・`COPY TO`。PG の評価位置（並べ替え後・読み飛ばし行）を実測で確かめられない形は受理しない。
- 未検証: PG17 との照合は未実施（docker 環境が無いため。期待値は PG の評価規則〔投影は出力行ごと・左から右、`nextval` は非トランザクション〕から導いた絶対値）。読み取りレプリカの `25006` は結合テストから構築できないため未検証（#4211 の `ConstSelect` と同じ入口を通る）。

## Issue #4363 実装記録（`SELECT` の採番と `ORDER BY`・`LIMIT`・`OFFSET`、PL/pgSQL の整数変数の `setval`。SQL-40・SQL-80・TABLE-24 のポインタ）

### 実測（PostgreSQL 17.12。`postgres:17` の使い捨てコンテナ・`--network none`）

表 `t(a)` に 3,1,2 を入れ、`CREATE SEQUENCE s` で確かめた。評価位置は次のとおり。

| 形 | 結果 |
| ---- | ---- |
| `SELECT nextval('s'), a FROM t ORDER BY a` | 並べ替えの後に出力順で採番（a = 1,2,3 に 1,2,3）。3 消費 |
| `ORDER BY a DESC LIMIT 2` | 出力 2 行だけ消費 |
| `LIMIT 1 OFFSET 1`（ORDER BY の有無によらず） | 読み飛ばした行も消費（2 消費。返る値は 2 番目） |
| `OFFSET 2`／`ORDER BY a OFFSET 5`（3 行） | 3 消費（返る行は 1／0） |
| `WHERE a > 1 ORDER BY a LIMIT 1` | WHERE で落ちた行は消費しない（1 消費） |
| `ORDER BY n DESC`（n は採番項目の別名） | 並べ替えの前に走査順で採番（評価位置が異なる） |
| `ORDER BY a FETCH FIRST 1 ROWS WITH TIES` | 2 行返るが 3 消費（先読みの行も採番） |
| `FROM` なし `SELECT nextval('s') LIMIT 0`／`LIMIT 1`／`OFFSET 1` | 0／1／1 消費（`OFFSET 1` は 0 行） |
| PL/pgSQL `PERFORM setval('s', x)`（bigint・smallint・integer の変数） | 受理（次の `nextval` は x + 1。第 3 引数 `false` や boolean 変数なら x） |
| numeric・double precision・text の変数の `setval` | `42883`（状態は変わらない） |

### 受理した形と評価順

- 単一表走査（単純形ビューを含む）の採番項目は、残りの走査（`WHERE`・`ORDER BY`・`LIMIT`）が確定した後に出力行ごとに採番する。`ORDER BY` のキーが採番項目を参照する形（別名・序数・既定の列名・式）は `0A000`（採番前）。残り項目を指す序数は採番項目を除いた後の位置へ付け替える。
- `OFFSET` は残りの走査を `OFFSET 0`・`LIMIT n + OFFSET` に組み替え、採番したうえで先頭の読み飛ばし分を結果から捨てる（PG と同じく消費する）。`LIMIT` の加算があふれる形は `0A000`。
- `FROM` なしは `LIMIT 0`（負値を除く）なら起動せず、それ以外は 1 回だけ採番し、`OFFSET` は採番後に行を落とす。ルーチンを含む形の `LIMIT`・`OFFSET` と、集計・`HAVING` との併用は従来どおり `0A000`。
- PL/pgSQL の `setval` の値の位置は、整数型の変数だけを裸の整数へ置換する。numeric・浮動小数・text は `42883`、NULL は `0A000`（状態は変えない）。`EXECUTE ... USING` の `$n`・式引数（`x + 1`）は閉じたまま。

### 既知の差

- `OFFSET` の組み替えで残りの走査の行数が増え、結果行数上限（`54000`）の判定に読み飛ばし行が含まれる（元より早く返りうる。採番前なので消費しない）。
- `LIMIT 0` の `FROM` つき走査は従来どおり範囲外として拒否する（走査の `LIMIT` の範囲検証）。

### 残る拒否（#4363 の時点。現状は「Issue #4587 実装記録」）

採番項目を参照する `ORDER BY` キー・`WITH TIES`・行に依存する式・`DISTINCT`・集計・`GROUP BY`・窓・サブクエリ・JOIN・集合演算・`WHERE` の中の呼び出し・行ロック句・`EXPLAIN`・`INSERT ... SELECT`・CTAS・ビュー本文・カーソル・一時表・`CASE`／`COALESCE` の枝・`max(nextval(..))`・NULL 変数と式引数の `setval`。`STABLE` 関数の本体の採番は従来どおり `intentional:`。

## Issue #4587 実装記録（`SELECT` の採番の残る形と `setval` の `NULL`・式の引数。SQL-40・SQL-80・SQL-68・TABLE-24 のポインタ）

### 受理の基準

消費数と「値と行の対応」が SQL の意味の順だけで決まる形だけを受理する。PostgreSQL の実行計画の選択や、本実装が行を確定する時期に左右される形は受理しない。

### 実測（PostgreSQL 17.12。2026-12-25。`postgres:17` の使い捨てコンテナ・`--network none`）

`t(a)` は 3,1,2 の順に挿入し、`s` は 1 から始めた。`d(a)` は 1,1,2。

| 文 | 結果 | 消費 |
| ---- | ---- | ---- |
| `SELECT a + nextval('s') FROM t`／同 `ORDER BY a` | 4,3,5／2,4,6（並べ替えの後に採番） | 3 |
| `CASE WHEN a > 1 THEN nextval('s') ELSE 0 END` | 枝に届いた行だけ | 2 |
| `COALESCE(a, nextval('s'))`／`COALESCE(NULLIF(a,1), nextval('s'))` | 3,1,2 | 0／1 |
| `CASE nextval('s') WHEN 1 THEN 10 WHEN 2 THEN 20 END` | 10,20,NULL | 3 |
| `SELECT nextval('s') WHERE nextval('s') > 0`／同 `LIMIT 0` | 2／0 行 | 2／0 |
| `SELECT 1 WHERE nextval('s') > 0 OFFSET 1` | 0 行 | 1 |
| `nextval('s') AS n, a ... ORDER BY n DESC`（`LIMIT 1` も同じ） | 走査順に採番してから並べ替え | 3 |
| `ORDER BY a FETCH FIRST 1 ROWS WITH TIES`（`t`） | (1,1) | 2 |
| `d` で `FETCH FIRST 1`／`2`／`3` 行 `WITH TIES` | 2／2／3 行 | 3（読み飛ばし + 返した行 + 次の行） |
| `nextval('s') FROM t FOR UPDATE`／`FOR SHARE` | 1,2,3 | 3 |
| `setval` の `NULL` の引数・不在の名前 + `NULL` | `NULL`（状態は不変）／`42P01` | — |
| `setval('s', 9007199254740993 + 1)`・`x / 0`・int の最大値 + 1 | 正確な値・`22012`・`22003` | — |
| `EXECUTE 'SELECT setval(''s'', $1)' USING` の numeric・text・型なし `NULL` | `42883` | — |

`scripts/pg17_compare.sh scripts/pg17_compare/select_sequence` の照合（`postgres:17`）で、差は下の「`NULLIF` の型」の 1 件だけだった。

次は本実装が受理しない形の実測（同じ版・日付・表。`u` は空の表、`vd` は `SELECT DISTINCT a FROM t` のビュー、`ct.x` は `und-x-icu` 照合の `'a'`）。PG17 はどれも受理する。行の順と消費数はこの 1 回の観測で、実行計画に依存しうる。

| 文 | 結果 | 消費 |
| ---- | ---- | ---- |
| `SELECT a FROM t WHERE nextval('s') > 0`／条件に `AND a > 1` を足す | 3,1,2／3,2（安い条件を先に評価） | 3／2 |
| `SELECT DISTINCT nextval('s') FROM t`／`DISTINCT a % 2, nextval('s')` | 2,3,1／3 行 | 3／3 |
| `count(nextval('s'))`・`max(nextval('s'))` | 3 | 3 |
| `SELECT a, nextval('s') FROM t GROUP BY a`／`nextval('s'), count(*) OVER ()` | (3,1),(2,2),(1,3)／1,2,3 に 3 | 3／3 |
| `SELECT (SELECT nextval('s')) FROM t`／`WITH c AS (SELECT nextval('s'))` を `t` と結合 | 全行 1 | 1／1 |
| 派生表の中の呼び出し／自己 JOIN／`vd` の走査 | 1,2,3 | 各 3 |
| `UNION ALL` の両側の呼び出し | 1〜6 | 6 |
| `INSERT INTO u SELECT ...`／`CREATE TABLE ... AS SELECT ...` | 3 行を書き込み | 各 3 |
| `CREATE VIEW ... AS SELECT nextval('s') ...`／そのビューの走査 | 作成のみ／1,2,3 | 0／3 |
| `DECLARE` して `FETCH 1` | 1 | 1（取り出した行だけ） |
| `EXPLAIN`／`EXPLAIN ANALYZE` | 計画の表示 | 0／3 |
| `COPY (SELECT ...) TO STDOUT` | 1,2,3 | 3 |
| 一時表の `nextval('s'), a ... ORDER BY a` | (1,1),(2,3) | 2 |
| `nextval('s') AS n, nextval('s2') AS m ... ORDER BY n DESC` | (3,1),(2,2),(1,3) と `a` | 3 と 3 |
| `nextval('s') AS n, a ... ORDER BY n, a + 0` | 走査順に採番 | 3 |
| `CASE WHEN x < 'B' THEN nextval('s') ELSE 0 END FROM ct` | 1（ICU 順で真） | 1 |

### 単純形 `CASE` の `WHEN NULL`（PostgreSQL 17.11。2026-12-25。`t(a)` は 1,2,3）

| 文 | 結果 | 消費 |
| ---- | ---- | ---- |
| `CASE a WHEN 1 THEN nextval('s') WHEN NULL THEN 5 ELSE 0 END` | 1,0,0 | 1 |
| `CASE a WHEN NULL THEN nextval('s') ELSE 0 END` | 0,0,0 | 0 |
| `CASE nextval('s') WHEN NULL THEN 1 WHEN 2 THEN nextval('s') ELSE 0 END` | 0,3,0 | 4 |
| `CASE nextval('s') WHEN NULL THEN 1 ELSE 0 END`（比較値がすべて `NULL`） | 0,0,0 | 0 |

本実装も同じ。条件の評価は、実行前の検証と同じ束縛器を通す。

### 一時表の走査と定数の `NULL`（PostgreSQL 17.11。2026-12-26。`scripts/pg17_compare/select_sequence/{temp_table,constant_null}.scn`）

一時表 `tt(a)` は 3,1,2 の順に挿入し、`s` は 1 から始めた。`t` は `a` が 1,2,3 の永続表。

| 文 | 結果 | 消費 |
| ---- | ---- | ---- |
| `SELECT a + nextval('s') FROM tt`／`CASE WHEN a > 1 THEN nextval('s') ELSE 0 END, a` | 走査順に永続表と同じ値 | 3／2 |
| 同 `nextval('s') AS n, a ... ORDER BY n DESC LIMIT 1`／`ORDER BY a FETCH FIRST 1 ROWS WITH TIES` | 最後の行／先頭の行 | 3／2 |
| 一時表の走査を `ROLLBACK`／READ ONLY の Tx で（行あり／0 行） | 値は戻らない／`25006`／0 行 | 3／0／0 |
| `NULL::int` と算術・比較する `nextval('s')`（左右どちらでも。部分式の畳み込み結果が `NULL` の場合も） | `NULL` | 0 |
| `CASE NULL::int WHEN nextval('s') ...`／`NULLIF(NULL::int, nextval('s'))` | `ELSE`／`NULL` | 0 |
| `CASE nextval('s') WHEN NULL::int ...`（比較値がすべて型付きの定数 `NULL`。`currval` も同じ） | `ELSE` | 0（`ELSE` の中の呼び出しは行数分） |
| `CASE nextval('s') WHEN NULL::int THEN 1 WHEN 100 ...`／`WHEN z`（`NULL` の列） | `ELSE` | 行数分 |
| 本体の `CASE nextval('s') WHEN NULL::int ...`（`LANGUAGE sql`・`plpgsql`。`psql` で直接）／`WHEN v`（`v` は `NULL` の変数） | `0` | 0／1 |
| `NULL::text`・型なし `NULL` と `nextval('s')` の `\|\|`（左右・入れ子）／`NULL::jsonb \|\| to_jsonb(nextval('s'))` | `NULL` | 0 |
| `NULL::int[] \|\| nextval('s')::int`／`NULL::text \|\| ARRAY[nextval('s')::text]` | 配列 | 1 |
| `~`・`->`・`->>`・`@>` の片側が定数の `NULL` | `NULL` | 0 |
| `NULL::int IS DISTINCT FROM nextval('s')` | `t` | 1 |
| 名前付き準備文の `$1::int + nextval('s')`（`$1` は `NULL`。`FROM` なし） | `NULL` | 1〜5 回目は 0、6 回目以降は 1（汎用計画） |
| `z + nextval('s')`（`z` は `NULL` の列）／`NULLIF(nextval('s'), NULL::int)`／`COALESCE(NULL::int, nextval('s'))` | `NULL`／値／値 | 行数分 |

表のうち、配列の `||`・`~`・`->`・`->>`・`@>`・`IS DISTINCT FROM`・名前付き準備文の行は `.scn` ではなく `psql` で直接測った。

`scripts/pg17_compare.sh scripts/pg17_compare/select_sequence` の差は次の 3 種だけだった。

- `NULLIF` の列の型（下の「既知の差」）。
- READ ONLY の Tx の一時表の `25006` の前に、PG は RowDescription を送る。
- 名前の `$1` の Describe のパラメータ型は、PG が regclass（2205）、本実装が text（25。#3344）。

一時表の走査の採番項目の `current_schema()`・`current_schemas(false)` の値と、引数の個数の違反（`42883`。定数の `NULL` で評価されない枝の中も同じ）は、採番を進めないことも含めて PostgreSQL 17.11 の `psql` で直接測った（2026-12-26）。`current_schemas` の列引数は本実装が `0A000` にする（`tracked: #3534`）。

### `EXPLAIN`・`COPY TO` の内側（PostgreSQL 17.11。2026-12-27。`postgres:17.11` の使い捨てコンテナ・`--network none`・`psql`）

`t(a)` は 3,1,2 の順に挿入、`e0` は空表。

| 文 | 結果 | 消費 |
| -- | -- | -- |
| `EXPLAIN SELECT nextval('sq'), a FROM t`（`VERBOSE`・`FORMAT JSON`・`ORDER BY n DESC LIMIT 1` も） | 計画を表示 | 0 |
| `EXPLAIN` で名前が不在／表の名前／USAGE の無いロール | `42P01`／計画を表示／計画を表示 | 0 |
| `EXPLAIN ANALYZE`（3 行の `t`） | 計画を表示 | 3 |
| 同 `ORDER BY a LIMIT 1 OFFSET 1`／`e0` | 計画を表示 | 2／0 |
| `COPY (SELECT nextval('sq'), a FROM t) TO STDOUT` | 走査順に (n,3),(n+1,1),(n+2,2) | 3 |
| `COPY (SELECT a + nextval('sq') AS x FROM t ORDER BY a) TO STDOUT (FORMAT csv, HEADER)` | 並べ替えの後に採番 | 3 |
| `COPY (... ORDER BY n DESC LIMIT 1)` | 走査順に採番してから並べ替え、最後の 1 行 | 3 |
| `COPY` の `currval` | 全行が現在値 | 0 |
| `COPY (SELECT nextval('nope') FROM t または e0)` | `42P01` | 0 |
| `COPY (SELECT nextval('sq') + 1/(a-3) FROM t)`（先頭行で失敗） | `22012` | 1 |
| 明示 Tx の `COPY`・`EXPLAIN ANALYZE` の後に `ROLLBACK` | 値は戻らない | 3 |
| READ ONLY の Tx の `COPY`・`EXPLAIN ANALYZE`（行あり） | `25006` | 0 |
| READ ONLY の `EXPLAIN`、0 行の `COPY` | 成功 | 0 |
| USAGE の無いロールの `COPY`・`EXPLAIN ANALYZE`（行あり／0 行） | `42501`／成功 | 0 |
| `COPY (SELECT current_schema(), nextval('sq') FROM t) TO STDOUT` | (public,n)・(public,n+1)・(public,n+2) | 3 |
| `COPY (SELECT nextval('sq') FROM t WHERE current_schema() = 'public') TO STDOUT` | 3 行 | 3 |
| `COPY (SELECT nextval('sq') + length(current_schema()) AS n FROM t ORDER BY n) TO STDOUT` | 払い出し値 + 6 の昇順で 3 行 | 3 |

### 受理した形

- 永続表の単一表走査を `EXPLAIN`（TEXT・`FORMAT JSON`・`VERBOSE`）・`EXPLAIN ANALYZE`・`COPY (SELECT ...) TO STDOUT` の内側に置く形。値・順・消費数は素の `SELECT` と同じ。静的な `EXPLAIN` は名前と権限だけを検証し、値を消費せず writer も取らない。計画の行は採番項目を除いた走査のもの。DDL を積んだ Tx の可否は素の走査と同じ。`current_schema()`・`current_schemas()` を投影・採番項目の式・`WHERE`・`ORDER BY` に含む形も素の `SELECT` と同じく受理する（`COPY TO` は事前検査と `binary` の列型の導出も値を解決して行う）。
- 一時表の単一表走査。受理する投影・`ORDER BY`・`LIMIT`・`WITH TIES` は永続表と同じ。走査は一時コア、名前の解決・権限・採番は永続側の Tx が行う（`core/routine_call.rs`・`core/temp_route.rs`）。
- 定数の `NULL`（`NULL`・その `CAST`・それを片側に持つ二項演算と `||`・第 1 引数に持つ `NULLIF`・比較値がすべて定数の `NULL` の単純形 `CASE` の被演算子）により PG が呼ばない `nextval`・`currval`。ルーチン本体の外で、行の値の代入前に除く（`sql::routine_fold::elide_constant_null_calls`）。名前と権限の事前検証は除く前の式で行う。
- 単一表走査の投影の、行に依存する式（列を型付きリテラルへ置き換えて定数式の経路で評価する）と、`CASE`・`COALESCE` の枝の中の呼び出し。到達した枝だけを採番し、評価した条件は固定する。
- `FROM` なし `SELECT` の枝の中と `WHERE` の中の呼び出し。`LIMIT 0` は `WHERE` も起動しない。
- 採番項目を参照する `ORDER BY`（別名・序数・既定の列名・同じ式。採番項目が 1 つの文だけ）。全行を走査順に採番してから並べ替える。`FETCH FIRST n ROWS WITH TIES`、行ロック句。
- `setval` の値と第 3 引数の、`NULL`・定数式・`EXECUTE ... USING` の `$n`。名前の解決（`42P01`／`42809`）→ 引数の評価 → `NULL` なら何もしない → 権限 → 範囲、の順。

### 残る拒否（`tracked: #3534`）

`0A000` または構文段の拒否で、値は消費しない。

| 形 | 理由 |
| ---- | ---- |
| `FROM` つきの `WHERE` の中の呼び出し | PG は条件をコスト順に並べ替え、消費数が計画に依存する |
| `DISTINCT`・集計・`GROUP BY`・窓 | 重複除去・集計の方式に依存する |
| サブクエリ・派生表・CTE・JOIN・集合演算・評価後射影形ビュー | 結合方式・引き上げに依存する |
| ビュー・マテリアライズドビューの本文 | 本文の採番は未対応 |
| SCHEMA の DDL を積んだ Tx の CTAS の採番（`tracked: #3533`） | 名前の解決が未結線 |
| 採番を持つ `INSERT ... SELECT` で、`id` を採番する SEQUENCE を内側でも呼ぶ（移行した旧表） | 書き込み段の採番と順が交ざる |
| 同じく、挿入先に発火しうる `BEFORE` トリガがある（`DO UPDATE` は `BEFORE UPDATE` も） | PG は行ごとに採番とトリガを交互に実行し、値と行の対応が変わる |
| `INSERT ... SELECT` の省略列が `SERIAL`・`IDENTITY`・SEQUENCE の `DEFAULT` | 採番の有無によらず `0A000`（本 Issue の前から）。PG は受理する |
| 採番を持つ `INSERT ... SELECT` の `ON CONFLICT ... RETURNING` で、挿入先に発火しうるトリガがある（`DO UPDATE` は UPDATE 側と参照アクションの子表も） | 書き込み段が `RETURNING` 付きの UPSERT でトリガを発火しない（本 Issue の前から）。採番の前に拒否する。内側が 0 行でも同じ |
| 採番を持つ `INSERT ... SELECT` の `RETURNING` に式項目がある | PG は定数の評価エラー（`1/0`・`n + 1/0`）を計画時に返し 0 消費。本実装の評価は書き込みの中なので、式項目は採番の前にすべて拒否する（定数だけの `1/0` は構文段の `42601`）。内側が 0 行でも同じ。PG は `n + 1` などを受理する |
| 採番を持つ `INSERT ... SELECT` の `RETURNING` で、文脈が自テナントの `Private` 行を読めない（`engine` を直接使う場合だけ） | 書き込み段が返せない行は `XX000`。採番の前に同じエラーを返す。内側が 0 行の文と、全行が衝突する `DO NOTHING` も拒否する |
| カーソル | `DECLARE` で行を確定するため、`FETCH` した行だけ消費する PG と数が合わない |
| 一時表の走査の `EXPLAIN`・`COPY TO` | 一時コアと `COPY` の一時表経路へ先に振り分ける別経路 |
| `FROM` なしの `SELECT` の `EXPLAIN`・`COPY TO` | 構文段で拒否する（採番と無関係） |
| DDL を積んだ Tx の一時表の走査の採番 | 一時コアが永続側の未確定の DDL を読まないため閉じる（Describe も同じ `0A000`） |
| 一時表の行ロック句つきの走査の採番 | 一時表の行ロック句は未対応 |
| `ORDER BY` が採番項目を参照し、採番項目が 2 つ以上／採番項目を含まない式キー | PG は式の共有・遅延をする |
| 修飾付きの `ORDER BY` キー（`t.a`）の名前が採番項目の出力名と同じ（採番後に並べ替える文では、別の式の出力名と同じ場合も） | 名前の解決が修飾を区別せず、出力の値で並べ替えてしまう |
| 採番後の並べ替えの文字列キーの式が、バイト順でない照合の列を参照／バイト順でない照合の列を採番項目の式で参照 | 採番後の並べ替えはバイト順だけを扱う／型付きリテラルは列の照合を持たない |
| `VECTOR` 系・ENUM・BIT・OID 系・配列の列、疑似列 `id` を採番項目の式で参照 | 型付きリテラルへ戻せない |
| `UUID`・`BYTEA`・`JSONB` の列を採番項目の式で参照 | 型付きリテラル（`CAST`）の値を式で使えない |
| `WITH TIES` で返る行数が結果行数上限に達し、次の行がある（`54000`） | 次の行まで読んで採番できない |
| 検索形 `CASE` の比較でない条件（`WHEN true`・真偽値の列・`IS NULL` など。`42601`） | 構文段が比較の条件だけを受理する（本 Issue の前から） |
| `NUMERIC` の列を採番項目の式で参照（`0A000`） | 式評価器が `CAST` で作った numeric を演算に使えない |
| 採番項目の式の `current_schemas` の引数が定数でない（列参照など。`0A000`） | 束縛器は定数の引数だけを受理し、行ごとの置き換えより前に確かめる |
| 2^53 以上の整数の値を持つ列を採番項目の式で参照（`22003`。採番前） | 式評価器が正確に扱えない |
| DDL を積んだ Tx の行ロック句つきの採番 | 受理の許可一覧に無い |
| `setval` の式の中の列参照・関数（利用者定義）・`nextval`・`currval`、`setval` の式位置や `FROM` つき、トップレベルの `$n` | 範囲外 |

条件つきの枝の中の利用者定義関数と、SQL/JSON の問い合わせ関数の引数の中の採番は従来どおり `0A000`。

次の候補は、この順に扱う。

1. 型なしの `NULL`・定数関数などの省略と、型・2^53 の制限
2. 一時表の `EXPLAIN`・`COPY TO`
3. 実行計画に依存する形（`WHERE`・`DISTINCT`・集計・JOIN など）とカーソルの扱いは、オーナー判断

### 既知の差

- `NULLIF(int, nextval(..))` の列の型は bigint（PG は integer。値は同じ。`FROM` なしの形も同じで、本 Issue の前からの型付け）。
- 型なしの `NULL` を片側に持つ `FROM` つきの演算（`NULL + nextval(..)`）は `0A000`、投影の比較（`NULL::int = nextval(..)`）は `42601`。PG はいずれも 0 消費で受理する（本 Issue の前から。`tracked: #3534`）。
- 型なしの `NULL` の `||` も拒否する（`FROM` つきは `0A000`、`FROM` なしは `42703`）。PG は 0 消費で受理する（`tracked: #3534`）。
- 配列の `||` は、型を問わず束縛の事前検証で拒否し消費しない。このため省略は `||` の被演算子の型を見ない。配列の連結を受理するときは条件の見直しが要る。PG はこれらを受理する（`tracked: #3534`）。
- 定数の `NULL` を引数にした関数（`abs(NULL::int) + nextval(..)`）の畳み込みと、利用者定義関数を含む部分式は対象外で、本実装は消費する（`tracked: #3534`）。
- 単純形 `CASE` の比較値がすべて型付きの定数 `NULL` で、被演算子が利用者定義関数を含む場合は、本実装は被演算子を評価する（素の `NULL` だけの場合は評価しない。`tracked: #3534`）。
- `||` 以外の非二項演算子は省かない。`NULL::jsonb @> to_jsonb(nextval(..))` は、PG は 0 消費、本実装は消費する。`->`・`->>` は `nextval` を添字にした形が `42883`、`~` は投影では構文段の `42601` で、どちらも消費しない（`tracked: #3534`）。
- 採番を含む投影の式と `FROM` なしの `WHERE` の `$n` は Parse で `42601`。PG は受理し、名前付き準備文は汎用計画へ移ると消費数が変わる。
- 全要素が定数の `NULL` の `COALESCE`・`CASE`（`COALESCE(NULL::int, NULL::int) + nextval(..)` など）は定数の `NULL` と扱わず、本実装は消費する。PostgreSQL は定数畳み込みで呼ばないと考えられる（PG 実機では未確認。`tracked: #3534`）。
- 定数の `NULL` により呼ばれない採番でも、名前と権限は検査する（`42P01`・`42501`）。
- ルーチン本体（`DO`・関数・トリガ）では省かず消費する。本体の変数が定数の `NULL` と区別できないため。PG 17.11 は、変数の代入式 `y := v + nextval(..)` は毎回消費、`SELECT v + nextval(..) INTO y` は 7 回の呼び出しで 2 回消費（`FROM` つきは 0）で、後の 2 形と本体のリテラル `NULL::int`（単純形 `CASE` の比較値を含む）は本実装が多く消費する（`tracked: #3534`）。
- 途中の失敗では採番を先に評価するため、PG が 0 消費の形（`a / 0 + nextval(..)`）でも消費することがある。行は返さない。
- `SELECT` の式で 2^53 を超える整数の演算は `22003`（#4211 からの差）。払い出し値が 2^53 を超える `CASE`・`COALESCE` の枝も評価時に `22003` で、消費は戻らない（`tracked: #3534`）。PG は受理する。
- 名前と権限は走査の前に検査するため、0 行でも `42P01`・`42501` を返す（#4280 からの差）。
- `ORDER BY` が採番項目を参照する形は全行を読むため、`LIMIT` が小さくても結果行数上限で `54000` になりうる（採番前）。
- 型なしの `NULL` を被演算子にして数値と比べる単純形（`CASE NULL WHEN 1`）は、PG は `42883`。本実装は一致しない分岐として受理する（本 Issue の前から）。
- READ ONLY の Tx の `setval('s', NULL)` は文の種類で `25006`。
- 読み取りレプリカの挙動は未検証。
- 静的な `EXPLAIN` も名前と権限を実行と同じ順で検査するため、表の名前は `42809`、USAGE の無いロールは `42501`（PG はどちらも計画を表示する）。
- 引用付きの `"null"` という名前の列を採番項目の式で参照すると `0A000`（ほかの引用付きの列は受理する）。値は消費せず、採番が黙って省かれる形は再現しない（PG 実機では未確認。`tracked: #3534`）。

### `INSERT ... SELECT` の内側

内側の `SELECT` の投影（`FROM` なしは式・`WHERE`）の採番を受理する。実行の段は `insert-select.md`「内側の採番」。
受理する形・値・順は素の `SELECT` と同じで、`RETURNING`・`ON CONFLICT`・明示 Tx・ルーチン本体（トリガ本体を除く）でも使える。
`EXPLAIN ANALYZE` と、SCHEMA の DDL を積んだ Tx では受理しない。

値に依らない拒否（権限・列数と型・上表の形・`READ ONLY`・行数の上限・RLS 有効な挿入先への `row_security = off`）は最初の採番より前に返し、値を消費しない。
所有 SEQUENCE の無い移行済み表で `id` を省略した文の `23502` も同じ段で返す（内側が 0 行でも同じ）。
`DEFAULT` の無い `NOT NULL` 列を省略した文と、その列を `DO UPDATE` の `EXCLUDED` で `NOT NULL` 列へ代入する文も同じ。
行数の上限は、採番後の行数ではなく走査が返しうる行数の上界で判定する。

実測（PostgreSQL 17.11。2026-12-28。使い捨てコンテナ・`--network none`）。`t(a)` は 3,1,2 の順、`s` は 1 から。

| 形 | PG の結果（括弧は `(n, a)`。`DEFAULT`・`IDENTITY` の行は `n` と省略列 `k` の組） | 消費 |
| ---- | ---- | ---- |
| `SELECT nextval('s'), a FROM t ORDER BY a` | (1,1),(2,2),(3,3) | 3 |
| 同じ SEQUENCE の `DEFAULT` を持つ列を省略 | `(n,k)`=(1,2),(3,4),(5,6)。省略列が先なら `(k,n)`=(2,1),(4,3),(6,5) | 6 |
| 別の SEQUENCE の `DEFAULT` を省略 | `(k,n)`=(100,1),(101,2),(102,3)。`lastval` は 102 | 3 |
| `IDENTITY ALWAYS` の列を省略 | `(k,n)`=(1,1),(2,2),(3,3) | 3 |
| `nextval` を呼ぶ `BEFORE ROW` トリガ | 投影が 1,3,5、トリガが 2,4,6 | 6 |
| `LIMIT 0` | 0 行 | 0 |
| 途中の `23505`（1 行目）／`23514`（2 行目）／`22003`（2 行目）／`23502` | 失敗 | 1／2／2／1 |
| CTAS `ORDER BY a` | (1,1),(2,2),(3,3)。列は `bigint` | 3 |
| CTAS の `42P07`・`IF NOT EXISTS`・`WITH NO DATA`・`42701` | 作らない・行なし | 0 |
| CTAS の後の `ROLLBACK` | 払い出した値は戻らない | 3 |
| `RETURNING 1/0`・`RETURNING n + 1/0` | `22012` | 0 |
| RLS 有効な表へ `row_security = off` のロールで挿入 | `42501` | 0 |
| `b int NOT NULL` を省略して `SELECT nextval('s') FROM t`（3 行） | `23502` | 1 |
| 同じ形で内側が 0 行 | 成功（0 行） | 0 |
| `NOT NULL` の `n` へ省略列の `excluded.c` を代入する `DO UPDATE`（衝突なし・3 行） | 成功（3 行） | 3 |

値・順・消費数の照合は `scripts/pg17_compare/select_sequence/insert_select.scn`（2026-12-28 の実行で一致）。

既知の差:

- 書き込みの途中の失敗（制約違反など）では、本実装は全行を採番した後なので、消費数が PG より多くなる。
- 代入できない値（`smallint` の範囲外など）のエラーは採番の後に返る。
- 省略列で決まる `23502` は 0 消費で返し、内側が 0 行でも失敗する。PG は 1 行目まで消費して失敗し、0 行なら成功する（`EXCLUDED` の代入は衝突が無ければ成功する。`tracked: #3534`）。
- `LIMIT 0` は本実装では `22000`（本 Issue の前から）。値は消費しない。

### CTAS の内側

`CREATE TABLE ... AS` の内側の採番を受理する。受理する内側の形・値・順は素の `SELECT` と同じで、明示 Tx・同じ Tx で作った SEQUENCE や表・`USING OPERATION_ID` でも使える。
自動コミットの文は暗黙 Tx で実行するため、Tx の持続時間の上限（`54000`）が掛かる。

実行の順: `READ ONLY`・DDL 権限・作成先 → 台帳の照合 → 名前の確認 → 内側の検証と `23502` → 採番の事前検査（名前・権限・接続情報の関数との併用）→ 列定義の導出と表の作成 → 走査 → 行数の上限（`54000`）→ 採番 → 行と台帳の書き込み。
値に依らない拒否は最初の採番より前に返し、表・台帳・値を残さない。
DDL を積んだ Tx は、CTAS と採番の両方の条件を満たし、SCHEMA の DDL を積んでいないときだけ受理する。

計画時の実測（PostgreSQL 17.11。2026-12-29。使い捨てコンテナ・`--network none`）。`t(a)` は 3,1,2 の順、`s` は 1 から。

| 形 | PG の結果 | 消費 |
| ---- | ---- | ---- |
| `ORDER BY a LIMIT 1 OFFSET 1` | 2 番目の値の 1 行 | 2 |
| `ORDER BY n DESC LIMIT 1` | 走査順に採番し、最後の 1 行 | 3 |
| `CASE WHEN a > 1 THEN nextval('s') ELSE 0 END` | 枝に届いた行だけ採番 | 2 |
| `FROM` なし／`SELECT 7 n WHERE nextval('s') > 0` | 1 行 | 1 |
| 別名の無い `nextval('s')` | 列名 `nextval`、型 `bigint` | 行数分 |
| `WITH NO DATA`・`IF NOT EXISTS`（表が既存）で SEQUENCE が不在 | `42P01` | 0 |
| `WITH NO DATA` または 0 行で、名前が表を指す | 成功 | 0 |
| USAGE の無いロール: 行あり／`WITH NO DATA`・0 行 | `42501`／成功 | 0 |
| 明示 Tx の `ROLLBACK`・`ROLLBACK TO` | 表は残らず、値は戻らない | 行数分 |

受理する形の値・順・消費数は `scripts/pg17_compare/select_sequence/ctas.scn` で照合した（`postgres:17.11`、2026-12-29 の実行で一致）。
USAGE の無いロール・表を指す名前・`IF NOT EXISTS` と不在の SEQUENCE の行は、照合に含めず計画時の実測だけによる。

既知の差:

- 名前は `WITH NO DATA` と 0 行でも検査する（PG は表の名前を許す）。CTAS は DDL 権限を要し、その主体には SEQUENCE の ACL を適用しないため、USAGE の差は表に出ない。
- `IF NOT EXISTS` で表が既にある文は、内側を検証せず no-op を返す（PG は不在の SEQUENCE 名を `42P01`。本 Issue の前からの扱い）。
- 採番以外の項目の評価エラーは採番の前に返る。PG は失敗した行までの分を消費する。
- 値のバイト量の上限は採番の後に判定する。
- 小数リテラルを含む式の列型は `double precision`（PG は `numeric`。採番の有無によらない）。
- 名前の無い式は `42601`（PG は `?column?` の列を作る。本 Issue の前から）。
- `WITH TIES` は CTAS の内側では `0A000`（採番の有無によらない）。

## Issue #4599 実装記録（`setval` の式の大きい整数。SQL-80・TABLE-24 のポインタ）

### 扱い

- `setval` の式は定数式の整数モード（`BindEnv::exact_int`）で束縛する。整数の数値種別は
  `proj_kind_in_mode` の 1 か所で導出し、`abs`・`NULLIF`・`GREATEST`／`LEAST` も 2^53 超を整数型とする。
- `abs`・`NULLIF`・比較は、2^53 超の整数（scale 0 の `Numeric`）を i128 で正確に扱う。
- 倍精度だけを扱う位置（他の関数・小数との混合）へ 2^53 超が届く場合は `22003`（丸めない）。
- 引数の型の不一致は評価より先に `42883` にする（PostgreSQL と同じ順）。名前の解決（`42P01`・`42809`）が
  先である順は変えない。
- 失敗した `setval` は採番の現在値を変えない。
- 種別を束縛時に確定できない整数の式（`abs`・`NULLIF`・`COALESCE` など）の `oid`・`reg*` への変換は、
  int4 を超える値を `int8` の規則（範囲外は `22003`）、非整数を `42846` にする。この変換は `setval` 以外の
  位置でも同じ（従来は `XX000`）。

### 実測（PostgreSQL 17.11。2026-12-26。`scripts/pg17_compare/setval_expr/forms.scn`）

「修正前」は `d8def890b`。`big` は 2^53 より大きく `bigint` に収まる整数。

| `setval` の値の式 | PostgreSQL 17 | 修正前 | 本 Issue |
| -- | -- | -- | -- |
| `abs(big)`・`nullif(big, 1)` | 値 | `XX000` | 値 |
| `trunc(big)`・`floor(big)`・`big + 1.5` | `42883` | `XX000` | `42883` |
| `abs(-9223372036854775808)` | `22003` | `XX000` | `22003` |
| `nullif(-9223372036854775808, 1)` | 値 | `XX000` | 値 |
| `abs(9223372036854775807) + 1` | `22003` | `XX000` | `22003` |
| `abs(2^63)`・`nullif(2^63, 1)` | `42883` | `XX000` | `42883` |
| `coalesce(NULL, big)`・`CASE … THEN big`・`(big)` | 値 | `42883` | 値 |
| `greatest`・`least`（`big`） | 値 | `XX000` | 値 |
| `coalesce(5, abs(big)) / 2` | `2` | `42883` | `2` |
| `9223372036854775808 / 3`・`- 1` | `42883` | 値を返す | `22003` |
| `0 - 9223372036854775808` | `42883` | 値 | 値（変更なし） |
| `CASE WHEN trunc(big) > 0 …` | 値 | `XX000` | `22003` |
| `abs(2^63 + 1)` など 2^63 超の整数 | `42883` | `22003` | `22003`（変更なし） |
| `big IS DISTINCT FROM …` を条件にした `CASE` | 値 | `0A000` | `0A000`（変更なし） |
| `CAST(abs(big) AS oid) > 0`・`nullif`・`coalesce(NULL, …)` | `22003` | `XX000` | `22003` |
| `CAST(coalesce(1.5, big) AS oid) > 0` | `42846` | 未実測 | `42846` |
| `abs(big) % 3`・`coalesce(NULL, big) % 3` | 値 | 未実測 | 拒否（`setval` は値を返さない） |

同じ式を他の位置で使った結果（`setval` 以外の経路の受理範囲は本 Issue で広げない）:

| 式 | 位置 | PostgreSQL 17 | 本 DB |
| -- | -- | -- | -- |
| `abs(big)`・`nullif(big, 1)` | `SELECT`・`WHERE`・`INSERT` の値 | 受理 | `22003` |
| `coalesce(NULL, big)` | `SELECT`・`WHERE` | 受理 | `22003` |
| `coalesce(NULL, big)` | `INSERT` の値 | 受理 | 受理（同じ値） |
| `trunc(big)` | `SELECT`・`WHERE` | 倍精度の結果 | `22003` |
| `trunc(big)` | `INSERT` の値（`bigint` 列） | `22003` | `22003` |
| `coalesce(5, abs(big)) / 2` | `SELECT`・`WHERE` | `2` | `22003` |
| `coalesce(5, abs(big)) / 2` | `INSERT` の値 | `2` | `2`（修正前は `22P02`） |

`SELECT`・`WHERE` は投影の束縛（2^53 の上限）、`INSERT` は畳み込みの精度検査（`sql::const_expr`）が
拒否する。どちらも丸めた値は返さない。

### 既知の差と理由

- 2^63 の葉は `0 - 9223372036854775808` で `i64::MIN` を作るために整数型として持つ（PostgreSQL は
  numeric 型で `42883`）。この形は値ではなく字面で判定する。
  `0 - abs(9223372036854775808)` のように値が同じになる他の形と、それ以外の整数演算の被演算子は
  `22003`（この形の PostgreSQL 17 は未実測）。2^63 超の整数も `22003`。
- `jsonb_build_array`／`jsonb_build_object` に 2^53 超が届く形は `0A000`（json 型の関数は十進のまま
  書く）。意図的な拒否: 2^53 超の整数は numeric の値として評価器に届き、`jsonb` の組み立て関数は
  numeric の値を受け付けない。丸めた値を書かない fail-closed を保ち、`jsonb` の受理範囲は本 Issue で
  広げない（この形の PostgreSQL 17 は未実測）。
- 倍精度だけを扱う関数や小数との比較へ 2^53 超が届く形は `22003`。評価器が numeric 型を持たないまま
  丸めた値を返さないためで、PostgreSQL は numeric で評価して値を返す。
- `%` の受理範囲は本 Issue で広げない。`abs(big) % 3` や `coalesce(NULL, big) % 3` は
  `setval` と `INSERT` の値で拒否する（PostgreSQL 17 は値を返す）。
- `IS DISTINCT FROM` を含む `setval` の式は、定数式の判定が受け付けず `0A000` のまま（本 Issue の
  整数の扱いとは別）。

### 挙動の変更

- `setval` の上表の形が値を返すか、定義済みの SQLSTATE になる。
- `9223372036854775808` を被演算子にする整数演算は、字面の `0 - 9223372036854775808` を除き `22003`。
- 型が合わない `setval` の引数は、評価時のエラー（`22012` など）より先に `42883`。
- `INSERT`・`DEFAULT` で、評価されない引数に 2^53 超を含む整数の式は、倍精度の除算ではなく整数除算になる。
