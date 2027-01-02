# 明示トランザクション BEGIN / COMMIT / ROLLBACK（Issue #942）

- ステータス: **Accepted（実装既定値）**
- 対応: Issue #942・TASK-221
- 改訂: Issue #3312・TASK-349（Tx 内の DDL の方式。方式は決定済み・実装は #3313〜#3318。
  「明示トランザクション内の DDL の方式」節）
- 改訂: Issue #2396・TASK-333（決定 1 を改訂。writer の遅延取得と `40001` の判定は
  下記 1a。実装は #2399〜#2405・#2408 で進行中。#2399・#2400・#2401・#2404・#2405・#2412 は実施済み。設計記録は #2397）
- ポインタ: `docs/spec/04-behavior/sql-surface.md` SQL-31・SQL-80・
  `docs/spec/04-behavior/persistence.md` RECOVER-12・
  `docs/spec/04-behavior/error-format.md` ERR-6
- 関連ポインタ: SQL-38・SQL-19・ERR-7・PERSIST-4・WIRE-15・RLS-7・TASK-335・RECOVER-5・RECOVER-6・RECOVER-8・TASK-96・TASK-97・TASK-99・
  TABLE-3・SQL-18（SQL 表層の 0 行 DELETE も台帳記録。#983）・WIRE-16（複数文実行。
  `wire-multi-statement.md`）・WIRE-19（`ReadyForQuery` 状態バイト。PR #1041
  レビュー指摘対応で #943 の担当分を本 PR へ吸収し実装済み）

## 背景・目的

各書き込み文（`INSERT`／`UPDATE`／`DELETE`／`TRUNCATE`／UPSERT）は、`tenant.rs`
の `*_unchecked` 関数の中で `Storage::begin_write_txn()` → 書き込み →
`commit_boundary::commit` まで自己完結していた（autocommit）。`BEGIN` などは
許可リストに無いため `42601` で拒否され、複数文メッセージ（Issue #938・
`wire-multi-statement.md`）では書き込み文は最後の 1 文に限られていた。

本 Issue は、簡易クエリ・拡張クエリの両経路で `BEGIN`〜`COMMIT`／`ROLLBACK`
を受理し、複数の書き込み文を 1 つの redb 書き込みトランザクションにまとめて
原子的に commit／破棄できるようにする。

## 設計の要点（判断記録）

### 1. `BEGIN` の時点で redb の write txn を取得して保持する（改訂前の判断）

> 2026-10 の改訂（Issue #2396）で、下記 1a に置き換わる（Explicit のみ。
> Implicit は従来どおり開始時に取得する）。以下は経緯として残す改訂前の判断。

`redb::WriteTransaction`（`=4.2.0`）はライフタイム引数を持たず、全フィールドが
`Arc`／`Mutex`／`Atomic` なので `Send`。`Drop` は abort 相当（panicking 中を
除く）。単一ライタ（TABLE-3）なので、`BEGIN` で write txn を取得すれば
`COMMIT`／`ROLLBACK` までの間に他者は commit できない。台帳
（`recovery::ledger::record_in_txn`）も同じ write txn 内で書かれるため、
「台帳エントリが `COMMIT` と同じトランザクションで永続化され、`ROLLBACK`・
接続断で消える」（RECOVER-12）は追加コードなしで成立する。

代償: 読み取り専用のトランザクションでも単一ライタを占有する。既知のトレード
オフとして記録する（#2396 で解消予定。1a 参照）。

### 1a. writer の遅延取得と `40001` の判定（Issue #2396・TASK-333）

決定 1 の代償（読み取りだけの明示トランザクションも、他セッションの書き込みを
待機上限まで待たせる）を解消するため、writer の取得を最初の書き込み文へ遅らせる。
取得前の読み取りが古くなった場合は `40001`（serialization_failure）として判定する
（1.0 前の BREAKING CHANGE。ポインタ: SQL-31・SQL-38・SQL-19）。本節は後続の実装
Issue（#2399〜#2405・#2408〜#2413）が拠り所にする設計記録で、実装前の判断を固定する。

#### 1a-1. writer の取得時点

- `BEGIN` では writer を取らない。`BEGIN` 時点の確定済み `redb::ReadTransaction`
  （読み取りスナップショット）だけを開く。
- writer は最初の書き込み文で取得する。書き込み文は DML（INSERT・UPDATE・DELETE・
  TRUNCATE・UPSERT・ファイル形 INSERT・COPY FROM）、ロック句、`LOCK TABLE`。
- トランザクション内の表・索引の DDL（`CREATE TABLE`・`DROP TABLE`・`ALTER TABLE` の一部・`CREATE INDEX`・`DROP INDEX`）は、権限・作成先の判定の後、writer を取得して共有 write txn へ積む（改訂 #3313）。未対応の形（SCHEMA 配下の `CREATE TABLE`・索引 DDL〔#3725 で受理〕以外・一時表など）と他種別の DDL は、これまでどおり writer を取得する前に `0A000` で拒否する（SERIAL/IDENTITY 列を持つ `CREATE TABLE` は #3553 で受理に変えた。「Tx 内の SERIAL・IDENTITY 列」節）（「明示トランザクション内の DDL の方式」節の「#3313 の実装記録」）
- 読み取りだけのトランザクションは writer を一度も取得しないため、他セッションの
  書き込みを待たせない。
- 暗黙のトランザクション（WIRE-16）は対象外。従来どおり開始時に取得する（#2401）。
  拡張クエリの Sync 区間の暗黙 Tx は、最初の書き込み Execute で開始する（`wire-extended-query-bind-execute-sync.md` の「Sync 区間の暗黙トランザクション」節・#4320。実装は #4321 で、区間内の `BEGIN` は writer を保持したまま明示 Tx へ昇格する）。

#### 1a-2. スナップショットの切り替え（SQL-19）

- writer を取得する前の読み取り: `BEGIN` 時点のスナップショット。例外として、アドバイザリロックを取得した
  `READ COMMITTED` の Tx は、条件を満たせば起点を開き直す（`READ ONLY` は表を読んだ後でも開き直す）（[advisory-lock.md](advisory-lock.md) の D8・#4531）。
- writer を取得した後の、書き込み文の述語・対象行の評価とそれ以降の読み取り:
  取得時点の最新の確定状態＋自トランザクションの未 commit 変更（#2403）。

#### 1a-3. 判定の時点と順序

最初の書き込み文で、次の順に処理する。

1. writer gate を取得する（待機上限を超えたら `55P03`）。
2. permit を保持したまま `40001` を判定する。
3. 該当すれば write txn を書き込み前に drop（abort）し、permit を解放して `Failed`
   へ遷移し、`40001` を返す。
4. 該当しなければ、取得時点のスナップショットで文を実行する。

- 行・台帳（RECOVER-12）・カタログ・世代に一切書く前に判定するため、副作用はゼロ。
  以降の文は `25P02` を返し、受け付けるのは `ROLLBACK` だけ（ERR-7。クライアントは
  `ROLLBACK` の後に再試行する）。
- permit を保持して判定するのは、取得時点までのすべての commit が記録済みである
  ことを保証するため（1a-5 の順序不変条件）。
- writer 取得前に読み取りが無い（読み取り集合が空）場合は判定せず、`40001` にならない。
- `40001` のエラーメッセージにテナント ID・表名・世代を含めない（既存の stderr 方針と同じ）。

#### 1a-4. 読み取り集合（#2404）

- 持ち方: `ActiveTxn` が保持する「読み取った基底表の名前の集合」。
- 記録する期間: writer を取得する前の読み取りだけ。取得後は記録しない。
- 含める読み取り: 結合・部分クエリ・集合演算の各表、ビューを展開した先の基底表、
  `USING PLAN` の辞書構築と検索本体、`EXPLAIN`、`COPY (...) TO STDOUT`、
  カーソル（`DECLARE`）の内側の SELECT。
- 除外する読み取り: 一時表（TABLE-44。セッションローカルで他セッションの commit の
  影響を受けない）。
- fail-closed: 文の種別ごとに参照先を確定できない場合（カタログの参照など）は
  「全表を読んだ」というワイルドカードとして扱う。読み取り側を過大に見積もっても、
  1a-6 の可視性フィルタは書き込み側に掛かるため、他テナントの存在情報は漏れず、
  偽陽性が増えるだけで済む。

#### 1a-5. commit 記録（書き込み側の足跡。#2404）

**置き場所**: `Storage` が持つインメモリの有界な記録とする（redb には永続化しない）。
明示トランザクションはプロセスの再起動をまたがないため永続化は要らず、redb に置くと
刈り込みのたびに durable な書き込みが発生してファイルが育つ。

**キー**: 既存のストレージ全体の書き込み世代（`GENERATION_TABLE`）。
`commit_boundary::commit` を通るすべての commit は、`prepare_generation_bump` で世代を
必ず 1 つ進めてから commit する（既存の契約）。commit 記録にはその commit が書き込んだ
世代の値 `G_c` を付ける。読み取りスナップショットの世代 `G_s` は、`BEGIN` で開いた
`ReadTransaction` 自身から `current_generation_in_txn` で読む（対応が正確になる）。

**順序不変条件（偽陰性を防ぐ要）**:

- 記録の追加は、redb の commit が成功した後、`WriterPermit` を解放する前に行う。
- writer を取得したセッションから見ると、取得時点の世代 `G_now` までのすべての
  commit が記録済みになる。判定では `G_s < G_c ≤ G_now` の範囲の記録をすべて照合する。
- この範囲に記録が欠けた世代があれば、fail-closed で衝突として扱う（構造上の多層防御）。
  欠けが通常の経路で起きないことは構造テストで固定する。

**内容**: commit ごとに、書き込んだ表それぞれについて次の 2 つを持つ。

- 行の足跡: その commit が書き換えた行の、書き込み前の行と書き込み後の行の
  (`tenant_id`, `visibility`) の組の集合。INSERT は後の行だけ、DELETE は前の行だけ、
  UPDATE と UPSERT は前後の両方。
- DDL フラグ: その表のスキーマやカタログを変えたかどうか。

**収集する箇所**:

- 既存の契約「行を書き換えるすべての経路は、commit 前に `bump_table_generation_in_txn`
  を呼ぶ」（`tests/table_generation_bump_coverage.rs` が構造的に固定）を起点にし、
  同じ箇所で足跡を積む。
- 対象は autocommit・暗黙のトランザクション・明示トランザクションの COMMIT・DDL・
  参照アクションの連鎖で書き換わった子表・ファイル形 INSERT・NoSQL 表層の書き込み。
- 行の (`tenant_id`, `visibility`) が分からない経路は、「その表の全組」として記録しない。
  全組の記録は、他テナントの Private 行だけを変えた commit でもその表を読んだセッションに
  `40001` を返すため、1a-6 の可視性契約を破り、他テナントの書き込みを観測できる側チャネルに
  なる。足跡を安全に記録できない書き込みは、redb の commit より前に fail-closed で拒否する
  （1a-7 の上限到達時と同じ拒否。`54000`）。通常の経路が拒否に落ちないことを構造テストで固定する。
  DDL は足跡ではなく DDL フラグで表すため、この拒否の対象外とする。

#### 1a-6. 判定規則（テナントと表の組の粒度。SQL-31・SQL-38 (2)）

読み取り集合の表 T について、`G_s` より後の記録が次のいずれかに当たれば `40001`。

- DDL フラグが立っている。
- 行の足跡に、判定するセッションから可視な組が含まれる。可視かどうかは、読み取り時の
  RLS 暗黙適用（RLS-7 の `PolicyContext`）と同じ判定関数で評価する（判定ロジックを
  二重に実装しない）。

**他テナントの Private 行を除外する根拠（側チャネルを作らない）**:

- 他テナントが Private 行だけを書き換えた commit の足跡には、判定するセッションから
  可視な組が含まれない。その commit は `40001` の原因にならない。
- このセッションの読み取りはもともと RLS の暗黙適用で可視の行に限られるため、不可視の
  行への書き込みを除外しても取りこぼし（偽陰性）は生じない。
- その結果、`40001` が起きるかどうかと起きる時点から、他テナントの不可視の行への書き込みの
  有無も件数も推測できない。
- 既存の表単位・全テナント共通の `table_generation` を `40001` の判定に流用しない。
  流用すると他テナントの不可視の行への書き込みでも世代が進み、側チャネルになる
  （`table-generation-rejection-granularity.md` の判断は `USING PLAN` の照合に限った話で、
  本判定には適用しない）。

**粒度**: 行や述語ではなく表の粒度で判定する。偽陽性の `40001` はあり得るが、偽陰性は許さない。

#### 1a-7. 保持範囲と上限

**保持範囲**:

- 「生存中の明示トランザクションのうち、writer 未取得のもの」の `G_s` の最小値より古い
  記録は捨てる。読み取り集合が空かどうかは問わず、`BEGIN` の時点から保持対象にする。
  `BEGIN` 後・最初の SELECT 前に起きた commit も、その後の SELECT が `BEGIN` の
  スナップショットを読むため、衝突判定に必要になる。読み取り集合が空の間に限って記録を
  捨てると、後から読み取りが入ったとき記録欠落（fail-closed の衝突扱い）になり、無関係な表や
  他テナントの Private 行だけの更新でも `40001` になって 1a-6 の可視性契約を保てない。
- 生存中トランザクションの `G_s` は、`Storage` 上の登録簿に RAII のハンドルで登録する。
  登録の順序: 登録簿のロックを取り、そのロックを保持したまま `ReadTransaction` を開いて
  `G_s` を読み、登録してからロックを放す。刈り込みも同じロックの下で行う。これにより、
  スナップショット取得と登録の間に `G_s` より新しい記録が刈り込まれることはない。
  `COMMIT`・`ROLLBACK`・`fail`・期限切れ・writer の取得・drop のどの経路でも登録を外す。
- 生存中のものが無ければ、記録は保持しない。
- `max_duration`（既定 20 秒、CLI のハード上限 60 秒）で生存期間に上限があるため、
  通常の保持範囲は直近の数十秒分に限られる。

**上限（無制限に増えない）**:

- 記録の総量に固定の上限を設ける。総量は「表ごとの記録の総数」と、各記録が持つ行の足跡
  （(`tenant_id`, `visibility`) の組の集合）の要素数の合計の両方で数える。件数だけでは
  足跡が大きい記録でメモリ使用量を制限できないため。具体値は実装既定値として
  #2404 で決める（決定 5 と同じく spec 由来の数値ではない）。
- 単一 commit の収集途中に足跡の要素数が 1 commit あたりの上限へ達したときは、「その表の
  全組」に畳まない。全組への畳み込みは、他テナントの Private 行だけを書き換えた commit でも
  その表を読んだセッションに `40001` を返し、1a-6 の可視性契約とテナント境界に反するため。
  代わりに可視性境界ごとに要約する:
  - 判定するどのセッションからも可視な種別の行（全テナント共通で見える行）は、テナントを
    区別せず「全セッションから可視な組」の 1 要素へ畳む。どのセッションにも可視なので、
    不可視の組を可視扱いすることにならない。
  - テナント固有に可視な行（Private）は (`tenant_id`, `visibility`) の組を畳まない。それでも
    上限へ達する commit は、redb の commit より前に abort して fail-closed で拒否する（`54000`）。
    不可視の組を可視扱いして記録するより、書き込みを断る方を選ぶ。
  - 偽陰性は作らない。拒否は commit 前なので、記録できない書き込みが確定することはない。
  上限の大きさと、通常の負荷で拒否に落ちないことは構造テストで固定する（「通常負荷で
  起きない」ことを安全性の根拠にはしない。根拠は上記の拒否と要約の可視性境界である）。
- 上限を超えたら最古の記録から捨て、捨てた最大の世代を「床」として保持する。
- `G_s` が床より古いトランザクションは、writer の取得時に fail-closed で `40001` とする
  （偽陽性は許容）。
- 上限に達したことで出る `40001` から観測できるのは全体の commit 量だけ。これは writer の
  保持と待機が既に観測されうるのと同程度の情報で、行や件数の情報は含まない。この残余
  リスクを許容し、上限は通常の負荷で到達しない大きさに取る。
- 上限と刈り込みを検証するテストは #2404 の担当。

#### 1a-8. カーソルとの関係

- writer の取得前に宣言したカーソルは `BEGIN` 時点のスナップショット、取得後に宣言した
  カーソルは取得時点のスナップショットを読む（WIRE-15）。
- 取得前に宣言したカーソルの内側の SELECT は読み取り集合に入る。
- 取得前のカーソルが残っている間は、`BEGIN` 時点の `ReadTransaction` を保持する。
- 実装は #2403、検証は #2411（engine・wire）。

#### 1a-9. 本節で決めないこと（申し送り）

- `55P03` が出る箇所・上限の起点の検証は #2409 で実施済み。状態バイトの検証は #2410、3 クライアントの層 B は #2412 で実施済み（`docs/design/three-client-e2e-harness.md` の #2412 の節）
- READ ONLY の読み取りトランザクション・上限の適用 → #1933 で実装済み（「READ ONLY の読み取りトランザクション」節）。並行のスナップショット一貫性・テナント境界の検証 → #1935 で検証済み（`tests/sql_t01_39/sql38_read_only_concurrency.rs`・`core/deferred_writer_tests.rs`）、書き込み拒否 → #1934、行ロック句・`LOCK TABLE` → 「行ロック句・`LOCK TABLE` の扱い」節（#2230・#2231・#1957・#1958）
- CHANGELOG と `implementation-status.md` は #2413 で記載済み
- 早期の事前判定（gate を待つ前に明らかな衝突を返す最適化）は任意とし、#2405 の判断に委ねる。

#### 1a-10. 実装上の決定（#2404）

読み取り集合（1a-4）と commit 記録（1a-5・1a-7）の実装で固定した決定。判定（`40001`）は #2405。

**読み取り集合**（`sql/read_set.rs`）:

- AST から参照表を集めない。実行時に必ず通る 2 点で記録する: `catalog::user_rows_table_name`
  （行テーブル名の生成点）と、関係の解決点 `catalog::get_table_schema_in_txn_impl`（行を読まない
  `EXPLAIN` とビュー名を拾う）。マテビューの実体名の生成点も同様。カタログ全体の列挙
  （`list_tables_in_txn`）はワイルドカード。どれも読み取りを過大に見積もる側に倒れる。
- 記録は thread-local の RAII 区間。`core.rs` の `execute_in_active_txn` と `begin_copy_active`
  が、明示トランザクションかつ writer 未取得のときだけ張る。writer を取得した時点
  （`SessionTransaction::ensure_writer`）で区間の内容を `ActiveTxn::read_set` へ移して以降を止める。
  同じ文の取得後の読み取り（`INSERT ... SELECT` の元表）は入らない。
- 一時表の文は `core/temp_route.rs` の振り分けで記録を止める。表数の上限 `MAX_READ_SET_TABLES`
  （1024）を超えたらワイルドカードへ畳む。
- `information_schema`・`pg_catalog` は関係として未対応（`0A000`）のため、それらを読む経路は存在せず、
  記録の対象外（対応する場合は列挙点でワイルドカードにすること）。
- 既知の限界: 読み取りが別スレッドで表を開く経路は記録されない（表の解決は文の実行スレッド上で
  行われる前提。並列化されるのは行の採点だけ）。

**commit 記録**（`storage/commit_log.rs`）:

- `Storage` が `Option<Arc<CommitLog>>` を持つ（一時表用ストレージは `None`）。`Storage::open` の
  最後（移行 commit の後）に arm し、それ以前の commit は記録対象外。
- 登録は `Storage::open_registered_snapshot`（ログのロックを保持して `ReadTransaction` を開き `G_s` を
  読んで登録）。`ActiveTxn::registration` が持ち、writer を `active.writer` へ格納した後に外す
  （#2405 の判定の差し込み位置。判定中に必要な記録を刈り込ませない）。
- 追記は `commit_and_finish` の準備段階（世代の採番と検査。durable な書き込みの前）と、commit 成功後・
  permit 解放前（post-commit 区間の先頭）の 2 段。追記は panic・失敗させない（mutex の汚染は回収して
  `tainted` を立て、照会側が判定不能として扱う）。
- 書き込まれた表は表世代の差分（`catalog::changed_table_generations_in_write_txn`）で確定する。
  開始時点の確定状態は、記録を始めた永続ストレージで `begin_write` の直後に開いた `ReadTransaction` を
  使う。差分を取るのは commit の準備段階で登録が存在するときだけで、登録が無ければ差分も取らず記録も
  保持しない。準備段階の後に登録が現れた場合は、その commit の記録が無いので床をその世代まで上げる
  （fail-closed。`BEGIN` が進行中の autocommit と重なると、その `BEGIN` は最初の書き込みで `40001`
  になりうる。偽陽性側で、窓は準備段階から追記までに限られる）。
- 行の足跡は書き込み点が `note_row`・`note_row_bytes`（行のヘッダから `(tenant_id, visibility)` を読む）・
  `note_table`（0 行でも世代を進める経路）・`note_ddl` で、`GatedWriteTxn`（`Box` でアドレス固定）に結び付く
  frame へ積む。frame は process 共有の登録簿にアドレスをキーとして置く（逆参照しない）。
  書き込まれた表のうち足跡も DDL も積まれていないものがあれば、redb の commit より前に拒否する
  （`StorageError::CommitFootprintUnrecordable`。`54000` の固定文言 `commit footprint limit exceeded`。
  テナント ID・表名・件数は含めない）。書き込み点の結線漏れは取りこぼしではなく拒否として表れる。
  クレート内テストでは常に検査する（`cfg(test)` で記録要否を常に真にしている）ため、全既存テストが
  結線漏れの検出器になる。
- `Public` 行は表ごとに 1 要素へ畳む。`PolicyContext::is_visible` は `Public` 行のテナントを見ないため
  判定は変わらない（`commit_log::tests::public_collapse_matches_policy_is_visible` が `is_visible` に対して
  固定する）。`Private` は `(tenant_id, Private)` のまま畳まない。更新で可視性が変わらない経路は更新後の
  行 1 つで前後を表し、削除・置換・TRUNCATE は消える前の行のヘッダから積む。
- DDL（スキーマ・カタログ・マテビュー実体・トリガ・移行）は `note_ddl`。マテビューの更新を DDL として
  扱うのは偽陽性側の近似（読んだセッションに `40001` が出る側）で、行の足跡を持たない実体の更新を
  表単位で表す。

| 定数（実装既定値。spec 由来の数値ではない） | 値 | 超えたときの扱い |
| --- | --- | --- |
| `MAX_COMMIT_RECORDS` | 16384 | 最古から追い出し、床を上げる |
| `MAX_FOOTPRINT_ELEMENTS`（全記録の合計） | 262144 | 同上 |
| `MAX_FOOTPRINT_ELEMENTS_PER_COMMIT` | 1024 | commit 前に `54000` で拒否 |
| `MAX_READ_SET_TABLES` | 1024 | ワイルドカードへ畳む |

1 commit の上限は全体の上限より小さい。RLS 下の書き込みは所有者の行に限られるため、通常の 1 commit が持つのは
表ごとに「自テナントの Private」と「Public」の 2 要素までで、1 commit の上限は複数テナントにまたがる管理系
経路のためのもの。

照会 API は `CommitLog::records_between(g_s, g_now)`（床より古い・世代の欠け・汚染は `Unverifiable`）、
`SessionTransaction::read_set()`・`snapshot_generation()`。`ensure_writer_with` が #2405 で結線した（1a-11）。

**足跡の取り方（経路ごと）**:

| 経路 | 足跡 |
| --- | --- |
| 挿入（単一・複数・型付き・トリガ・UPSERT の挿入側） | `insert_unique_row` が書いた行のヘッダから |
| 更新（単一行・述語形・結合形・トリガ・UPSERT の更新側・FK の連鎖） | 更新後の行（可視性は不変）。UPSERT の更新側は更新前の行も |
| 削除（単一行・述語形・置換・FK の連鎖・トリガ） | 消える前の行のヘッダ |
| TRUNCATE | `retain_in` で消える各行のヘッダ（0 行でも `note_table`） |
| DDL・マテビュー・トリガ定義・採番・CTAS・移行 | `note_ddl` |
| テスト専用の生の挿入 | `note_row` |

#### 1a-11. 実装上の決定（#2405）

writer 取得時の `40001` 判定（1a-3・1a-6・1a-7）の実装で固定した決定。

- **挿入位置と順序**: `SessionTransaction::ensure_writer_with` の中で、gate 取得 → 読み取り集合の確定 →
  判定 → 衝突なしなら登録を外して終了、の順。判定は行・台帳・カタログ・世代へ何も書く前に、permit を
  保持したまま行う。衝突なら `ActiveTxn` を drop（write txn の abort → permit 解放）して `Failed` へ遷移し、
  副作用は残らない。
- **`PolicyContext` の受け渡し**: `ensure_writer`／`ensure_writer_with` は書き込み文を実行する接続の
  `PolicyContext` を必須引数で受ける（判定を飛ばす経路を作らない）。判定用の文脈を新たに作らない。
- **判定の入力**: 読み取り集合が空なら判定しない。`g_now` は取得時点の確定世代（permit 保持中は他の commit が
  起きないため安定）。`g_now` が `G_s` 以下なら衝突なし。
- **判定不能は衝突**: commit 記録を持たないストレージ・記録の床より古い・世代の欠け・mutex 汚染は
  `40001` に倒す（fail-closed。新しい `wire_code` は作らない）。世代の読み取り失敗は `XX000`。
- **述語**: `storage::commit_log::conflicts_with`。読み取り集合に含まれる表（ワイルドカードは全表）への
  記録のうち、DDL、または `PolicyContext::is_visible` で可視な足跡（自テナントの Private・Public）があれば衝突。
  可視性は必ず `is_visible` を通し、判定ロジックを二重に持たない。他テナントの Private だけの commit は
  原因にならない。
- **取得前の存在確認**: `LOCK TABLE` の取得前の存在確認は読み取り集合へ入らない（読まずに書く形のため。
  テストで固定）。
- **採らないこと**: 早期の事前判定（gate を待つ前の衝突返却）は行わず、判定経路を 1 本に保つ。
- テスト: `crates/engine/src/core/serialization_failure_tests.rs`・
  `crates/engine/src/storage/commit_log.rs` の述語テスト・
  `crates/engine/tests/sql_t01_39/sql31_serialization_failure.rs`（SQL-31・SQL-38）。

### 2. writer gate（待機上限付き。ロック待ちで `55P03`）

`crates/engine/src/storage/writer_gate.rs`。`Mutex<GateState>` と `Condvar` で
構成し、`GateState` は `{ held_by: Option<ThreadId> }`。

- **改訂（#2396・1a）**: `begin_explicit_write_txn` の呼び出しが `BEGIN` から最初の書き込み文へ
  移り、`55P03` が出る箇所も最初の書き込み文へ移る。待機上限と gate の構造は変えない。
- **autocommit 経路**（`Storage::begin_write_txn`）と**明示トランザクション
  経路**（`Storage::begin_explicit_write_txn`）は同じ保持方針をとる。どちらも
  ゲートを待機上限つきで取得し、`redb` の書き込みトランザクションが commit／abort
  されるまで `WriterPermit`（RAII）を保持する。`storage::GatedWriteTxn` が
  `redb::WriteTransaction` と permit を同じ寿命で束ねる。超過時は
  `StorageError::WriteLockTimeout`（`55P03`）。
- 当初の実装では、autocommit が `redb` のライタを得た直後にゲートを手放して
  いた。このため autocommit の書き込みがライタを持っている間に別セッションが
  ゲートを取得すると、`redb::Database::begin_write` の中で待機上限なしに
  止まっていた（PR #1041 レビュー指摘）。現在は「ゲートを保持していること」と
  「`redb` のライタを保持していること」が常に一致するため、ライタ待ちはすべて
  ゲートの待機上限で打ち切られる。
- **デッドロックが起きない理由**: ゲートは 1 段しかなく、`redb` のライタへの
  経路はゲート経由だけ。待機はすべてゲートの待機上限で打ち切られる。
- **自己デッドロックの防御**: 書き込みトランザクションを保持しているスレッド自身が
  再度ゲートへ到達した場合は待たずに即座に `WriteTxnHeldByCurrentSession`
  エラーを返す（`55P03` へ写像。書き込み経路の配線漏れに対する多層防御）。

### 3. `tenant.rs` の書き込み本体を `WriteTarget` で共有する

`pub(crate) enum WriteTarget<'a> { Autocommit(&'a Storage), InTxn(&'a redb::WriteTransaction) }`
と `WriteTarget::with_txn`（`f: impl FnOnce(&WriteTransaction) -> Result<(T, TxnEffect), E>`
を受け取り、`Autocommit` は `begin_write_txn` → `f` → `commit`（`f` が
`TxnEffect::NoOp` を返したときは commit せず abort）、`InTxn` は `f` の結果を
そのまま返す。`E` は `TenantWriteError` から変換できる型なら何でもよく、述語形
DML は `PredicateDmlError<E>` を使う）を導入した。Issue #942 では次の 4 関数のみを
対象にし、Issue #1179 で行を書き換える全書き込み関数へ拡大した:

- `insert_row_unchecked`（Rust API の行形 INSERT）
- `insert_rows_unchecked`（同・バッチ）
- `insert_typed_row_unchecked`（SQL 表層の単一行 typed INSERT）
- `truncate_tables_unchecked`（`TRUNCATE TABLE`）
- （Issue #1179）`insert_typed_rows_unchecked`（複数行 `VALUES`・COPY）・
  `upsert_typed_rows_unchecked`（`ON CONFLICT`）・`update_row_unchecked`・
  `update_row_columns_unchecked`（単一行 `UPDATE`）・`delete_row_impl`
  （単一行 `DELETE`。`RETURNING` を含む）・`delete_rows_where_unchecked`・
  `update_rows_where_unchecked`（述語形 `DELETE`／`UPDATE`）
- （Issue #1353）`replace_typed_rows_by_text_key`（ファイル形 `INSERT` のチャンク置換）。
  `incremental::index_file`・`sql::exec::execute_file_insert` が `WriteTarget` を受け取り、
  埋め込み I/O は BEGIN 時点で既に保持している単一ライタの下で `max_duration` の範囲内に行う
  （文の前にしか期限を見ないため、埋め込み中に期限を超えても次の要求の期限解放と COMMIT 時の
  期限検査が abort させる。正しさは崩れない）。`INITIALLY DEFERRED` の FK は他の書き込み経路と同じく
  COMMIT 時の検査へ回す。NoSQL バッチ（`index_file_batch`）は従来どおり `Autocommit` のみ

`sql::exec` は各実行関数の `_in` 版（`WriteTarget` を受け取る本体）を持ち、既存の
関数は `Autocommit` を渡す薄いラッパーとして挙動を変えない。`core.rs` の
`execute_in_active_txn` が `Insert`（単一行・複数行・UPSERT）・`Delete`・`Update` を
受理し、成功後に `mark_written` する。`RETURNING` は UPSERT を除く全 DML
（`INSERT`・`UPDATE`・`DELETE`。Issue #1272 で `UPDATE`・述語形 `DELETE` を追加）で
受け付け、UPSERT だけ下記の `0A000` で拒否する。
`parsed_operation_id` は `Delete`・`Update` の `operation_id` も返し、同一
トランザクション内での再利用（`25000`）は全 DML に効く。

**明示トランザクション内で拒否（`0A000`）を維持するもの**: 表・索引以外の DDL と、表・索引の DDL の未対応の形（改訂 #3313: 表・索引の DDL の主な形は受理に変わった。「明示トランザクション内の DDL の方式」節の「#3313 の実装記録」）。ファイル形 `INSERT`
（DDL を積んだ後も #3548 で受理に変わった。「#3548 の実装記録」）と、`USING PLAN` を伴う検索 SELECT・`EXPLAIN` は Issue #1353 で受理に変わった
（「6. トランザクション内の読み取り」参照）。

**明示トランザクション内の `RETURNING` で拒否（`0A000`）するもの（Issue #1182・#1272・#1273 の
経緯・SQL-31・SQL-21）**: なし（全 DML の `RETURNING` を受理する）。UPSERT
（`INSERT ... ON CONFLICT ... RETURNING`）は Issue #1273 で受理に変わり、
`execute_insert_returning_form` の `Upsert` 腕が autocommit と同じ
`execute_upsert_returning_in` へ `WriteTarget::InTxn` を渡す（衝突判定・不可視な衝突先の
扱い・台帳・制約検査は `tenant::upsert_typed_rows_impl` が共有）。
単一行・述語形の `UPDATE ... RETURNING` と述語形の `DELETE ... RETURNING` は Issue #1272
で受理に変わり、`execute_in_active_txn` が autocommit と同じ
`execute_update_returning_form`・`execute_predicate_delete_returning_form` へ
`WriteTarget::InTxn` を渡す（返却行数＝影響行数・可視集合での対象選定・RLS は共通）。
`RETURNING` を黙って落とす fail-open にはしない。fail-closed の契約: autocommit では
投影の失敗（`54000` 等）がその文自身の write トランザクションを abort するが、`InTxn` では
文ごとの abort は無く、`execute_parsed_in_txn` がエラーを受けて `txn.fail()` を呼び共有の
`write_txn` を drop（abort）する。明示トランザクションは `Failed` へ遷移して部分書き込みは
永続化されず（COMMIT は `25P02`、受け付けるのは ROLLBACK だけ）、暗黙トランザクション
（WIRE-16・Issue #1175。文の実行ディスパッチは起源を区別しない）は abort して `Idle` に
戻る。

**commit 後の副作用の監査（Issue #1179）**: 上記の書き込み関数と呼び出し元
（`sql::exec`・`core.rs`）に、`commit_boundary::commit` の後で共有インメモリ状態
（キャッシュの差分更新・索引・統計）を変更するコードは無い（キャッシュはテーブル世代
キーで失効する方式）。したがって `InTxn` でも本当の COMMIT より前に走ってしまう
副作用は無い。

**空バッチ**: `insert_rows_unchecked` の空バッチ（`rows.is_empty()`）は、main と
同じく commit せずに `write_txn` を abort する（`TxnEffect::NoOp`）。当初の実装は
空の `write_txn` を `commit_boundary::commit` で commit していたため、グローバル
世代が進み、世代で失効するキャッシュを無駄に捨てていた（PR #1041 レビュー指摘）。
他の関数は基本的に常に書き込む（`truncate_tables_unchecked` は 0 行でも台帳記録と
テーブル世代の進行を行う既存契約）ため `TxnEffect::Wrote` を返す（述語形 DML の
件数上限超過は `TxnEffect::NoOp` で、呼び出し元が `54000` を返し `Failed` へ遷移する）。

### 4. 状態機械（`crates/engine/src/sql/transaction.rs`）

`SessionTransaction<'e>`（`enum TxnState<'e> { Idle, Active(Box<ActiveTxn<'e>>),
FailedRecoverable(Box<ActiveTxn<'e>>), Failed { session_at_begin: SessionState, expired: bool } }`）。
`FailedRecoverable` は巻き戻せる savepoint を持つ Tx の失敗状態（「失敗状態からの savepoint 復帰（Issue #1947）」節）。`ActiveTxn` は
`writer: Option<GatedWriteTxn>`（permit を内包）・`read_snapshot: ReadTransaction`・`started_at`・
`statements`・`seen_operation_ids`・`written_tables`・`written_by_tenant`・`has_writes`・
`session_at_begin` と、dirty テーブル判定（確定済みの世代の読み取り）に使う
`&'e Storage` を保持する。

- **改訂（#2396・1a。#2399 で状態の形を実施済み）**: `ActiveTxn` は `writer: Option<GatedWriteTxn>`
  （未取得／取得済み）と `BEGIN` 時点の確定済み `read_snapshot: ReadTransaction` を持つ。
  - #2399 は挙動不変のリファクタ（SQL-31・PERSIST-4・TASK-333）。#2400 で明示トランザクションの
    writer を `BEGIN` ではなく**最初の書き込み文**で取得する形へ変えた（BREAKING。実施済み）。
    `BEGIN` は読み取りスナップショットだけを開き、writer を待たない（`55P03` も出さない）。
  - 取得の入口は `SessionTransaction::ensure_writer`（冪等）。`core.rs` の書き込み腕
    （INSERT・ビュー DML・DELETE・UPDATE・TRUNCATE・データ変更 CTE・INSERT…SELECT・`setval` 系）が
    `write_txn()` を取る直前に呼ぶ。`COPY FROM` は確定処理（CopyDone 後）で取得するため、
    データ受信中は持たない。`lastval` も同じ腕のため writer を取る（粒度は粗いが安全側）。
    DDL（`0A000`。改訂 #3312: 実装後は `ensure_writer_with` で取得する）・一時表・読み取り・カーソルは取得しない。ロック句・`LOCK TABLE` は今も
    `42601` で拒否されるので届かない（#2230・#1958 は同じ入口を呼ぶ）。
  - `55P03`（待機上限超過）の発生点は `BEGIN` から最初の書き込み文へ移る。受けた Tx は `Failed`
    になり、以降の文は `25P02`、受理するのは `ROLLBACK` だけ。取得前は何も書いていない。
  - `ensure_writer` は 1a-3 の「gate 取得 → permit 保持のまま判定 → 格納」の挿入点で、`40001` 判定は
    #2405 で入った（1a-11）。
  - 暗黙トランザクション（WIRE-16）は開始時に writer を取る（スナップショットは取得後に開く。#2401）。Issue #4675 で、
    形によって最初の書き込みへ移した（下の「暗黙 Tx の占有の時点」）。
  - 取得の前後の回帰（read-your-writes・COMMIT までの隔離・ROLLBACK 後のキャッシュ非汚染・ファイル形
    `INSERT`・`USING PLAN`・`EXPLAIN`・`COPY FROM`・`setval`）は #2402 のテストで固定済み（SQL-19・SQL-31）。
  - **読み取りの意味（#2403 で結線済み）**: 読み取り源は `SessionTransaction::read_source` の三分岐で選ぶ。
    writer 取得前は `read_snapshot`（`BEGIN` 時点）、取得後で dirty ありは共有 write txn（取得時点の
    最新＋自分の変更）、取得後で変更なしは文ごとの確定状態（permit 保持中は取得時点と一致）。
    取得後の述語形 `UPDATE`／`DELETE` の述語評価は、取得時点の write txn で行うため、`BEGIN` 後・取得前に
    他セッションが commit した行も対象に入る。`dirty_tables` の比較基準は最新の確定状態のままにする
    （`read_snapshot` 基準にすると取得前に他セッションが書いた表まで dirty になり、キャッシュ回避と
    遅延 FK 検査の範囲が不要に広がるため）。
  - **既知の残り**: 取得前の `USING PLAN` の SELECT・`EXPLAIN` は自前で確定スナップショットを開く
    既存経路のまま文ごとの確定状態を見る（`BEGIN` 時点への一般化は辞書スナップショットの構築変更を伴い
    #2402 と競合するため見送り）。読みが `BEGIN` 時点より新しい側へずれるだけで、`40001` 判定には
    偽陽性側にしか倒れず偽陰性は生まない。
  - **検証のカタログ引き先（#2403 レビュー対応）**: 明示 Tx 内の `DECLARE` と `COPY TO` の検証は、実行と同じ
    読み取り源（`BEGIN` 時点のスナップショット／共有 write txn／確定状態）でカタログを引く。
    `COPY FROM` は書き込みのため最新のカタログで検証する。文の字句・構文解析の入口（`parse_tokens_gated`
    系。Parse メッセージ等 Tx 状態を持たない入口と共有）は今も最新の確定カタログで解決し、実行段が
    スナップショットのスキーマで再束縛する。食い違いは `42P01` 等の fail-closed になる（誤読はしない）。
  - DoS 面: `BEGIN` だけで黙る接続が単一ライタを占有できなくなる。一方、読み取りだけの Tx は
    `ReadTransaction` を最大 `max_duration` 保持し、その間は redb がページを回収できない（有界。
    期限切れ処理がスナップショットを解放する）。
  - writer が `None` で `has_writes` が真の状態は不変条件違反で、`COMMIT` は `XX000`
    （`session` を開始時点へ復元）、`dirty_tables` は `Err` で fail-closed に倒す。
  - writer を取得しないまま `COMMIT` した場合は読み取りトランザクションを drop するだけで、
    commit も世代の更新もしない（一時側の確定・`ON COMMIT` は従来どおり実行する）。
  以下の記述は改訂前（`BEGIN` で取得）のもの。
- **`BEGIN`**: `Idle` → `Active`（`Storage::begin_explicit_write_txn` 経由。改訂後は
  `BEGIN` で writer を取得しない。取得は最初の書き込み文）。
  `Active` 中の再 `BEGIN` は `25001`（`ActiveSqlTransaction`）で `Failed` へ
  遷移。`Failed` 中は `25P02`。
- **`COMMIT`**: `Idle` は警告（`25P01`）つきの成功（Issue #4540。下の箇条）。`Active` は
  `has_writes` なら `commit_boundary::commit`、無ければ `drop`（abort）して
  `Idle` へ。`Failed` は `25P02` のまま（`ROLLBACK` のみ受理し続ける）。
  持続時間の上限を過ぎた `Active` の `COMMIT` は確定させず、abort して
  `Failed` へ遷移し `54000` を返す（文実行時の上限超過と同じ契約）。commit
  自体が失敗した場合は、PostgreSQL と同じくロールバック扱いとし、`BEGIN`
  時点の `SessionState` を復元してから `Idle` へ戻る（PR #1041 レビュー指摘）。
- **`ROLLBACK`**: `Active`／`Failed` いずれからも `Idle` へ戻り、`BEGIN` 時点の
  `SessionState`（`SET search_mode`・`CREATE FUNCTION` 等）を復元する
  （PostgreSQL の挙動に準拠する実装判断。spec は沈黙）。`Idle` からの
  `ROLLBACK` は警告（`25P01`）つきの成功（Issue #4540。次の箇条）。
- **Tx の外の `COMMIT`・`ROLLBACK`**（別名 `END`・`ABORT` を含む。Issue #4540・SQL-31・SQL-69・ERR-6
  ポインタ）: NoticeResponse（`WARNING`・`25P01`・`there is no transaction in progress`）→ タグ →
  `ReadyForQuery('I')`。writer を取らず、行・台帳・カタログに作用しない。`AND CHAIN` は `0A000` のまま
  （PG17 は `25P01`）。拡張クエリと簡易クエリの `ROLLBACK` の扱いは
  `wire-extended-query-bind-execute-sync.md` の「実装記録（#4540）」。警告を読まないクライアントは、タグ
  `COMMIT` だけでは先行する書き込みがその `COMMIT` で確定したと判断できない（RECOVER-7・RECOVER-12
  ポインタ）。
- **通常の文**: `Idle` は既存 autocommit（`execute_parsed_in_session`）を
  そのまま通す（挙動は不変）。`Failed` は実行せず `25P02`。`Active` は
  上限検査 → `operation_id` 再利用検査 → 種別判定 → 実行、の順。
- **`Active` 中のどの文でエラーが起きても**、その場で `write_txn` を abort
  し permit を解放して `Failed`（ロックは保持しない）へ遷移し、元のエラーを
  そのまま返す。Failed 状態から `COMMIT` はできないため、失敗した文が残した
  部分書き込みが永続化されることはない。**文エラーの扱いに redb の savepoint は不要**
  （`ROLLBACK TO` の巻き戻しでの利用は「savepoint の redb 結線（Issue #1943）」節を参照）。
  ただし、巻き戻せる savepoint を持つ明示 Tx は writer を即時に解放せず `FailedRecoverable`
  として保持し、`ROLLBACK TO` で復帰できる（「失敗状態からの savepoint 復帰（Issue #1947）」節）。
  構文・許可リスト検証のエラー（`execute_sql_in_txn` の `parse_sql` 失敗）、
  簡易クエリの複数文分割・位置検証のエラー、拡張クエリプロトコルの
  Parse／Bind／Describe／Execute のエラー応答も同じく `Failed` へ遷移させる
  （PostgreSQL と同じく、エラーの種類を問わない。PR #1041 レビュー指摘）。
  `SessionTransaction::fail` は `Active` 以外では状態を変えない（冪等）ため、
  wire 層はエラー応答のたびに状態を問わず呼べる。
- **同一トランザクション内での `operation_id` の再利用**: 台帳照合より前に
  `seen_operation_ids` と照合し、一致すれば `25000`
  （`InvalidTransactionState`）で `Failed` へ遷移する。台帳は自トランザクションの
  未 commit エントリを見て `23505` を返してしまうため、それより先に検査する。
  テーブルを問わず同じ ID を拒否する（保守的な側に倒す）。`ROLLBACK TO` で巻き戻した範囲の
  ID は登録から外れ、同じ Tx 内で再利用できる（「savepoint 巻き戻しと冪等台帳」節）。

### 5. 上限（実装既定値。spec 由来の数値ではない）

- `max_duration`（`BEGIN` からの経過時間の上限）: **20 秒**
- `max_statements`（トランザクション内の文数の上限）: **1,000**
- **改訂（#2396・1a）**: `max_duration`・`max_statements` はこれまでどおり `BEGIN` から数える
  （不変）。`lock_wait` が効き始めるのは最初の書き込み文から。下記の「`Active` の間だけ
  読み取りタイムアウトを切り詰める」規則には「`Active` かつ writer 未取得」の場合が新たに
  生じる。**決定（#2409）**: 切り詰めと期限での解放は writer の有無に関係なく `Active` 全体に
  効く（起点は `BEGIN`）。writer 未取得の場合の目的は、`BEGIN` 時点の読み取りスナップショットを
  解放して redb がページを回収できるようにすること。engine 側は #2409 のテスト
  （`tests/write_lock_wait.rs` T5〜T10・`core_misc/transaction_limits.rs`）で固定し、wire 側の
  確認は #2410 に委ねる。
- 超過時は `54000`（`PayloadTooLarge`）で `Failed` へ遷移する。
- 起動時 CLI（`--max-transaction-duration-ms`・`--max-transaction-statements`。Issue #1553）で
  設定できる。範囲・ハード上限は [transaction-limits-cli.md](transaction-limits-cli.md) 参照。
- `max_duration` は文の実行時・`COMMIT` 時に検査するほか、wire 層
  （`handshake::post_auth_loop`）が要求を受け取るたびに
  `SessionTransaction::release_if_expired` で検査する。期限を過ぎていれば、
  要求の種類（Sync・Flush 等の SQL を伴わない要求を含む）を問わず
  共有書き込みトランザクションを abort してライタを解放し、`Failed` へ遷移する。
  その後の最初の文／`COMMIT` には `54000` を 1 回だけ返し、以降は `25P02`。
- 要求が 1 件も届かない無通信の間も `max_duration` で解放する（PR #1041
  レビュー指摘）。`Active` の間だけ、wire 層（`handshake::read_next_frame_header`）
  が次の要求の型バイトを待つ読み取りタイムアウトを「上限までの残り時間」と
  接続の読み取りタイムアウト（`limits::READ_TIMEOUT`＝30 秒。WIRE-5）の小さい方へ
  切り詰める。期限到達でタイムアウトしたら `release_if_expired` で abort して
  ライタを解放し、応答は送らずに接続を維持したまま受信待ちを続ける（最初の文／
  `COMMIT` に `54000` が返る点は受信時の検査と同じ）。
  - 型バイトの受信待ちで期限に達した場合は接続を維持する（フレームの境界のため）。
    型バイトの受信後、長さ・本文の受信全体にも同じ期限を課す。途中で期限に達したときの扱いは
    下の「受信の途中で上限に達したとき」。
  - 期限は絶対時刻で、受信経路の一番下（`liveness::SideBufTcp`）がソケットを読むたびに
    確かめる（`receive_deadline`。Issue #4710）。平文でも TLS でも、次の要求の待ち・本文・
    `COPY` のデータ・切断の前の読み捨てに同じに効く。拡張クエリのエラーの後の `Sync` までの
    読み捨てでは、占有が残る失敗（`SAVEPOINT` がある明示 Tx）のときに効く。生の `TcpStream`
    のように印（trait `DeadlineBound`）を持たない型は、接続の処理の入口へは渡せない。
  - 無通信の上限（WIRE-5）は不変: 期限到達後の再待機は、受信待ちを始めた時点
    からの経過を差し引いた読み取りタイムアウトの残りで待ち、尽きたら従来どおり
    応答なしで切断する。
  - `Failed`・`Idle` はライタを保持しないため切り詰めない。
- 受信の途中で上限に達したとき（Issue #4710。平文と TLS で同じ。`frame_receive`）:
  - 上限の時点で Tx を取り消してライタを解放し、受信中の 1 通の続きだけを **2 秒**の猶予
    （`limits::TRANSACTION_LIMIT_GRACE`。固定値）まで読む。猶予は、解放し終えた時刻からの絶対時刻で数え、
    延びない。1 通の受信の合計は、接続の読み取りタイムアウトも超えない。
  - 読み切れたら、接続を続ける。`54000` は、その要求への応答で返る。明示 Tx の `Sync` など、エラーを返さない
    要求なら、次の文への応答で返る。Tx は上の「期限を過ぎていれば」と同じ失敗状態になる
    （`Sync` の区間と複数文のメッセージは、全体を取り消して `Idle` へ戻る）。
  - 読み切れなければ、FATAL の `54000` を返して接続を閉じる。`ReadyForQuery` は送らない。
    閉じる前の読み捨ては 1 秒・64 KiB まで（`protocol_dispatch::drain_and_close`）。その後もデータが届くと、
    接続はリセットされ、まだ読んでいない `54000` は失われることがある。
  - `COPY FROM STDIN` は、猶予が残りの全体で 1 回。猶予の内に `CopyDone`・`CopyFail` が届けば
    `54000` を返して接続を続ける。先に別の失敗が起きていれば、その失敗を返す。何も確定しない。
  - 上限の後に始まった 1 通には猶予を掛けない。
  - `Sync` の区間が失われた後に届いた `CopyData`・`CopyDone`・`CopyFail` は、`54000` を返した後、`Sync` まで
    読み捨てる（WIRE-21 (3)）。届いた拡張クエリのメッセージの長さが不正なら、その失敗だけを返して閉じる
    （これらの `COPY` のメッセージの長さが範囲外のときも同じ）。
  - 読み取りタイムアウトが上限より先に来たときは、これまでどおり応答なしで閉じる（WIRE-5）。
  - PostgreSQL 17 との違い: PostgreSQL は受信の途中でも FATAL を送って必ず閉じる（猶予は無い）。受信の途中で
    ErrorResponse を送ってよい点は同じ。閉じるときにだけ先に送るのは、接続を続けるときに要求と応答の対応を
    ずらさないため。
  - 資源: 猶予を使う 1 接続が余分に使うのは、時間が最大で約 4 秒（猶予 2 秒・応答の書き込み 1 秒・切断の前の
    読み捨て 1 秒）、メモリが受信中の本文の 1 MiB まで。既定の同時接続数（64）の全部が同時に使っても、本文の
    分は 64 MiB。`COPY` では、それまでに受け取った行（生データの累計で既定 64 MiB まで）も、その間は残る。
    スレッドは増えず、ライタは解放済みなので他の接続を待たせない。
- 結果の送信中にも `max_duration` を効かせる（Issue #4714。平文と TLS で同じ）。
  - 上限を過ぎた後に送信の待ちが必要になったら、接続を閉じて Tx を取り消す。待たずに送れる分は、応答のバッファ 1 つ分
    まで送る。
  - 複数文のメッセージと `Sync` の区間では、先に届いた `CommandComplete` の文も取り消される
    （「起源（Explicit／Implicit）ごとの遷移差分」の節の暗黙 Tx と同じ）。
  - 対象は書き込みの占有を持つ Tx（`sql::writer_hold::WriterHold`）。Tx の外の文と HTTP の応答には、送信の合計の上限を付けない。
- `lock_wait`（他セッションが writer gate を待つ上限）: **30 秒**
  （`Storage::DEFAULT_WRITE_LOCK_WAIT`。既存 `READ_TIMEOUT` と同じ値）。
  起動時 CLI `--write-lock-wait-ms`（`100`〜`60000` ms）で変更できる（Issue #1554。
  [write-lock-wait-cli.md](write-lock-wait-cli.md)）。
  超過時は `55P03`。

#### 占有を持ち続けられる時間（Issue #4675 で確認・Issue #4661 で文の実行中にも適用）

権限のあるロールが、書き込みの占有を持ち続けられる時間の上限は次のとおり。

| 状態 | 上限 |
| ---- | ---- |
| 文と文の間（無通信を含む） | `max_duration`（既定 20 秒・CLI で 60 秒まで）。wire 層が受信待ちとフレームの受信を残り時間で区切り、占有を手放す |
| 文の開始時・`COMMIT` | `max_duration`・`max_statements` を検査する |
| 占有を持つ Tx の文の実行中（DML・`SELECT`・DDL・`DO`・関数・`COPY`。`USING PLAN` の LLM を待つ間を含む）と、`COMMIT` の中の遅延 `FOREIGN KEY` の検査 | `max_duration` の残りで打ち切る。確認点の無い処理（下の表）は、その処理が終わるまで止まらない |
| 明示 Tx の途中の文が占有を待つ間 | `max_duration` の残りで待つのをやめ、`55P03` にする（DDL は以前から `54000`。下の説明） |
| 暗黙 Tx（複数文・Sync 区間・文単位）が占有を待つ間 | 効かない。待った時間は数えない（最初の書き込みで取る Tx は、起点を待った分だけ 1 回後ろへずらす）。書き込みロックの待機上限（`55P03`）で終わる |
| 確定（物理的な commit） | 効かない。始めた確定は最後まで行う |
| wire を通さない埋め込み利用で、次の文を送らない間 | 自動では効かない（期限は次の文か `COMMIT` で検査する）。呼び出し側が `release_if_expired` で放す（下の「埋め込み利用」） |

- 無操作だけを対象にした上限は無い。接続の読み取りタイムアウト（30 秒）が別にかかる。
- 複数文の暗黙 Tx と Sync 区間の暗黙 Tx も同じ上限を使う。
- 占有を持たない Tx（読み取り専用と、まだ書いていない Tx）の文は、これまでどおり最後まで動き、次の文か `COMMIT` が `54000` に
  なる。ほかの書き込みを止めないため。
- 自動コミットの 1 文は Tx を開かないので、この上限の対象外（`statement_timeout` で止める）。文単位の暗黙 Tx で実行する `DO` などには
  効く。これらは以前から、上限を過ぎると確定で `54000` になっていた。

文の実行中の上限は、次の仕組みで効かせる（Issue #4661）。

- 文の全部の入口（`run_in_transaction` の内側・`COPY`・PL/pgSQL）が `SessionTransaction::with_duration_limit` を通り、上限の
  時刻をスレッドに張る。行ループなどの確認点（`interrupt::check` 系）が、文の期限とは別に見る。両方を過ぎていれば Tx の上限を
  優先する。
- 効き始めるのは占有を取ったとき。取得は `acquire_writer` の 1 か所なので、`DO` や関数の途中の書き込みで取った場合も漏れない。
  取った時点で上限を過ぎていたら、何も書かずに放す。
- 上限の起点は、文と文の間の判定と同じ `started_at`（明示 Tx は `BEGIN`）。占有なしで上限より長く読んだ Tx の次の文は、
  占有を待つ前に文の開始時の判定で `54000` になる。この応答は変えていない。変わるのは、文の途中で上限を過ぎる 2 つの形。
  1 つの `DO` や関数の中で上限を過ぎてから初めて書く形は、待たずに `54000`。上限の内側で始まった文が占有を待つうちに
  上限を過ぎる形は `55P03`。以前はどちらもその文が成功し、確定は必ず `54000` だった。どの形も何も残らない。
- 占有を待つのは、全部の種類の文で Tx の残り時間まで（以前は DDL だけ）。待っても、書く前に `54000` になるだけだから。
  切れた待ちの SQLSTATE と文言は、待機上限で切れたときと同じ `55P03`。混雑による失敗なので、ERR-7 で再試行してよい
  コードを保つ。既定値（時間の上限 20 秒・待機上限 30 秒）では、明示 Tx の途中の待ちはいつも残り時間のほうで切れる。
  切れた後の Tx は上限を過ぎているので、`ROLLBACK TO` を含む次の文は `54000` になる。Tx の最初からやり直す。
- DDL・権限・ロールの文の待ちが残り時間で切れたときは、以前と同じ `54000` のまま（`report_ddl_wait`）。待たない取得（`NOWAIT`・
  `SKIP LOCKED`）と、待機上限・`statement_timeout` が先に来たときの応答も変わらない。
- `FOREIGN KEY` の検査（DML と `COMMIT`）の走査は、以前は中断しなかった。今も文の期限と切断では止めず、Tx の上限だけで止める。
  ただし、検査が使う索引を作る処理と、その前に数える処理は、文の期限と切断で止まる。`COMMIT` は `57014` になりうる
  （[key-gin-index-rebuild.md](key-gin-index-rebuild.md)）。
- 過ぎたら、文の開始時の上限超過と同じ `54000`・同じ文言で Tx を復帰できない失敗にし、占有をその場で放す。`ROLLBACK TO` では
  戻れず、ルーチンの `EXCEPTION` 節はどの条件名でも捕まえない（捕まえると上限を迂回できる）。
- 占有の前の権限の判定（[privilege-check-paths.md](privilege-check-paths.md)）は、占有を持たないので対象にしない。
- 一意キー索引の作り直しのうち、Tx の外の commit には効かせない。使う時間は、前から残り時間の一部に縮めている
  （[unique-index-split-rebuild.md](unique-index-split-rebuild.md)）。文の中の作り直しには効き、残りは登録されて次の Tx が進める。
- PostgreSQL 17 との差: `transaction_timeout` は `25P04` で接続を切る。本製品は `54000` で Tx だけを失敗にし、接続は残す。
  上限が既定で有効なことと、占有を持つ Tx の文だけを止めることも違う。

上限を過ぎた文が成功と返ることはある。確認点は 1,024 回に 1 回だけ時計を読むので、過ぎた後に読む機会が無いまま文が終わるとき
（小さい表の文や、確認点の無い処理）。文の終わりには確かめない。確定の前には必ず確かめるので、Tx を開く形で、上限を過ぎてから
始めた `COMMIT` が成功することは無い。上限の内側で始めた確定は、途中で過ぎても最後まで進む（遅延 `FOREIGN KEY` の検査の間を除く）。

| 形 | 過ぎた後に時計を読まずに終わった文 | その後 |
| ---- | ---- | ---- |
| 明示 Tx | 成功 | 次の文か `COMMIT` が `54000`。何も残らない |
| 複数文の簡易クエリ・Sync 区間の暗黙 Tx | 成功 | 次の文か最後の確定が `54000`。何も残らない |
| 自動コミットの 1 文で、文単位の暗黙 Tx を使うもの（`DO`・`UPDATE ... FROM` など） | `54000`（文の中の確定が確かめる） | 何も残らない |
| それ以外の自動コミットの 1 文 | 成功 | 確定している（Tx を開かないので上限の対象外。`statement_timeout` で止める） |

実行中の上限を入れる前の版（`c465eef56`）と、10 種類の文 × 4 つの形 × 2 つの表の大きさ（3 行・1,500 行）で、過ぎる確認点の位置を
1 つずつ変えて比べた（156 通り）。97 通りは同じで、残りの 59 通りは、以前は成功と返って確定が `54000` だった文が、その場で `54000` に
なる。変わったのは明示・暗黙の Tx の中の DML・`SELECT`・`DO` で、DDL 4 種類と自動コミットは全部同じだった。以前より緩くなった形は無い。
代表は `tests/sql4661_txn_duration.rs` が固定する。

この比較の DDL にはベクトル検索を入れていないので、別に実時間で比べた（ほかのビルドが無い開発機。検索の形ごとに各版 16 回以上）。Tx の
中の `CREATE TABLE AS`（総当たり・再順位付け）は、両版とも上限で止まって `54000` になり、超えた時間の最大もほぼ同じ（20 万行 × 256 次元で
27 ms と 30 ms）。上限を過ぎて成功と返った文の次の文か `COMMIT` は、全部 `54000` だった。Tx の中の `CREATE TABLE AS` は索引を使わない
（書き込みトランザクションの `ReadSource::snapshot()` が `None`。以前から同じ）。索引を使う反復は、まだ書いていない Tx の `SELECT` で比べた。

確認点の無い処理は、1 回の処理が終わるまで上限を超えて占有を持ちうる（確認点を足すことは #4691 で扱う）。文は成功と返り、次の文か `COMMIT` が `54000` になることが
ある。上限を 100 ms〜1.5 秒で変えて測った、超えた時間の最大（release・ほかのビルドも動く開発機。値は目安）:

| 処理 | 条件 | 上限なしの時間 | 超えた時間の最大 |
| ---- | ---- | ---- | ---- |
| HNSW の構築（占有を取った後、まだ何も書いていない Tx の最初の検索。`--search-engine hnsw`） | 4 万行 × 128 次元 | 1.7 秒 | 1.6 秒 |
| 同上 | 8 万行 × 128 次元 | 10.8 秒 | 9.9 秒 |
| 窓関数の整列 | 20 万行 | 0.16 秒 | 0.21 秒 |
| `ORDER BY ... LIMIT` | 20 万行 | 0.07 秒 | 0.004 秒 |
| 利用者が渡す `LlmClient`（`complete_interruptible` を上書きしないもの）・`Embedder` の中 | engine をライブラリとして使い、外部を待つ実装を渡す | 実装しだい | 上限なし（戻った直後に止まる） |

最後の行は測った値ではない。渡された実装の中は engine から止められないので、対応しない。wire-server が使うのは `OllamaClient`（待つ間も止まる）と
`HashingEmbedder`（外部を待たない計算だけ）なので、当てはまらない。

総当たりのベクトル検索（書いた後の Tx の `SELECT ... LIMIT 10`。256 次元・各 16 回・ほかのビルドが無い開発機）が上限を超えた時間の最大:

| 行数 | 上限なしの時間 | 近い順 | 遠い順 | 以前の版（近い順・遠い順） |
| ---- | ---- | ---- | ---- | ---- |
| 5 万 | 51 ms | 8 ms | 6 ms | 51 ms・50 ms |
| 10 万 | 105 ms | 16 ms | 12 ms | 104 ms・101 ms |
| 20 万 | 213 ms | 29 ms | 29 ms | 203 ms・208 ms |

- 時間の大半は行の読み込みで、ここは途中で止まる。遠い順（`DESC`）か `LIMIT` の無い形は、距離計算も 4,096 行ごとに確かめて止まる。
  近い順で `LIMIT` のある形の距離計算は、終わるまで止まらない（#4691 で扱う）。超えた時間は行数にほぼ比例する。
- 4 万行 × 128 次元では、索引の反復が 6 ms（以前は 48 ms）、再順位付け（`lexical`・候補 1,000 件）が 37 ms（以前は 62 ms）。
- HNSW の構築は表の大きさとともに延び、上のとおり既定の 20 秒に近づく。もっと大きい表では、既定の上限も 1 回の検索で超えうる。
  `CREATE INDEX ... USING hnsw` は宣言だけを書き、その場では構築しない。
- 時間はクライアントで `BEGIN` の送信から測ったので、往復の分を含む。
- 再順位付けのモデル（ONNX）と WASM の関数は測っていない。再順位付けは `--rerank-timeout-ms`（既定 1 秒・最大 60 秒）を推論のバッチの
  区切りで見るので、超えるのはその時間に 1 バッチの推論を足したものまで。WASM は 1 回の呼び出しが
  `--wasm-max-call-duration-ms`（既定・最大 5 秒）で止まる。

`USING PLAN` の LLM の応答を待つ間（Issue #4661）:

- 待つ前・待つ間・戻った直後に、Tx の上限・文の期限・取り消し・切断を確かめる（`EngineCore::expand_query` の 1 か所）。
  `SELECT`・`EXPLAIN`（`VERBOSE` を含む）と、`DO`・関数の本体の `SELECT ... USING PLAN` が、ここを通る。
- Tx の上限は `54000`、文の期限と取り消しは `57014`。両方を過ぎていれば Tx の上限を優先する。LLM 自体の時間切れと失敗は、
  これまでどおり `XX000`。失敗して戻ったときに期限か上限も過ぎていれば、期限・上限のほうを返す。
- `OllamaClient` は、名前解決・接続・送信・受信の待ちを 50 ms ごとに区切って確かめる。接続 5 秒と、1 回の読み書き 30 秒の上限は
  変えていない。少しずつ返し続ける相手を止めるのは、文の期限・Tx の上限・取り消しと、応答の大きさの上限だけ。
- 公開 trait `LlmClient` には、中断を確かめる関数を受け取る `complete_interruptible` を足した。既定の実装は `complete` を呼ぶだけ
  なので、既存の実装はそのまま動く。その場合、待つ間は止まらず、戻った直後に止まる。
- 質問の埋め込み（`Embedder`）は、待つ間には止められない。戻った直後に確かめる。
- wire-server で効くのは pg wire の接続だけ。HTTP（NoSQL）表層の `plan` 指定の検索と `EXPLAIN` は、`statement_timeout` と切断の検知を
  持たないので、`OllamaClient` の 1 回ごとの上限と応答の大きさの上限だけで終わる（#4716 で扱う）。Tx を開かないので、占有は持たない。

埋め込み利用（wire を通さずに engine を直接使う）で、次の文を送らない間は、engine は上限を自動では検査しない。対応しないと決めた:

- engine は自分のスレッドを持たず、呼ばれたときにだけ動く。Tx は呼び出し側が持つ値なので、別のスレッドから終わらせるには、
  全部の文に排他の費用がかかる。呼び出し側は、自分がいつ次の文を送るかを知っている。
- 呼び出し側は、次の文を待つ時間を `SessionTransaction::remaining_duration()`（Tx が開いていなければ `None`）までにし、切れたら
  `SessionTransaction::release_if_expired()` を呼ぶ。過ぎていれば占有を放して `true` を返し、明示 Tx の次の文か `COMMIT` は `54000` に
  なる。wire-server も、受信待ちで同じことをしている。
- 呼ばなければ、次の文・`COMMIT`・`ROLLBACK` か、Tx の値の破棄まで占有が残る。ほかの書き込みは、待機上限の `55P03` で終わる。

### 6. トランザクション内の読み取り（未 commit 変更の反映。Issue #1179）

読み取りの入力源を `storage::read_source::ReadSource`（確定済みスナップショットの
`redb::ReadTransaction` と、明示トランザクションが保持する共有
`redb::WriteTransaction` の双方を実装）へ抽象化し、`sql::scan`・`aggregate`・
`group_by`・`window`・`subquery`・`set_op`・`join`・`relation_snapshot`・`exec`・
`arena`・`catalog` の読み取り本体を同じコードで動かす。`EngineCore::read_only_in_active_txn`
が次のとおり経路を選ぶ。

> 改訂（#2396・1a）: 以下の「単一ライタにより BEGIN 時点と厳密に一致する」「BEGIN 以降カタログと
> 世代は誰にも変えられない」という根拠は、writer を保持している間（取得後）にしか成り立たない。
> writer 取得前は「`BEGIN` で開いた確定済み `ReadTransaction` に固定する」、取得後は「取得時点の
> 最新状態＋自トランザクションの未 commit 変更を読む」（#2403 で実装済み。三分岐は 4 節）に差し替わった。`USING PLAN` の
> 世代の事前・事後照合も同じ考え方で書き直す。

- 自トランザクションが未 commit の変更を持たない（`SessionTransaction::dirty_tables`
  が空）間: 従来どおり BEGIN 時点の確定済みスナップショットで読む（キャッシュ利用可。
  単一ライタにより BEGIN 時点と厳密に一致する）。
- 変更を持つ間: 共有書き込みトランザクションを読み取り源にして、autocommit と同じ
  実行本体（`EngineCore::execute_read_statement`。スキーマ取得・サブクエリ解決・
  RLS 適用・実行）を呼ぶ。対象は `Select`（`USING PLAN` なし）・`Aggregate`・`Scan`
  （ウィンドウ関数を含む）・`SetOperation`・`Join`・`DECLARE` の内側 SELECT・
  `COPY (...) TO STDOUT`。サブクエリ・JOIN・集合演算が別テーブルの未 commit 変更を
  読む場合も、文全体が同じ読み取り源を使うため反映される。RLS の判定ロジックには
  手を入れない（読み取り源だけが変わる）。
- **dirty テーブル**は、文が直接書き込んだテーブル（`mark_written`）と、書き込み
  トランザクション内のテーブル世代が確定済みの世代から変化したテーブルの和。
  行を書き換える全経路は commit 前に `bump_table_generation_in_txn` を呼ぶ契約
  （`tests/table_generation_bump_coverage.rs` が構造的に固定）で、参照アクションの
  連鎖で書き込まれた子テーブルも bump するため、`mark_written` の記録漏れに依存しない。
  取得に失敗した場合は fail-closed に dirty として扱う。

**キャッシュの構造的ゲート（P0）**: テーブル世代キーのキャッシュ（`arena_cache`・
`hnsw_cache`・`sparse_cache`・`visible_cache`・`scalar_index`・`relation_snapshot`）は
具体型 `&redb::ReadTransaction` のまま残し、`ReadSource::snapshot()` が `Some`
（確定済みスナップショット）のときだけ使える構造にした。書き込みトランザクションでは
`None` を返し、読み取り本体はキャッシュなしの brute-force 経路へ落ちる（ベクトル検索の
投影遅延も使わない）。理由: ROLLBACK したトランザクションのテーブル世代は次に commit
される別の書き込みで再利用されるため、未 commit の行から作ったキャッシュエントリが
確定済みデータとして別セッション（別テナントを含む）へ返る恐れがある。
`WriteTransaction` を読み取り源にするときは、存在しないテーブルを `open_table` が作成
してしまう副作用を避けるため、`list_tables` で存在を確認してから開く。

**`USING PLAN`・`EXPLAIN` の扱い（Issue #1353）**: dirty のとき、カタログ・スキーマ・
テーブル世代・索引宣言は確定済みスナップショットから読み、辞書構築（LLM 展開の入力）と
`USING PLAN` の検索本体の行の読みだけを共有書き込みトランザクションへ切り替える
（`EngineCore::execute_validated_with_dict`・`dictionary_from_write_txn`）。トランザクション
内は DDL 不可で単一ライタを保持するため（改訂 #3312: DDL 済みの Tx では成り立たない。V5 参照）、BEGIN 以降カタログと確定済みの世代は誰にも変えられない。
世代の事前・事後照合は同じ確定済み側から読むので一致し、書き込みトランザクション側で読むと
dirty では必ず不一致になるため使わない。辞書は `DictionaryCache` に lookup も insert もしない
（未 commit の行から作った辞書を世代キーのキャッシュに載せると、ROLLBACK 後の世代再利用で
別セッション・別テナントへ漏れる。P0）。行を読まない `EXPLAIN`（`USING PLAN` なしの
Search・Aggregate・Scan）は確定済みのまま出力が決まる。想定外の文種別は `Internal` で拒否する。
書き込み後の読み取りはキャッシュ・HNSW を使わない brute-force になる
（性能上のトレードオフ。テーブル単位のキャッシュ再利用は後続課題）。

## 明示トランザクション内の DDL の方式（Issue #3312・SQL-80・TASK-349 ポインタ）

- ステータス: **方式は決定済み・実装は進行中**。実装は子 Issue #3313〜#3318（親 #3311）が担う。#3313（表・索引。下記「#3313 の実装記録」）は実装済みで、それ以外の種別は各実装が入るまでは現行の `0A000` が正しい挙動である
- ポインタ: SQL-80・SQL-31・SQL-23・SQL-52・TABLE-22・TABLE-36・TABLE-44・TASK-349（関連: SQL-69・SQL-38・SQL-32・RECOVER-12・TABLE-10・PERSIST-1）
- 本節は実装上の判断とポインタ表記だけを書く。spec 本文は転記しない（[spec-confidentiality](../../.claude/rules/spec-confidentiality.md)）
- #3312 は設計記録のみで、コード・依存・`0A000` の挙動は変えなかった（#3313 以降の実装記録は各節の末尾へ追記する）

### 現状の整理（拒否の理由）

- 入口は `EngineCore::execute_in_active_txn_inner`（`core.rs`）。既定の拒否腕（`transaction_feature_not_supported`）と、関数・ポリシー・GRANT/REVOKE・既定権限・所有者・ロールの個別の拒否腕、および `core/temp_route.rs::execute_temp_routed_in_txn` の一時表の索引 DDL が、writer を取る前に `0A000` を返す
- autocommit の DDL 本体の大半は、`catalog.rs` の `create_table`・`drop_tables`・`alter_table_*`・`create_index_bound`・`drop_index`・`create_or_replace_view_checked`・`create_enum_type` などの関数の中で、それぞれ自前の write txn を開いて commit する。そのため Tx の `ROLLBACK` では取り消せない
- `_in_txn` 本体を既に持つ種別と持たない種別がある（下表の「本体」列）
- 前例が 1 つある。暗黙 Tx（WIRE-16）の `CREATE [OR REPLACE] FUNCTION`（#2882）は `udf_ddl::CatalogWrite::InTxn` で共有 write txn へ書く。関数世代は commit 成功後に進める（`SessionTransaction::mark_function_written` → commit 後の `bump_function_generation`）

### 基本方式（決定）

- **D1: Tx の共有 write txn を、カタログ変更の唯一の書き込み先にする**。各 DDL 本体を「write txn を受け取る `_in_txn` 本体」と「autocommit の薄いラッパー」に分ける（決定 3 の `WriteTarget` の DML と同じ形）。Tx 内では本体へ `InTxn(write_txn)` を渡す。autocommit の挙動は変えない
- **D2: 別の上書き層（インメモリのカタログ写し）は作らない**。redb の write txn 自身を Tx 内の上書き層として使う。退けた案:
  - インメモリの上書き層: カタログ読み取りの全経路と二重実装になり、取りこぼしが fail-open になる
  - DDL を COMMIT 時まで遅らせて実行する: 後続文が変更後のカタログを見られない
  - DDL ごとに `Durability::None` で commit する: 「savepoint の redb 結線」節（#1943）で既に退けている
  - redb の fork: 依存の変更になる
- **D3: 1 つの DDL 文の中で write txn を 2 つ以上開く本体は、Tx 内では受理しない**。単一の write txn へ組み直すまで `0A000` のまま（fail-closed）。1 文の DDL の原子性（SQL-23 の改訂注記・TABLE-10）は従来どおり維持する
- **D4: DDL が触れたすべての表（作成・削除・rename の新旧の名前・依存の連鎖で変わった表）について `commit_log::note_ddl` を呼ぶ**。呼び漏れは既存の `CommitFootprintUnrecordable`（`54000`）で commit 前に拒否される。この fail-closed は緩めない
- **D5: 文の実行ディスパッチは起源（明示 Tx か暗黙 Tx か）を区別しない**（既存方針）。受理した DDL は暗黙 Tx（WIRE-16）でも同じ規則で積まれる。暗黙 Tx の writer の取得の時点は「暗黙 Tx の占有の時点」（Issue #4675）
- **D6: PL/pgSQL の本体と `DO` の中の DDL は、引き続き `0A000` で拒否する**。入れ子の文が `execute_in_active_txn_inner` を通るため、トップレベルの受理がそのまま入れ子へ広がる。これを防ぐゲートを各子 Issue の実装時に置く。内部 savepoint（`EXCEPTION` 節）は差分方式の対象外（#2227・#2879 節）

### DDL 種別ごとの Tx 内の扱い

列の意味: 「本体」は現状の autocommit の commit 形（「自前」は関数内で `begin_write_txn` を開くこと）、「Tx 内」は積む／拒否を維持、「担当」は子 Issue。

| 種別 | 文 | 本体 | Tx 内 | 担当 | 注意 |
| --- | --- | --- | --- | --- | --- |
| 表 | `CREATE TABLE`（列制約・PK・UNIQUE・FK・CHECK・暗黙 SEQUENCE を含む） | 自前。`create_table_in_txn`・`create_table_with_implicit_sequences_in_txn` あり | 積む | #3313 | 暗黙の採番状態は SEQUENCE の行に従う |
| 表 | `DROP TABLE [CASCADE]` | 自前。`drop_tables_in_txn`・`drop_targets_with_dependents_in_txn` あり | 積む | #3313 | 依存の連鎖（VIEW・SEQUENCE・トリガ・ポリシー・ACL）も同じ write txn で処理する |
| 表 | `ALTER TABLE`（列の追加・削除・型変更・既定値・NOT NULL・制約の追加と削除・RENAME・複数アクション） | 自前。一部に `_in_txn` あり、`alter_table_in_single_txn` あり | 積む | #3313 | 既存行の検証・書き換えは上限の中で行う（「上限」） |
| 表 | `CREATE TABLE ... AS` | `ctas_exec` の本体（`create_table_as_body`）が呼び出し元の write txn を受け取り、autocommit の包みが取得と commit を担う（#3851）。write txn は 1 つで、名前の確定は write txn 上（V3）。早期の確定済み状態の確認は包みの最適化にだけ残す | 積む。DDL を積む前の CTAS（`WITH DATA`・`WITH NO DATA`・`USING OPERATION_ID`・`IF NOT EXISTS`。作成先が public）を受理する（#3856・#3859）。DDL を積んだ後は #3860、SCHEMA 配下の作成先は #3861 で受理。残る受け皿は #3863（暗黙 Tx の wire 応答） | #3313 | 確定済みカタログを読む列定義の導出・内側の問い合わせの検証を write txn へ付け替える（#3860） |
| 表 | 一時表の `CREATE TEMP TABLE`・`DROP TABLE` | 一時ストア＋`SessionTempCatalog`。現状は Tx 内で `0A000`（temp-table.md） | 積む | #3313 | 一時 write txn（`ensure_temp_txn`）と `session_at_begin` の復元で巻き戻す。永続表と一時表を混ぜた DROP は従来どおり `0A000` |
| 索引 | `CREATE [UNIQUE] INDEX`（式・部分・GIN・HNSW の宣言）・`DROP INDEX` | 自前（`create_index_bound`・`drop_index`）。`_in_txn` 本体なし | 積む（本体を分離する） | #3313 | redb 内の索引カタログ世代を鍵にするキャッシュへ載せない（V4） |
| 索引 | 一時表の索引 DDL | `temp_route` で `0A000` | 積む | #3313 | 一時側の write txn に積む |
| VIEW | `CREATE VIEW`・`DROP VIEW [CASCADE]` | 自前。`drop_view_in_txn` あり | 積む（実装済み。「#3315 の実装記録」） | #3315 | `CREATE OR REPLACE VIEW` は DDL を積む前なら受理（#3554。「#3554 の実装記録」）。DDL を積んだ後と SCHEMA 配下の受理範囲は「#4339 の実装記録」。列別名／`WITH CHECK OPTION` つきの残る拒否は #3533 |
| VIEW | マテビューの作成・`REFRESH [CONCURRENTLY]`・`DROP`・マテビューの索引 | 自前。`create_materialized_view_in_txn` などあり | `CREATE MATERIALIZED VIEW`（Issue #3555 の一部。「#3555 の実装記録」）と `REFRESH [CONCURRENTLY]`・`DROP`（Issue #3703。「#3703 の実装記録」）を受理。実行境界は autocommit と同じで、実行者の文脈だけを Tx 内で評価し、他文脈は印を立てて COMMIT の成功後にジョブを起こす（Issue #3945。`matview-materialization-boundary.md` の 3.7）。マテビューへの `CREATE [UNIQUE] INDEX`・`DROP INDEX` は確定済み・同じ Tx で作ったマテビューのどちらにも通る（`create_matview_index_in_txn` が write txn 上で解決する）。包含の保証（走査する実体が包含される文脈のものだけ）が成り立つのは、この PR の認可を経て同じ Tx で作ったマテビューに限る。UNIQUE 索引の走査は、どちらも実行者の文脈の実体だけに限る（#3865。他文脈の実体は読まない。3 テナントの越境は #3866 の `table_rls/table42_matview_unique_cross_tenant.rs` で固定）。DDL を積んだ後の CREATE・REFRESH・DROP と SCHEMA 配下の CREATE・REFRESH は `0A000`（受け皿 #3533） | #3555 | 実体化の実行境界の設計記録（Proposed）: [matview-materialization-boundary.md](matview-materialization-boundary.md)。本体を共有 write txn 版と autocommit の包みに分けた（第 2 の実装を作らない）。REFRESH・DROP の Tx 内の受理は #3703 で実装した（他文脈の実体に触れない境界。「#3703 の実装記録」） |
| SEQUENCE | `CREATE`／`ALTER`（`RESTART` を含む。#3554）／`DROP SEQUENCE`・RENAME | 自前。`create_sequence_in_txn`・`drop_sequence_in_txn` あり | 積む（実装済み） | #3315 | メモリ上の採番値は非トランザクション性（sequence-namespace-and-ledger.md D4）。内部 ID の再利用は払い出し時にカーソルを捨てて防ぐ。`ALTER SEQUENCE ... RESTART` は #3554 で受理し、メモリ上の現在値は COMMIT 成功の直後に permit を保持して捨てる。RESTART の後の `nextval`・`setval`・`DEFAULT nextval` は #3702 で受理した（write txn 単位の Tx カーソル。「#3702 の実装記録」）。RESTART の無い `ALTER SEQUENCE` のオプション変更・`DROP SEQUENCE` の後は #3779 で受理した（「#3779 の実装記録」）。`RENAME TO` の後は `0A000`（受け皿は #3782） |
| SCHEMA | `CREATE`（要素つきは DDL を積む前。#3554）／`DROP`（`CASCADE` を含む。#3554）／`ALTER SCHEMA ... RENAME TO` | 自前（`namespace.rs` の `*_gated`）。`*_gated_in_txn` 本体を分離 | 積む（実装済み） | #3315 | DDL を積んだ後の要素つき `CREATE SCHEMA`・SCHEMA 配下の関係の DDL は `0A000`（受け皿は #3533。`ALTER TABLE ... SET SCHEMA` は #4026 で受理）。matview を含む SCHEMA の `DROP SCHEMA ... CASCADE` は #3703 で受理した |
| 型 | `CREATE TYPE`（ENUM）・`DROP TYPE` | 自前（`create_enum_type_in_txn`・`drop_enum_type_in_txn` を分離） | 積む（実装済み） | #3315 | `ALTER TYPE ... ADD VALUE` は SQL に未公開（`42601` のまま）。同じ Tx の型を `CREATE TABLE`（#3547）・`ADD COLUMN`（#3621）の列型に使える |
| 関数 | `CREATE [OR REPLACE] FUNCTION`・`DROP FUNCTION` | 自前。`create_function_in_txn` あり。暗黙 Tx は #2882 で実施済み | 積む（実装済み） | #3316 | `function_generations` は commit 後に進める。ROLLBACK 時はセッションの UDF キャッシュを再読込する |
| トリガ | `CREATE [OR REPLACE] TRIGGER`・`DROP TRIGGER` | 自前（`create_trigger_inner`・`drop_trigger`） | 積む（実装済み） | #3316 | 共有の public 表への作成を拒否する既存の `0A000`（#3382）は維持する |
| ポリシー | `CREATE`／`ALTER`／`DROP POLICY`・`ALTER TABLE ... ROW LEVEL SECURITY` | 自前（`policy.rs`・`row_security.rs`） | 積む（実装済み） | #3316 | 積んだ後の後続文は `0A000`（下の「#3316 の実装記録」。結線は #3311 の残りで、受け皿は #3533） |
| 権限 | `GRANT`／`REVOKE`・`ALTER DEFAULT PRIVILEGES`・`ALTER ... OWNER TO` | 自前（`privilege/apply.rs`・`default_acl.rs`・`owner_change.rs`） | 積む（実装済み） | #3316 | 同上 |
| ロール | `CREATE`／`ALTER`／`DROP ROLE` | 自前。`*_in_txn` あり | 積む（実装済み） | #3316 | ログイン名の対応表も同じ write txn に入る。ロール DDL の後の `SET ROLE` は `0A000`（結線は #3311 の残りで、受け皿は #3533）（改訂: #4354 で受理した。「#4354 の実装記録」） |
| 拒否を維持 | `PARTITIONED` 付きの書き込み（分割実行。SQL-32 ポインタ） | — | `25001`（既存の `PartitionedDmlInTransaction`） | — | 変えない |
| 拒否を維持 | PL/pgSQL 本体・`DO` の中の DDL | — | `0A000` | 受け皿なし | D6 |
| 拒否を維持 | D3 に当たる本体と、どの子でも結線していない DDL | — | `0A000` | 各子 | fail-closed の既定 |

`25001` と `0A000` の使い分け:

- PostgreSQL がトランザクションブロックの中で禁じる文は `25001` にする（現状は分割実行だけ）
- 本 DB が Tx 内で未対応なだけの文は `0A000` にする
- 将来 `CREATE INDEX CONCURRENTLY` などを受理する場合は `25001` 側に入れる（現状は構文として `42601`）

### 可視性

- **V1: 同じ Tx の後続文が読むカタログ**: DDL を積んだ Tx は `ActiveTxn` に DDL 済みの印（例 `has_ddl`）を持つ。印がある間は、カタログ・スキーマ・表世代・索引宣言・ポリシー・ACL・ロール・関数の読み取りを**すべて共有 write txn から**行う。確定済みの状態を黙って読む経路は作らない。結線前の経路は `0A000` で拒否する（fail-closed）
- **V2: 権限・ポリシー・ロールの判定**: 同じ Tx の中でこれらを変えた後の判定は、必ず write txn 側の定義で行う（確定済み側で判定すると REVOKE や CREATE POLICY の後に古い権限で読めてしまい fail-open になる）。DDL の権限ゲート（`42501`）は、writer を取る前に 1 回判定し（権限の無い主体に writer を取らせず、従来の順序も保つため）、writer を取った後に write txn 上で再判定する（`BEGIN` 後に他のセッションが commit した REVOKE を見落とさないため）
- **V3: 名前の存在・衝突の判定**: `42P07`・`42P01` などは writer を取った後に write txn の中で確定する。確定済み状態での事前確認（`relation_name_exists` など）は最適化として使ってよいが、エラーを確定する根拠にはしない（CTAS の TOCTOU 対策と同じ型）。他のセッションの DDL は writer の待機（`55P03`）で直列化されるため、COMMIT 前の名前の衝突を観測できない
- **V4: キャッシュの構造的ゲートを DDL にも広げる（P0）**: 世代を鍵にするキャッシュ（表世代・redb 内の索引カタログ世代・`DictionaryCache`・`relation_snapshot`・HNSW など）に、write txn から読んだ内容を lookup も insert もしない。ROLLBACK するとその世代番号が再利用され、別のセッションや別のテナントへ漏れるため。決定 6 の既存の規則を DDL にも適用する
- **V5: `USING PLAN`・`EXPLAIN` の世代照合**: 決定 6 の「Tx 内は DDL 不可なので確定済み側で照合する」という前提は、DDL 済みの Tx では成り立たない。DDL 済みの Tx では照合の前後とも write txn から読む。`EXPLAIN` 系は #3550 で結線した（下の「#3550 の実装記録」。`USING PLAN` を伴う `SELECT` 本体は #3743 で結線した。下の「#3743 の実装記録」）
- **V6: 他のセッションからの見え方**: redb は commit 前の write txn の内容を他の read txn に見せないため、COMMIT 前の名前・存在は他のセッションから見えない。COMMIT の後は既存の `note_ddl` の記録により、該当する表を読んでいた他の Tx に `40001` が出る（1a-6）。共有されるオブジェクトの DDL はもともと COMMIT 後に全テナントへ見えるため、新しい側チャネルにはならない
- **V7: 拡張クエリの Parse／Bind／Describe／Execute**（`refresh_prepared_in_txn`・`PreparedPathStamp`。Issue #3551 で実装）: DDL 済みの Tx では名前解決を write txn で行う。できない経路は再 Parse を促す `0A000` にする。ROLLBACK の後は刻印を失効させる。方式は次のとおり
  - **Tx の版**: Tx は表・索引の見え方の版（`TxnCatalogView`＝接続内の Tx の世代＋単調増加の番号）を持つ。番号は DDL を積み始めるたびと `ROLLBACK TO` のたびに進み、`WriteMarks` には入れず戻さない（戻すと、取り消した DDL の後に Parse した文が現在の版と一致する）。DDL を積んでいない間は `None`（確定済みカタログと同じ見え方）。
  - **刻印**: 準備済み文は Parse・再 Parse の時点の版を持つ。txn 対応の Parse（`parse_sql_prepared_with_declared_in_txn`）が重ね見の下で Parse して刻む。一時表の経路の文は刻まない（版は常に `None`）。DDL 済みの Tx ではそのため版が食い違い、DDL・Tx 制御・`SET`/`SHOW` 以外の Execute は固定文言の `0A000`（`statements using temporary tables are not supported after DDL ...`）で拒否する。例外は一時コアだけで完結する文で、版を照合せず受理する（改訂 #4341。「#4341 の実装記録」）。
  - **重ね見の各入口**: Parse・Bind（`bind_prepared_in_txn`・`bind_refreshed_in_txn`）・Describe（`describe_prepared_in_txn`・`describe_parsed_in_txn`）・Execute（`execute_prepared_in_txn`）が、DDL 済みの Tx で `sql::txn_overlay` を文の区間に張る。ビュー展開・`ON CONFLICT ON CONSTRAINT`・ファイル形 `INSERT` の拒否は重ね見の有無で判定するため、Execute も張る（張らずに門だけ外すと fail-open になる）。
  - **再 Parse と照合**: 準備済み文の版が現在の版と違えば、`search_path` の判定とは別に元の SQL を再 Parse する。`$n` の個数・型、結果列が Parse 時に公告した内容と違えば `0A000`（PG17 の `cached plan must not change result type` に当たる）。再 Parse の検証エラー（`42703` 等）はそのまま返す。再 Parse の入力を持たない文（解決テナント未束縛のセッションの Parse）は照合できないため `0A000`（意図的な拒否。「#3817 の実装記録」の (3)）。照合できた文には現在の版を刻む。`ROLLBACK`・`ROLLBACK TO`・COMMIT で版が `None` へ戻ったときも、窓の中で Parse した文は同じ規則で再 Parse する。
  - **Execute**: 準備済み文の版が現在と一致すれば、受理の範囲は簡易クエリと同じ関数（`check_post_ddl_statement`・`check_post_ddl_triggers`）が決める。一致しない portal（Bind の後に同じ Tx で DDL・`ROLLBACK TO` があった）は、DDL・Tx 制御・`SET`/`SHOW` 以外を固定文言の `0A000`（`the portal was bound before DDL in this transaction; bind it again`）で拒否し、Tx を `Failed` にする。分割実行の `25001` は先に返す。
  - **安全弁（intentional）**: 版の刻印を持たない生の `ParsedSql`（公開入口 `execute_parsed_in_txn` が受け取る文）は、DDL 済みの Tx では DDL・Tx 制御・`SET`/`SHOW` 以外を `0A000` にする。照合の根拠が無い文を通さない（fail-closed）。
  - **束縛ロールのセッション**（#3744 で、所有者相当を除く ACL の照会が要る主体〔`needs_acl_lookup`〕に狭めた）: ACL・同一性の照会が確定済みカタログを引くため、DDL 済みの Tx の拡張クエリは Parse・Bind・Describe・Execute のいずれでも固定文言の `0A000` で拒否する（DDL・Tx 制御・`SET`/`SHOW` は通す。#4343 で受理へ変えた（現在の挙動は「#4343 の実装記録」。経緯は「#3818 の実装記録」）。実測は #3724・#3744・#3818）。古い ACL で通す経路を作らない（V2）。簡易クエリは従来どおり。
  - **キャッシュ（V4）**: 重ね見の下の Parse・Describe・Bind は、簡易クエリの Parse と同じ関数（`TableLookup for Storage`）を通る。Describe の列導出（`describe_schema_overlaid`）と `$n` の型推論（`infer_param_types` の `schema_of`）は重ね見を優先する。実行本体が使う `read_txn_with_schema` は変えない（確定済みスナップショットの行と write txn のスキーマを混ぜない）。`describe_parsed_in_session_src`・`bind_prepared_snap` に、世代を鍵にするキャッシュ（`DictionaryCache`・`relation_snapshot`・HNSW）への参照が無いことをコードで確認した。
  - **#3548・#3549 との統合**: 拡張クエリの Describe は `bind_insert_select` を `writer` なしで呼ぶため、`INSERT ... SELECT` の挿入先スキーマも `describe_schema_overlaid`（重ね見があれば write txn、無ければ確定済み）で読む（内側 SELECT の列導出と同じ読み取り源。確定済みの古い表で束縛すると、同じ Tx の `ADD COLUMN` を `42703` にしてしまう）。`ON CONFLICT ON CONSTRAINT` は Describe（`writer` なし）では重ね見の区間を `0A000` で拒否したまま（索引名の判定を write txn で行えないため。受け皿 #3533）。`dropped` の Tx の Execute は `execute_parsed_in_txn_inner` の `check_post_ddl_statement`・`check_post_ddl_triggers` を通るためトリガ判定を素通りしない。`dropped` の Tx での重ね見の入口（`enter_for_prepared`）は文の字句を見られないので、非表の関係のキーを常に走査する（安全側）。消えた表・ビューへの参照は Parse・Bind・Describe・Execute のいずれでも `42P01`。
  - **解消済み（Describe と Execute の食い違い。#3717）**: DDL 済みの Tx で `MERGE`・`UPDATE ... FROM`・`DELETE ... USING`・データ変更 CTE を Describe しても、Execute と同じ `check_post_ddl_statement` で固定文言の `0A000` にする。受理は #3691（データ変更 CTE の簡易クエリは #3967 で受理。`UPDATE ... FROM` の簡易クエリは #3718 で受理し、Describe は `check_simple_query_only_after_ddl` で閉じたまま。受け皿は #3697）。
  - **エラーの scrub**: 拡張クエリの公開入口（Parse・Bind・再検査・同一性の取得）は、返すエラーを解決テナントで scrub してから返す（`scrub_for_session`。内部キー `#<id>.<name>` を `<schema>.<name>` へ戻す。二重に scrub しても結果は変わらない）。Describe・Execute・refresh は従来から出口で scrub する。
  - **PG17 との差**: `ALTER COLUMN TYPE` で `$n` の推論型が変わる形・列が消えて推論型が `Text` へ倒れる INSERT は PG17 なら透過に再計画する（または `42703`）が、本実装は再 Parse の照合で拒否する（fail-closed。消えた列は #3824 で PG17 と同じ `42703`・`42804` に揃えた。型の変わる `$n` の受理は #3823 で Parse 時の型の再解析へ広げた。残る `0A000` の受け皿は #3697。`sql3551_txn_extended_after_ddl.rs` が固定し、段ごとの現状は「#3745 の実装記録」の表にある）。Bind の後に DDL が入った portal を Execute の時点で再計画することもしない（PG17 も再計画せず、DDL の段で `55006`、`ROLLBACK TO` の後の Execute は `34000`。差は意図的。「#3822 の実装記録」）。PG17 の実機での挙動は「PG17 との差（Issue #3698）」節で実測し、位置・型・列の消え方・portal の形を #3815 で広げた（再計画しない形は `0A000`、PG17 は再計画または `42703`・`42804`・`42883`・`55006`・`34000`。形ごとの表は同節の「後続の記録（#3815）」）

### writer の取得

- 判定はすべて、カタログ・行・台帳・世代に何も書かないうちに行う
- DDL は最初の書き込み文と同じ入口 `SessionTransaction::ensure_writer_with(ctx, ..)` で writer を取る。待機の上限は `55P03`、`40001` の判定は 1a-3・1a-11 のとおり
- 判定の順序:
  1. READ ONLY の `25006`（既存の先行判定）
  2. `PARTITIONED` の `25001`
  3. 権限ゲートの 1 回目（`42501`）
  4. `ensure_writer_with`
  5. 権限の再判定と名前の判定（write txn 上）
  6. 書き込みと `note_ddl`

### 上限

- DDL も 1 文として `check_and_register_statement` で数える。文数の上限 `max_statements` に入り、超えたら `54000` で `Failed` にする。持続時間の上限 `max_duration` は `BEGIN` から数える（不変）
- 既存の行を処理する DDL（`CREATE INDEX` の構築・制約の追加時の既存行の検証・`ALTER COLUMN TYPE` の書き換え・CTAS）は、ループの中で期限を検査する。期限は文の期限と Tx の残り時間の小さい方とし、超えたらその DDL は `54000` で `Failed` にする。走査ループの検査点は #3314 で結線した（「#3314 の実装記録」）
- 1 commit あたりの足跡の上限（`MAX_FOOTPRINT_ELEMENTS_PER_COMMIT`）は従来どおり適用する。DDL はフラグで表すため要素数には数えない

### 破棄

- `ROLLBACK`・`25P02` からの `ROLLBACK`・接続断（drop）・期限切れの解放（`release_if_expired`）のいずれでも共有 write txn は abort される。redb 上のカタログ変更は残らない
- redb の外にある状態は、COMMIT 成功後に適用するフックとして `ActiveTxn` に積む（`mark_function_written` を一般化する形。abort の経路では捨てる）。主な対象は `function_generations`・セッションの UDF キャッシュ・一時カタログ・`search_path` の刻印・メモリ上の採番値。書き込み中（commit 前）に共有のインメモリ状態を変えるコードは置かない。子 Issue ごとに #1179 と同じ「commit 後の副作用の監査」を受入条件にする
- `ROLLBACK TO`: redb 上のカタログ表の作成・削除・行は #2879 の差分方式（`table_image`）で巻き戻る。`SHAPES` に無い型の表は `Unrestorable`（`0A000`）で fail-closed になる。savepoint 時点の commit 後フックの列とセッションのキャッシュも同じ時点へ戻す（#3317）
- 変更ログと PITR: 明示 Tx は 1 commit = 1 レコードで commit 時の最終内容を読む（change-log-pitr.md D4）ため、DDL と DML が同じ commit に混ざる。変更ログのオラクル試験とレプリカでの適用で検証する（#3313・#3318）

### #3313 の実装記録（表・索引の DDL）

- 実装の入口は `core/txn_ddl.rs`（`execute_in_active_txn_inner` の `CreateTable`・`DropTable`・`AlterTable`・
  `CreateIndex`・`DropIndex` の腕から呼ぶ）。明示 Tx と暗黙 Tx（WIRE-16。複数文メッセージ）が同じ入口を通るため、
  暗黙 Tx でも同じ DDL を受理し、後続の文が失敗すれば表・索引ごと巻き戻る
- 実行本体は autocommit と同じ本体へ共有 write txn を渡す。`catalog.rs` は `create_index_bound`・`drop_index` を
  「検証＋write txn 内本体」と autocommit のラッパーへ分け、共有 txn 版（`create_index_in_shared_txn`・
  `drop_index_in_shared_txn`・`create_table_in_shared_txn`・`drop_tables_in_shared_txn`・
  `alter_table_in_shared_txn`）が commit 記録（`note_ddl`）と表世代・索引カタログ世代の bump を本体の直後に行う。
  commit は Tx の COMMIT が 1 回だけ行う。`sql/ddl.rs` の `execute_*_in_txn` が名前の存在確認を write txn で
  確定する（V3）
- 判定順: READ ONLY（`25006`）→ DDL 権限（`42501`）→ 作成先の検査 → 未対応の形の `0A000`（writer を取る前・
  カタログを読む前）→ writer の取得（`55P03`・`40001`）→ DDL 本体。本体が失敗した Tx は復帰不可の `Failed`
  （`SessionTransaction::mark_ddl_started` が印を立て、`is_recoverable` を偽にする）
- Tx の DDL 状態（`TxnDdlState`）: `started`（読み取り源を常に writer にする。改訂 #3317: `ROLLBACK TO` の拒否と復帰不可の判定からは外した）、
  `removed`（DROP 済み）、`evict_sequences`（DROP TABLE・DROP COLUMN が道連れに削除した SEQUENCE の内部 ID）。
  採番器の現在値は commit 成功後にだけ捨てる。`ActiveTxn` と一緒に捨てるため ROLLBACK・失敗・期限切れでは何も
  実行されない。遅延 FK 検査は同じ Tx で DROP した表を対象から外す
- 受理する形: `CREATE TABLE`（列制約・PK・UNIQUE・CHECK・FK を含む。public）・`DROP TABLE [IF EXISTS] a, b
  [RESTRICT|CASCADE]`（永続表のみ）・`ALTER TABLE` の `ADD COLUMN`・`DROP COLUMN`・`ALTER COLUMN SET/DROP NOT NULL`・
  `SET/DROP DEFAULT` とそれらの複数アクション・`CREATE [UNIQUE] INDEX`（式・部分・GIN・HNSW の宣言）・`DROP INDEX`
- DDL 後の文（暫定の許可リスト。受け皿は #3533。#3311 の残り）: 受理するのは DDL・Tx 制御・`SET`/`SHOW`・`INSERT`
  （単一行・複数行・`ON CONFLICT`・`RETURNING`）・`INSERT ... SELECT`（#3548。内側が下の読み取りの許可形のとき）・
  `ON CONFLICT ON CONSTRAINT`（#3548）・ファイル形 `INSERT`（#3548）・`UPDATE`・`DELETE`（#3546。単一行・述語形・`RETURNING`）・`TRUNCATE`（#3546）・
  `SELECT`/集計/スキャン/JOIN/集合演算/定数 SELECT
  （`USING PLAN`・ルーチン呼び出し・ビュー展開を除く）・`EXPLAIN` 系と `COPY`（#3550。結線済みの形だけ。下の「#3550 の実装記録」）。
  後続の参照を結線していない形の DDL（`removed`）の後は DDL 以外を `0A000` にする（受け皿は #3533。`DROP TABLE`・`DROP INDEX` のうち結線済みの形は #3549 で受理）。
  それ以外（`DELETE ... USING`・`MERGE`・データ変更 CTE・ビュー経由の更新〔受け皿は #3533。実表だけの簡易クエリの `UPDATE ... FROM` は #3718 で受理〕、
  カーソル・`LOCK`・`DO`・`SET ROLE` など）は `0A000`。
  拡張クエリの Execute は、準備済み文の版の刻印が現在の Tx の版と一致する文を簡易クエリと同じ受理範囲で実行する
  （`execute_prepared_in_txn`。V7。Issue #3551）。刻印を持たない生の `ParsedSql`・版が食い違う portal・束縛ロールのセッションは、
  DDL・Tx 制御・`SET`/`SHOW` 以外を `0A000` にする（`execute_parsed_in_txn_unscrubbed` の安全弁。V7）。拡張クエリの `COPY` は
  Execute の入口（`arm_copy_target`）が Bind 時の版を照合し、一致する portal を簡易クエリと同じ範囲で受理する（#3723。
  #3550 では一律 `0A000` だった）。簡易クエリの `COPY` は `begin_copy_in_txn` が受理する。
- 確定済みカタログを読む解析の表スキーマの引き当て（`impl TableLookup for Storage`・INSERT の
  `InsertSchemaLookup`）は、Tx が変更した表（dirty）の write txn 上のスキーマを文の区間だけ重ねて見る
  （`sql::txn_overlay`。スレッドローカルの RAII。重ねるのは張った `Storage` だけで、一時表用の別 `Storage`
  には効かない）。実行本体は write txn を直接読む。確定済みカタログ側の権限（ACL）は重ねないため、
  束縛ロールのセッションが同じ Tx で作った表へ触れる経路は、#3724 で実測して固定した（「#3724 の実装記録」）。
  自分で DDL を積む形では、表を作れるのは所有者相当の主体だけで、簡易クエリは受理、拡張クエリは固定文言の `0A000`（#3696）。
  ACL の対象・DDL 権限の無い初期ロールは作成の段で `42501`。ACL の対象に同じ Tx の表を見せる経路は無く、
  セッションを分けた形でも `42P01` になる（当初の想定の `42501` ではない。成功する経路は無く、fail-closed のまま）
- 世代を鍵にするキャッシュ（V4）: write txn から読んだ内容をキャッシュへ載せない。DDL を積んだ Tx の読み取りは
  常に writer から読み、ROLLBACK 後の世代の再利用でも別セッションの検索へ漏れないことをテスト
  （`sql80_txn_table_ddl.rs`）で固定した
- `ROLLBACK TO`: 本 Issue では暫定で `0A000`（名前付き・PL/pgSQL の内部 savepoint の両方）、DDL 後の `SAVEPOINT` は
  巻き戻し不能として登録していた。改訂 #3317: 下の「#3317 の実装記録」で巻き戻せるようにした
- `ALTER TABLE` のうち Tx 内で今も拒否する形（何も適用しない。改訂 #3552: 制約の追加・削除・`RENAME`・`ALTER COLUMN TYPE` の単独形は受理に変えた。行セキュリティの切替の単独形は #3316 で受理している。下記の #3552 の実装記録）。根拠は `alter_table_in_txn_target`（`sql/ddl.rs`）が `None` を返す形と、`into_validated_alter_table`（`sql/allowlist.rs`）の拒否で、`mixed_forms_still_rejected_in_a_transaction`・`multi_action_alter_with_unsupported_members_is_rejected_by_kind` が固定する:
  - 単独形（`0A000`）: なし（`SET SCHEMA` は #4026、`ALTER COLUMN ... DROP EXPRESSION` は #3715 で受理）
  - 複数アクション（`0A000`）: 制約の追加・削除・行セキュリティの切替を含む形（Issue #4370 で型変更を含む形は受理に変えた。ただし SCHEMA 配下の表の Tx 内の複数アクションは型変更を広げず `0A000`。受け皿 #3533）
  - 複数アクション（`42601`。構文検証が拒否。自動コミットと同じ）: `RENAME TO`・`RENAME COLUMN`・`SET SCHEMA` と他のアクションの混在（`SET SCHEMA` の単独形は受理）
  - `ALTER TABLE` 以外の形（`CREATE TABLE ... AS`・SCHEMA 配下の対象・一時表の DDL など）の受理状況は、「明示トランザクション内の DDL の方式」節の表を正とする（本節では重ねて列挙しない。既存行を処理する DDL の期限の検査点は #3314 で結線した）
- 変更ログのオラクル試験: `FANDHE_CHANGE_LOG_ORACLE=1`（`--all-features`）で `sql_t40_up`・`sql_named`・`table_rls`・
  `sql_t01_39` を流して緑（DDL と DML が混ざる commit を含む）。`make change-log-oracle` の全体（2 段）は未検証

### #3552 の実装記録（ALTER TABLE の制約・改名・型変更）

- `ALTER TABLE` の `ADD CONSTRAINT`（UNIQUE・PRIMARY KEY・CHECK・FOREIGN KEY）・`DROP CONSTRAINT`・`RENAME COLUMN`・`RENAME TO`・`ALTER COLUMN TYPE` の単独形を、明示・暗黙 Tx で受理する。`catalog.rs` の各本体を begin・commit・世代 bump を含まない `*_in_txn` へ切り出し、自動コミット側が同じ本体を呼ぶ（第 2 の実装を作らない）
- 複数アクションの子: 共有 write txn（明示・暗黙 Tx）の許可リスト（`multi_action_child_in_txn`）は ADD/DROP COLUMN・SET/DROP NOT NULL・SET/DROP DEFAULT に限り、`DROP EXPRESSION`・制約の追加・削除・型変更を含むと `0A000`（何も適用しない）。`RENAME TO`・`RENAME COLUMN` と他のアクションの混在は、自動コミットと共有 Tx の両方で、構文検証（`into_validated_alter_table`）が `42601` で拒否する。制約の追加・削除・型変更との混在は、自動コミットも `0A000`。自動コミットは `DROP EXPRESSION` を複数アクションの子として受理する（本体は `apply_alter_action_in_txn`）。実行して確認し、`multi_action_alter_with_unsupported_members_is_rejected_by_kind`・`multi_action_with_drop_expression_differs_between_shared_txn_and_autocommit` で固定
- 既存行の走査・書き換えのループは `interrupt::check_reason` で Tx の期限・切断を検査し、超えたら fail-closed で失敗させる
- `RENAME TO`・`RENAME COLUMN` の後は同じ Tx の後続の読み取り・DML などの非 DDL 文を `0A000` で拒否する（古い ACL のまま読む fail-open の防止。受け皿は #3693。`DROP CONSTRAINT` は #3740 で受理へ変更）。許可するのは、トランザクション制御（`COMMIT`・`ROLLBACK`・`SAVEPOINT` 系）・`SET TRANSACTION`・セッション変数の `SET`／`SHOW`・表・索引などの DDL（`check_post_ddl_statement`）
- 中断確認: 改名・型変更・制約 DDL の件数に比例するループ（カタログ・台帳・ジョブ・ビュー依存・FK・索引・ポリシー・トリガ・ACL・所有者・SEQUENCE の走査と書き戻し）は、間引き付きの確認（`check_reason_at`。期限と切断の両方を見る）を持つ。段の境目と最終確認は間引きなしの即時確認（`check_now_at`。期限と切断の両方）で、最終確認は中断できる処理の最後に置く。文の原子性と中断の原則: 中断できる処理（redb への書き込み・走査・表世代の更新）と、取り消せない処理（commit_log のフレームへの DDL 印の追加。上限超過の印を含む）を分ける。取り消せない処理は、中断できる処理と最終の即時確認がすべて終わった後に 1 回で一括適用し、適用中は中断しない。中断した文はフレームを一切変えない（中断の後に `rollback_footprint_to` で戻す設計は採らない。確定した文の印と上限超過は、後から `ROLLBACK TO` が savepoint 時点へ戻す。#3709）。経路ごとの順序: (1) 共有 write txn の制約の追加・削除・列追加などは、本体の後に合流点 `alter_table_in_shared_txn` が、表世代の更新、最終確認 `ddl_final`、対象表の DDL 印の順で行う（自動コミットは `confirm_ddl_then_note` が同じ順）。(2) 表改名・列改名・型変更・SET SCHEMA の共有本体（`rename_table_key_in_txn`・`alter_table_rename_column_in_txn`・`alter_column_type_in_txn`）は、最終確認も DDL 印の記録も持たず、DDL 印の候補（表名の一覧）を返すだけにした。最終確認 `ddl_final` と一括適用（`confirm_ddl_records_then_note` → `apply_ddl_records`）は、入口ごとに最後の書き込みの後で 1 回だけ置く。入口は、列改名・型変更が `finish_alter_with_notes`（対象表の世代更新、最終確認、一括適用。自動コミットの入口と共有 Tx の合流点 `alter_table_in_shared_txn_with_notes` が呼ぶ）、表改名が `alter_table_rename`（自動コミット）・`alter_table_rename_in_txn`（共有 Tx）、SET SCHEMA が `alter_table_set_schema_in_txn`（自動コミットの `alter_table_set_schema` と、Tx 内の `execute_set_schema_in_txn` の両方が呼ぶ）。共有本体の中に最終確認を置かない理由は、本体の呼び出し元が本体の後にも書き込みを続け得るため（SET SCHEMA は表改名の本体の後に、索引宣言・GIN の物理テーブル・所有 SEQUENCE・`DEFAULT nextval` の参照名を付け替える）。段の境目の確認は中断するだけで DDL 印を足さないため本体に残す。依存の数・カタログ全体に比例するループ（FK の参照元・SET SCHEMA の索引宣言と所有 SEQUENCE と他表の DEFAULT・台帳とジョブの書き戻しを含む）は、収集側だけでなく後続の反復・書き戻しの側にも確認点を持つ。表の列数・制約数・索引の列数で抑えられるループと、定数のバッチで抑えられるループだけが、確認点を持たない。最終確認の後に残るのは DDL 印の一括適用だけで、適用中は中断しない。`DROP COLUMN` と `DROP SEQUENCE` は Issue #3647 で同じ構造にそろえた（次の項目）。固定テスト: `crates/engine/src/catalog/rename_interrupt_tests.rs`（`install_fire_at_nth_check` が、間引き付きと即時の確認の両方を通過回数に数えて、確認点を 1 つずつ発火させる）
- 中断確認（DROP COLUMN・DROP SEQUENCE。Issue #3647）: 上の構造に `ALTER TABLE ... DROP COLUMN` と `DROP SEQUENCE` をそろえた（SQL-80・TABLE-19・TABLE-24 のポインタ）。依存・状態行・ACL・索引宣言の走査に間引き付きの確認点を置き、`DROP SEQUENCE` は最後の書き込み（ACL の削除）の後に `drop_sequence_final`（即時）を 1 回だけ置く。`DROP COLUMN` の最終確認は従来の `ddl_final`。共有本体は入口ごとの opt-in で、`DROP TABLE`・`DROP SCHEMA CASCADE`・matview の削除・`ALTER SEQUENCE RENAME` は、本体の途中で DDL 印を足す（または本体の後にも書き込みを続ける）ため、#3647 の時点では中断しない版のまま使い、新しい確認点を通らなかった（Issue #3707 で、共有 write txn の入口を DDL 印の候補を返す構造に直して確認点を足した。後述の「#3707 の実装記録」）。`map_sequence_error` に `Interrupted` の腕を足し、自動コミットの SEQUENCE DDL の中断を `57014` にした（従来は `XX000` に落ちていた）。`remove_relation_revisions_in_txn` は `DROP TABLE` からしか呼ばれず、`DROP TABLE` がループの中で DDL 印を先に足すため対象にしていない。固定テスト: `crates/engine/src/catalog/drop_interrupt_tests.rs`
- 中断確認（`ReadSource::open_table` の物理表の列挙。Issue #3708 の判断。SQL-80 のポインタ）: `impl ReadSource for redb::WriteTransaction` の存在確認 `write_txn_table_exists`（`storage/read_source.rs`）には**確認点を足さない**と判断した。理由は 3 つ。(1) redb 4.2.0 の `WriteTransaction::list_tables` は表名の木を全件読んで `Vec<String>` を作ってから返すため、反復側へ確認点を置いても中断できるのは比較の部分だけで、主なコストは中断できない（`table_listing` の `site` 付きの列挙も同じ限界を持つ。挙動は変えず、この注記に留める）。(2) `ReadSource::open_table` のエラー型 `redb::TableError` に中断を表す値が無い。`TableDoesNotExist` へ偽装すると呼び出し側が「無い」と読んで続行するため fail-open になり、trait の型を変えると約 190 の境界へ波及する。(3) この実装は DML・COMMIT・トリガ本体（`TriggerReadSource` が委譲）・Tx 内の読み取りで共有され、取り消せない処理（DDL 印・commit の準備）の後ろにも呼ばれうる。確認点を足すと「確認点を取り消せない処理より後ろに置かない」原則に反し、間引きカウンタ（thread-local）の位置も DML でずれる。production コードを変えないため、DML・COMMIT の経路の挙動と性能は構造的に不変。中断できる入口は trait の外で opt-in とし、`table_listing::redb_table_exists(.., Some(site))`（または呼び出しのローカルな `TableExistenceCache`）で存在を確かめて `open_existing_table_read_only` で開く（前例は `get_enum_type_in_shared_txn`・改名の `table_listing_rename`）。書き込みを挟むループでは存在キャッシュを使わない。redb の公開 API に、書き込み txn 上で作らずに存在を点検索する手段は無く、依存の変更が要るため扱わない。固定テスト: `crates/engine/src/storage/read_source.rs` の `write_txn_open_table_has_no_interrupt_checkpoint`（期限切れのプローブ・切断の poll が入っていても `open_table` は成功し、poll も確認点の通過記録も無く、1 回の呼び出しの `list_tables` は 1 回で、無い表を作らない）。
- SQLSTATE は自動コミットと同じ写像（23505・23514・23503・22P02・42P07・42701・42704・42703）。テスト: `crates/engine/tests/sql_t40_up/sql3552_txn_alter_constraints.rs`。PostgreSQL 17 実機との突き合わせは「PG17 との差（Issue #3698）」節で実施した（一致）（既知の PG の SQLSTATE との一致を根拠とした）

### #3314 の実装記録（上限・`25001`・可視性の固定）

ポインタ: SQL-80・SQL-31・SQL-23・SQL-52・TABLE-22・TABLE-36・TABLE-44・TASK-349（関連: SQL-32・SQL-71）。

- **Tx の持続時間の期限を走査 DDL へ結線**（この結線は、全部の文に共通の仕組みへ置き換えた。「占有を持ち続けられる時間」節。
  Issue #4661）: `execute_table_ddl_in_txn` の先頭で `DeadlineScope::install` により
  `SessionTransaction::duration_deadline`（`started_at + max_duration`。加算があふれたら、当時は `54000`、今は上限なし）を張る。writer の待機
  （`effective_lock_wait`）と、下記の走査ループの確認点が、`statement_timeout` の期限との早い方で打ち切る。
  打ち切りが `StatementTimeout` で、かつ Tx の持続時間を過ぎていれば、`fail_duration_exceeded` が復帰不可の `Failed`
  にして `54000` を返す（文の開始時点の上限超過と同じ契約）。過ぎていなければ `57014`。
- **確認点**（commit より前。`CatalogError::Interrupted` で返し、表層で `QueryCanceled` へ写す。文言は固定で名前・件数を含めない）:
  一意制約の重複走査・`SET NOT NULL` の NULL 検査・部分索引と式索引の既存行検証・式/部分 UNIQUE の重複走査・
  GIN の初回構築・生成列の `ADD COLUMN` の全行計算・実体化ビューの一意索引の実体走査。
  これに伴い、行のある表で `0A000` にしていた走査 DDL のゲート（`reject_scan_ddl_on_nonempty_table`）を撤去した。
- **autocommit への副作用**: 同じ本体を通る autocommit の走査 DDL も `statement_timeout`・切断検出で中断できるようになった。
  確認点は commit より前なので副作用は残らず、1 文の DDL の原子性は保たれる。
- **`25001` の判定順**: 拡張クエリの Execute で、DDL 後の分割実行（`PARTITIONED` 付き `UPDATE`/`DELETE`・`CANCEL PARTITIONED DML`）は
  `check_extended_execute_after_ddl` を素通りさせ、`execute_parsed_in_txn_inner` の `25001` に先に到達させる（従来は `0A000` が先だった）。
- **固定したテスト（変更なしで成り立っていた性質）**: 他セッションからの COMMIT 前の表は、一度も作られていない名前と
  エラーの種類・文言が一致する（同じテナント・別テナント）。別セッションの DDL は名前にかかわらず writer の待機で `55P03`。
  読んだ表への他セッションの commit の後の DDL は `40001` で、DDL の印は立たず何も残らない（読んでいない表では `40001` にならない）。
  DDL も文数の上限に数えられ、暗黙 Tx（複数文メッセージ）でも超過でメッセージ全体が残らない。
- **追跡の結果（DDL 後の文の結線）**: `UPDATE`・`DELETE` の実行本体は `WriteTarget::InTxn` を受け取るが、表スキーマを
  確定済みカタログ（`Storage::get_table_schema`）から取って束縛する経路があり、同じ Tx で作った表・追加した列を解決できない。
  索引カタログ・一意の強制・FK・生成列・世代キャッシュについても write txn を読むことを示せていない。規則（束縛と実行の両方が
  write txn を読むことを追跡で示せた種類だけを許可リストへ入れる）に従い、`UPDATE`・`DELETE`・`TRUNCATE`・`INSERT ... SELECT`・
  `ON CONFLICT ON CONSTRAINT`・DROP 後の参照・`EXPLAIN`・`USING PLAN`・拡張クエリの Execute（`25001` の順序を除く）は `0A000` のまま残し、
  受け皿は #3533（#3311 の残り）とした。`UPDATE`・`DELETE`・`TRUNCATE` は #3546 で、`INSERT ... SELECT`・`ON CONFLICT ON CONSTRAINT`・
  ファイル形 `INSERT` は #3548 で結線した（下の「#3546 の実装記録」「#3548 の実装記録」）。
- **権限の再判定（V2）**: 表・索引の DDL の権限ゲート（`require_ddl`）はセッションの主体だけで決まりカタログを読まないため、
  write txn 上で再判定する意味がない。カタログに依存する `require_creation_target`（SCHEMA の権限）は、SCHEMA 配下の DDL を `0A000` のまま
  残すため結線していなかった。SCHEMA 配下の `CREATE TABLE` は #3607 で、writer を取った後に write txn 上で再判定する形で結線した（「#3607 の実装記録」）。束縛ロールの DDL 後の DML の権限は、DML を結線した時点で検証済み（#3724 の実装記録）。
- 単独のテストバイナリ `tests/sql80_txn_ddl_deadline.rs`（時間依存のため束ねない）。走査 DDL は中断確認点（poll）の回数で位置を決め、その位置で Tx の期限が過ぎるまで待つ形で、1 回の実測時間に頼らない（#3756）。

### #3317 の実装記録（`ROLLBACK TO`・失敗からの復帰・接続断）

- 水位: `WriteMarks`（`sql/savepoint.rs`）に DDL 状態の水位（`ddl_started`・`ddl_removed`・`ddl_evict_len`）を足し、
  `SAVEPOINT` 時点で複製、`ROLLBACK TO`（`restore_at`）が redb の復元・差分の再適用・世代の突き合わせがすべて成功した
  後にだけ戻す（失敗した経路ではメモリ上の状態を変えない）。`evict_sequences` は追記専用の列なので長さで切り詰める。
  これを戻さないと、取り消した `DROP TABLE` が所有していた生きている SEQUENCE の現在値を COMMIT 後に捨て、採番が
  重複する
- DDL 後の `SAVEPOINT`: 行と同じ差分方式（`table_image`）で捕捉する。`restore_at` の DDL ゲートと `plan_savepoint` の
  DDL ゲートを外した。差分を取れない場合（未知の型・multimap・上限超過・期限超過）は従来どおり `Unrestorable`
  （`ROLLBACK TO` は `0A000`）
- 失敗からの復帰: `is_recoverable` から DDL の条件を外した。失敗した DDL は、それより前の savepoint への
  `ROLLBACK TO` でだけ取り消せる（差分は redb の実内容から取るため部分的な書き込みも時点へ戻る）。savepoint が無ければ
  従来どおり復帰不可。`XX000`・`40001`・上限超過は従来どおり復帰不可
- PL/pgSQL・`DO` の内部 savepoint: DDL 後は `pl_rollback_to` が `0A000`（設計 D6。対応しない）
- 戻さないもの: 採番状態（非トランザクショナル。commit 記録の足跡・変更ログのキー・上限超過は #3622・#3709 で戻すようにした。末尾の節）。`function_scopes` は暗黙 Tx 専用で savepoint と交わらないが、明示 Tx の関数 DDL を入れる
  #3316 で同じ水位方式へ含める必要がある（申し送り。#3316 の判断: 戻さなくても余分な世代 bump になるだけで安全。
  「#3316 の実装記録」の S8）
- 破棄: `25P02` からの `ROLLBACK`・drop（接続断）は既存の abort 経路で成立し、テストで固定した
- テスト: `sql80_txn_ddl_savepoint.rs`（engine）、`sql80_txn_table_ddl.rs`（wire。文末 `;` の psql 形・失敗からの復帰・
  ソケット切断）

### #3315 の実装記録（VIEW・SEQUENCE・SCHEMA・型の DDL）

- 入口: `core/txn_ddl_objects.rs`（`execute_table_ddl_in_txn_inner` から委ねる。Tx の持続時間の期限を共有する）。実行本体は
  autocommit と同じ `sql::ddl` の `*_in_txn`。`catalog` 側は `create_enum_type`・`drop_enum_type`・`drop_view_with_behavior`・
  `alter_sequence`・`rename_sequence`・SCHEMA の作成・削除・改名を、write txn 内本体（begin・commit を含まない）と
  autocommit のラッパーに分けた。判定順は #3313 と同じ（READ ONLY → DDL 権限 → 作成先 → 未対応の形の `0A000` →
  writer 取得 → 作成先の再判定 → 本体）
- 受理した形: `CREATE VIEW`・`DROP VIEW [IF EXISTS] [RESTRICT|CASCADE]`、`CREATE`／`DROP SEQUENCE`・`ALTER SEQUENCE`
  （`RESTART` なし。`RESTART` は #3554 で追加）・`RENAME TO`、要素なしの `CREATE SCHEMA`・`DROP SCHEMA`（`CASCADE` なし。要素つき・`CASCADE` は #3554 で追加）・`ALTER SCHEMA ... RENAME TO`、
  `CREATE TYPE ... AS ENUM`・`DROP TYPE`。`IF [NOT] EXISTS` で何も書かない場合は DDL の印を巻き戻す。末尾 `;` と暗黙 Tx
  （複数文メッセージ）でも同じ規則
- **SEQUENCE の内部 ID の再利用対策**: 内部 ID のカウンタは redb の txn と一緒に ROLLBACK で巻き戻るが、採番器の
  カーソルは巻き戻らない。このため明示 Tx で作った SEQUENCE を採番して ROLLBACK すると、同じ ID を払い出された別の
  SEQUENCE が古い現在値を引き継ぐ。`create_sequence_in_txn_evicting` が ID を払い出した直後にその ID のカーソルを全テナント
  分捨てる。払い出した ID は確定済みのどの SEQUENCE にも割り当てられておらず、writer 保持中は並行して使う者もいないため、
  捨てるのは孤児だけである。「commit 前に共有メモリを変えない」原則の例外で、再利用は必ずこの払い出しを通るため中断の
  各経路（ROLLBACK・`ROLLBACK TO`・接続断・期限切れ・commit 失敗）を個別に塞ぐ必要がない（起動時の移行だけは
  カーソルが無いため従来の関数を使う）。以前の「内部 ID は再利用しない」という記述はこの意味に改める
- 採番状態は非トランザクション: ROLLBACK しても採番済みの値は戻らず、`DROP SEQUENCE` の採番器の破棄は commit 成功後に
  `evict_sequences` で行う。`DROP`・`ALTER`・RENAME の後の読み取り・INSERT は、確定済みカタログの古い定義・名前を
  引かないよう `removed` で拒否する
- **SCHEMA の DDL の後の文**: 後続文の `search_path` の解決と作成先の選択は確定済みカタログを読むため、SCHEMA を
  作成・削除・改名した後は SCHEMA の DDL・`SET`/`SHOW` 以外を `0A000` にする（`TxnDdlState` の 2 つの印 `schema_added`・`schema_reshaped` の和。#3726。`ROLLBACK TO` でも
  戻さない安全側の印）。SCHEMA の内部 ID も ROLLBACK で再利用されうるが、SCHEMA 配下の関係は未結線で、SCHEMA の DDL
  の後は他の文を拒否するため、SCHEMA ID を鍵にするメモリ上のキャッシュは Tx 内で埋まらない
- VIEW: 列別名・`WITH CHECK OPTION` の事前検査は確定済みカタログを読むため、DDL を積む前の Tx（writer 保持中で
  write txn の起点と一致する）でだけ受理し、積んだ後は `0A000`。本文の参照先・名前衝突・件数上限は write txn 内の
  本体が判定する。同じ Tx で作った VIEW を読むと確定済みカタログに無いため `42P01`（fail-closed）
- 型: 同じ Tx で作った ENUM 型を使う `CREATE TABLE` は Issue #3547 で受理する（列型の解決を共有 write txn から行う。
  同じ Tx で `DROP TYPE` した型は、利用可能な型が解決されなければ `42704`（`search_path` の後順位の SCHEMA に同名の型が残るときは、そちらへ解決され public 表からのスキーマ境界をまたぐ依存として `42501`）、依存列があれば `2BP01`）。同じ Tx の型を使う `ALTER TABLE ... ADD COLUMN` も
  Issue #3621 で受理する（型名の解決を共有 write txn から行い、同じ Tx で `DROP TYPE` した型は `42704`。
  未修飾名の読み取り源は `CREATE TABLE` と同じ。`ALTER COLUMN TYPE` の型名も Issue #3714 で write txn から解決する）
- 権限の再判定（V2）: 作成先の権限（`require_creation_target`）は writer 取得の前後で判定し、SCHEMA の所有者ゲートは本体の
  中で write txn 上に判定する。ACL・ロールの Tx 内 DDL（#3316）が入るときは、確定済み側ではなく write txn 側で判定し直す
- 未対応として `0A000` を維持（受け皿は #3533。#3311 の残り）: SCHEMA 配下の型の改名（SCHEMA 配下の `ALTER SEQUENCE` は Issue #4022、`CREATE VIEW`・`DROP VIEW` は Issue #4020、`CREATE SEQUENCE`・`DROP SEQUENCE` は Issue #4021 で受理。`CREATE MATERIALIZED VIEW` は Issue #3555 で受理。マテビューへの索引は受理で、`REFRESH`・`DROP` は #3703 で受理した）
  （内部キー `#<id>.…`）、`ALTER TABLE ... SET SCHEMA`（要素つき `CREATE SCHEMA`・`DROP SCHEMA ... CASCADE`・`CREATE OR REPLACE VIEW`・
  `ALTER SEQUENCE ... RESTART` は #3554 で受理した。「#3554 の実装記録」）。PL/pgSQL・`DO` の中の DDL は設計 D6 のとおり
  対応しない
- テスト: engine の `sql80_txn_object_ddl.rs`（COMMIT・ROLLBACK・`ROLLBACK TO`・内部 ID の再利用・権限・READ ONLY・拒否の形）、
  wire の `sql80_txn_object_ddl.rs`（psql 形・切断・暗黙 Tx）。拒否を固定していた既存テストは新しい挙動へ更新した

### #3554 の実装記録（`CREATE OR REPLACE VIEW`・`ALTER SEQUENCE ... RESTART`・要素つき `CREATE SCHEMA`・`DROP SCHEMA ... CASCADE`）

ポインタ: SQL-80・SQL-31・TABLE-24・TABLE-27・TABLE-41・TABLE-42・TASK-349。親 #3533 の F5（MATERIALIZED VIEW 以外）。
依存・unsafe・CI 構成の変更なし。本体は autocommit と共有し（第 2 の実装を作らない）、commit は Tx の COMMIT が 1 回だけ行う。

- **`CREATE OR REPLACE VIEW`**: DDL を積む前に限って受理する。互換性検査（旧・新の出力列の Describe）は確定済みカタログしか読めず、
  積んだ後は write txn と食い違いうるため、writer を取る前・カタログを読む前に `0A000`（列別名つき `CREATE VIEW` と同じ理由。受け皿 #3533 F7）。
  writer 保持中で DDL 前なら確定済みカタログは write txn の起点と一致する。検査の計画は `EngineCore::plan_replace_view`
  （autocommit の再試行ループと共有）、置換本体は `Storage::create_or_replace_view_in_txn`（旧定義の CAS・指紋・新本文の検証・
  依存ビューの再検証。前処理は `prepare_replace_view`）。判定順は autocommit と同じ（循環 `42P17` → 列の互換 `42P16`）。
  Tx 内で CAS が食い違うことは writer の保持と「DDL 前」の条件で起こらず、起きたら再試行せず `XX000`（fail-closed）。
  DDL の印は、既存を置換したとき `removed`（同じ名前のまま定義が入れ替わるため後続の読み取り・INSERT を拒否）、新規作成のとき `CREATE VIEW` と同じ
- **`ALTER SEQUENCE ... RESTART`**: カタログ（定義の `restart_value` と全テナント分の状態行の削除）だけを Tx に積む。メモリ上の採番器の
  現在値は、`TxnDdlState::restart_sequences` に ID を積み、COMMIT 成功の直後・writer permit の保持中に `evict` する（`commit_active` が
  `commit_and_finish` の post-commit で実行。autocommit の `Storage::alter_sequence` と同じ順序）。既存の `evict_sequences`（`evict_dropped`。
  permit 解放後・generation も消す）は DROP 用で、RESTART には流用しない（permit 解放後の窓で他セッションが古い現在値から払い出しうる・
  RESTART で残すべき currval の generation まで消えるため）。ROLLBACK・失敗・接続断では何もしない（メモリの現在値は非 transactional に
  残る。PostgreSQL と同じく RESTART は transactional、`nextval` は非 transactional）。`ROLLBACK TO` は `WriteMarks::ddl_restart_len` で列を切り詰める。
  同じ Tx で RESTART した後の `ALTER SEQUENCE`（RESTART なしのオプション変更）は、その ID の現在値を write txn の状態（Tx カーソル、無ければ状態行）だけから読む
  （メモリに残る古い現在値で範囲を誤検査しない）。RESTART の後の `nextval`・`setval`・`INSERT ... DEFAULT nextval` は #3554 の時点では `removed` の門で
  `0A000` だったが、#3702 で受理に変えた（下記「#3702 の実装記録」。この段落の `restart_sequences` の列は #3702 で write txn の frame へ移した）
- **要素つき `CREATE SCHEMA`**: DDL を積む前に限って受理する。要素の名前解決（他の SCHEMA・`search_path`・`public` 修飾）は確定済みカタログを
  読むため、DDL 後（先行する `CREATE SCHEMA` を含む）は writer を取る前に `0A000`（受け皿 #3533 F2）。`execute_create_schema_with_elements` を
  「権限・所有者・名前解決の準備」と「write txn 内本体（`create_schema_with_elements_in_txn`）」に分け、Tx 版は所有者を共有 write txn 上で解決し
  （同じ Tx の `CREATE ROLE` を反映）、作成した表の世代 bump も同じ txn で行う。SCHEMA 配下の関係の単独 DDL（F2）は `0A000` のまま。要素つきを受理しても
  危険でない理由: 名前の解決を 1 文の中で要素の実行器が自前で閉じて行い、作成後は `schema_changed` の門で後続文を SCHEMA の DDL・Tx 制御・`SET`/`SHOW` に絞る
- **`DROP SCHEMA ... CASCADE`**: `drop_schema_cascade_gated` を write txn 内本体 `drop_schema_cascade_gated_in_txn`（列挙・依存の閉包・削除。commit 後の副作用を含まない）と
  autocommit の包みに分けた。Tx の腕は commit 後の副作用を印として積む（配下 SEQUENCE の `evict_dropped` は `evict_sequences`、UDF カタログの世代は `mark_function_written`）。
  配下または依存の閉包に matview があるときは、所有者・権限の検査（`42501`）の後・最初の書き込みの前に何も書かずに `0A000`（#3555 のオーナー決定「Tx 内の
  matview の DROP は受理しない」を保つ。autocommit は従来どおり消す）。SCHEMA は `(tenant_id, name)` だけで引き、他テナントの同名は不在と同じ `3F000`
- **V4（キャッシュ）**: write txn から読んだ内容を世代キャッシュへ載せない。互換性検査と名前解決は確定済みカタログだけを読み、in-txn 本体は世代キャッシュを lookup も insert もしない
- **未対応として `0A000` を維持**: DDL を積んだ後の `CREATE OR REPLACE VIEW`・要素つき `CREATE SCHEMA`（#3533）、SCHEMA 配下の関係の DDL（#3533）、
  （matview を含む SCHEMA の `DROP SCHEMA ... CASCADE` は #3703 で受理した。RESTART の後の `nextval`・`setval` は #3702 で受理した）
- **public SEQUENCE の RESTART は全テナントの状態行を消す**（autocommit の既存の決定。`sequence-namespace-and-ledger.md` §9.2。Tx 内でも同じ。ROLLBACK では全テナントが不変）。人の確認事項として残す
- **PostgreSQL 17 との照合**: 実機で照合した形は `CREATE OR REPLACE VIEW` の列の削除（`42P16`）に限る。`ALTER SEQUENCE` の transactional と `nextval` の非 transactional、自己参照の `42P17` は未照合（`SELECT nextval(...)` の単独形は #3798 で受理済み。`serial_identity.scn`・`isolated_forms.scn` の再照合で PG17 と一致）。結果は「PG17 との差（Issue #3698）」節。根拠は PostgreSQL 17 の既知の挙動（`ALTER SEQUENCE` は transactional で `nextval` は非 transactional、
  `CREATE OR REPLACE VIEW` の列の削除・型変更・改名は `42P16`、自己参照は `42P17`）。
- **#3551 との統合（拡張クエリ）**: 4 つの形はいずれも `mark_ddl_started` を通り、`restore_ddl_started`（no-op の `DROP SCHEMA IF EXISTS` を含む）
  と `ROLLBACK TO` の復元でも `TxnCatalogView` の `view_epoch` は進むだけで戻らない。DDL の前に Parse した準備済み文は版の不一致で再 Parse され、
  結果は `0A000`（置換・RESTART・`schema_changed` の門）か `42P01`（`DROP SCHEMA CASCADE` で消えた表。PG17 の実測は `42P01`（`3F000` ではない。本実装の `0A000` との差は「PG17 との差（Issue #3698）」節））になる。固定するテストは `sql3554_txn_extended_after_object_ddl.rs`。
- **同じ Tx で作った関数**: `CREATE FUNCTION` は `has_ddl` を立てないが、確定済みカタログを読む検査（`CREATE OR REPLACE VIEW`・要素つき `CREATE SCHEMA`・
  列別名つき `CREATE VIEW`）の前提を壊すため、`has_function_ddl` でも `0A000` にする（受け皿 #3533）。
- テスト: engine の `sql3554_txn_object_ddl_forms.rs`（4 つの形の COMMIT・ROLLBACK・`ROLLBACK TO`・再オープン・`42P16`・`42P17`・DDL 後の拒否・3 テナントの越境）、
  既存の拒否固定（`sql80_txn_object_ddl.rs`・`table27_schema_ddl.rs`・`table27_schema_elements.rs`・`table24_alter_sequence.rs`・`table41_view_or_replace.rs`）を受理の固定へ更新、
  wire の `sql80_txn_object_ddl.rs`（コマンドタグ・暗黙 Tx の原子性）。`table_generation_bump_coverage.rs` の commit 位置を追随

### #3316 の実装記録（関数・ポリシー・権限・ロール・トリガ）

ポインタ: SQL-80・SQL-31・SQL-23・SQL-52・TABLE-22・TABLE-36・TABLE-44・TASK-349。

- **入口**: `core/txn_security_ddl.rs`（`execute_in_active_txn_inner` の関数・ポリシー・権限・所有者・ロール・トリガの腕と、
  `core/txn_ddl.rs` の `ALTER TABLE ... ROW LEVEL SECURITY` の腕から呼ぶ）。明示 Tx と暗黙 Tx が同じ入口を通る。実行本体は
  autocommit と同じ `sql/*_ddl.rs` の `execute_*_in`（書き込み先 `Option<&WriteTransaction>` を受ける。`None` が autocommit）で、
  第 2 の実行器は作らない。Tx の持続時間の期限（`DeadlineScope`）と `54000` の扱いは表・索引の DDL と同じ。
- **本体の分割（D1）**: `catalog/txn_target.rs` の `Storage::run_catalog_write(target, body)` が「自前の write txn を開いて
  変更があれば commit」と「共有 write txn へ相乗り（commit も abort もしない）」を 1 つの本体で表す。ポリシー・行セキュリティ・
  トリガ・ACL・既定権限・所有者・ロール・メンバーシップ・関数の削除の各本体は 1 回の write txn で完結していたため（D3 に当たる
  ものは無かった）、`*_in` 版へ移した。autocommit の判定順・エラー・no-op で commit しない挙動は変えない。表世代の bump と
  `note_ddl` は本体が共有 txn の上で行う。関数の世代だけは commit 後に回す（autocommit は呼び出し側が commit 後に進め、Tx は
  `mark_function_written` が COMMIT 成功後に進める）。
- **判定順**: READ ONLY（`25006`）→ 権限ゲート（`42501`。autocommit の腕と同じ位置・順。writer を取る前）→ 未対応の形の
  `0A000`（一時表への `OWNER TO`・共有 public 表への `CREATE TRIGGER`〔本体の判定〕）→ writer の取得（`55P03`・`40001`）→
  DDL を積んだ印 → 本体。付与者の権限（grant option）・所有者・依存の判定は本体が write txn の上で行うため、writer を取った後の
  再判定は構造的に満たされる（`BEGIN` の後に他セッションが commit した変更も見る）。セッションだけで決まるゲートは
  カタログを読まないので再判定の意味が無い（V2）。no-op（`IF EXISTS` の skip・所有者が変わらない・状態が変わらない行セキュリティ）は
  印を巻き戻す。
- **後続文の制限（P0。暫定。受け皿は #3533。#3311 の残り）**: ポリシー・行セキュリティ・GRANT/REVOKE・既定権限・所有者・ロール・トリガ・
  `DROP FUNCTION` を積んだ Tx は `TxnDdlState::guarded`（種別の集合。「#3727 の実装記録」）に種別を足し（`started` も立つ）、`check_post_ddl_statement` が DDL・Tx 制御・
  セッション変数の `SET`/`SHOW` 以外を固定文言の `0A000` にする。権限判定・ポリシー適用・トリガの発火・関数の解決は確定済みの
  カタログを読むため、同じ Tx で変えた内容を見ずに通す fail-open を作らない（SELECT・INSERT・`SET ROLE`・ルーチン呼び出し・
  カーソル・`EXPLAIN`・`COPY` などは `0A000`）。文言は文の種類だけで名前・存在を含まない。`CREATE [OR REPLACE] FUNCTION` は従来
  （暗黙 Tx。#2882）どおり印を立てず、セッションのレジストリ経由で後続の呼び出しが新定義を見る。表の DDL の後の
  `CREATE FUNCTION` は関数本体の束縛が確定済みカタログを読むため `0A000` のまま。本種別の DDL は表・索引の DDL の後でも
  受理する（本体が write txn だけを読む）。拡張クエリの Execute の許可リストにも足した。
  （#3713 で `Policy`・`Privilege`・`Role`・`Owner`・`Trigger` の後は受理に変えた。残る拒否は関数の DDL の後など。「#3713 のまとめ」参照。）
- **SCHEMA 配下の対象と名前解決の食い違い（P0）**: 名前解決は文ごとに確定済みのカタログで行われるため、同じ Tx で作った
  public の表・関数は、`search_path` で見える SCHEMA 配下の同名の関係・関数へ誤って解決されうる（実測: `search_path = public, s`
  で `s.t` がある状態の `BEGIN; CREATE TABLE t ...; GRANT SELECT ON t TO bob` が `s.t` へ付与された。テストで再現し修正）。
  そこで、表・索引の DDL（`relations_changed`）または関数の DDL を積んだ後は、内部キー（`#<id>.<name>`）に解決された対象を
  固定の `0A000` で拒否する（`reject_schema_keys_after_shape_change`。関係と関数を混ぜない。トリガ関数を同じ Tx で作って
  トリガを張る形を通すため。受け皿は #3533。#3315 の残り）。何も積んでいない間は解決が確定済みの状態と一致するので受理する（共有 public 表には
  トリガを持てない〔#3361〕ため、トリガの対象は SCHEMA 配下の表に限られる）。ポリシー・行セキュリティは未修飾の名前を
  `search_path` で解決せず public の表として扱うため、この食い違いは起きない。SCHEMA 配下の表の `CREATE TABLE` 以外の DDL は Tx 内で受理しない（受け皿は #3533）。
  SCHEMA の作成・削除・改名は #3315 で受理する。SCHEMA 配下の表の `CREATE TABLE` は #3607 で受理するが、作った後は表の DDL（`relations_changed`）として数えるため、
  この拒否が同じ Tx で作った関係にも掛かり、前提は変わらない。
  （#4028 で、関係を対象にするトリガ・権限・ポリシー・行セキュリティの DDL は受理に変えた。拒否は関数のキーと `OWNER TO` に残る。「#4028 の実装記録」参照。）
- **commit 後の副作用の監査（S8）**: 共有 txn の本体は redb の外の状態を変えない。関数の世代は `function_scopes`（COMMIT 成功後
  にだけ bump）、セッションの UDF レジストリは ROLLBACK／`ROLLBACK TO` が `SessionState` の複製で戻す。採番器・ログイン名の
  対応表（`roles` と同じ write txn）・キャッシュ（世代を鍵にするものは write txn の内容を載せない）は対象外または変更なし。
  `function_scopes` は `ROLLBACK TO` で戻さない（取り消した関数 DDL の scope を COMMIT 後に余分に bump するだけで、他セッションの
  refresh が再読込するだけ。偽陰性を生まない）。
- **`ROLLBACK TO`**: `WriteMarks` に `ddl_guarded`（種別の集合）の水位を足し、`restore_at` の成功後にだけ戻す。権限・ポリシー・トリガ・
  ACL・所有者・ロール・メンバーシップ・ログイン名・関数の各カタログ表の型は `table_image::SHAPES` に含まれるため差分方式で戻る。
- **変更ログ・PITR**: 1 commit = 1 レコード（既存）。表の足跡を持たないロール DDL だけの Tx も COMMIT できる。
- **受理しない形（`0A000`）**: PL/pgSQL 本体・`DO`・動的 `EXECUTE` の中の本種別の DDL（D6。`plpgsql_host::classify` が DML と SELECT 系
  以外を拒否する。注記 `intentional: docs/design/explicit-transaction.md`）、共有 public 表への `CREATE TRIGGER`（#3382）、
  一時表への `OWNER TO`、積んだ後の後続文（受け皿は #3533。#3311 の残り）。
  （#3713 で積んだ後の後続文は種別ごとに受理へ変えた。関数の DDL の後は #3533 の F3。「#3713 のまとめ」参照。）
- テスト: `table_rls/sql80_txn_security_ddl.rs`（COMMIT・ROLLBACK・越境〔同じテナント・別テナント〕・後続文の `0A000`・組み合わせ・
  `ROLLBACK TO`・判定順・`DO`・トリガと関数）、`sql_t40_up/sql66_udf_*`（Tx 内の関数 DDL）、`rls13_*`・`sql39_*`・`sql40_*`・
  `table45_trigger_ddl`（旧 `0A000` の固定を新しい挙動へ更新）、wire は `wire_proto/sql80_txn_table_ddl.rs`（psql 形・接続断）。

### #3555 の実装記録（Tx 内の `CREATE MATERIALIZED VIEW`。SQL-80・SQL-31・SQL-23・TABLE-42・TASK-349 ポインタ。親 #3533）

依存・unsafe・CI 構成の変更なし。Issue #3555 の一部（`CREATE`）で、`REFRESH`・`DROP` の Tx 内の受理は #3555 に残る（下記）。

- 範囲（オーナー決定。当時の記録で、REFRESH・DROP は #3703 で受理した）: Tx 内は `CREATE MATERIALIZED VIEW`（`WITH [NO] DATA`・`IF NOT EXISTS`・列別名）だけ受理する。`REFRESH [CONCURRENTLY]`・`DROP MATERIALIZED VIEW`（`IF EXISTS`・`CASCADE` を含む）は main と同じ判定位置・同じ `0A000` のままで、`core.rs` の入口の既定の腕が拒否する。同じ Tx で `CREATE` した直後でも同じ。理由: REFRESH・DROP は全文脈の旧実体を消すため、認証構成から外した文脈・別テナントの旧実体の有無（評価の成否に依存する）が拒否・削除量の差として実行者に表れ、期限の成否にも出うる。この扱いを決めるまで受理しない（受け皿 #3555。autocommit は分離した実行境界のまま〔#3632 で決定〕、既存の連鎖削除は #3703）。
- 方式: autocommit の `CREATE` の本体を「共有 write txn に積む本体」と「自動コミットの包み」に分けた。第 2 の実装は作らない。
  - CREATE: `create_materialized_view_body`（`core/matview_exec.rs`）。包み `execute_create_materialized_view` が専用の write txn を開き commit を 1 回行う。
  - Tx の入口: `core/txn_matview_ddl.rs`。`execute_table_ddl_in_txn_inner` から委ねるため、Tx の持続時間の期限と writer の取得（`55P03`・`40001`）を表・索引の DDL と共有する。
  - REFRESH・DROP の本体は main のまま（分割していない）。
- 判定順: 先行する DDL を積んだ Tx では `check_post_ddl_statement` が実行入口より先に `0A000`（同じ Tx で DDL を積んだ後の CREATE。以下より先）→ READ ONLY（`25006`）→ DDL 権限（`42501`）→ 作成先の検査と本文の依存検査 → 未対応の形の `0A000`（writer を取る前）→ 実体化の認可（`42501`。名前の存在判定より前。明示 Tx〔`BEGIN` 後の文〕では writer を取る前。暗黙 Tx〔複数文メッセージ〕は main の既存の契約で開始時に writer を取るため、競合時は `55P03` が先で、これは writer の使用状況だけに依存し対象名・行・テナントの内容に依存しない）→ writer の取得（明示 Tx）→ 作成先の再判定と write txn 上の名前の存在確認（`IF NOT EXISTS` の no-op を含む）→ DDL の印 → 本体。失敗した Tx は前の savepoint への `ROLLBACK TO` 以外では戻れない。名前の存在確認（`42P07`・`IF NOT EXISTS` の skip）は、writer の取得後の確定済みスナップショットの点引き（`Storage::relation_name_taken_snapshot`。表・ビュー・索引・matview・SEQUENCE）で行い、書き込み用の表を開かず物理表を列挙しない。先行する DDL を積んだ Tx の CREATE は入口が `0A000` で拒否済み（何もしない DDL の no-op・`ROLLBACK TO` で巻き戻した DDL・失敗した CREATE から戻った後は印が立たない）のため、スナップショットは write txn の起点と一致する（`snapshot_name_check_agrees_with_the_write_txn_for_prior_statements`）。writer を保持している間は他の commit が無い。最終的な衝突判定は `begin_streamed_create_in_txn` が write txn 上で行う（既存の `*_exists_in_txn` と autocommit の経路は変えない）。
- 本文の束縛（出力列・評価計画・照合順序）は確定済みカタログを読む。このため CREATE は、同じ Tx で DDL を積む前なら受理し、積んだ後は `0A000` にする（`txn_ddl.rs` の許可リストの既定の腕と、入口の防御的な再判定）。
- 期限・切断（Tx 内のみ。fail-closed への変更）: Tx 内（`MatviewTargets::Authorized`）でだけ、本体の文脈ごとの評価ループの周回の先頭に `interrupt::check` を置き、作成者以外の文脈の評価失敗を握りつぶす腕から `QueryCanceled`（期限・切断）を外し、本体の最後のカタログ変更の後（`WITH NO DATA` と `IF NOT EXISTS` の no-op を含む）に間引きなしの `interrupt::check_now`（期限と切断・キャンセルの両方）を置いた。期限が文の期限（`statement_timeout`）なら `57014`、Tx の持続時間の期限（`execute_table_ddl_in_txn` が `txn.duration_exceeded()` を見て変換）なら `54000` で、どちらの期限が先に切れたかではなく、変換時点の Tx の状態で SQLSTATE が決まる（両方が切れていても `txn.duration_exceeded()` が真なら `54000`、そうでなければ `57014`。#3314 の記録と同じ）。**autocommit は確認を足さない**（#3944 から他文脈を実行者の文の中で評価しないので、他文脈の期限切れ・切断は実行者へ現れない。`autocommit_create_does_not_evaluate_other_contexts_in_the_executors_statement` で固定。旧名 `autocommit_create_hides_expiry_in_other_contexts_like_main`）。`MatviewTargets::Autocommit` は `matview_exec.rs` の外から構築できない（印の型のフィールドが非公開）。 **#3945 で他文脈の評価が実行者の Tx から外れた**: Tx 内の確認は実行者の文脈の評価だけに掛かり（文脈ごとの `interrupt::check`・変換ループ・最後の `check_now`）、他文脈の `QueryCanceled` を伝播する腕は無い。
- テナント境界（P0）: 評価主体と文脈の集合は autocommit と同じ `materialization_contexts_for`。成功応答の行数は実行者自身の文脈だけ。**Tx 内**の CREATE は、`WITH NO DATA`・`IF NOT EXISTS`・存在する名前を含めて、実行者が対象のすべての文脈（注入された文脈の集合）を包含する場合（同一テナントで、対象の許可可視性が実行者の部分集合）に限り受理し、そうでなければ名前の存在判定（`IF NOT EXISTS` の no-op を含む）・走査・カタログ変更の前（明示 Tx では writer の取得の前。暗黙 Tx は開始時に writer を取る既存の契約のため、競合時は `55P03` が先）に固定文言の `42501` で拒否する（#3629 の判断。他テナントの非公開行に依存する評価量が実行者の成否・期限超過〔`57014`・`54000`〕に表れないようにする。判定は `PolicyContext::covers_all_visible_to`、入口は `EngineCore::authorize_txn_matview_targets`。判定は注入集合と実行者の値だけで決まり、対象名・存在に依存しないため、名前の有無で応答は変わらない）。共有の本体は `MatviewTargets` を受け取り、Tx の入口は認可関数でしか作れない `AuthorizedContexts` だけを渡すため、Tx で検査を飛ばす経路は無い（どの入口が Tx に当たるかは、wire-server の `execute_sql_in_txn`〔簡易クエリの明示 Tx・複数文の暗黙 Tx〕と `execute_parsed_in_txn`〔拡張問合せ〕の `InTransaction` の腕だけで、`Idle` は autocommit へ回る）。wire-server は認証構成の全テナントを注入するため、2 テナント以上の構成では Tx 内の CREATE は実行者によらず拒否される。**autocommit は本 PR では変えない**（別テナントの文脈を含む注入集合でも従来どおり成功する）。autocommit は分離した実行境界のまま（#3632 で決定。実行境界の設計記録の 3.1）、Tx 内の包含しない構成は `42501` に据え置く（同 3.7 の決定）。同一テナントの狭い可視性の文脈の評価失敗は実行者へ返さない。保護対象 DDL（権限・ポリシー・ロール・トリガ）の後の CREATE は、本文の評価が確定済みの権限・ポリシーを読むため `0A000`。DDL を積んだ後のマテビューの読み取りは `check_post_ddl_statement` の実装に従い `0A000`（`matview_read_after_ddl_in_a_transaction_follows_the_post_ddl_rules` で固定）。 **#3945 以降**、成功応答の行数・同期の評価は実行者の文脈だけで、他文脈は印だけを同じ write txn に書き、COMMIT の成功後にジョブで実体化する（ROLLBACK・`ROLLBACK TO`・commit 失敗では印も定義と一緒に消えてジョブも起きない。Tx の外から印は見えない）。
- 別の DDL から matview の実体を消せる経路（調査記録）: Tx 内の `DROP TABLE ... CASCADE`・`DROP VIEW ... CASCADE` は依存する matview を連鎖削除し、main で既に到達できる経路のため本 PR は変更しない（受け皿 #3703）。`DROP SCHEMA ... CASCADE` は #3554 で Tx 内で受理し、配下または依存の閉包に matview があるときも #3703 で受理した（「#3703 の実装記録」）。 確定済み matview の public の `DROP TABLE ... CASCADE` は Tx 内で受理し matview も消える挙動を `drop_base_table_cascade_in_a_transaction_removes_a_committed_matview` で固定した（COMMIT 後は全テナントで `42P01`、ROLLBACK 後は各テナントの実体と自分の行が残る。#3951）。
- 未対応の形（fail-closed の `0A000`。受け皿は #3533）: SCHEMA 配下のマテビューの CREATE、同じ Tx で DDL を積んだ後の CREATE（同じ Tx で 2 つ目の CREATE を含む）、保護対象 DDL の後の CREATE、確定済みのマテビューの読み取り（DDL を積んだ後。PostgreSQL は受理する）。Tx 内の `REFRESH`・`DROP` は #3703 で受理済み。同じ Tx で作ったマテビューの読み取り・書き込み・マテビュー上のビュー作成は、確定済みカタログに無いため `42P01`（fail-closed）。PL/pgSQL・`DO` の中のマテビュー DDL は設計 D6 のとおり対応しない。
- CREATE の後に同じ Tx で許可リストを通る DDL の応答（`ddl_after_create_matview_in_the_same_transaction_matches_the_documented_table` で固定）: 同じ Tx で作ったマテビューへの `CREATE [UNIQUE] INDEX`・`DROP INDEX` は受理（UNIQUE 違反は `23505`、COMMIT 後に `REFRESH CONCURRENTLY` が通る、ROLLBACK／`ROLLBACK TO` で残らない。`index_on_a_matview_created_in_the_same_transaction_works`）。表の作成・基表への `ADD COLUMN`・`DROP TABLE ... CASCADE`（マテビューも消える）・SEQUENCE・型・SCHEMA の作成は受理。基表の `DROP TABLE`（RESTRICT）・`DROP COLUMN` は `2BP01`、`RENAME COLUMN` は `0A000`。マテビューを表・ビューとして `ALTER`・`DROP` する文は `42809`。同じ Tx での 2 つ目の CREATE・`REFRESH` は `0A000`。マテビュー上のビュー作成・マテビューの読み書きは `42P01`。
- 変換区間の中断確認と commit 箇所の監査（#3555 の残作業。SQL-80・TABLE-42・SQL-31 のポインタ）:
  - 本文の結果を行値へ変換する区間（`eval_matview_body_for`）に、Tx 内の CREATE だけ行ごとの `interrupt::check` を置いた（`interruptible` 引数。REFRESH は常に偽）。行数が多くても、文の期限・切断（`57014`）と Tx の持続時間の期限（`54000`）が変換の最中に検出される。検出した中断は本体の既存の腕が文脈によらず伝播する。autocommit は本体の確認点を変えない（分離した実行境界で、同期の評価は実行者の文脈だけ。#3632 で決定）（`autocommit_check_count_per_row_is_unchanged_by_the_conversion_loop_check` で行数あたりの確認回数を固定）。
  - commit 箇所の監査: CREATE は `execute_create_materialized_view` の 1 か所（本体は分割済み）。REFRESH は `execute_refresh_materialized_view` の 2 か所（`WITH NO DATA` の早期 commit と `WITH DATA` の最終 commit。旧実体の全文脈の削除は `begin_streamed_refresh_in_txn` が担う）。DROP は `Storage::drop_materialized_views`（`catalog/materialized.rs`）の 1 か所で、`drop_materialized_view_in_txn` が分割済みの本体。REFRESH と DROP を「本体」と「自動コミットの包み」に分ける作業は、Tx 側の呼び出し経路を作る受理の実装と同時に行う。
  - Tx 内の REFRESH・DROP は #3703 で受理した（旧実体の掃除は別の境界へ回した。実行境界の設計記録の 5.2）。後続の実装は、包含の認可を名前の存在判定・旧実体の削除と明示 Tx の writer 取得より前に置き、本体へ `MatviewTargets::Authorized` を渡し、世代を鍵にするキャッシュへ write txn の内容を載せない。実行境界の設計記録（Proposed）は [matview-materialization-boundary.md](matview-materialization-boundary.md)。
- テスト: `table_rls/sql80_txn_matview_ddl.rs`（COMMIT・ROLLBACK・`ROLLBACK TO`・CREATE の全形の包含による受理と拒否・REFRESH・DROP の `0A000`・判定順・READ ONLY・未対応の形・期限切れ・autocommit 不変）、`wire_proto/sql80_txn_matview_ddl.rs`（コマンドタグ・暗黙 Tx の原子性）、`wire_sql/wire_create_materialized_view.rs`（複数テナント・単一テナントの構成）。ROLLBACK 後の世代の再利用の固定は #3634・#3704 で足した（`core/txn_matview_ddl/generation_reuse_tests.rs`・`table_rls/sql80_txn_matview_generation_reuse.rs`・`table_rls/sql80_txn_matview_dml_midstate.rs`・`wire_proto/sql80_txn_matview_generation_reuse.rs`）。拒否を固定していた既存テストのうち `CREATE MATERIALIZED VIEW` を例にしていたものは、例を `CREATE TABLE ... AS`（Tx 内で未対応。受け皿 #3533）へ差し替えた。

### 子 Issue への割り当て（申し送り）

| 子 | 内容 |
| --- | --- |
| #3313 | 表・索引・制約・CTAS・一時表、変更ログのオラクル試験 |
| #3314 | 上限の期限検査（実装済み）、`25001` の判定順（実装済み）。V1・V5・V7 の結線と権限の再判定は、追跡の結果を下の記録に残し、残りは #3533（#3311 の残り） |
| #3315 | VIEW・SEQUENCE・SCHEMA・型（実装済み。「#3315 の実装記録」）。マテビューは `CREATE` だけ #3555 で実装済み（「#3555 の実装記録」）。`REFRESH`・`DROP` は #3703 で実装済み |
| #3554 | `CREATE OR REPLACE VIEW`・`ALTER SEQUENCE ... RESTART`・要素つき `CREATE SCHEMA`・`DROP SCHEMA ... CASCADE`（実装済み。「#3554 の実装記録」。#3533 の F5 のうち MATERIALIZED VIEW 以外） |
| #3316 | 関数・トリガ・ポリシー・権限・ロール（実装済み。「#3316 の実装記録」。積んだ後の後続文の結線は #3533（#3311 の残り）） |
| #3317 | `ROLLBACK TO`・接続断・commit 後フックの巻き戻し（実装済み。「#3317 の実装記録」） |
| #3318 | Tx の途中・COMMIT の途中の SIGKILL で部分 commit が 0 件であること（`crash-test-cross-table` の道具 #2417・#2418 を拡張） |

- 拒否を固定している既存テスト（`sql_named/*` などの `0A000` のアサーション）は、各子の実装時に新しい挙動へ更新する。期待値は弱めない
- DDL 種別ごとの設計記録（`temp-table.md`・`create-view.md`・`udf-catalog.md`・`role-privilege-model.md` など）の `0A000` の記述も各子の実装時に更新する。本 Issue では現行の挙動の記述として残す

## 分離レベルの受理方針（Issue #1937）

明示トランザクションの分離レベル指定の受理方針は spec 側が定義する。
本節はポインタ表記のみとし、受理範囲・表示・修飾子の契約は本書へ記述しない。
ポインタは `docs/spec/04-behavior/sql-surface.md` SQL-38・SQL-31、
`docs/spec/04-behavior/data-model.md` TABLE-3、`docs/spec/04-behavior/persistence.md` PERSIST-4。
構文の実装は #1938（`ISOLATION LEVEL`）・#1939（`SET TRANSACTION`／`SET SESSION CHARACTERISTICS`）・
Issue #1931（`READ ONLY`）、挙動テストは #1940、`40001` は #2396 が担う。
`BEGIN ISOLATION LEVEL ...` の構文解釈は Issue #1938 で実装した（`validate_transaction_control_tokens`）。
受理範囲・エラー契約は上記ポインタ先に従い、本書には記述しない。
`START TRANSACTION`／`END`／`ABORT` の別名は Issue #1930 で受理した（下記「別名」節はポインタのみ）。

- **engine の宣言型**: `crates/engine/src/txn.rs` の `IsolationLevel` は単一バリアントのまま維持する。
  #1938 は要求されたレベルを別の `sql::transaction::RequestedIsolationLevel` として
  `ValidatedTxnControl`（`ParsedSql::Transaction` の payload）から `ActiveTxn` へ記録するだけで、
  実行は変えない（`SessionTransaction::isolation_level()` で読める。暗黙・未指定は `None`）。
  引用識別子の `"ISOLATION"` 等が受理される既存の性質は変えていない。
- **`SET TRANSACTION` 系の実装（Issue #1939）**: モード列の語彙は `BEGIN` と同じ関数
  （`parse_txn_mode_list`）で解釈し、`ParsedSql::SetTransaction` へ運ぶ。契約は SQL-38 (7)(a)・SQL-31 の
  ポインタ先に従い、本書には契約の詳細（受理時期・SQLSTATE・失敗状態への遷移・セッション既定の適用範囲）を書かない
  （下記「公開境界」）。実装の入口は `SessionTransaction::set_transaction_modes` と `SessionState` の既定の保持。
- **fail-closed・テナント境界**: 未対応・不正な形は従来どおり `42601`／`0A000` で拒否する。
  分離レベルの指定は RLS 相当のテナント境界にも可視集合にも影響しない。
- **未割り当ての後続**: `SHOW` による分離レベル等の表示対応を担う sub-issue は #1936 配下にまだ無い。担当は #1936 で決める。
- **公開境界**: 受理範囲などの契約詳細を本書へ記述する場合は、AGENTS.md の公開境界拡張手順（管理者承認）が必要。
  現時点では承認を得ておらず、記述していない。

## 行ロック句・`LOCK TABLE` の扱い（Issue #1956）

行ロック句（`SELECT ... FOR UPDATE／NO KEY UPDATE／SHARE／KEY SHARE [OF ...] [NOWAIT|SKIP LOCKED]`）と
`LOCK TABLE` の受理・結果の契約は spec 側が定義する。本節は実装側の写像と担当の分担だけを記録し、
各形の SQLSTATE・トランザクション外の扱い・併用可否は本書へ記述しない。
ポインタは `docs/spec/04-behavior/sql-surface.md` SQL-38（(3)(4)(5)(7)）・SQL-31、
`docs/spec/04-behavior/data-model.md` TABLE-3、`docs/spec/04-behavior/persistence.md` PERSIST-4、
関連は RLS-12・RLS-7。行ロック句の取得は #2230、`LOCK TABLE` は #1958 で実装済み（#1955 の現状欄は着手前の記録）。

- **判断（実装側の写像）**: 行ロック句と `LOCK TABLE`（8 モード）は、単一ライタの writer 取得に写す。
  行・表・ロックモードの粒度は区別しない（モードで変わるのは必要な権限だけ。Issue #4675。
  [privilege-check-paths.md](privilege-check-paths.md)「`LOCK TABLE` の権限」）。根拠は 1a-1（書き込み文の一覧にロック句・`LOCK TABLE` が含まれ、
  writer 取得の契機になる）と #1955 本文。行単位の細粒度ロックと複数ライタ（MVCC）は対象外（#1955 本文）。
- **取得経路（実装側の判断）**: 明示トランザクション内では #2396 の遅延取得経路
  （`Storage::begin_explicit_write_txn`、`crates/engine/src/storage/writer_gate.rs` の `acquire`）を使い、
  取得時の `40001` 判定も同じ経路に載せる（1a-3・1a-6）。待機上限は 2 節の書き込みロック待機上限
  （`StorageError::WriteLockTimeout` から `55P03` への写像）に従う。
  `NOWAIT` は「即時取得を試みる経路」で実現する。#2230 では `LOCK TABLE ... NOWAIT`（#1958）と同じ
  `Storage::begin_explicit_write_txn_nowait` を流用し、新しい API は作らない。
- **複数句の合成（#2230・#2231）**: 強度・`OF` の対象は writer の取得に影響しない。待機方針は
  `RowLocking::writer_wait` が `WriterWait` を返す（合成規則は spec 側の SQL-38 を参照）。
- **`SKIP LOCKED` の実装（#2231）**: 実装箇所は `crates/engine/src/core/row_lock_exec.rs`、
  writer の取得を試みる API は `try_ensure_writer`・`try_begin_implicit`（`sql/transaction.rs`）。
  契約の詳細は spec 側（SQL-38 (4)(5)・RLS-12・RLS-13）を参照し、本書へは記述しない。

- **保持期間（#2230）**: 明示 Tx は `ensure_writer_with` で取得して COMMIT／ROLLBACK まで保持し、dirty にはしない。
  autocommit は文単位の暗黙 Tx（`begin_implicit_with(.., nowait)`）で取得し、文の終わりに解放する
  （書き込みなしとして drop）。取得後の読み取りは句のない SELECT と同じ経路を通る。
  一時表だけを対象にした行ロック句は未対応の `0A000` のまま。

| 形 | spec ポインタ | 担当 | 現状 |
| -- | ------------- | ---- | ---- |
| 行ロック句 4 種・`OF`・`NOWAIT`・`SKIP LOCKED` の構文 | SQL-38 (7) | #1957 | 構文解釈済み（`ParsedSql::LockingSelect`） |
| 行ロック句によるロック取得・`NOWAIT` | SQL-38 (4) | #2230 | 実装済み（#2230。writer の取得として扱う） |
| `SKIP LOCKED` の実行 | SQL-38 (4)(5) | #2231 | 実装済み（#2231。実装箇所は上記） |
| `LOCK [TABLE]` の 8 モードの構文・取得・表名の解決 | SQL-38 (4)(7) | #1958 | 実装済み（#1958） |
| `LOCK [TABLE]` のモードごとの権限・ビューへの `LOCK` | SQL-38・SQL-40 | #4675 | 実装済み（#4675） |
| READ ONLY トランザクション内での扱い | SQL-38 (3) | #1934 | 実装済み（#1934。書き込み系の文は `25006`） |
| writer 取得時の直列化判定 | SQL-38 (2)・SQL-31 | #2396 系 | 1a 節の記録のとおり |

- **READ ONLY トランザクション内**: ロック句つき SELECT・`LOCK TABLE` は `25006` で拒否する
  （Issue #1934。「READ ONLY での書き込み拒否」節）。8 モードすべてを拒否する。
- **要確認（担当 Issue が確定する。本節では決めない）**:
  - `SKIP LOCKED` の結果規則 → #2231 で実装済み（実装箇所のみ上記に記録）
  - トランザクション外の `LOCK TABLE` のエラー契約 → #1958（#1958 本文でも要確認）
  - autocommit の文に付いたロック句が writer を保持する期間 → #2230
- **テナント境界（fail-closed）**: ロック句の結果と `LOCK TABLE` の表名解決を、他テナントの行・表の
  存在や件数のオラクルにしない。1a-6 の「可視性判定関数を共有し、側チャネルを作らない」を再利用する
  （SQL-38 (5)・RLS-12・RLS-7）。未対応の形は従来どおり `42601`／`0A000` で拒否する。
- **公開境界**: 受理範囲・SQLSTATE などの契約詳細を本書へ記述する場合は、AGENTS.md の公開境界拡張手順
  （管理者承認）が必要。現時点では承認を得ておらず、記述していない。

## `#943` との分担

`ReadyForQuery` の状態バイト（`'I'`／`'T'`／`'E'`。WIRE-19）は当初 `#943` が
担当する計画だったが、PR #1041 レビュー指摘（codex P1: 簡易・拡張クエリ両
プロトコルとも `SessionTransaction` 導入後も常に `'I'` を送出しており、
`BEGIN` 後もクライアントからトランザクションが終了したように見える不整合）
への対応として本 PR へ吸収し実装済み（`wire-server::result_encoder::
encode_ready_for_query`／`simple_query.rs`／`extended_query::handle_sync`）。

`#943`（WIRE-19）は上記の中核実装を前提に、残差の検証（単一文の異常遷移・
複数文（WIRE-16）・空クエリ・COPY・拡張クエリの Execute 段エラーの状態
バイト、および無改造の実クライアント 3 種による観測）を層 A
（`crates/wire-server/tests/wire19_ready_for_query_status.rs`・
`wire942_extended_transaction.rs` の失効テストへの状態アサーション追加）・
層 B（`crates/wire-server/tests/three_client_e2e.rs::
three_clients_observe_transaction_status_transitions`）として実施した。
production コード（`crates/wire-server/src/`）は無変更・テスト専任。

## wire-server への結線

- `handshake.rs::post_auth_loop` が接続単位の `Option<SessionTransaction<'e>>`
  を `session` と並べて保持する（`engine.map(|e| e.new_session_transaction())`）。
  未 commit のまま接続が切れた場合、共有 `write_txn` は commit されずに abort
  され、`WriterPermit` も解放される。
- `simple_query.rs::execute_and_respond`／`run_statement` は
  `engine.execute_sql_in_session` の代わりに `engine.execute_sql_in_txn` を
  呼ぶ（`txn` が `Idle` の間はビット同一の挙動）。
- `statement_splitter::check_write_placement(stmts, initially_in_txn)` が
  `TransactionControl` 遷移を模擬し、`BEGIN` を含む複数文メッセージでは書き込み
  文の位置制約を緩和する（詳細は `wire-multi-statement.md` 参照）。
- 明示トランザクション中の `COPY`（Issue #1179）は `crate::copy::run` へ委譲する。
  `COPY FROM STDIN` は `EngineCore::commit_copy_in_txn`（`check_and_register_statement`
  → 共有 `write_txn` への複数行 INSERT → `mark_written`。既存の `commit_copy_in` と
  実行本体を共有）、`COPY (...) TO STDOUT` は `EngineCore::begin_copy_in_txn`（未 commit
  変更を反映）を呼ぶ。COPY 中のあらゆるエラー（CopyFail・デコード失敗・上限超過・
  実行エラー）はトランザクションを `Failed`（ReadyForQuery `'E'`）へ遷移させ、成功時の
  ReadyForQuery は `txn.status()` から導出する。`Failed` 中の `COPY` は autocommit として
  実行せず `25P02` で拒否する（PR #1041 レビュー指摘）。時間の上限は COPY の
  サブプロトコルの受信にも効き、上限でライタを解放して、残りを 1 回の猶予の間だけ読む
  （`frame_receive::TxnReceive`。「5. 上限」の「受信の途中で上限に達したとき」）。

## エラー時の遷移と `Failed` 中の拒否（入口別の網羅表）

`Active` 中のエラーは種類を問わず `Failed` へ遷移させ、`Failed` 中は `ROLLBACK`
以外を `25P02` で拒否する（持続時間の上限で解放した直後の最初の 1 回だけは
`54000`。`SessionTransaction::take_failed_error`）。PR #1041 のレビューを受けて、
入口ごとに次のとおり確認した。なお、`FailedRecoverable` 中は `ROLLBACK TO` も受理する
（「失敗状態からの savepoint 復帰（Issue #1947）」節）。

| 入口 | `Active` 中のエラー → `Failed` | `Failed` 中の拒否 |
| ---- | ---- | ---- |
| 簡易クエリ: 複数文の分割・位置検証（`simple_query::respond_splitter_error`） | `txn.fail()` | `25P02` |
| 簡易クエリ: 各文（`EngineCore::execute_sql_in_txn`） | 字句・構文・許可リスト検証のエラーは `fail()`、上限超過・`operation_id` 再利用・実行エラーは `execute_parsed_in_txn` が `fail()` | parse より前に先頭トークンで判定し、`ROLLBACK`・`ROLLBACK TO` 以外は `25P02` |
| 最初の書き込み文での `40001`（writer 取得時の判定。#2396・1a） | `execute_parsed_in_txn` が `fail()`（write txn は書き込み前に abort） | `25P02` |
| 簡易クエリ: `BEGIN` | 入れ子は `25001` で `fail()` | `25P02` |
| 簡易クエリ: `COMMIT` | 期限切れは abort して `Failed`・`54000`。commit 失敗はロールバック扱いで `Idle` | `25P02` |
| 簡易クエリ: `COPY`（`handshake::post_auth_loop`） | 実行エラー・CopyFail は `copy::run` が `fail()`（Issue #1179。正常終了は `'T'` のまま） | `25P02`（`crate::copy::run` へ委譲しない） |
| 簡易クエリ: 空文字列 | 対象外（エラーにならない） | EmptyQueryResponse（副作用なし） |
| 簡易クエリ: 応答のエンコード失敗（`RowDescription`・`DataRow`・`CommandComplete`） | 文の実行後でも `txn.fail()` | — |
| 拡張: Parse | エラー応答は `respond_error_and_await_sync` を通り、`post_auth_loop` が `ignore_till_sync` を見て `fail()` | `ROLLBACK`・`ROLLBACK TO`・空文字列以外は、本体の構造検証（`08P01`）の後、パラメータ型 OID 指定の検査（`0A000`）・parse より前に `25P02` |
| 拡張: Bind | 同上 | `ROLLBACK`・`ROLLBACK TO` 以外のステートメント（空文を含む。#4583）は、本体の構造検証の後、format code の検証・ステートメントの存在確認より前に `25P02`（未登録・`Failed` 前に Parse 済みのものを含む） |
| 拡張: Describe | 同上 | 結果列を持たない statement・portal は受理（副作用なし。statement は照会もしない。例外: Parse の時点で Describe できなかった主体には、結果列を持たない statement でも `25P02` のことがある。[sql-cursor-with-hold.md](sql-cursor-with-hold.md)「実装記録（#4583）」）。結果列を持つ portal の Describe(Portal)（#4574）、結果列を持つ文の Describe(Statement)（#4583。`FETCH` はオーナーの決定、2026-12-22）、見つからない portal の Describe(Portal)（#4571。Sync を越えて破棄された portal を含む）は `25P02`（[sql-cursor-with-hold.md](sql-cursor-with-hold.md) の D2 の優先順位） |
| 拡張: Execute | 実行エラーは `execute_parsed_in_txn` が `fail()`。後処理のエラー応答は `ignore_till_sync` 経由で `fail()` | 未実行の `ROLLBACK`・`ROLLBACK TO`・空文字列以外の portal は、本体の構造検証の後、portal の存在確認・実行状態より前に `25P02`（期限切れの未報告分は `54000`）で拒否し、portal を終端状態 `Failed` にする（実行を開始済みの `Suspended`・`Done` も残り行の送出・タグの再送をしない） |
| 拡張: Close・Sync・Flush | 対象外（エラー応答は `ignore_till_sync` 経由で `fail()`） | 受理（副作用なし） |
| フレーミング・プロトコル違反 | 接続を切断し、`SessionTransaction` の drop で abort | 同左 |
| 全メッセージ共通（受信直後） | 期限切れなら `release_if_expired` で `Failed` にしてライタを解放 | — |
| 無通信（受信待ち） | 期限到達で受信待ちを打ち切り、`release_if_expired` で `Failed` にしてライタを解放 | — |

## 検証

- 予告（#2398）: NoSQL 表層から到達できない分類に `40001` を加える。

- `crates/wire-server/tests/err7_retryable_codes_no_side_effects.rs`（Issue #2421。ERR-7）:
  明示トランザクションの最初の書き込み文の `55P03`（`'E'`）→ 後続文と `COMMIT` は `25P02`
  → `ROLLBACK` で `'I'` に戻り、行・台帳に痕跡なし、`BEGIN` からの同一 `operation_id` の
  全体再試行が 1 回だけ反映されることを固定。

- `crates/engine/tests/core_misc/recover12_txn_failure_no_ledger.rs`（Issue #2068）: 明示 Tx の
  `ROLLBACK`・事前拒否（`23502`・`42601`）の後に台帳へ記録が無いこと（`operation_recorded`・
  `last_operation_id`）、新しい `BEGIN` での同一 ID 再利用（別内容を含む）、読み取り文の
  `USING OPERATION_ID` の `42601` 拒否、テナント境界を固定。
- `crates/engine/tests/sql31_transaction.rs`: BEGIN/INSERT/INSERT/COMMIT の
  可視性・ROLLBACK の完全巻き戻し・入れ子 BEGIN の `25001`・トランザクション外
  COMMIT/ROLLBACK の警告つきの成功（#4540）・同一トランザクション内 `operation_id` 再利用の
  `25000`・対応外文（DDL）の `0A000`（各子 Issue の実装時に新しい挙動へ更新する。#3312）・文数上限の `54000`・TRUNCATE と INSERT の原子的
  commit・接続断相当（drop）での完全ロールバックを固定。
- `crates/engine/tests/sql31_txn_dml.rs`（Issue #1179）: 複数行 INSERT・UPSERT・
  UPDATE・DELETE の COMMIT／ROLLBACK／drop、`UPDATE`・述語形 `DELETE` の `RETURNING`
  （Issue #1272。read-your-writes・ROLLBACK で行・索引・台帳に痕跡なし・テナント境界・
  未知列での fail-closed）、全 DML への
  `operation_id` 再利用検査、遅延 FK の COMMIT 時検査（連鎖で書き換わったテーブルの
  下位の遅延 FK を含む）、未 commit 変更の読み取り（Scan・Aggregate・GROUP BY・JOIN・
  自己 JOIN・サブクエリ・集合演算・カーソル）、キャッシュ汚染の回帰（ROLLBACK 後に
  世代が再利用されても未 commit 行が現れない）、RLS を固定。
- `crates/engine/tests/sql_returning.rs`
  （`upsert_returning_inside_explicit_transaction_returns_changed_rows`）: 明示トランザクション内の
  UPSERT の `RETURNING` が受理され返却行数＝影響行数になることを固定（Issue #1273）。
  `sql31_txn_dml.rs` の `upsert_returning_*` は read-your-writes・ROLLBACK で行／索引／台帳に
  痕跡なし・DO NOTHING 衝突行を返さない・テナント境界・不可視な衝突先の `42501` と
  `Failed` 遷移を固定。
  `sql21_returning_row_count_parity.rs` は UPSERT・`UPDATE`・述語形 `DELETE` の `txn: true` セルで
  返却行数・影響行数・物理差分の一致を両可視性モードで固定。暗黙トランザクション側の
  対応外文の例は `DROP TABLE`（`crates/engine/tests/wire16_implicit_txn.rs`・
  `crates/wire-server/tests/wire16_multi_statement.rs`・`wire16_implicit_transaction.rs`）で
  固定し、`UPDATE ... RETURNING`・UPSERT の `RETURNING` の受理は
  `wire16_implicit_transaction.rs` が固定。
- `crates/wire-server/tests/wire19_ready_for_query_status.rs`・
  `wire942_extended_transaction.rs`（Issue #1179）: トランザクション内 COPY の
  ReadyForQuery 状態・拡張クエリ経路の UPDATE／DELETE／UPSERT・停滞した COPY の
  受信期限を固定。
- `crates/wire-server/tests/`: 既存の複数文・COPY・エラー射影テストが
  `check_write_placement` のシグネチャ変更・`SqlOutcome` の新 variant 追加後も
  無変更のまま green（回帰なし）。
- `crates/wire-server/tests/err4_http_projection.rs`・
  `crates/wire-server/docs/nosql-api.md`（`nosql_api_doc.rs`）: 新規 5 分類
  （`55P03`／`25000`／`25001`／`25P01`／`25P02`）を NoSQL 表層からの到達不能
  分類として追加し、production の応答エンコーダ経由で射影のみを固定する
  （NoSQL 表層の `op` 許可リストにトランザクション制御が無いため）。
- RECOVER-12 の再送手順の検証（Issue #1354。実装済み）: engine の
  `crates/engine/tests/recover12_explicit_txn_resend.rs`（行制約を持つ表での台帳照合の
  順序）、wire の `crates/wire-server/tests/recover12_explicit_txn_resend.rs`（層 A）、
  `three_client_e2e.rs` の層 B（psql／psycopg／node pg の 3 クライアント。
  [`three-client-e2e-harness.md`](./three-client-e2e-harness.md)）。
- 暗黙トランザクションの writer の取得時点の固定（Issue #2401・#4675。SQL-31・WIRE-16）: 開始で取る形と
  最初の書き込みで取る形、取得後は読み取りを跨いで保持すること、最初の書き込みの `55P03` で `Idle` へ戻ること
  （`core/deferred_writer_tests.rs`・`tests/core_misc/wire16_implicit_txn.rs`・`tests/write_lock_wait.rs`）、wire 越しの
  複数文メッセージ（`crates/wire-server/tests/write_lock_wait_parity.rs`）。
- wire 越しの取得時点と状態バイトの固定（Issue #2410・#4675。SQL-31・WIRE-16・WIRE-19）: 先頭が読み取りの
  暗黙 Tx は読み取りの応答が届いた後、書き込みの文で `55P03` になる。待機中は書き込みの応答が届かず、取得後の
  読み取りは待つ間の commit を読む（`write_lock_wait_parity.rs`）。遅延取得後の `ReadyForQuery` の状態バイト
  （writer を持たない `Active`・最初の書き込みの `55P03`／`40001`・`BEGIN` を含む複数文・拡張クエリ・期限切れ）は
  `crates/wire-server/tests/wire19_deferred_writer_status.rs`。
- 先頭文（または唯一の文）が 0 行 DELETE の場合の再送判定（Issue #1403。実装済み）:
  明示トランザクション内の DELETE は autocommit と同じフォーム関数へ `WriteTarget::InTxn`
  を渡し、0 行でも台帳を共有 write txn へ記録して `mark_written` する。このため従来の
  既知の制約は解消済みで、engine の `recover12_explicit_txn_resend.rs` が単一行形・
  述語形の両方で固定する（commit 後の再送は台帳由来の `23505`、COMMIT 前の接続断では
  台帳が残らない対照、後から INSERT された行を再送が消さないこと、テナント単位の台帳）。
  本番コードの変更は不要だった。
  wire 層 A（`crates/wire-server/tests/recover12_explicit_txn_resend.rs`）にも同じ
  シナリオを射影した（Issue #1433）: 単一行形・述語形 × `RETURNING` 有無（0 行のため
  `DataRow` は無く、再送は `RowDescription` より前に `ErrorResponse`）・暗黙トランザクション
  （複数文メッセージ）。本番コードの変更は無い。

## 起源（Explicit／Implicit）ごとの遷移差分（Issue #1175）

`ActiveTxn` は起源 `TxnOrigin`（`Explicit`／`Implicit`）を持つ。起源の違いは状態遷移
だけで、文の実行ディスパッチ（`core.rs::execute_parsed_in_txn`）は区別しない。

| 事象 | Explicit | Implicit |
| ---- | -------- | -------- |
| writer の取得時点（#2396・1a） | 最初の書き込み文（取得前の読み取りは `40001` の判定対象） | 開始時（従来どおり。#2401・WIRE-16。取得前に読み取りが無いため `40001` の経路を持たない） |
| 開始 | `BEGIN`（`begin`） | メッセージ先頭で wire 層が `begin_implicit`（`Idle` からのみ。それ以外は `XX000`） |
| 文のエラー・上限超過・`operation_id` 再利用（`fail`） | `Failed`（`ROLLBACK` 待ち。巻き戻せる savepoint があれば `ROLLBACK TO` でも復帰可。#1947 節） | `Idle`（write txn を abort・ライタ解放） |
| 確定 | `COMMIT`（上限超過は `Failed` へ遷移し `54000`） | 最後の文の成功後に `commit_implicit`（上限超過・commit 失敗のどちらも `Idle`） |
| 期限切れ（`release_if_expired`） | `Failed`（次の文で `54000`） | `Idle`（メッセージをまたがないため通常は到達しない） |
| `BEGIN`／`COMMIT`／`ROLLBACK` が届いた場合 | 通常の遷移 | 不変条件違反として abort して `Idle`、`XX000` |
| `ReadyForQuery` の状態バイト | `'T'`／`'E'` | メッセージ内の途中は送らず、終了時は常に `'I'` |

拡張クエリの Sync 区間の暗黙 Tx（開始は最初の書き込み Execute・commit は Sync・`BEGIN` による昇格）は同節の設計に従う。この表は #4321 が実装時に更新する。

## 対象外・申し送り

- Tx 内の DDL（#3312）: 方式は「明示トランザクション内の DDL の方式」節で決定済み。表・索引は #3313 で実装済み（「#3313 の実装記録」）。残りは #3314〜#3318。PL/pgSQL・`DO` の中の DDL は拒否を維持する（D6。受け皿の Issue なし・対応しない）。
- #2396 関連の申し送り: #2408（`55P03`・上限の起点・カーソル・状態バイトの整合と層 B）、
  #2411（カーソルの分割の検証。実装は #2403）、#2413（CHANGELOG・実装記録。記載済み）、#1933（READ ONLY）、
  #2230（行ロック句・`LOCK TABLE` は専用節を参照）。
- 待ちの途中で期限を越えた最初の書き込み文は、writer を取って成功する（取得後に期限を再検査しない）。
  次の文か `COMMIT` が `54000` で拒否し永続化しない（fail-closed。#2409 の T10 で現行契約を固定）。
  取得後の再検査が要るなら別 Issue で扱う。
- 書き込み後の読み取りでのキャッシュ・HNSW の再利用（テーブル単位の最適化。現状は
  brute-force）。
- `DUPLICATE_OPERATION_ID` と `UNIQUE_VIOLATION` の `code` ラベル区別は Issue #1180 で
  engine の `ErrorClass` と HTTP `code` に実装済み（ERR-6）。pg wire の `ErrorResponse` は
  ERR-1 の既存形式（`S`/`C`/`M`）のままで、固定文言の違いで区別する。
- 暗黙トランザクション（WIRE-16）による複数文の書き込み位置制約の撤廃は
  **Issue #1175 で実装済み（制約付き）**。`BEGIN` を含まないメッセージのうち書き込みが
  最後以外にある形は、メッセージ全体を 1 つの暗黙トランザクションで原子的に実行する
  （詳細は [`wire-multi-statement.md`](./wire-multi-statement.md)「原子性」節）。
  使える文は明示トランザクションと同じ許可リスト（Issue #1179 で拡大済み。`RETURNING`
  は UPSERT のみ未対応）。`BEGIN` より前の書き込みを
  明示ブロックへ昇格させる PostgreSQL の意味論（`INSERT; BEGIN; ...`）は対象外。
- アクセスモード修飾子（SQL-38・Issue #1932）: `BEGIN [WORK|TRANSACTION] [READ ONLY|READ WRITE]` を
  構文解釈し、`ActiveTxn` が `TxnAccessMode` を持つ。モードなしの `BEGIN` と `READ WRITE` は
  従来どおりの読み書き Tx。`READ ONLY` の暫定ゲート（`0A000`）は Issue #1934 で除去し、
  `READ ONLY` の Tx を開始できる（「READ ONLY での書き込み拒否」節）。PostgreSQL との差異として、アクセスモードの重複・矛盾（`READ ONLY READ WRITE`）
  は `42601`（fail-closed）。引用識別子 `"READ"` も受理される（既存の `"WORK"` と同じ性質）。
- savepoint（`SAVEPOINT`／`RELEASE`／`ROLLBACK TO`）は親 #1941 配下で実装済み（#1942〜#1947）。詳細は「SAVEPOINT 構文と savepoint スタック」「savepoint の redb 結線」「savepoint 巻き戻しと冪等台帳」「savepoint 巻き戻しと Tx 内の書き込み記録・世代」「savepoint 巻き戻しとカーソル」「失敗状態からの savepoint 復帰」の各節。受理構文・エラー契約は SQL-69 のポインタ先に従う。残る対象外・申し送りは次のとおり。
  - savepoint のクラッシュ耐性テストは #1948（作業中）。
  - 書き込み後に作った savepoint と一時表を使った Tx の `ROLLBACK TO` は Issue #2879 で実装済み（「書き込み後の savepoint の巻き戻し」節）。残る `0A000` は差分を取れない場合（未知の型のテーブル・上限超過）と PL/pgSQL の内部 savepoint（同節の「残る制約」）。
  - commit 記録の足跡（`commit_log::Frame`）と採番状態は戻さない（#1945 節）。
  - カーソルに束縛しない portal の破棄は扱わない（#1946 節）。
  - savepoint 名の照合は大文字小文字を区別する（PostgreSQL の畳み込みとの既知の差。#1942 節）。
- `COMMIT AND CHAIN`・`PREPARE TRANSACTION`。分離レベルの指定は「分離レベルの受理方針」節のポインタ先の契約に従う（`BEGIN ISOLATION LEVEL` は #1938 で実装済み、`SET TRANSACTION` 系は #1939 で実装済み）。
  別名 `START TRANSACTION`／`END`／`ABORT` は Issue #1930 で受理した（下記「別名」節）。
- NoSQL 表層のトランザクション（設計上 `0A000`。`op` 許可リストに追加しない）。
- 上限の既定値（20 秒・1,000 件・30 秒）と CLI のハード上限（60 秒・10,000 件。Issue #1553 で暫定採用）の確定 → オーナー判断。

## カーソルとの関係

`DECLARE`／`FETCH`／`CLOSE`（Issue #937・WIRE-15・TASK-218）は本トランザクション
機構の上に実装されており、カーソルは `sql::transaction::ActiveTxn` に埋め込
まれるため、`COMMIT`／`ROLLBACK`／`fail`／期限切れ／接続断のいずれでも自動的に
クローズされる。詳細は `docs/design/sql-cursor.md` 参照。

改訂（#2396・1a-8）: writer の取得前に宣言したカーソルは `BEGIN` 時点のスナップショット、
取得後に宣言したカーソルは取得時点のスナップショットを読む（WIRE-15。実装は #2403・検証は #2411）。
取得前に宣言したカーソルが残っている間は、`BEGIN` 時点の `ReadTransaction` を保持し続ける。

## 別名（Issue #1930・SQL-69 (1) ポインタ）

本節はポインタ表記のみとし、受理構文・エラー契約の詳細は本書へ記述しない
（AGENTS.md の公開境界拡張手順〔管理者承認〕が必要なため。現時点では承認を得ていない）。

- ポインタ: `docs/spec/04-behavior/sql-surface.md` SQL-69・SQL-31。
- 実装箇所: `sql::transaction::validate_transaction_control_tokens`・`is_transaction_control_head`・
  `is_rollback_statement`、複数文メッセージの分割器（制御文の分類）。
- テスト: `crates/engine/tests/sql_t40_up/sql69_txn_aliases.rs`・
  `crates/wire-server/tests/wire_proto/sql69_txn_aliases.rs`・`wire942_extended_transaction.rs`。

## SAVEPOINT 構文と savepoint スタック（Issue #1942・SQL-69 ポインタ）

本節はポインタ表記と実装上の判断のみとし、受理構文・エラー契約の詳細は本書へ記述しない
（「別名」節と同じ理由）。

- ポインタ: `docs/spec/04-behavior/sql-surface.md` SQL-69。
- 範囲: `SAVEPOINT`／`RELEASE`／`ROLLBACK TO` の構文解釈と、`ActiveTxn` が持つ名前付き
  スタック（`sql::savepoint::SavepointStack`）まで。巻き戻しは Issue #1943（次節）。
- 表現: `TxnControl` に 3 variant、`ValidatedTxnControl` に `savepoint_name` を追加した
  （新しい `ParsedSql` variant は作らない。`ParsedSql::Transaction` を列挙する既存の分岐
  〔一時表のトークン走査免除・Describe・制御文脈の無い入口の拒否〕がそのまま効くため）。
- 実装箇所: `sql::transaction`（`validate_transaction_control_tokens`・`parse_savepoint_name`・
  `SessionTransaction::{savepoint, release_savepoint, rollback_to_savepoint}`・
  `is_rollback_statement`）、`core.rs` の `ParsedSql::Transaction` 分岐、複数文の分割器
  （`ROLLBACK TO` を Tx 終了の `ROLLBACK` と区別し `in_txn` を変えない）。
- 上限: 3 文とも文数・持続時間の上限に計上する（スタック長が文数上限で有界になる）。
- fail-closed: 巻き戻せない `ROLLBACK TO` は成功させず必ず Tx を `Failed` へ倒す
  （取り消したつもりの書き込みが後続の `COMMIT` で確定する fail-open を避ける。#1943 で
  巻き戻せる条件が定まった。次節）。
- `is_rollback_statement` は `ROLLBACK TO ...` で `false`。Failed（`FailedRecoverable` を含む）中は
  `is_allowed_while_failed` が `ROLLBACK`／`ROLLBACK TO` だけを通す。`FailedRecoverable` は
  スタックを保持し、Failed からの復帰は #1947 で実装した（同節）。
- 名前の照合は大文字小文字を区別する完全一致（lexer が引用の有無を保持しないため、
  混同を避ける安全側。PostgreSQL の畳み込みとの差異は既知）。
- #1941 への申し送り: 巻き戻し本体（#1943〜#1946）と Failed へのスタック引き継ぎ（#1947）は
  実装済み。残りは crash-test（#1948）。
- テスト: `crates/engine/tests/sql_t40_up/sql69_savepoint_syntax.rs`・
  `crates/wire-server/tests/wire_proto/sql69_savepoint_syntax.rs`、単体は
  `sql::savepoint`・`sql::transaction`・`sql::statement_splitter`。

## savepoint の redb 結線（Issue #1943・SQL-69 ポインタ）

本節はポインタ表記と実装上の判断のみ（spec 本文は転記しない）。ポインタ:
`docs/spec/04-behavior/sql-surface.md` SQL-69（(3) は writer の保持）。

- 採用する API: `WriteTransaction::ephemeral_savepoint`／`restore_savepoint`。
  `persistent_savepoint` は採用しない（`Durability::Immediate` が必須で
  `WriteDurability::None` の構成と両立せず、system table に残るため後始末と crash の
  残骸の問題が出る）。
- redb 4.2.0 の保証と制約（`transactions.rs` で確認）:
  - dirty（テーブルを一度でも開いた）な write txn からは savepoint を作れない
    （`InvalidSavepoint`）。dirty は一度立つと下りない。
  - 取れるのは確定済みの root で、トランザクション途中の状態ではない。
  - 復元すると、それより後に作った savepoint は無効になる。同じ savepoint へは何度でも復元できる。
  - 復元時にテーブルのハンドルが開いていると panic する（assert）。
  - 生存中は作成後に不要になったページの解放が遅れる。
- 帰結: redb の API だけで巻き戻せるのは「writer が最初にテーブルを開く前の状態」だけである。
  書き込み後に作った savepoint は Issue #2879 で、基底への復元 + 内容差分の再適用により巻き戻せる
  ようにした（「書き込み後の savepoint の巻き戻し」節。以下は #1943 時点の結線の記録）。
- 本 DB での結線:
  - 各 savepoint に種別を持たせる（`sql::savepoint::SavepointKind`）。`Restorable` は作成時に
    writer 未取得、または writer 取得済みで redb の probe（`ephemeral_savepoint`）が成功した
    もの。`Unrestorable` は probe が `InvalidSavepoint` だったもの。engine の書き込み記録には
    頼らない（記録漏れで savepoint より前の書き込みまで巻き戻す事故を構造的に避ける）。
    スタックは古い側から `[Restorable…, Unrestorable…]` の順に並ぶ。
  - 基底 savepoint（`ActiveTxn::savepoint_base`）は、writer 取得直後（テーブルを開く前。
    `ensure_writer_with`）か、`SAVEPOINT` 時の最初の probe 成功で取る。`Restorable` が
    1 つも残らなくなる `RELEASE` と、`COMMIT` の確定処理の前に解放する。
  - `ROLLBACK TO` は writer が無ければ何もせず、あれば `restore_savepoint(基底)` を呼ぶ。
    成功後に対象より新しい savepoint を除く（対象は残す）。writer・登録・読み取りスナップ
    ショットには触れず、writer は Tx の終了まで保持する（SQL-69 (3)）。
  - fail-closed（Tx を `Failed` にする）: `Unrestorable` は `0A000`、一時表の書き込み
    トランザクションが開いている Tx は `0A000`（別ストアのため片側だけ巻き戻る fail-open を
    避ける）、基底の欠落・redb エラーは `XX000`（詳細は返さない）。
  - 復元後に作る savepoint は redb が dirty になるため `Unrestorable` になる（保守側の制約）。
    `LOCK TABLE` などで writer を先に取っても、テーブルを開くため同様に `Unrestorable`。
- 付随状態: commit 記録の足跡は戻さない（書き込み記録は Issue #1945、`seen_operation_ids` は
  Issue #1944 で復元する。次節以降参照）。カーソルは Issue #1946（次々節）、`Failed` からの復帰は #1947（「失敗状態からの savepoint 復帰」節）の範囲。
- 退けた案: Tx の途中で `Durability::None` の commit をして新しい writer で savepoint を取る
  案。他セッションに未確定の状態が見え、分離が壊れるため退けた。
- テスト: `crates/engine/tests/sql_t40_up/sql69_savepoint_rollback.rs`・
  `crates/wire-server/tests/wire_proto/sql69_savepoint_syntax.rs`、単体は
  `sql::savepoint`・`sql::transaction`。

## savepoint 巻き戻しと冪等台帳（Issue #1944・SQL-69・RECOVER-1 ポインタ）

`ROLLBACK TO` の後に冪等台帳と矛盾しないよう、永続側とメモリ側を分けて扱う。

- 永続の台帳（`op_ledger`・`last_op`。RECOVER-2・RECOVER-7）は行と同じ共有 redb writer に
  記録される。#1943 の `restore_savepoint(基底)` が writer 全体を戻すので、巻き戻した文の
  台帳エントリは同時に消える。台帳テーブルを別途削除する処理は置かない（二重の取り消し・
  テナント境界の問題を避ける）。`COMMIT` 後に巻き戻した文の記録が残らないことはテストで固定する。
- メモリ側の `ActiveTxn.seen_operation_ids` は登録順ログと照合用集合で表す。`SAVEPOINT` が
  ログ長を水位として記録し、`ROLLBACK TO` が水位より後の ID を集合から外す。SAVEPOINT は O(1)
  で、ログ長は文数上限で有界になる。
- 判断: 巻き戻した ID は同じ Tx 内で再利用できる。永続の台帳も同じ点まで戻っており、巻き戻した
  文は未確定なので、内容が異なる再実行も新しい記録として受理する。savepoint より前に登録した
  ID は従来どおり `25000`。`RELEASE` は登録を変えない。文数カウンタは戻さない（上限を保つ）。
- 順序と fail-closed: 戻すのは `restore_savepoint` 成功後の経路だけで、水位は `truncate_after`
  の前に読む。`Unrestorable`・一時表・redb エラー・水位欠落は何も戻さず Tx を `Failed` にする。
- テスト: `crates/engine/tests/sql_t40_up/sql69_savepoint_ledger.rs`、単体は
  `sql::savepoint`・`sql::transaction`。

## savepoint 巻き戻しと Tx 内の書き込み記録・世代（Issue #1945・SQL-69 ポインタ）

ポインタ: `docs/spec/04-behavior/sql-surface.md` SQL-69。本節は実装上の判断のみ。

- 洗い出し: Tx 内で巻き戻しの影響を受ける状態は `ActiveTxn` の `has_writes`・`written_tables`・
  `written_by_tenant` だけである。世代キーのキャッシュ（arena・HNSW・sparse・可視行・スカラー索引・
  relation スナップショット）は確定済みスナップショットからしか作られず（キャッシュの構造的ゲート）、
  未 commit 行は載らない。辞書キャッシュは dirty の間は lookup も insert もしない。いずれも
  巻き戻しでの無効化は不要。
- 保存と復元: `Restorable` な savepoint は作成時点の記録（`sql::savepoint::WriteMarks`）を複製して持ち、
  `ROLLBACK TO` が redb の復元と対にして書き戻す。`Restorable` は redb 上 dirty でない時点にだけ作れるので
  保存する集合は実質空で、スタック長は文数上限で有界のまま。
- 突き合わせ（fail-closed）: 記録を縮める前に、復元後の表世代が確定状態と一致すること（世代差分ゼロ）を
  `collect_dirty_tables` で確認し、不一致・読み取り失敗は `XX000` で Tx を `Failed` にする。
- 効果: 復元後の読み取りは `TxnReadSource::Committed` へ戻り世代キーのキャッシュ・索引を再び使える。
  全書き込みを巻き戻した Tx の `COMMIT` は writer を捨てるのでグローバル世代を進めず、commit 記録にも
  残らない。遅延 FK の走査範囲は実際の書き込みに一致する。
- 戻さないもの: 採番状態（`SequenceAllocator`・`currval`／`lastval`）は PostgreSQL と同じく非
  トランザクショナルで、全体 `ROLLBACK` と同じ扱い。commit 記録の足跡（`commit_log::Frame`）と変更ログの
  書いたキー・上限超過は、#3622 で DDL 印と表イベントを、#3709 で行の足跡・表の要素・キー・上限超過を savepoint 時点へ戻す
  ようにした（末尾の節）。
- テスト: `crates/engine/tests/sql_t40_up/sql69_savepoint_write_marks.rs`、単体は
  `sql::savepoint`・`sql::transaction`。

## Tx 内の SERIAL・IDENTITY 列（Issue #3553・SQL-80・TABLE-24 ポインタ）

`CREATE TABLE` の SERIAL 系（`SMALLSERIAL`・`SERIAL`・`BIGSERIAL`）と `GENERATED ... AS IDENTITY` を、明示 Tx と
暗黙 Tx（複数文メッセージ）で受理する（#3313 の暫定の `0A000` を外した）。

- 入口: `sql::ddl::precheck_create_table_in_txn` が表スキーマと暗黙 SEQUENCE の宣言を返す。IDENTITY オプションの
  `22023` などの意味検証はここで行い、DDL の印（`mark_ddl_started`）を立てる前に失敗する。何も書かない拒否のため、
  Tx は失敗状態になっても savepoint まで `ROLLBACK TO` で戻せる（PostgreSQL と同じく Tx 自体は中断される）
- 本体: `execute_create_table_in_txn` が、宣言があれば `catalog::sequence::create_table_with_implicit_sequences_in_txn`
  を共有 write txn で呼ぶ。暗黙 SEQUENCE の定義・所有者・既定値・既定権限 ACL は表と同じ txn に積まれ、COMMIT で一括確定し、
  ROLLBACK では何も残らない。`ROLLBACK TO` で消えるのは表の作成前に置いた savepoint へ戻した場合だけで、
  作成後に置いた savepoint へ戻すと（`SessionTransaction::restore_at` は savepoint 時点の差分を再適用する）表も暗黙 SEQUENCE の
  定義も維持され、永続の状態行だけが savepoint 時点へ戻る。メモリ上のカーソルは `Storage` が持つ `SequenceAllocator` にあり戻らない。
  同じ Tx 内では進んだカーソルから採番が続き、巻き戻した値は再び出ない
  （`sql80_txn_serial_columns.rs` の `rollback_to_savepoint_taken_after_create_keeps_table_and_sequence`）。
  一方、プロセスを開き直すとメモリ上のカーソルは無く、永続の状態行から（状態行が無ければ START から）再開するため、
  巻き戻した払い出し値が再発行され得る。固定している条件は、Tx 内で表を作り、作成後の savepoint を置き、採番してから
  `ROLLBACK TO` で戻し、同じ (テナント, SEQUENCE) で採番しないまま COMMIT して開き直す流れで、開き直し後の採番は払い出し済みの 1 から始まる
  （同ファイルの `rollback_to_savepoint_after_create_reverts_the_persisted_state_row_but_not_the_cursor`）。
  再発行される値は巻き戻した書き込みにしか入っておらず、commit 済みの行どうしの二重採番にはならないが、`RETURNING`・`currval` で
  一度観測した値が再び出ることはある。`sequence-namespace-and-ledger.md` の「8.2 アロケータと永続化」・「11.2 補強 txn の不採用」の
  ROLLBACK 後のクラッシュでの再払い出しと同系統だが、こちらはクラッシュを要さず通常の再オープンで起きる。上記以外の流れ
  （COMMIT 前に別の採番が状態行を進める場合・既存 SEQUENCE の場合）は未固定。
  本体が途中で失敗した場合（暗黙 SEQUENCE を積んだ後の外部キー参照先の不在など）は Tx が `Failed` になり `COMMIT` は確定しない。
  作成前に置いた有効な savepoint があり、エラーが復帰可能（`42P01` など）なら `ROLLBACK TO` で途中までの書き込みごと戻して
  続けられる。ストレージエラー等の `XX000` は共有 write txn を破棄して復帰不可にする（`ROLLBACK` のみ）。この `XX000` 経路は fault-injection の手段が無いためテストでは固定していない（未固定）。
  `commit_log::note_ddl` と表世代の bump は本体の直後に行い、commit は Tx 側が 1 回だけ行う
- 再利用 ID: 暗黙 SEQUENCE の内部 ID の払い出しは `create_sequence_in_txn_evicting` を通り、その ID のメモリ上のカーソルを
  全テナント分捨てて世代を進める（#3315）。ROLLBACK・`ROLLBACK TO`・接続断・期限切れ・commit 失敗の後に内部 ID のカウンタが
  戻って ID が再利用されても、古いカーソルとセッションの `currval`・`lastval` を引き継がない
- COMMIT 前に払い出した値は ROLLBACK で戻さない（PostgreSQL と同じ）。ただし SEQUENCE の定義ごと消えるため、
  同じ名前で作り直すと START から始まる。
  巻き戻した作成は名前を占有し続けず、再作成では通常の命名規則が働く（`choose_implicit_sequence_name_in_txn` が残存する
  同名の関係を検査するため、先に `s_id_seq` があれば衝突番号が付く）
- 中断: 暗黙 SEQUENCE の作成は列ごと（間引きなしの `interrupt::check_now_reason`）・名前候補ごと（間引き付きの `check_reason`）に中断確認点を持ち、Tx の持続時間上限・
  `statement_timeout` に当たると `CatalogError::Interrupted` で文を打ち切る（`57014`。Tx の上限なら `54000`）。writer を保持したまま
  長く作り続けない
- `IF NOT EXISTS` で既存名のときは何も作らず、DDL の印も立てない
- 引き続き `0A000` にする形: 一時表の SERIAL・IDENTITY（autocommit と共通。暗黙 SEQUENCE を永続カタログへ作れない）、SCHEMA 配下の表は `CREATE TABLE` だけ #3607 で受理に変えた（SERIAL・IDENTITY 列は #3608 で受理に変えた）
- テスト: `sql80_txn_serial_columns.rs`（COMMIT・ROLLBACK・`ROLLBACK TO`〔作成前後の savepoint〕・暗黙 SEQUENCE 作成後の表の作成失敗・再作成時の命名・再利用 ID・`IF NOT EXISTS`・事前検査の失敗・3 テナント・
  再オープン後の継続、作成途中の失敗の網羅〔失敗の種類 x savepoint x 終わり方の表駆動。期限切れの軸は Issue #3611 で、即時確認点も数えるプローブ `install_fire_after_checks_counting_immediate` と発火位置の観測口 `probe_fired_site` により、`column`・`name_candidates`・`owner`・`acl`・`final` の発火位置を `Sp` ごとに網羅し、部分書き込みの後と最後の確認点での `ROLLBACK TO`・`COMMIT`・復帰後の再作成を固定する〕）と wire の暗黙 Tx（`wire_proto/sql80_txn_table_ddl.rs`）。拒否を固定していた `sql80_txn_table_ddl.rs` の関数は SERIAL の行を外した
- PostgreSQL 17 との照合: 主要シナリオ（COMMIT 後の採番、ROLLBACK 後の `42P01`、作り直し後の採番、`ROLLBACK TO`、`IF NOT EXISTS`、
  IDENTITY ALWAYS の明示値 `428C9`、不正オプション `22023`）を実機で確認し、SQLSTATE と値が一致した

## savepoint 巻き戻しとカーソル（Issue #1946・SQL-69・WIRE-15 ポインタ）

ポインタ: `docs/spec/04-behavior/sql-surface.md` SQL-69 (5)。本節は実装上の判断のみ。

- 水位による閉鎖: savepoint は作成時の `CursorRegistry::next_id` を水位として持ち、`ROLLBACK TO` は
  識別子が水位以上のカーソル（savepoint より後に宣言したもの）を閉じる。閉じた名前は `34000`
  （不在・他セッション・巻き戻しで閉じた、のいずれも区別しない固定文言）で、名前は再宣言できる。
- 残すもの: 水位未満のカーソルは開いたまま残る。行集合は `DECLARE` 時点で確定済み（INSENSITIVE）なので
  巻き戻した書き込みを含まない。`FETCH` の位置は戻さず、`CLOSE` も取り消さない（PostgreSQL と同じ）。
  `RELEASE` はカーソルに触れない。
- `next_id` の単調性: 巻き戻しでも `next_id` は戻さないため、portal 束縛の `cursor_id` は再利用されない。
  閉じたカーソルを指す中断 portal は再 Execute 時の照合で `34000` になる（`ROLLBACK TO` は
  Tx 世代を変えないので、照合の決め手はカーソル識別子）。
- 上限: 閉鎖後に保持バイト合計を計算し直すので、本数・バイトの枠は回復する。
- 応答を届けられなかった取得、または失敗中の Tx で保持行を未送信のまま捨てた portal の個体は、`WITHOUT HOLD` でも id で閉じる（`ROLLBACK TO` で Tx が続くため。Issue #4504。[sql-cursor-with-hold.md](sql-cursor-with-hold.md) D6）。
- 読み取り集合（SQL-38）: 閉じたカーソルの内側 SELECT の読み取りは縮めない（安全側。偽陰性を生まない）。
- 対象外: カーソルに束縛しない portal の扱い（PostgreSQL は savepoint より後の portal を破棄する）は
  本 Issue の範囲外。公開 API の変更なし。
- テスト: engine `sql69_savepoint_cursor`・`sql69_savepoint_rollback`・`sql::cursor`、
  wire-server `wire15_cursor_portal_binding`。

## 書き込み後の savepoint の巻き戻し（Issue #2879・SQL-69 ポインタ）

本節はポインタ表記と実装上の判断のみ（spec 本文は転記しない）。ポインタ:
`docs/spec/04-behavior/sql-surface.md` SQL-69（失敗状態からの復帰は SQL-31、台帳は RECOVER-1）。

`BEGIN; INSERT; SAVEPOINT s; INSERT; ROLLBACK TO s; COMMIT` が PostgreSQL と同じ結果になる。一時表を使った Tx
でも `ROLLBACK TO` が通る。

- **方式**: 基底への復元 + 内容差分の再適用。明示 Tx は writer 取得直後（テーブルを開く前）に基底 savepoint を
  **常に**取り、COMMIT／ROLLBACK まで保持する（`RELEASE` でも解放しない）。writer が書き込み済みの時点の
  `SAVEPOINT` は、確定済み状態（writer は排他のため基底の状態と一致）と writer の内容を全テーブルで突き合わせ、
  行単位の差分（追加・更新・削除、作成・削除されたテーブル）を `StateImage` として savepoint に保存する
  （`storage::table_image`）。`ROLLBACK TO` は `restore_savepoint(基底)` の後に差分を再適用して savepoint 時点の
  状態を再構成し、既存の付随状態の復元（セッション・カーソル・書き込み記録・`operation_id` 水位）へ進む。
- **完全性（fail-open を作らない根拠）**: 差分は engine の書き込み記録ではなく redb の実内容から計算する。書き込み
  経路（`open_table` 等の呼び出し箇所）を 1 つも計装しないため、記録漏れによる巻き戻し不足は構造上起きない。
  基底へ戻してから足す順序のため、差分計算の誤りは「savepoint 前の書き込みが失われる」側に倒れ、取り消した
  はずの書き込みが残る側には倒れない。再適用後は表世代の差分集合を SAVEPOINT 時の記録と突き合わせ、不一致は
  `XX000`（復帰不可）。
- **型の扱い**: `WriteTransaction` には型なしでテーブルを開く API が無いため、engine が使う `(K, V)` の型の組を
  `table_image` の `SHAPES` に列挙し、テーブルごとに順に試す（不一致は `TableTypeMismatch`）。全て不一致の
  テーブル・multimap テーブルがあれば差分を取れない扱い。新しい型のテーブルを足したら `SHAPES` へ足す
  （取りこぼしは `0A000` に倒れるだけで fail-closed。網羅は `sql69_savepoint_post_write` の多機能 DB の試験が見る）。
- **種別**: `SavepointKind` は `Restorable`（基底へ戻すだけ）・`Imaged`（差分つき）・`Unrestorable`（差分を取れない）。
  `SAVEPOINT` 文自体は常に成功する（PostgreSQL と同じ）。差分を取れないのは、未知の型のテーブル、差分のバイト数の
  上限超過、Tx の持続時間の期限超過のとき。`ROLLBACK TO` は従来どおり `0A000` の固定文言で Tx を `Failed` にする。
- **上限（実装既定値。spec 由来の数値ではない）**: 差分の合計は savepoint 1 個あたり 16 MiB、Tx 全体で 64 MiB
  （`MAX_IMAGE_BYTES_PER_SAVEPOINT`・`MAX_IMAGE_BYTES_PER_TXN`）。割り当て前に計上する。走査は排他 writer を保持した
  まま全テーブルを読むため、Tx の持続時間の期限で打ち切る。基底の常時保持は redb のページ解放を Tx 終了まで
  遅らせるが、持続時間の上限で有界。
- **一時表**: 一時ストア（別インスタンスのインメモリ redb）にも同じ仕組みを適用する。`ensure_temp_txn` が一時 writer を
  開いた直後（明示 Tx のみ）に一時側の基底を取り、`SAVEPOINT` 時に一時 writer が開いていれば一時側の差分も保存する。
  `ROLLBACK TO` は永続側・一時側の戻し先がそろっていることを変更前に全部検査してから、永続側 → 一時側の順で適用する
  （永続側の後に一時側が失敗しても `XX000` は復帰不可で COMMIT できない）。savepoint の後に初めて一時表を使った
  場合は、一時側を基底（空）へ戻す。失敗状態の保持条件から「一時表を使っていない」を外した。
- **テナント境界**: 差分は writer 全体を対象とするが、writer は単一セッションの排他所有で、確定済み状態との差分は
  自 Tx の書き込みだけである。RLS 判定は変えない。エラーは固定文言（表名・キー・値を含まない）。
- **残る制約・申し送り**:
  - PL/pgSQL の `EXCEPTION` 節の内部 savepoint は差分方式の対象外（書き込み後は `0A000`、一時表使用中も `0A000`）。
  - 差分の走査は DB 全体に比例する（書き込み後の `SAVEPOINT` ごと）。世代でテーブル単位に絞る最適化は、世代の
    不変条件が全テーブル（カタログ・台帳を含む）に及ぶことを示せるまで行わない。
  - commit 記録の足跡と採番状態は従来どおり戻さない（#1945 節）。
- **退けた案**: 書き込みごとの undo log（呼び出し箇所が数百あり漏れの検出手段が無く、漏れは fail-open）、Tx 途中の
  `Durability::None` commit（#1943 節で退けた）、文の再実行（`random()`・採番・台帳の非決定性で再現できない）、
  redb の fork／パッチ（依存の変更でオーナー承認が要る）。
- **テスト**: `crates/engine/tests/sql_t40_up/sql69_savepoint_post_write.rs`（基本形・UPDATE／DELETE・一意索引・入れ子・
  台帳・書き込み記録・失敗状態からの復帰・カーソル・テナント境界・一時表・多機能 DB・採番）、
  `sql69_savepoint_rollback.rs`・`sql69_savepoint_failed_recovery.rs`・`sql69_savepoint_syntax.rs`、
  `crates/wire-server/tests/wire_proto/sql69_savepoint_syntax.rs`、単体は `storage::table_image`・`sql::savepoint`・
  `sql::transaction`（未知の型の fail-closed）。

## 失敗状態からの savepoint 復帰（Issue #1947・SQL-31・SQL-69 ポインタ）

文エラーで `Failed`（`25P02`）になった明示 Tx を、`ROLLBACK TO` で `InTransaction` に戻せる。

- 状態: `TxnState::FailedRecoverable(ActiveTxn)` を追加した。外から見える状態は `Failed`
  （ReadyForQuery `'E'`）のままで、`Active` だけを照合する既存のアクセサ（writer・読み取り源・
  カーソル）は失敗した Tx に何も渡さない（fail-closed）。`ActiveTxn` に失敗フラグを足す案は、
  直し漏れた 1 箇所が fail-open になるため退けた。
- 保持条件（`SessionTransaction::fail`）: 明示 Tx・巻き戻せる（`Unrestorable` でない）savepoint がある・
  巻き戻し先（writer 未取得、または基底 savepoint。一時側を開いていればその基底も。Issue #2879 で
  「一時表を使っていない」条件を外した）がある。満たさなければ従来どおり即時に writer を解放する（savepoint 作成前の失敗は復帰できない）。
- 復帰させない失敗（`fail_unrecoverable`）: 文数・持続時間の上限超過（`54000`）、`40001`（保持した
  writer が衝突判定を素通りするため）、`XX000`（不変条件違反・redb エラー）。
- 受理する文: `ROLLBACK` と `ROLLBACK [WORK|TRANSACTION] TO ...`（parse 前の判定は
  `is_allowed_while_failed`。字句エラーは偽）。ほかは `25P02` で状態も保持したまま。`3B001`・`0A000`
  は `FailedRecoverable` に据え置き、別の savepoint で再試行できる。
- 復帰: Active 中と同じ `restore_to_savepoint` を使う（キャッシュ・カーソルの整合は同関数に足す
  #1945・#1946 がそのまま効く）。文数・持続時間の上限に計上する。成功で `Active`、全分岐で状態を
  書き戻す。
- writer の保持と DoS: 復帰の余地がある間は writer を保持するが、`remaining_duration`・
  `release_if_expired` を `FailedRecoverable` にも効かせ、`BEGIN` 起点の持続時間上限で必ず解放する
  （期限後は `54000` を 1 度だけ返し、以降は `25P02`）。
- 結線: engine `core.rs` の parse 前ゲートと文実行ディスパッチ（`fail_for`）、wire-server の拡張クエリ
  Parse・Bind・Execute の免除に `ROLLBACK TO` を追加した。
- テスト: `crates/engine/tests/sql_t40_up/sql69_savepoint_failed_recovery.rs`・
  `crates/engine/tests/core_misc/transaction_limits.rs`（期限）・
  `crates/wire-server/tests/wire_proto/sql69_savepoint_syntax.rs`・
  `crates/wire-server/tests/wire942_extended_transaction.rs`、単体は `sql::transaction`。

## READ ONLY での書き込み拒否（SQL-38 (3)・ERR-6・Issue #1934）

`BEGIN READ ONLY` の Tx は writer を一度も取らず、書き込み系の文を `25006`
（`read_only_sql_transaction`）で拒否して `Failed` へ遷移させる。契約の詳細は spec のポインタ先に従い、
本節は実装の構造だけを記す。

- **判定は許可リスト方式**: `core.rs` の `read_only_permits` が読み取り・セッション設定・カーソル等だけを許し、
  DML・DDL・`COPY FROM`・ロック・`USING OPERATION_ID` 付きの文と未知の variant は拒否する（fail-closed）。
  文の種類だけで判定し、表名・テナントは参照しない。拒否は writer・台帳・採番・カタログへ触れる前に起きる。
- **経路**: 主判定は `execute_in_active_txn_inner` の先頭（PL/pgSQL 本体・`DO` の入れ子の文も通る）。
  `COPY FROM` は `begin_copy_active_inner` と一時表向けの入口で CopyInResponse の前に拒否する。
  `SessionTransaction::ensure_writer_with` と `LOCK` 実行腕の `25006` は取りこぼしに備えた保険。
- **優先順位**: `PARTITIONED` 付き書き込みは既存の `25001` が先。DDL・ポリシー・`CREATE FUNCTION` は
  権限判定（`42501`）より先に `25006`。PL/pgSQL 本体の書き込みは、既存の非 VOLATILE 拒否（`0A000`）・
  台帳必須構成の `23502` が先に動く（VOLATILE かつ台帳任意のときだけ `25006`）。
- **PostgreSQL との既知の差**: 一時表への書き込みと `COPY FROM`、弱いモードの `LOCK TABLE` も拒否する
  （fail-closed）。緩和が必要なら別 Issue で扱う。
- HTTP の射影は 403。NoSQL にはトランザクション制御が無く到達しない。
- 明示の `BEGIN` を伴わない文は次節。

## 既定 READ ONLY の自動コミット・暗黙のトランザクション（SQL-38・ERR-6・Issue #4627）

契約は spec のポインタ先に従い、本節は実装の構造・PG17 の実測との差・試験の場所だけを記す。

- **アクセスモードの保持**: `SessionTransaction` の `autocommit_block`（`AutocommitBlock`）が持ち、
  `autocommit_access_mode` が読む。wire-server の `execute_and_respond` と `extended_query.rs` の Sync 区間が
  `enter_autocommit_block`・`leave_autocommit_block` で入れ外しする。`SessionState` に置かないのは、巻き戻しが使う
  セッションの写しに終わった通の記録を残さないため。
- **文の種類による判定**: 前節の `read_only_permits` を、自動コミットの文は `execute_parsed_in_session_body`、Tx の中の
  文は `execute_in_active_txn_inner` が呼ぶ。`COPY FROM` は `begin_copy_validated`・`begin_copy_temp`、束縛済みの
  書き込みの入口（NoSQL）は `reject_if_read_only` が見る。
- **`read_only_permits` では決まらない文**: 採番を含む `SELECT`・`COPY TO`、ルーチン呼び出し、`DO`、行ロック句は、
  文単位の暗黙 Tx を READ ONLY で始め、本体の文の判定か writer の取得（`ensure_writer_with`）が止める。Tx の外の
  カーソル文は `execute_cursor_outside_txn` へ直行し、`read_only_permits` を通らない。カーソルの問い合わせは採番と
  SQL／PL 関数の呼び出しを束縛の段で受理しないため、READ ONLY でなくても書き込みに届かない。次の安全網も包む。
- **安全網**: `storage/read_only_scope.rs` が 1 文を区間で包む。区間に入ったのと同じスレッドが `Storage` の
  `begin_write_txn`・`begin_explicit_write_txn_nowait`・`begin_partitioned_chunk_txn` を通るときだけ writer を拒否し、
  区間の出口（`StatementModeScope::finish`）が文のエラーへ写す。別スレッドの処理・複製の適用・一時表専用の DB・
  redb を直接開く経路は対象外。拒否の印は非公開の型で、公開の `StorageError` に variant を足さない。
- **表示**: `SHOW transaction_read_only`・`current_setting` は `session_settings::transaction_read_only` が、Tx のモード・
  安全網の区間の値・セッションの既定の順に見る。

`postgres:17.11` の実測との差（`scripts/pg17_compare/read_only_default/`。READ ONLY の判定は、表に無い形では一致した）。

| 形（既定 READ ONLY） | PG17 の実測 | 本実装 |
| -- | ---- | ------ |
| 一時表への `INSERT`・`UPDATE`・`DELETE` | 受理 | `25006`（明示の READ ONLY と同じ差） |
| `SET SESSION CHARACTERISTICS ... READ WRITE; BEGIN` の後の `ROLLBACK` | 既定は READ ONLY へ戻る | READ WRITE のまま（#4554 で「対応しない」とした差） |
| 1 つの Sync 区間の `SET SESSION CHARACTERISTICS ... READ WRITE` → `SELECT <利用者関数>()` → `ROLLBACK` の次の通の `INSERT` | `25006`（既定も戻る） | 受理（既定は READ WRITE のまま。同じ差） |
| `SET SESSION CHARACTERISTICS ... READ WRITE; COMMIT; INSERT` | 受理 | `0A000`（メッセージ全体を実行しない。#3534） |
| `SET TRANSACTION READ WRITE; INSERT` を 1 通で | 受理 | `25P01`（何も実行しない） |
| 既定 READ WRITE での `SET TRANSACTION READ ONLY; INSERT` を 1 通で | `25006` | `25P01`（何も実行しない） |
| 権限の無い主体の `INSERT`・`TRUNCATE` | `25006` | `42501`（明示の READ ONLY と同じ差） |
| 権限の無い主体の `nextval`・`setval` | `42501` | `25006`（明示の READ ONLY と同じ差） |
| `START TRANSACTION READ WRITE` | 受理 | `42601`（従来から） |
| 無いスキーマを修飾名で指す `DROP TABLE`・`TRUNCATE` | `25006` | `3F000`（明示の READ ONLY と同じ差） |
| 列リストの無い `INSERT INTO <ビュー> VALUES` | `25006` | `0A000`（従来から） |
| `SELECT nextval(..)`・`setval(..)`・書き込む関数 | RowDescription の後に `25006` | `25006` だけ |
| 拡張クエリの `SELECT ... FOR UPDATE` | Bind で `25006` | Execute で `25006` |

- テスト: `sql_t01_39/sql38_read_only_default.rs`・`wire_proto/sql4627_read_only_default.rs`・
  `storage/read_only_scope.rs` の単体試験。

## READ ONLY の読み取りトランザクション（SQL-38・SQL-31・SQL-46・Issue #1933）

`BEGIN READ ONLY` は writer を取らず、commit 記録の登録簿にも載らない素の redb 読み取りトランザクションで開く。

- **登録しない理由**: READ ONLY は `ensure_writer_with` で必ず `25006` になり `40001` の判定に到達しない。
  登録があると他セッションの commit が足跡を計算し、記録を `G_s` より新しい分だけ保持させられるため、
  その負荷を READ ONLY が他セッションへ掛けないようにする。`BEGIN READ ONLY` が他セッションの commit 中に
  待たされることもない。
- **読み取り集合**: `read_set_scope` は READ ONLY で `None`。読み取り集合は空のまま。
- **世代**: `snapshot_generation` は未登録の 0（暗黙 Tx と同じ扱いで、判定には使わない）。
- **EXPLAIN**: writer を取らないことだけを保証する。検証は従来どおり最新の確定カタログ（#2403 の既存契約）。
- **上限**: 持続時間・文数は `BEGIN` から数え、アクセスモードに関係なく効く。
- 並行のスナップショット一貫性・テナント境界は #1935 で検証済み（`tests/sql_t01_39/sql38_read_only_concurrency.rs`・`core/deferred_writer_tests.rs`）。`USING PLAN` 付き SELECT と `EXPLAIN` は文ごとに最新の確定状態を読む既知の残りのため、一貫性の対象外（writer を取らないことだけを確かめる）。

## savepoint のクラッシュ耐性（Issue #1948・SQL-69・RECOVER-5 ポインタ）

`ROLLBACK TO`・`RELEASE` を含む明示 Tx を書くプロセスを SIGKILL し、再オープン後の永続状態を検証する。
既存の `crash-test-sequence` ジョブ（`scripts/crash_test_sequence.sh`・`crates/engine/examples/crash_tool_sequence.rs`
の `*-savepoint` サブコマンド）へ段を足した。本番コードの変更はなく、新しい CI ジョブも作らない
（必須チェック名を増やさないため）。

- **Tx の形**: 書き込み前に作った savepoint だけが `ROLLBACK TO` できる（#1943）ので、常に
  `BEGIN` → `SAVEPOINT` → 書き込みの順にする。反復 `k` の形は `k % 3` で決める。0 は巻き戻した
  `operation_id` を同じ Tx 内で再利用する形、1 は `RELEASE`、2 は入れ子の巻き戻しと基底の `RELEASE`。
- **オラクル**: (1) 巻き戻した行（`j = 9`）が存在しない、(2) commit 済みの `k` は `j` が `{1, 2}` ちょうど、
  (3) 適用済みの `k` が 0 からの連続、(4) 台帳が適用済みの `k` とちょうど一致、(5) 第 2 テナントは不変。
- **決定的 kill 段**: `write-savepoint-pause` が `ROLLBACK TO` 直後・`RELEASE` 直後・COMMIT 直後で停止し、
  SIGKILL 後の適用済み個数が `PAUSED` 行の期待値と完全に一致することを確かめる。
- **finish**: 同一文の再送は `23505`、巻き戻した内容での再送は `22023`（台帳は commit した内容を保持）。
- **対象外**: 書き込み後に作った savepoint（Issue #2879 で巻き戻せるようになったが、crash 段は
  追加していない。復元・再適用は COMMIT 前の未確定状態への操作で、確定は従来の単一 commit だけのため）、
  wire-server 経由の試験、`WriteDurability::None` 構成。

## PL/pgSQL の内部 savepoint（Issue #2227・SQL-70）

`EXCEPTION` 節つきの PL/pgSQL ブロックは、本体の前に `SessionTransaction::pl_savepoint_push` で内部 savepoint を積み、
捕捉時に `pl_rollback_to`、全出口で `pl_release` する。利用者の `SAVEPOINT` と同じ `SavepointStack` を使い、
不変条件 `[Restorable…, Unrestorable…]` を保つ。名前は NUL を含み利用者が書けないため `RELEASE`／`ROLLBACK TO` から
見えず、文数に計上せず、暗黙 Tx でも積める。巻き戻せない（`Unrestorable`・一時表を使った Tx）ときは捕捉せず `0A000`
で Tx を失敗させる（`FailedRecoverable` でも内部エントリは `pl_release` で必ず除去する）。詳細は
[plpgsql-subset.md](plpgsql-subset.md)「Issue #2227 追記」節。Issue #2879 の差分方式は利用者の `SAVEPOINT`
だけに適用し、内部 savepoint は従来のまま（書き込み後・一時表使用中は `0A000`）にした。ブロックごとに全テーブル
走査が走る性能リスクを避けるため。不変条件は `Imaged` を含め「巻き戻せる種別と `Unrestorable` の混在」。

## 明示トランザクション複数文のクラッシュ耐性（Issue #2415・SQL-31・TABLE-10 ポインタ）

crash 道具 `crates/engine/examples/crash_tool_cross_table.rs` の `txn` モードは、SQL 表層（`execute_sql_in_txn`）だけで 3 表（`xt_ledger`・`xt_items`・`xt_batches`）をまたぐ明示トランザクションを繰り返す。親は TASK-332。

- 1 Tx の文列: `BEGIN` → 条件付き `UPDATE`（`WHERE id = 0 AND applied = <期待値>`）→ `INSERT`（明細を 2 文に分割）→ `INSERT`（バッチ）→ `COMMIT`。
- writer は `BEGIN` ではなく最初の書き込み文で取得される（Issue #2396）。そのため Tx 内で `SELECT` して条件を決めず、期待値を `UPDATE` の `WHERE` に畳み込み、`BEGIN` 直後の最初の文を書き込み文にする。どの文でも `55P03`・`40001` が起こりうる前提で、失敗時は `ROLLBACK` して `wire_code` だけを報告する。
- `verify`: 台帳の適用数 S に対し、バッチ表が 0..S の連番・明細表が 0..S×4 の連番かつ導出 payload と一致、表間の件数一致、S が 0 なら失敗、別テナントから 0 行であること。1 表だけ進んだ／戻った状態（部分コミット）は失敗になる。
- `self-check txn`: 完全な Tx は ok、台帳・明細・バッチのどれか 1 つだけ進めた DB と空 DB は ng になることを確かめ、オラクルの空振りを防ぐ。
- `scripts/crash_test_cross_table.sh` が既存の `crash-test-cross-table` ジョブ内で batch・txn の 2 段を同じ検査（SIGKILL の終了コード 137・acked 下限・行数の単調増加）で実行する。
- 申し送り: kill 位置の制御と中断未観測の検査は #2416 で実装済み（次節）。DDL は #2417（道具）・#2418（kill 位置の分類）で実装済み。

## 明示トランザクションの kill 位置制御（Issue #2416・PERSIST-1・SQL-31・TABLE-10 ポインタ）

- 道具は 1 Tx の文列を `run_one_txn` に共通化し、観測点 4 種（台帳 `UPDATE` 直後・明細前半 `INSERT` 直後・バッチ `INSERT` 直後で `COMMIT` 前・`COMMIT` が `Ok` を返した直後）を通知する。ランダム kill 用の `write ... txn` と決定的 kill 用の `write-pause` が同じ Tx 本体を使う。
- 出力プロトコル: `write ... txn` は台帳 `UPDATE` 直後に `IN_TXN batch=<k>`、`COMMIT` 成功後に `COMMITTED batch=<k> rows=<n>` を出す。`write-pause <db> <in-txn|before-commit|after-commit> <warmup>` は `warmup` 件をコミットしたのち、指定点で `PAUSED point=<p> batch=<k> expect_rows=<n> expect_batches=<m>` を出して停止する（上限 60 秒。SIGKILL が来なければ非 0 終了）。
- 期待値: 途中・COMMIT 直前の kill では当該 Tx は何も残らず、COMMIT 直後の kill では全部残る。`COMMIT` は redb の Immediate commit を同期的に行い、ack 前でも `Ok` 返却後は永続済みのため、直後は完全一致で検証できる。
- `scripts/crash_test_txn_kill_points.sh`（`make crash-test-txn-kill-points`）が 3 点をセットごとに実行し、PAUSED が最後の進行行であること・終了コード 137・verify の `rows`／`batches` が期待値と完全一致することを確かめる。観測できなかった点があれば失敗にする。
- ランダム段（`crash_test_cross_table.sh` の txn 段）は最後の進行行で kill 位置を分類し、`rows <= acked + 4` の上限検査を足し、txn 段全体で `IN_TXN` を 1 度も観測しなければ失敗にする。判定を段全体にするのは遅い runner での不安定化を避けるため（3 点の網羅は決定的段が担う）。
- 実行場所: 既存の `crash-test-cross-table` ジョブの step（必須チェック名は不変）。DDL の道具は #2417、kill 位置の分類は #2418、DDL エラー・`55P03` は #2419。

## DDL を含む明示トランザクションの crash テスト（Issue #3318・SQL-80・SQL-31・SQL-23・SQL-52・TABLE-22・TABLE-36・TABLE-44・TASK-349 ポインタ）

- 道具は `crates/engine/examples/crash_tool_txn_ddl.rs`（`write`・`write-pause`・`verify`・`self-check`）。engine の本番コードは変えず、公開 API の `execute_sql_in_txn` だけで Tx を組む。
- 文列（Tx k）: `CREATE TABLE td_<k>`・空の表への `CREATE UNIQUE INDEX`・行の `INSERT`（in-txn 点）・スカラー `CREATE INDEX`・既存の台帳 `td_log` への `INSERT`（before-commit 点）・`COMMIT`（after-commit 点）。
- 期待: in-txn・before-commit では当該 Tx のカタログ・行・索引宣言・物理構造・台帳行が全く残らず、after-commit では全部残る。`verify` は表集合が連続した通番であること・索引宣言が各 Tx の 2 件ちょうどであること・行と台帳行の完全一致・一意索引の読み取り専用検証と重複拒否・スカラー索引の読み出し一致・未 commit の Tx の物理表の残骸なし・別テナントから行が見えないことを fail-closed で確かめる。`self-check` が負の対照を持つ。
- ランダム段: `write` が `IN_TXN`・`COMMIT_SENT`（`COMMIT` の直前。間に待機なし）・`COMMITTED` を出し、最後の進行行が `COMMIT_SENT` なら Tx 数は ack 済み n か n+1、それ以外は n と完全一致。`IN_TXN` を 1 度も観測しなければ失敗。`COMMIT_SENT` の観測は必須にしない（COMMIT は短く遅い runner で不安定になるため。redb commit の前後は決定的段が毎回検査する）。
- 対応しない: `commit_active` の redb commit 前後への同期点の追加。本番コードの変更と feature 付きの別ビルドが要るため。
- 実行場所: `scripts/crash_test_txn_kill_points.sh` の段 B（決定的）・段 C（ランダム）。既存の `crash-test-cross-table` ジョブの step（必須チェック名は不変）。

## 失敗時の台帳非記録と読み取り文の `USING OPERATION_ID`（Issue #2068・RECOVER-12・RECOVER-9・SQL-10 ポインタ）

- 台帳エントリは `COMMIT` と同じ redb の write txn に載る。`ROLLBACK`・接続断・事前拒否（`23502`・`42601`）の後には何も残らず、新しい `BEGIN` の内側で同じ `operation_id` を（別の内容でも）使える。この性質は共有 write txn の abort で台帳も同時に消える既存の仕組みから出るもので、追加のコードは無い（本番コードの変更なし）。
- NOT NULL 違反（`23502`）は台帳照合の後に起きうるため、失敗した文の台帳が共有 write txn に書かれうる。Tx が `Failed` から `ROLLBACK` で破棄されるので残らない。
- 読み取り文（kNN・走査・集約・定数・`EXPLAIN SELECT`）に付けた `USING OPERATION_ID` は、autocommit・明示 Tx・`BEGIN READ ONLY` のすべてで `42601` により拒否される（無視されて受理される形は無い）。kNN の形は USING 句の未対応、それ以外は文末の余剰トークンとして拒否される。明示 Tx は `Failed` へ遷移し、ID は台帳にも Tx 内の使用済み ID にも登録されない。READ ONLY の Tx でも parse の段で `42601` になり `25006` には届かない。
- 範囲外: `ROLLBACK TO` 後の再利用（`sql69_savepoint_*` が担当）・wire 層越しの射影・暗黙トランザクション（`wire16_implicit_txn.rs`）。

## 末尾 `;` の扱い（Issue #3171・SQL-31・SQL-38・SQL-69・WIRE-15・WIRE-16 ポインタ）

本節は判断の記録のみで、spec 本文は転記しない。

- 背景: psql の `-f`／`-c` は文末に `;` を付けて 1 メッセージに 1 文ずつ送る。簡易クエリの分割器は
  唯一の `;` が文末にあるとき元テキストをそのまま engine へ渡すため、Tx 制御文・`SET TRANSACTION`・
  `FETCH`・`CLOSE` の専用検証器が末尾の `;` を余剰トークンとして `42601` にしていた。`BEGIN;` が失敗すると
  後続の文が autocommit で実行される。拡張クエリの `Parse("BEGIN;")` も同じ検証器を通る。
- 判断 1: 末尾の単一 `;` は各検証器の入口で外す（`sql::lexer::strip_one_trailing_semicolon`）。
  検証器の呼び出し元は `core.rs` の 1 か所で、振り分けは先頭語だけを見るため `core.rs` は変えない。
  `is_rollback_statement`／`is_allowed_while_failed` も先頭語しか見ないので、`Failed` 中の `ROLLBACK;` が戻れる。
- 判断 2: 外すのは 1 個だけにする。`BEGIN;;`・`BEGIN; ;`、途中の `;`（`BEGIN; COMMIT`）は
  engine 入口では `42601`（fail-closed）。一般の文（`expect_end_of_statement`）と `LOCK` も末尾 1 個しか
  受理しないため、文の種類で受理範囲がずれないようにそろえた。簡易クエリでは分割器が空文を捨てるので
  `BEGIN;;` は従来どおり通る。
- 判断 3: `COMMIT AND CHAIN;`・`PREPARE TRANSACTION ...;` は `;` を外したあとも従来どおり `0A000`。
- `DECLARE ... FOR SELECT ...;` は内側 SELECT の検証が末尾 `;` を 1 個受理するため、検証器は変えていない。
- テスト: `crates/engine/tests/sql_t01_39/sql31_trailing_semicolon.rs`・
  `crates/wire-server/tests/wire_proto/sql31_trailing_semicolon.rs`、単体テストは `sql/transaction.rs`・
  `sql/cursor.rs`・`sql/lexer.rs`。

### #3546 の実装記録（DDL 済みの Tx の UPDATE・DELETE・TRUNCATE。SQL-80）

- **結線**: `EngineCore::dml_table_schema` を設け、`UPDATE`・`DELETE`（単一行・述語形・`RETURNING`）の束縛が読む表スキーマを書き込み先に
  そろえた。`WriteTarget::InTxn` は共有 write txn、`Autocommit` は従来どおり確定済みカタログ。これで tenant 層の `expected_schema` 照合が
  同じ Tx で作った表・追加した列・索引と食い違わない。スレッドローカルのオーバーレイには頼らない（データ変更 CTE などからも呼ばれるため）。
  世代キャッシュには触れない（V4）。DML の実行本体は世代キャッシュを lookup も insert もしない。
- **許可リスト**: `check_post_ddl_statement` に `UPDATE`・`DELETE`・`TRUNCATE` を `INSERT` と同じ条件（DROP・SCHEMA の DDL の後でない）で加えた。
  トリガ本体の名前解決・型解決・変数と列の衝突検査は確定済みカタログを読むため、同じ Tx の DDL と食い違いうる。そこで、最上位の
  `UPDATE`・`DELETE`・`TRUNCATE` が行・文トリガを発火しうる場合は、書き込みの前に固定文言の `0A000` で拒否する（`check_post_ddl_triggers`。
  受け皿は #3533）。判定は共有 write txn 上のトリガ・外部キーのカタログだけで行い（対象表と、外部キーの参照アクションで波及しうる
  子表〔推移的。`TRUNCATE ... CASCADE` は連鎖で加わる表〕に、該当イベントのトリガがあるか）、行数・行の内容・他テナントの行に依存しない
  （0 件でも拒否する）。外部キーで波及する子表は、トリガの実行計画と同じ走査（`reject_referential_child_triggers`）で辿る
  （親の DELETE → ON DELETE の動作、親の UPDATE → ON UPDATE の動作。CASCADE は同じイベント、SET NULL・SET DEFAULT は UPDATE、
  NO ACTION・RESTRICT は何も起きない。表ごとにイベント別に訪問済みを持ち、自己参照・循環で止まる）。保守的な拒否: `WHEN` 付き・
  `UPDATE OF` 付きのトリガも、該当イベントを持てば数える（実際には発火しない場合も拒否する。受け皿は #3533）。
  無効化されたトリガ・継承・パーティション表は SQL 表層に無い。判定は読み取り専用 Tx（`25006`）の後に走り、対象は `search_path`
  解決後の内部キーで引く。セッションの一時表へ振り分けた文は永続側のトリガ判定の対象外。`TRUNCATE` の対象集合は実行本体と同じ
  `truncate_closure_in_txn`（重複除去・上限つき）で求める。子表・外部キーの走査には間引き付きの中断確認（`57014`）を入れる（この判定の
  新しい経路だけ。既存の DML・COMMIT・分割実行の走査は変えない）。書き込み権限ゲート（`42501`）は構文解析で先に走る。表・索引の DDL は運用者権限（所有者相当で ACL 照会の
  対象外）を要求するため、DDL 済みの Tx に ACL の対象になる主体は到達せず、トリガの有無が権限の無い主体へ見える経路は無い。`INSERT` 起点の発火（本体・トリガ本体の中の
  `UPDATE`／`DELETE`・`ON CONFLICT DO UPDATE`・外部キーの連鎖）は main と同じく通す。拡張クエリの Execute は Issue #3551 で簡易クエリと同じ受理範囲になり、この判定（`check_post_ddl_triggers`）も同じ関数が行う。
  PL/pgSQL（`DO`・ルーチン呼び出し）からの `UPDATE`・`DELETE`・`TRUNCATE` も DDL 後は到達しない。
- **`search_path` の解決**: 未修飾名の解決（`with_search_path_lookup`）の表の存在確認は、DDL を積んだ Tx の文の区間では `sql::txn_overlay` の
  重ね見も参照する。確定済みカタログだけを見ると、同じ Tx で作った `public.t`（`search_path = public, s` では先順位）を見落とし、後順位の確定済みの同名表（`s.t`）へ解決して別の表を
  変更してしまう。同名表が複数の SCHEMA にあるときの更新先は回帰テストで固定した。
- **`TRUNCATE` の `RESTART IDENTITY`**: 連鎖後の対象に所有 SEQUENCE（IDENTITY 列）を持つ表があると、Tx 内では `0A000` で拒否する
  （`truncate_tables_unchecked` の既存の規則。DDL 済みの Tx でも同じ）。許可リストの `TRUNCATE` は `RESTART IDENTITY` 無し、または所有 SEQUENCE の無い表に限る。
- **残した `0A000`**: `UPDATE ... FROM`・`DELETE ... USING`（独自の read txn を開く）・`MERGE`・データ変更 CTE（簡易クエリは #3967 で受理）・ビュー経由の更新は #3533（`UPDATE ... FROM` の実表・簡易クエリの形は #3718 で受理）。DROP の後は #3549 で受理した。
- **PG17 との照合**: 本記録の時点では未照合だった。Issue #3698 で実測し、結果は「PG17 との差（Issue #3698）」節にある。
- **PL/pgSQL の衝突検出（`42702`）と権限ゲートの順序**: 本 Issue の範囲外（main のまま）。受け皿は #3637（最上位 `FROM` の衝突の見落としは #3636）。

### #3548 の実装記録（DDL 済みの Tx の INSERT ... SELECT・ON CONFLICT ON CONSTRAINT・ファイル形 INSERT。SQL-80）

- **読み取り源の規則**: #3546 の `dml_table_schema` と同じ。書き込み先が `InTxn` なら共有 write txn、`Autocommit` なら確定済みカタログを読む。
  実行本体で重ね見（`sql::txn_overlay`）には新たに頼らない。解析段（`parse_insert_select` の `TableLookup`）は従来どおり重ね見を使う。
- **`INSERT ... SELECT`**: 実行本体（`execute_insert_select`）の挿入先スキーマを `dml_table_schema` に替えた。束縛（`bind_insert_select`）は
  DDL を積んだ Tx の実行腕だけが共有 write txn を渡す（`execute_parsed_insert_select` の `bind_from_writer`）。渡されたとき、挿入先スキーマ・
  `ON CONFLICT ON CONSTRAINT` の索引名の判定・内側 SELECT の結果列（Describe）を write txn から読む。Describe 側は
  `describe_parsed_in_session_src` に `writer` を足し、`describe_table_schema(s)`・`describe_cte_slot` が `writer` を優先する。`writer` が
  `Some` のときは、スキーマだけで列を導ける読み取りの形（`USING PLAN` なしの `Select`・`Aggregate`・`Scan`・`Join`・`SetOperation`・`ConstSelect`）
  以外を、確定済みカタログの古い内容で束縛しないよう `0A000` で拒否する（fail-closed）。autocommit・DDL を積んでいない Tx・Describe・
  `EXPLAIN` は `writer` を渡さず挙動を変えない。内側 SELECT の評価は既存の `execute_read_statement_with_limits(write_txn)` で、世代キャッシュを通らない
  （V4。キャッシュに write txn の内容を載せない）。
- **許可リスト**: `check_post_ddl_statement` に `INSERT ... SELECT` の腕を足した。内側の文の種類は `post_ddl_read_allowed` で判定し、最上位の
  読み取りの判定と共有する。内側が再帰 CTE・評価後射影形ビュー・集合返却関数・matview・ルーチン呼び出し・`USING PLAN` のときは従来どおり `0A000`
  （受け皿は #3533）。SCHEMA の DDL の後の扱いは変えない。`dropped` の Tx（#3549）の `INSERT ... SELECT` は受理し、トリガ判定（`check_post_ddl_triggers`）は `INSERT ... VALUES` と同じく対象表の INSERT（`ON CONFLICT DO UPDATE` は UPDATE も）を数える（#3549 マージ後の統合時に追加）。
  （履歴の記録。#3695 でルーチン呼び出し・matview・集計＋窓を受理に変え、`USING PLAN`・集合返却関数・再帰 CTE は DDL に依らない拒否として固定した。評価後射影形ビュー・単純形ビューは #3769。「#3695 の実装記録」）
- **`ON CONFLICT ON CONSTRAINT`**: `reject_index_derived_conflict_constraint` が読み取り源（共有 write txn または確定済み）を受ける。write txn の
  索引カタログを引く既存の `unique_index_def_for_table_in_txn` を共有する（`ALTER TABLE DROP CONSTRAINT` と同じ判定）。`CREATE UNIQUE INDEX` 由来の
  名前と存在しない名前は `42704`、同じ Tx で作った制約名（`CREATE TABLE` の PK・`CONSTRAINT .. UNIQUE`・`ALTER TABLE ADD CONSTRAINT`）は受理する。
  重ね見の区間で読み取り源が確定済みになる呼び出しが残った場合は、防御として従来の `0A000` を返す（fail-open にしない）。
- **ファイル形 `INSERT`**: `execute_insert_form` の `0A000` を外した。チャンク化段（`incremental::chunk_phase`）が読むスキーマ（ベクトル次元）は
  呼び出し元が選んだ読み取り源から引く（`index_file` が `target` を見て `InTxn` は共有 write txn、`Autocommit` は確定済み）。バッチ経路は autocommit 専用で
  確定済みのまま。置換書き込み（`replace_typed_rows_by_text_key`）は元から write txn のスキーマを読む。
- **トリガ**: `INSERT ... SELECT`（`ON CONFLICT DO UPDATE` を含む）起点の発火は、`INSERT ... VALUES` と同じ方針で通す。`check_post_ddl_triggers` の対象には
  加えない（`dropped` の Tx だけ #3549 との統合で対象に加えた。#3549 の記録を参照）。トリガ本体が確定済みカタログを読む件は #3546 と同じく受け皿 #3533 のまま。
- **テナント境界**: 内側 SELECT は既存の RLS を適用する読み取り経路でしか評価しない。挿入行の所有テナントと可視性は書き込み段が固定する。
  3 テナントの結合テスト（`sql80_txn_table_ddl.rs`）で、他テナントの行が結果・件数・`RETURNING` に出ないこと、同じキーへの `ON CONFLICT ON CONSTRAINT` が
  他テナントの行を更新しないこと、ファイル形の置換が他テナントの行を消さないことを固定した。
- **残した `0A000`**: 内側が結線外の形（上記）・`removed` の後（#3533。`dropped` の後は #3549 で受理）・`EXPLAIN INSERT ... SELECT`（#3533）・`dropped` の後の `EXPLAIN`・`COPY`（#3533。`dropped` でない Tx の `COPY`・`EXPLAIN INSERT ... VALUES` は #3550 で受理）・拡張クエリの Execute・Describe（#3551 で受理。拡張クエリの `COPY` は #3533）・
  トリガ本体の確定済みカタログ参照（#3533）。
- **PG17 との照合**: 本記録の時点では未照合だった。Issue #3698 で実測し、結果は「PG17 との差（Issue #3698）」節にある。既知の PG の挙動（`INSERT ... SELECT` の `INSERT 0 n` のタグ、
  `ON CONFLICT ON CONSTRAINT` に一意索引名を渡したときの `42704`）に合わせ、DDL を積んでいない Tx との結果・SQLSTATE の一致を結合テストで固定した。受け皿は #3533。

### #3549 の実装記録（DDL 済みの Tx で DROP の後の参照を受理する。SQL-80）

- **印の分割**: `TxnDdlState` に `dropped` を加えた。`removed` は「後続の参照をまだ結線していない形」の印のままで、`check_post_ddl_statement` の許可リストはこちらだけを見る。`dropped` は許可リストを閉じず、重ね見（`sql::txn_overlay`）が消えた表・ビューを「無い」とする。savepoint の印（`WriteMarks::ddl_dropped`）でも保存・復元する。
- **各 DDL の印**:

| DDL | 印 |
| --- | --- |
| `DROP TABLE`（matview を道連れにしない。SERIAL・IDENTITY の所有 SEQUENCE の道連れを含む。#3780） | `dropped` |
| `DROP TABLE`（CASCADE で matview が消える。#3786） | `dropped` |
| `DROP INDEX` | `dropped` |
| `DROP VIEW`（CASCADE で matview が消える形を含む。#3720・#3786） | `dropped` |
| `DROP SEQUENCE`（#3779） | `dropped`（`ddl_evict` を積む。同名の再作成は厳格側） |
| `ALTER SEQUENCE` の RESTART・オプション変更（#3779） | 印なし |
| `DROP TYPE`（`public` の ENUM。#3781） | 印なし（`CREATE TYPE` と同じ。型は関係と名前空間が別） |
| `DROP TYPE`（SCHEMA 配下の ENUM。#4023） | 印なし（public と同じ。`IF EXISTS` の skip は印を戻す） |
| `RENAME TO`（public の表・SEQUENCE の単独形で、改名先が確定済みカタログに無い。#3782） | `renamed`＋`dropped`（下の「#3782 の実装記録」） |
| SCHEMA 配下や改名先が確定済みの `RENAME TO`・SCHEMA 配下の `RENAME COLUMN`（public の `RENAME COLUMN` は #3783 で `column_renamed`） | `removed`（従来どおり。受け皿 #3533。`DROP CONSTRAINT` は #3740 で plain な DDL 済み Tx へ） |
| `dropped` の Tx での `CREATE TABLE`・`CREATE VIEW`・`CREATE SEQUENCE` が、確定済みカタログに在る同じ種類の名前の作り直し | `recreated`（#3784。「#3784 の実装記録」） |
| 同上で、種類の違う取り直し・改名済み・SCHEMA 配下の取り直し、SCHEMA 配下・改名済み・matview 等の自動名の取り直し（結線済みの種類の自動名は `recreated`。#3785） | `removed`（受け皿 #3533） |
| SCHEMA 配下の `DROP TABLE`・`DROP VIEW`・`DROP SEQUENCE`・`DROP INDEX`、`SET SCHEMA` | `removed`（SCHEMA 配下の DROP（`DROP INDEX` を除く）と `SET SCHEMA` は `schema_relations_dropped` も立つ。受け皿 #3533） |
| 同じ Tx で消した名前を再利用する CTAS、既存のビューを置換するか消した名前を再利用する `CREATE OR REPLACE VIEW`、消した SEQUENCE/ビューの名前での `CREATE INDEX` | `removed`（新しい名前への作成は `removed` を立てない。受け皿 #3533） |

注: SCHEMA 配下の `DROP`・`SET SCHEMA` の行は当時の印。現在の印と閉じ方は「#4338 の実装記録」を参照（`schema_relations_dropped` は `schema_relation_names_changed` に改名した。`removed` を立てるのは結線していない形だけ）。

> **現状（#4335 で改めた）**: 取り直し（種類違い・改名済み・自動名・CTAS・`CREATE INDEX`）と `CREATE OR REPLACE VIEW` の置換・再作成は、SCHEMA 配下を除き `recreated`（「#4335 の実装記録」）。

- **ビュー**: `dropped` の Tx は、名前を解決しうる文で write txn の非表の関係のキーを走査する（`non_table_scanned`。`view_definition` は writer を受け取れないため点照会にできず、この走査だけが残る。受け皿は #3533）。確定済みカタログに在り write txn に無いビューは同じ Tx で消えているため、`TableLookup::view_definition` は `Ok(None)` を返し、呼び出し元が表として引き直して `42P01` になる。走査していない・write txn に在るビューは従来どおり `0A000`。
- **`search_path`**: 同じ Tx で DROP 済みの表（重ね見が `Some(None)`）は `OverlayRelation::DroppedInWriteTxn` とし、存在判定は偽にする。後順位の SCHEMA の同名の表へ解決する（PG と同じ）。
- **トリガ**: `dropped` の Tx の `INSERT`・`INSERT ... SELECT`（#3548 と同じ規則。`ON CONFLICT DO UPDATE` は UPDATE も数える）は、対象表に該当イベントのトリガがあれば書き込みの前に `0A000`（`check_post_ddl_triggers`。判定は write txn のカタログだけで、データに依存しない。受け皿 #3533）。
- **キャッシュ（V4）**: 世代を鍵にするキャッシュへ write txn の内容を載せる経路は作っていない。ROLLBACK 後に別セッションの結果が元に戻ることは結合テストで固定した。
- **結線していない形（fail-closed）**: 拡張クエリの Execute は #3551 で受理済み（拡張クエリの `COPY` は #3533）、`dropped` でない Tx の `EXPLAIN`・`COPY` は #3550 で受理済み（`dropped` の後の `EXPLAIN`・`COPY` は #3533）、`INSERT ... SELECT`・`ON CONFLICT ON CONSTRAINT` は #3548 で受理済み（`dropped` の Tx でも通る）、`UPDATE ... FROM` 等は #3533、名前解決の存在判定の全走査は #3633 で点照会へ置き換え済み（`view_definition` 用の走査だけが残り、受け皿は #3533）。
- **PG17 との照合**: PG17 実機での照合は「PG17 との差（Issue #3698）」節で実施した（テストの期待値は既知の PG17 の SQLSTATE にそろえていた）。
- テストは `tests/sql_t40_up/sql3549_txn_after_drop.rs` と、wire-server の `sql80_txn_table_ddl.rs` の psql 形で固定している。

### #3622 の実装記録（`ROLLBACK TO` と commit 記録の足跡の巻き戻し。#3623・#3624・#3625・#3626。SQL-69・SQL-80 ポインタ）

- **問題**: `ROLLBACK TO` は redb の状態と `WriteMarks` だけを戻し、commit 記録の足跡を戻さなかった。
  (1) 変更ログの表イベント（`Dropped`・`Renamed`）が残り、COMMIT 時にその表が全行記録の対象になる。大きな表を DROP して
  取り消した Tx が、無関係な小さい書き込みの COMMIT でペイロード上限（`CommitFootprintUnrecordable`）に当たる。
  (2) `commit_log::note_ddl` の印が残り、取り消した DDL が `CommitSession::prepare` の記録に載り、並行する Tx が誤って `40001` になる
- **水位**: `WriteMarks` に `change_log_events`（表イベントの個数）と `commit_log_ddl_marks`（DDL 印が新しく立った順の列の長さ）を足し、
  `SAVEPOINT` 時点で控える。writer が未取得なら frame が無いので 0（後から取得された writer の足跡は全部 savepoint より後）。
  DDL 印は単調に立つだけの集合なので、集合の複製ではなく「false から true に変わった表の列」の長さを水位にする。
  同じ表に savepoint の前後で印がある場合、後の `note_ddl` は列に積まれず（すでに true）、切り詰めても前の印は残る
- **戻す位置**: `restore_at`（利用者の `ROLLBACK TO`・失敗からの復帰・PL/pgSQL の内部 savepoint の共通の本体）の、redb の復元・差分の
  再適用・世代の突き合わせがすべて成功した後。差分の再適用（`table_image::apply`。呼び出し元は `restore_at` だけ）の表削除は、イベントを積まない専用の削除にした。
  削除する表は基底に在って savepoint 時点に無い表（savepoint より前に DROP・改名済み）に限り、そのイベントは水位より前に残っている。
  積み直すと `max_events` を超えて frame が overflow し、切り詰めても戻らず、上限内の Tx の COMMIT が拒否される。同名の DROP と再作成は
  差分（delta）側の経路で、削除は行わない。既に立った overflow による拒否は維持する
- **再適用が積むキー（解消）**: 再適用の行の書き戻しがキーを frame へ積み、同名の GIN 索引の作り直しなどで `max_keys` を超えて上限内の Tx の COMMIT が拒否され得た問題は、#3644 で解消した（「#3644 の実装記録」）
- **変更ログの上限超過は `ROLLBACK TO` で戻らない（解消）**: 変更ログの frame が一度でもキー数・キー量の上限（`max_keys`・
  `max_key_bytes`）を超えると `overflow` が立ち、記録済みのキーも捨てられ、savepoint より後の文を `ROLLBACK TO` で取り消しても
  COMMIT が `CommitFootprintUnrecordable`（`54000`）で拒否されていた（拒否側。記録の誤りも欠落も無い。main から在る挙動）。
  (a)〜(d) の影響・範囲・失敗の向き・受け皿は、#3709 で解消した（「#3709 の実装記録」）
- **残ったキーの記録（#3639 の P1）**: 変更ログの書いたキーは戻さないため、`ROLLBACK TO` で取り消した INSERT のキーが frame に残る。
  main は取り消した DROP の表を `Dropped` による全行記録にしてキー集合を読み飛ばしていたが、イベントを戻すと表は `Keys` 記録になり、
  現在値の無い取り消し済みのキーが `removes` に積まれてペイロードを消費し、大量 INSERT の取り消しで COMMIT が `54000` で拒否され得た
  （main からの退行）。そこで `Keys` 記録の組み立て（`table_image::ReadMode::KeysSince`）は、現在値が無いキーのうち**基底（Tx 開始時の
  確定状態）にも無いもの**を `removes` へ積まず、課金もしない。根拠:
  - 記録は「基底 → 最終」の差分。基底にも最終にも無いキーの remove は no-op で、差分に含まれない
  - 基底は書き込みトランザクションの開始時点の確定状態で、writer gate により直前の commit と一致する。再生側（PITR・レプリカ・
    増分バックアップの適用）は `apply_change` で `removes` を `remove` として適用し、存在しないキーの remove は no-op。
    記録の基底が直前の確定状態であることを前提にしており、基底に無いキーの remove に意味を持たせる経路は無い
  - 検査はキー集合のまま（`verify_footprint` の行数の変化とキー数の比較は変えない）。除外するのは記録だけ
  - 追加コストは現在値の無いキーごとの基底の 1 回の引き。走査する件数を抑えるのは frame の `max_keys`（キー数）・`max_key_bytes` で、
    `build_body` の `Meter` は期限を持たず（`None`）、ペイロード上限は基底にも最終にも無いキーを課金しないため、この走査
    （現在値と基底の検索）のコストをペイロード上限は抑えない（COMMIT 時に収集済みキーの上限まで引き得る）。基底の表の読み取りの
    失敗・型の不一致は記録不能として拒否する（拒否側）
  - 副作用: 同じ Tx で書いて消した新規キー（基底に無い）の remove は記録されなくなる（従来は no-op の remove が載っていた）。
    変更ログのオラクル試験の「記録した値が現在値と一致する」検査は余分な記録を許すため、記録が減っても整合する
  - 記録の大きさ: `Keys` が積むのは、キー集合のうち最終に在るものの現在値と、基底に在って最終に無いものの remove だけで、
    最終の行数と基底の行数の和を超えない（取り消し済みの新規キーの数には依存しない）
  `Dropped`・`Renamed` を戻した表の組み合わせ（DROP・索引の DROP・savepoint 前に書いた行＋後の DROP・後の大量 DELETE／TRUNCATE と DROP・
  入れ子・同じ savepoint への複数回）は、変更ログのオラクル試験 `rollback_to_with_surviving_keys_records_the_real_diff` が実差分との
  突き合わせと再生で固定する。RENAME は Tx 内で未受理（#3597 の後に同じ仕組みで戻る。`Renamed` は単体で固定）。同じ Tx で作った表は
  基底に無く、イベントによらず全行で記録されるため影響を受けない
- **Keys 記録が収まらないときの全行記録（#3639 の P1・型ごと）**: 基底に在るキーの remove を残す方針では、savepoint 前の大量 DELETE の
  基底キーが `removes` になり、main では全行記録（表の置換）で通っていた表がペイロード・要素数の上限で拒否され得る。場面ごとの対処をやめ、
  `build_body` の 1 か所で型ごと解く。`ROLLBACK TO` が取り消した表イベントに現れた表名を frame の `rolled_back` に控え（main で全行記録
  だった表と同じ集合）、その表の Keys 記録を組み立てるとき、同じ残り予算で全行記録（`dropped` と `created` に載せる表の置換）も試す。
  - 採る方: 各候補が、残りの要素数・残りの符号化後のバイト数（上限 − 累計）に収まるかを判定し、両方収まるなら、符号化後の大きさと
    要素数の両方で全行記録以下のときだけ Keys 記録、そうでなければ全行記録。片方だけ収まるならそれ。どちらも収まらなければ従来どおり
    `CommitFootprintUnrecordable`（54000）。判定は純関数 `choose_representation` に置き、境界を単体テストで固定する
  - 符号化後の大きさ: `Meter` の生バイト（キーと値）ではなく、エンコーダと共有する大きさ計算（`bytes_len`・`dropped_entry_len`・
    `created_entry_len`・`table_change_len`・`payload_len`。長さ 4 バイト・件数・shape・表名を含む）で求める。エンコーダ自身も
    `payload_len` で上限を先に判定し、単体テストが `payload_len` と実際の符号化結果の一致を確かめる（2 重管理にしない）。累計は
    固定費（`dropped`・`created`・`tables` の件数 12 バイト）と、通常の表・全行の表の符号化後の消費。残りのバイト数の判定は
    累計から求め、Keys 記録と全行記録の比較も同じ値で行う。生バイトでは Keys 記録（削除キー分）が大きくても、符号化後は全行記録
    （`dropped`・`created` の表名分）が大きくなり得るため、生バイトで選ぶと、収まる記録を選び損ねて符号化時に拒否される
  - 根拠: 表ごとの採用は main の表現（全行記録）以下の大きさで、残りの要素数・残りの符号化後のバイト数は表ごとの消費の和で決まるため、
    main が通った組み合わせは、要素数でも符号化後の大きさでも必ず main 以下の消費で通る。この類の退行が場面によらず無い。代替の対象は
    main で全行記録だった表名に限る
  - 試行の打ち切り: Keys 記録が収まるときは、全行記録の試行を、走査したバイトが Keys 記録の符号化後の大きさを超え、かつ行数が Keys 記録の
    要素数を超えた時点で打ち切る（その時点で全行記録は両方の指標で Keys 記録より大きく、採られない）。採られない試行が、表ごとに残り予算
    いっぱいまで読む増幅を避ける。選択結果は変わらない
  - 取り消した表名の保持: `rolled_back` の件数にも `max_events` の上限があり、超えたら frame の overflow と同じ扱い（積んだ分を捨て、
    その Tx の COMMIT を commit 前に拒否）にする。fail-closed
  - 再生: 全行記録は `dropped`（削除）→ `created`（作成）→ 行の適用で表の置換になる。基底に在る表に対してのみ用い（名前が基底に在るので
    再生側の「無い表の削除」の拒否に当たらない）、PITR・レプリカ・増分の適用・オラクルの再生は、main が `Dropped` の表に用いていた同じ表現を
    同じ経路で適用する。表ごとの付随状態（索引・GIN・採番・世代の副表）は別の物理表で、それぞれ独立に記録され、置換は物理表の内容を最終内容へ
    置き換えるだけなので、付随状態の扱いは変わらない。テストは、選ばれた表現（`dropped`・`created` に載るか）を固定し、記録を基底（準備が済んだ時点の全表の内容）へ実際に適用した結果が
    最終状態と一致することを `base_point`・`finish_from` で照合する
  - 判定の位置: 上限の判定は、frame の overflow（キー数・バイト・イベント数。組み立て前）と、組み立て段の残り予算・要素数・エンコード後の
    検査（`encode_record_with`）の 2 段。代替の判定は組み立て段の 1 か所（`build_body`）に置き、要素数は `element_count` と同じ数え方（Keys 記録は `tables` の 1 + 行の数、全行記録は `dropped` 1・`created` 1・`tables` 1 の 3 + 行の数）で
    表ごとに累計する。エンコード後の検査は最終の砦として残る
  - 順序: 取り消した表の判定は、通常の表の消費（バイト・要素数）を先に確定した後に、名前順で行う。通常の表の後続の消費を見落として全行記録を
    選び、組み立て後の検査で拒否する誤判定を避けるため。取り消した表が複数あり合計が上限ぎりぎりのときは、先の表の選択が後の表の余地を減らし
    得る（拒否側。main が通る組み合わせは、各表で main 以下の表現を選ぶので通る）
  - コスト: 対象表だけ 2 回読む（試行は `Meter` の複製で、各回とも残りのバイト予算で打ち切られる）
- **戻す対象**: 変更ログの表イベント、commit 記録の DDL 印
- **戻さない対象**: 変更ログの書いたキー（上位集合でよい。表が最終に無ければ読まれず、在れば現在値を読む。同じ物理名が Tx 内で別の型の組になる経路は無い。
  物理名は接頭辞ごとの型付き定義で生成され、キー型が接頭辞に固定されるため、イベントを戻した後の現在値の読み取りで型が食い違わない）、commit 記録の行の足跡
  （余分に残るだけで偽陰性を生まない。表の結線も残すので、書き込み表の結線漏れの拒否は起きない。足跡の空の要素が残る状態は `note_table` が作る状態と同じ）、`overflow`（一度立てば維持。
  拒否側）、採番状態
- **fail-closed**: 安全性の根拠は、復元後の redb の状態が savepoint 時点の状態に等しく（状態の復元は redb の基底復元と保存した差分の再適用が担う。世代の突き合わせ〔`collect_dirty_tables`〕は変更表の集合だけを比べる補助検査で、行の内容や世代値の差は検出しない）、その状態を作った
  DROP・rename のイベントと DDL 印がすべて水位より前にあること。水位は復元が成立した後にしか適用しない。変更ログ側の検査
  （`verify_footprint`。基底に在って最終に無い表のイベント欠落・世代カウンタ表のキー欠落・行数の変化がキー数を超える書き込みを拒否）は
  補助で、同名の DROP と再作成のようにイベントの欠落を検出できない場合もあるため、検査には頼らない。変更ログのオラクル試験
  （`storage/change_log/oracle_tests.rs`。`cfg(test)` で常時有効）が各 commit の記録を実差分と突き合わせ、再生結果を最終状態と照合する
- **`note_ddl` の遅延との関係**: #3597 は `note_ddl` を最後の中断確認の後に積む（積んだ後に拒否・中断されても印を残さない）。
  本記録の水位は積まれた印の個数なので、積む位置が後ろへ動いても成り立つ。印を積んだ後に `ROLLBACK TO` で取り消した印は列から外れ、
  積む前に中断された文は列に現れない。どちらの経路でも「savepoint の時点より後に立った印だけが外れる」
- **世代**: 表世代・グローバル世代の bump は redb の復元と世代の突き合わせで戻るため、本件は触れない
- **テスト**: `rollback_to_restores_table_events_to_the_savepoint_watermark`・
  `rolled_back_drop_does_not_force_a_full_table_record_over_the_payload_cap`・
  `rolled_back_drop_after_a_write_savepoint_does_not_exceed_the_payload_cap`（`change_log/oracle_tests.rs`）、
  `rollback_to_replay_does_not_overflow_the_event_limit_at_the_boundary`（同）、
  `rolled_back_alter_before_the_writer_is_not_a_conflict`・`rolled_back_ddl_after_a_write_savepoint_is_not_a_conflict`・
  `rolled_back_drop_table_is_not_a_conflict`・`ddl_before_the_savepoint_still_conflicts_after_rollback_to`
  （`sql80_txn_ddl_savepoint.rs`）、`rollback_events_to_keeps_events_before_the_mark_in_order`（`change_log.rs`。`Renamed` の連鎖）・
  `rollback_ddl_to_clears_only_marks_raised_after_the_mark`（`commit_log.rs`）

### #3644 の実装記録（`ROLLBACK TO` の差分の再適用が変更ログのキーを積まない。SQL-69・SQL-80・RECOVER-14 ポインタ）

- **問題**: `restore_at` の差分の再適用（`table_image::apply`）は行を `open_table_logged` で書き戻し、キーを capture frame へ積んでいた。
  物理表の一括削除（`delete_table`）は個々のキーを記録しないため、同名の GIN 索引を別の列で作り直すなどした Tx では、旧表にだけ在るキーが
  差分の `removes` に入り、再適用で初めて積まれて `max_keys`・`max_key_bytes` を超え得た。frame は overflow し、上限内の Tx の COMMIT が
  `CommitFootprintUnrecordable`（`54000`）で拒否された（拒否側。記録の誤りも欠落も無い。main から在った）
- **方針**: 再適用の書き戻しを、キーを積まない復元専用の開き方（`table_image::restore_table`。素の `open_table`）にした。
  表削除をイベントを積まない専用の削除にした #3639 と同じ扱い。`apply_change`（増分バックアップの適用）は記録つきの `apply_table` のまま
- **採らなかった方針**: 積むキーを savepoint 時点へ戻す案は、savepoint ごとのキー集合の複製（最大 `max_keys`）または追記順のログと水位が要り、
  `overflow` の復元の意味論も決める必要がある。これは「変更ログの上限超過は `ROLLBACK TO` で戻らない」(d) と同じ問題で、規模が大きいため本件の対象外（#3709 で解消した。「#3709 の実装記録」）
- **欠落しない根拠**: 差分に入る各キーが基底と異なる理由は次のどれかで、記録は足りている
  1. savepoint より前に `CapturingTable` 経由で書いた。キーは既に frame に在り、`ROLLBACK TO` でも戻さない
  2. savepoint より前に表を DROP・rename した。そのイベントは水位より前に残り、表は `touched` として全行で記録される
  3. Tx 内で作った表（基底に無い）。イベントによらず全行で記録される
  - 入れ子の savepoint で前の savepoint へ戻ると後の差分は捨てられ、再適用されるのは前の差分だけで、これにも 1〜3 が成り立つ。
    `verify_footprint` の検査は変えない（既に立った overflow による拒否も維持）
- **許可箇所**: 素の `open_table` の `#[allow(clippy::disallowed_methods)]` は `restore_table` の 1 箇所。`clippy.toml` の一覧へ `table_image.rs` を追記した
- **テスト**: 変更ログのオラクル試験 `rollback_to_replay_of_a_recreated_gin_index_does_not_push_keys_over_the_key_limit`（`oracle_tests.rs`）。
  `ROLLBACK TO` を含まない手順が通る最小の `max_keys`（`M0`）で `ROLLBACK TO` を含む手順も通り、`M0 - 1` では COMMIT が `54000` になる。
  `M0` は旧索引のキー数より小さく、修正前は必ず溢れる。記録の再生と最終状態の一致も照合する。修正前の main では `M0` で `54000` になり失敗する

### #3550 の実装記録（DDL 済みの Tx の EXPLAIN・COPY。SQL-80・SQL-75・WIRE-17・WIRE-20 ポインタ）

- **原則**: 「`EXPLAIN X` は X 自体が DDL 後に受理される場合に限って受理する」。`COPY` は同等の `INSERT`（FROM）・`SELECT`（TO）が受理される条件に限る。
  どちらも権限・ポリシー・ロール・トリガの DDL の後、SCHEMA の DDL の後、表・索引を DROP した後（#3549 で `dropped` を足した後も、`EXPLAIN`・`COPY` は結線していないため同じ。受け皿は #3533）は `0A000`（ACL・ポリシーは確定済みカタログから読まれるため、
  開けると fail-open になる）。読み取りは write txn から行い（V1・V5）、世代キーのキャッシュには載せない（V4）。
- **`EXPLAIN`**: `check_post_ddl_statement` が `explain_allowed_after_ddl` で結線済みの形だけ受理する。検索（`USING PLAN` の有無とも）・集計・広域取得・JOIN
  （実表のみ）・集合演算・インライン展開の CTE・`INSERT ... VALUES`・述語形 `UPDATE`／`DELETE`・`ANALYZE`・`FORMAT JSON`。実行本体は `ExplainReadSource`
  （`Committed`／`Writer`）を受け、`Writer` では表スキーマ・GIN 宣言・世代を共有 write txn から読む。`EXPLAIN ANALYZE <DML>` の実行時は
  `execute_in_active_txn_inner` が内側の DML へ許可リストとトリガ判定を再適用する（トリガ付きの表は書き込みの前に `0A000`）。
- **V4（索引の表示）**: `Writer` 読み取り源（`ReadSource::snapshot()` が `None`）では、実行側が HNSW・スカラー索引・集計のキャッシュを使わない brute-force になる。
  EXPLAIN も同じにする（ANN は対象外、スカラーは `plain_scan`、集計は `full_scan`、索引名なし）。索引カタログのゲートのキャッシュは lookup も insert もしない。
  GIN・主キー点検索の分類は静的で、宣言は write txn から読む。
- **V5**: `EXPLAIN ... USING PLAN` は行を返さず計画と世代照合だけで完結するため受理に含める（`USING PLAN` を伴う `SELECT` 本体は #3743 で結線）。DDL 済みの Tx では
  世代の事前・事後照合とも write txn から読む。辞書は write txn から構築し、キャッシュには載せない。LLM の I/O が writer の保持中に起きる点は、
  dirty な Tx の既存経路と同じ（期限・上限は既存のまま）。決定 6（#1353）の「確定済み側で照合する」は DDL を積んでいない Tx の話として残る。
- **`COPY`**: 入口の `begin_copy_in_txn_unscrubbed` が `check_post_ddl_copy` で同じ条件を判定する。字句列の名前解決（`search_path`）は文の区間だけ重ね見を張り、
  `COPY FROM` の検証・束縛スキーマ・commit 時の照合・tenant 層の期待スキーマは write txn から読む（`execute_bound_insert_core` の `InTxn` は共有 write txn。
  DDL の無い Tx では確定済みと一致する）。Bind 時に確定済みカタログで解決した宛先の記録（pin）は、DDL 後は使わない。
  拡張クエリの Execute 経由は `arm_copy_target` が `0A000`（受け皿は #3533）。簡易クエリ・複数文メッセージの暗黙 Tx は受理する（暗黙 Tx は COPY の失敗で表ごと消える）。
- **残した `0A000`**: DROP の後・`UPDATE ... FROM`・`DELETE ... USING`・`MERGE` の `EXPLAIN`・具体化経路／再帰 CTE・CTE を入力にする JOIN の `EXPLAIN`・`EXPLAIN (VERBOSE)`
  （`output:` の列導出が確定済みカタログを引く）・`USING PLAN` を伴う `SELECT` 本体は #3533。`EXPLAIN INSERT ... SELECT` は #3533。拡張クエリの `COPY` は #3533。
  同じ Tx で作った表への拡張クエリの Parse・Bind は #3551 の重ね見で通るが、`COPY` は Execute の入口（`arm_copy_target`）が `0A000` にする（`SELECT`・`INSERT` は #3551 で受理）。
- **PG17 との照合**（`postgres:17.11` の使い捨てコンテナ）: `BEGIN; CREATE TABLE; ALTER TABLE ADD COLUMN; CREATE INDEX; COPY ... FROM STDIN`（3 行）は `COPY 3`、
  同じ Tx の `EXPLAIN`（通常・`ANALYZE, FORMAT JSON`）と `COPY ... TO STDOUT` は受理、COMMIT 後は 3 行。ROLLBACK した Tx の表は `42P01`。
  一意索引の下の重複 `COPY` は `23505`。本実装は同じタグ・行数・SQLSTATE をテストで固定した（計画の文面は既存の契約に従い PG とは異なる）。
- **テスト**: `sql3550_txn_explain_copy.rs`（engine。受理・COMMIT／ROLLBACK・列の追加・一意違反・3 テナント・V4・名前解決・残した拒否）と
  wire-server の `wire_proto/sql3550_txn_explain_copy.rs`（psql 形・暗黙 Tx・`COPY TO`・拡張クエリの拒否）。`sql80_txn_table_ddl.rs` の拒否固定 2 件は受理へ書き換えた。

## #3607 の実装記録（SCHEMA 配下の表の Tx 内 `CREATE TABLE`。SQL-80・SQL-31・TABLE-27・TASK-349 のポインタ。親 #3606・#3533 の F2）

- **受理する形**: `CREATE TABLE <schema>.<name>` と、`search_path` で作成先が SCHEMA に解決された未修飾名（内部キー `#<id>.<name>`）。
  `core/txn_ddl.rs` の `CreateTable` の腕が、SCHEMA 配下の関係を一律に `0A000` にする検査をやめた。他の SCHEMA 配下の DDL
  （`DROP`・`ALTER`・索引・VIEW・SEQUENCE・型）は従来の `0A000`（受け皿 #3533）。
- **判定順**: DDL 権限（`42501`）→ `require_creation_target`（確定済みカタログ。既存のまま）→ 未対応の列の形の `0A000`（writer を取る前・
  カタログを読む前）→ writer の取得 → **write txn 上の作成先の再判定**（SCHEMA の生存確認 → USAGE → CREATE）→ 既存の
  `IF NOT EXISTS` の no-op 判定・`42P16`・precheck → DDL の印 → 本体。再判定と precheck の失敗は印の前に返るため `ROLLBACK TO` で戻れる。
- **権限の再判定（V2）**: `require_creation_target` は確定済みカタログを読むため、同じ Tx の `GRANT`・`REVOKE` や、`BEGIN` 以降に確定した
  別セッションの変更を見落とす。writer を取った後に `schema_privileges_in_txn` を write txn へ向けて判定し直す
  （`recheck_schema_creation_in_write_txn`）。生存確認の不在は autocommit の本体と同じ写像（`42P01` 系）で、内部キーは出口の `scrub_error` で
  `<schema>.<name>` へ戻る。ACL は自テナントの行だけを引く。
- **未対応のまま残す形（writer を取る前に固定文言の `0A000`）**: ENUM 列（配列の要素を含む。受け皿 #3609）。SERIAL・IDENTITY 列は #3608 で受理に変えた（「#3608 の実装記録」）。
  文言は文の種類だけで、名前・存在を含まない。同じ Tx で `CREATE SCHEMA` した直後の `CREATE TABLE`（未確定の SCHEMA は解決器が
  見えず `3F000`。`schema_changed` の印も緩めない。受け皿 #3533）。
- **後続の文の名前解決（P0）**: 簡易クエリは重ね見（`sql::txn_overlay`）で未修飾名が同じ Tx の `s.t` へ解決される（`search_path = s, public` でも、
  確定済みの `public.t` を変えない。DML・SELECT はテストで固定）。DDL・`GRANT` のうち関数のキー・`OWNER TO` は `reject_schema_keys_after_shape_change` で拒否のまま（関係を対象にするトリガ・権限・ポリシーは #4028 で受理）
  （`0A000`、または解決後の権限判定の `42501`）。拡張クエリの Bind は同じ Tx の重ね見を見ずに再解決するため、未修飾名が `public` の同名の表へ
  解決されて別の表を変えうる。そこで `TxnDdlState::schema_relations_created` の印を新設し、立った後の拡張 Execute は Tx 制御・
  `SET`/`SHOW` 以外を固定文言の `0A000` にする（`check_extended_execute_after_ddl`。`25001` の順序の後。`ROLLBACK TO` では戻さない安全側の印。受け皿 #3533・#3551）。
- **`DROP SCHEMA`**: 同じ Tx で SCHEMA 配下に表を作った後の `DROP SCHEMA`（RESTRICT）は write txn 上の空判定で `2BP01`。表は孤児にならない。
- **テナント境界**: 修飾名の解決は自テナントでだけ ID を引くため、他テナントの SCHEMA と存在しない SCHEMA は解析段で同じエラー（`3F000`）になり、
  SQLSTATE・文言・Tx の遷移が一致する。
- **変えないもの**: autocommit の腕・`require_creation_target` 本体・`sql::ddl::execute_create_table_in_txn`・catalog 層（キーの形に依存しない）。
- **テスト**: `sql80_txn_schema_table.rs`（COMMIT・ROLLBACK・`ROLLBACK TO` の matrix、重複と復帰、`IF NOT EXISTS`、`search_path` の未修飾名、
  同じ Tx の親子表、同名の `public` の表を変えないこと、拡張 Execute の拒否、DROP 済み SCHEMA、テナント境界、再オープン、残す拒否）。wire は
  `sql80_txn_table_ddl.rs` に psql 形と暗黙 Tx の追記。`table27_search_path.rs` の「Tx 内 DDL は `0A000`」の固定は受理の検査へ置き換えた。

## #3609 の実装記録（SCHEMA 配下の ENUM 型を同じ Tx の表の列型に使う。SQL-80・SQL-31・TABLE-14・TABLE-27・TASK-349 のポインタ。親 #3606・#3533 の F2）

- **受理する形**: Tx 内の `CREATE TYPE <schema>.<name>`（内部キー `#<id>.<name>`）と、SCHEMA 配下の表の ENUM 列（スカラ・配列の要素）。
  `core/txn_ddl_objects.rs` の `CreateType` の腕が SCHEMA 配下の型を一律に `0A000` にする検査をやめ、`core/txn_ddl.rs` の
  `schema_table_unsupported_column_form`（#3608 で SERIAL・IDENTITY の拒否を外し、本 Issue で ENUM の拒否も外したため関数ごと削除）。
- **判定順（`CREATE TYPE`）**: DDL 権限 → `require_creation_target` → precheck → writer の取得 → 内部キーのときは
  `recheck_schema_creation_in_write_txn`（生存確認 → USAGE → CREATE。write txn 上）→ DDL の印 → 本体。public の型は従来の再判定のまま。
  型の本体は `create_enum_type_in_txn` が SCHEMA の生存も確認する。
- **型の SCHEMA の USAGE（D3）**: 修飾名（`s2.mood`）の解決は確定済みカタログの ACL を読むため、列型の ENUM 型の SCHEMA の USAGE を、
  writer 取得後に write txn 上で判定し直す（`recheck_enum_type_schema_usage_in_write_txn`）。ACL は自テナントの行だけを引く。
  失敗は印の前に返る。逆向き（同じ Tx で `GRANT USAGE` した直後に修飾名で解決する形）は解析段で `42501` になる（拒否側。受け皿 #3533）。
- **`ALTER TABLE` の fail-closed のゲート（D4。当時の記録。現状は #3714 の実装記録）**: `CREATE TABLE` と `DROP TYPE` の未修飾の型名は共有 write txn の `search_path` で解決するが、
  `ALTER TABLE` の `ADD COLUMN`・`ALTER COLUMN TYPE` は確定済みカタログで解決する。同じ Tx で作った SCHEMA 配下の型を見落とし、
  `public` の同名の型へ黙って解決される形を、ゲート無しで再現できることをテストで確かめた。`TxnDdlState::schema_types_created` の印
  （`ROLLBACK TO` でも戻さない）が立った後は、ENUM 型の列型（別名・配列の要素・`Multiple` の子を含む）を持つ `ALTER TABLE` を、writer を取る前に
  固定文言の `0A000` にする。緩めるのは #3621（`ADD COLUMN` の結線）・#3533。
- **拡張クエリ**: 型だけを作った Tx は `schema_relations_created` を立てない（Bind が型名を引く `CREATE TABLE`・`DROP TYPE` は共有 write txn を見る）。
- **変えないもの**: autocommit の腕・`require_creation_target` 本体・catalog 層・`sql::ddl` の `*_in_txn` 本体・D7（public の表 ⇄ SCHEMA 配下の型の `42501`）・
  Tx 内の SCHEMA 配下の `DROP TYPE`（当時は `0A000`。#4023 で受理）。
- **テスト**: `sql80_txn_schema_enum.rs`（savepoint の位置 × COMMIT・ROLLBACK の matrix、列の形、`search_path` の autocommit との差分検査、
  D7 の比較、`ALTER TABLE` のゲート、`DROP SCHEMA`、テナント境界、再オープン）。wire は `sql80_txn_table_ddl.rs` に psql 形と暗黙 Tx の追記。
  既知の穴: 同じ Tx の `REVOKE USAGE` を write txn 上の再判定が反映する越境側は、`REVOKE` が SCHEMA の所有者にしか打てず所有者が暗黙の権限を
  持つため、結合テストでは再現できていない（受け皿 #3533）。

## #3608 の実装記録（SCHEMA 配下の表の Tx 内 `CREATE TABLE` の SERIAL・IDENTITY 列。SQL-80・SQL-31・TABLE-24・TABLE-27・TASK-349 のポインタ。親 #3606・#3533）

- **受理する形**: SCHEMA 配下の表の SERIAL 系（SMALLSERIAL・SERIAL・BIGSERIAL）と IDENTITY 列（`ALWAYS`・`BY DEFAULT`、オプション付き）。
  `core/txn_ddl.rs` の `schema_table_unsupported_column_form` から SERIAL・IDENTITY の拒否を外した。残す拒否は ENUM 列（#3609）だけ。
  `ALTER TABLE ... ADD COLUMN` の SERIAL・IDENTITY は #3605 で受理に変えた。
- **暗黙 SEQUENCE**: 判定順の後半（再判定 → precheck → DDL の印 → 本体）は #3607 のまま。本体は public と共有の
  `create_table_with_implicit_sequences_in_txn` で、暗黙 SEQUENCE を表と同じ SCHEMA の内部キー（`#<id>.<name>`）で、表と同じ共有 write txn に積む。
  COMMIT で一括確定し、ROLLBACK・作成前の savepoint への `ROLLBACK TO` で表と一緒に消える（払い出し済みの値は戻らない。作り直すと START から）。
  既存の名前は衝突番号を付けて避け、エラー文言に内部 ID を含めない。
- **未修飾の SEQUENCE 文字列引数の解決（P0）**: `nextval('q')`・`currval`・`setval` と `DEFAULT nextval('q')` の未修飾名は、`search_path` の存在判定
  （`core.rs::with_search_path_lookup_src`）が引く。SEQUENCE は従来、確定済みカタログだけを引いていたため、同じ Tx で作った SCHEMA 配下の
  SEQUENCE を飛ばして後順位の `public` の同名 SEQUENCE へ解決しうる（別の SEQUENCE を進める・既定値を誤って束縛する）。SCHEMA 配下の SEQUENCE を
  Tx 内で作る経路はこれが初めてのため、本 Issue で露出する。内部キーの SEQUENCE に限り、重ね見（`sql::txn_overlay` の write txn のキー）の
  Present を存在ありとして採用する。Tx 内で SCHEMA 配下の SEQUENCE を消す経路は無い（`DROP SEQUENCE`・`DROP TABLE` の内部キーは `0A000`、
  `DROP SCHEMA` は後続文を閉じる）ため Present だけで足りる。public のキーは従来どおり確定済みカタログを引く（#3547 の方針）。
- **既知の限界（対象外）**: public の表を Tx 内で SERIAL 付きで作り、`search_path = public, s` に確定済みの `s.t_id_seq` があるとき、
  確定済みカタログ側だけを見る public のキーの判定が後順位へ落ちうる（#3599 由来。#3702 で解消した。「#3702 の実装記録」）。SCHEMA 配下の表を作った後の拡張 Execute は
  #3607 の印で従来どおり拒否（受け皿 #3533）。
- **テスト**: `sql80_txn_schema_serial_columns.rs`（列の種類、COMMIT・ROLLBACK・`ROLLBACK TO`、衝突番号、途中失敗の matrix〔失敗の種類 ×
  savepoint の位置 × 終わり方。期限切れは位置を掃引〕、内部 ID の再利用、`IF NOT EXISTS`、precheck の復帰、3 テナント、再オープン、
  エラー文言、`search_path` の解決〔先順位の SCHEMA・`public` 先頭〕）。`sql80_txn_schema_table.rs` の拒否固定は ENUM に絞った。

## #3605 の実装記録（Tx 内の `ALTER TABLE ... ADD COLUMN` の SERIAL・IDENTITY。SQL-80・SQL-31・TABLE-24・TABLE-5・TASK-349 のポインタ。親 #3533）

- **受理する形**: `ALTER TABLE <表> ADD COLUMN <列> {SMALLSERIAL|SERIAL|BIGSERIAL}` と
  `ADD COLUMN <列> <整数型> GENERATED {ALWAYS|BY DEFAULT} AS IDENTITY [(<SEQUENCE オプション>)]`。単一アクションと
  複数アクション（`ADD COLUMN a SERIAL, ADD COLUMN b BIGSERIAL` 等）のどちらも、Tx 内と autocommit の両方で受理する
  （autocommit も受理に変えたのは、拒否が構文段で共通で、本体を共有する方針〔第 2 の DDL 実行器を作らない〕のため。
  autocommit だけ拒否を残すと Tx だけが受理する逆転になり、受け皿の Issue も無い。自動運転下の判断で、人間の確認が要る）。
- **1 つの write txn**: 暗黙 SEQUENCE（`<table>_<col>_seq`）の作成・列の追加・既存行への採番の埋め戻し・所有者の設定を
  同じ共有 write txn で行う（`catalog::sequence::add_column_with_implicit_sequence_in_txn`）。COMMIT で一括確定し、
  ROLLBACK・ADD 前の savepoint への `ROLLBACK TO` で列・SEQUENCE・状態行が一緒に消える。ADD 後の savepoint へ戻した場合は
  列と SEQUENCE が残る。再利用された内部 ID の古いカーソルは `create_sequence_in_txn_evicting` が捨てる（#3315）。
- **埋め戻し**（`column_rewrite::backfill_serial_column_in_txn`）: 全テナント・全可視性の既存行を行キー `(tenant, rowid)` の順に
  書き直す（TABLE-5 の O(1) の fast default の例外。生成列の ADD COLUMN〔#3330〕と同じ走査）。採番はテナントごとに
  START から（TABLE-24 (2)）。テナントの連続区間が終わるたびに状態行を 1 回書く（`BackfillNumbering`。メモリは 1 テナント分で、
  `SequenceAllocator` のメモリ上のカーソルは作らない）。同じ Tx で ADD より前に INSERT した行も埋め戻される。
  上限到達（NO CYCLE）は `2200H`、行サイズ超過は `54000`。いずれも値・テナント・行 id を含まない固定文言で、commit せず txn を破棄する。
- **判定順**: 構文段（カタログ非参照。組み合わせ規則は `CREATE TABLE` と同じ SQLSTATE）→ 実行段（`sql::ddl::add_implicit_sequence_column_in_txn`:
  txn 内のスキーマ取得 → `IF NOT EXISTS` の skip〔SEQUENCE を作らず DDL の印も巻き戻す〕→ 型解決 → 行識別方式 → 列名重複 `42701` →
  IDENTITY のオプションの意味検証 `22023` → catalog 層の本体）。書き込みの前に決まる判定を先に行う。
- **中断**: 名前付きの確認点 `add_column_sequence`・`name_candidates`・`add_column_backfill`（行ループ。間引き付き）・
  `add_column_owner`・`add_column_final`（成功を返す直前）。Tx の持続時間上限・`statement_timeout` で `57014` 系になり、何も残らない。
- **最下層ガード**: カタログだけを書く `prevalidate_add_column`・`alter_table_add_column_in_txn` は、SEQUENCE 由来の既定値
  （`ColumnDefault::Sequence`・`Identity`）を持つ列を `Invalid` で拒否する（既存行に値が入らない列を作らせない）。
- **複数アクション**: `DROP COLUMN m, ADD COLUMN m SERIAL` で、新しい列の暗黙 SEQUENCE が、旧 `m` の所有 SEQUENCE の一括削除に
  巻き込まれないよう、同じ文で作った SEQUENCE の内部 ID を一括削除の対象から除く。既知の差: 旧 SEQUENCE が文の途中まで残るため、
  新しい SEQUENCE の名前は `t_m_seq1` になる（PostgreSQL は `t_m_seq`）。
- **既知の差・対象外**: 表の所有者の既定 ACL（`ALTER DEFAULT PRIVILEGES`）は暗黙 SEQUENCE へ適用しない（暗黙の採番は表の INSERT 権限だけで通り、
  ACL が効くのは明示の `nextval('<名前>')` だけ。付けない側は fail-closed）。PG17 との差と扱いは「PG17 との差」節の「後続の記録（#3711）」。上限到達の `2200H` の成否は他テナントの行数に依存する
  （利用者が `MAXVALUE`・SMALLSERIAL を選んだ場合に限り、DDL 権限を持つ運用者にだけ観測できる。生成列の評価エラーと同じ、共有資源の DDL の既知の性質）。
  SCHEMA 配下の表の Tx 内 `ALTER` の SERIAL・IDENTITY は #4027 で受理。一時表の SERIAL・IDENTITY は意図的な拒否（#3604 の決定。`temp-table.md`）。
- **テスト**: `sql80_txn_add_column_serial.rs`（列の種類、テナントごとの埋め戻しと続きの採番、同じ Tx での INSERT、ROLLBACK・
  `ROLLBACK TO`〔ADD の前後〕、`IF NOT EXISTS`、複数アクション、3 テナント、再オープン、autocommit、SCHEMA 配下の表の autocommit、
  従来方式の表の拒否、失敗の種類 × savepoint の位置 × 終わり方の matrix）と wire（`sql3610_txn_serial_identity.rs`）。

## #3633 の実装記録（名前解決が要らない文の非表カタログの全走査をやめる）

親 #3533。SQL-80・SQL-31・TASK-349 のポインタ。依存・unsafe・公開 API の変更なし。

- **方式**: DDL 済みの Tx の重ね見（`sql::txn_overlay`）は、張る時点で write txn のビュー・matview・SEQUENCE の全キーを走査しない。
  未修飾名の存在判定（`core.rs::with_search_path_lookup_src` の `exists`）が、解決器の渡した `key` だけを write txn へ点照会する
  （`catalog::non_table_relation_presence_in`。キー 1 件につき最大 3 回の `get` と中断確認 1 回。確認点は `overlay_probe`）。
  判定規則は全走査の集合判定と同じ（表の重ね見 → ビュー・matview・SEQUENCE の有無 → DROP 済みの表）。同値性は `catalog/dependency.rs` の
  単体テストが固定する。名前解決が要らない文（`COMMIT`・`ROLLBACK TO`・`SELECT 1`、拡張クエリの Bind・Describe・Execute を含む）では
  照会も走査も起きない（`sql80_txn_table_ddl.rs`・`sql3551_txn_extended_after_ddl.rs` が poll 回数で固定する）。
- **窓口の結線**: 点照会の窓口 `NonTableProbe`（`redb::WriteTransaction` と、トリガ本体が借りる `TriggerWriteHandle` が実装する。
  後者は write txn を公開しない）を、DDL 済みの Tx の文の経路（簡易クエリ・拡張クエリの Parse／Bind／Describe／Execute・`COPY`・
  PL/pgSQL ホスト・トリガ本体）へ引数で通す。`unsafe` やスレッドローカルへの借用の保持はしない。
- **fail-closed**: 重ね見が張られた区間で窓口を渡されずに関係・SEQUENCE の存在判定が呼ばれたときは、確定済みカタログへ
  黙って倒さず、名前を含まない固定文言の `0A000`。点照会の中断・読み取り失敗は解析のエラーとして返り、読み取り失敗（`XX000`）は
  復帰不可（`fail_for`）。
- **残る走査**: `TableLookup::view_definition` は writer を受け取れないため、`dropped`（または `removed` かつ `search_path` 解決が走りうる）
  Tx の、関係を参照しうる文だけは非表のキーを走査する（消えたビューの判定用）。準備済み文の入口は `search_path` 書き換え前の
  トークン列（`PreparedSql::base_tokens`）で要否を字句判定する。受け皿は #3533。この走査の内部表 3 つの存在確認は
  #3706 で `list_tables` 1 回に共有した（キーの反復だけが残る。理由は「#3706 の実装記録」）。
- **テナント境界**: 照会するキーは `(tenant, 名前)` に束縛した解決器が作ったものだけ。エラー文言に名前・キーを含めない。
- **テスト（#3705）**: 窓口なしの `0A000` は `crates/engine/src/core/txn_overlay_probe_tests.rs`（`core` の子モジュール。重ね見が `EngineCore.storage` のアドレスで照合されるため）、他テナントの同名 SCHEMA 配下の VIEW・SEQUENCE の不可視は同ファイルと `tests/sql_t40_up/sql3705_txn_probe_tenant_invisibility.rs`（双子の世界の完全一致）で固定する。

## #3702 の実装記録（Tx 内の `ALTER SEQUENCE ... RESTART` の後の採番と、public の SERIAL 作成後の未修飾 SEQUENCE の解決。SQL-80・SQL-31・TABLE-24・TABLE-27・TASK-349 のポインタ。親 #3533。#3554・#3608 の残件）

依存・`unsafe`・公開 API・CI 構成の変更なし。

- **RESTART の後の採番（Tx カーソル）**: RESTART した内部 ID の採番器のメモリ上の現在値は COMMIT まで古い。そこで、RESTART 済みの ID の
  `nextval`・`setval`・`currval` の永続化・RESTART なしの `ALTER SEQUENCE` の範囲検査は、共有メモリを読み書きせず、write txn 単位の
  Tx カーソル（`storage::commit_log::txn_sequence::SequenceRestarts`）で行う。置き場は `commit_log` の frame（`&redb::WriteTransaction` の
  アドレスで引き、`GatedWriteTxn` の寿命に結び付く）。採番の本体はすべて write txn を受け取るため、引数を足さずに全入口
  （INSERT・`id` 省略 COPY・トリガ本体・拡張クエリ・`DEFAULT nextval`）へ効く。ROLLBACK・失敗・期限切れ・接続断では frame ごと消え、
  共有の現在値は変わらない。スレッドローカルの `SequenceScope` に載せる案は、UPDATE・COPY を起点とするトリガ本体などスコープを張らない入口で
  漏れるため採らなかった。frame が無い write txn（一時ストレージ）では RESTART を固定文言の `0A000` で拒否する（fail-closed）。
- **意味論**（PostgreSQL 17 の既知の挙動に基づく表。RESTART 後の採番は実機で照合できていない。
  `scripts/pg17_compare/txn_ddl/serial_identity.scn`・`isolated_forms.scn` は RESTART の前後で `SELECT nextval(...)` を観測する
  シナリオだが、最初の `SELECT nextval(...)` が本実装で拒否されて後続が中断状態になるため比較にならない。
  RESTART の後に `INSERT` で採番する命令を持つシナリオは無く、RESTART と `SAVEPOINT` の組み合わせも照合していない。
  `SELECT nextval(...)` の単独形は #3798 で受理した。再照合は一致で、「#3798 の実装記録」を参照。「PG17 との差（Issue #3698）」節も参照）:

  | 流れ | 結果 |
  | ---- | ---- |
  | RESTART → nextval | START（`RESTART WITH`・同じ文の `INCREMENT` も効く）から |
  | RESTART → nextval → ROLLBACK | RESTART 前の現在値の続き |
  | RESTART → nextval → COMMIT | Tx 内の値の続き |
  | RESTART → SAVEPOINT p → nextval → ROLLBACK TO p → nextval | 続き（RESTART より後の採番は savepoint で戻らない） |
  | SAVEPOINT p → RESTART → nextval → ROLLBACK TO p → nextval | RESTART 前の現在値の続き |
  | RESTART#1 → nextval → SAVEPOINT p → nextval → RESTART#2 → nextval → ROLLBACK TO p → nextval | RESTART#1 の時代の続き |
  | RESTART → setval → ROLLBACK | RESTART 前の現在値の続き（メモリは変わらない） |

  Tx カーソルは RESTART ごとの「時代」の追記専用の列で、長さが `SAVEPOINT` の水位（`WriteMarks::ddl_restart_len`）になる。`ROLLBACK TO` は
  取り消した RESTART の時代だけを捨て、残った時代のカーソルは戻さない。カーソルの総数は `MAX_CURSORS` と同じ上限（超過は `54000`）。
- **COMMIT**: `commit_active` が commit の前に現在の時代のカーソルを永続の状態行へ書き戻す（`ROLLBACK TO` で状態行だけが戻ったものを含め、
  払い出し済みの値を COMMIT 後・再オープン後に再発行しない）。同じ Tx で DROP 済みの ID には書かない（孤児の状態行を作らない）。
  書き戻しの失敗は他の commit 前の失敗と同じく writer を drop して `XX000`。commit の後は permit の保持中に RESTART した ID のメモリを捨てる
  （ID の一覧は writer を消費する前に frame から取り出す）。RESTART していない SEQUENCE の既存の限界（#3612）は変えない。RESTART した
  SEQUENCE は COMMIT 前の書き戻しで対象外になる。
- **門**: `ALTER SEQUENCE ... RESTART` を含む形は `removed` を立てない。RESTART の無いオプション変更・`RENAME TO` は従来どおり `removed`
  （RESTART の前後に混ぜた Tx も `0A000`。受け皿 #3693）。`setval`・`lastval`（`ParsedSql::SequenceFunction`）は `removed`・`schema_changed` の間だけ
  拒否する（`check_post_ddl_statement`。実行本体は定義・ACL・存在を write txn から読む）。`guarded`（受け皿 #3713）・`schema_changed`（#3700）は閉じたまま。
  この許可は RESTART の有無によらず、DDL を積んだ Tx の `setval`・`lastval` 一般に及ぶ（`removed` でない限り）。
- **未修飾の SEQUENCE 名の解決（P0。#3608 の既知の限界の解消）**: 重ね見が張られた区間の `exists`（`core.rs::with_search_path_lookup_src`）は、
  SEQUENCE を `public` の裸のキーを含む全キーで write txn への点照会を正とする（在れば存在あり、無ければ存在なし。確定済みカタログへ落とさない）。
  実行側（`sequence_definition_with_owner_in_txn`・`setval_in_txn`）と読み取り源をそろえ、Tx 内の `DROP COLUMN` が消した所有 SEQUENCE の名前へ
  解決が残る経路も塞ぐ。表・ビュー・matview は SEQUENCE の存在とみなさない。probe が無いときの `0A000` は維持する。
- **対象外・残す拒否**: RESTART なしの `ALTER SEQUENCE`・`RENAME TO`・`DROP SEQUENCE` の後の参照は #3693、SCHEMA 配下の SEQUENCE の Tx 内 DDL は #3699、
  セキュリティ系 DDL・SCHEMA の DDL の後の `setval` 等は #3713・#3700、PostgreSQL 17 実機との照合は「PG17 との差（Issue #3698）」節。`ALTER TABLE ... ADD COLUMN ... DEFAULT nextval`
  の既存行の backfill は #3731 で受理した（「#3731 の実装記録」）。
- **テスト**: `sql3702_txn_restart_numbering.rs`（上表の全流れ・`DEFAULT nextval`・`currval` のみの書き込み・再オープン・DROP・失敗後の `ROLLBACK TO`・
  3 テナント・SCHEMA 配下の同名 SEQUENCE・残す拒否・未修飾名の解決）、`sql3554_txn_extended_after_object_ddl.rs`（DDL 前に Parse した文）、wire の
  `sql80_txn_object_ddl.rs`（psql 形の明示 Tx・暗黙 Tx）。拒否を受理へ変えた既存テスト（`sql3554_txn_object_ddl_forms.rs`・`sql80_txn_object_ddl.rs`）の注記も整理した。
- **トリガ・COPY・`DO` の固定**: #3742（下の「#3742 の実装記録」）。

## #3721 の実装記録（DROP の後の `EXPLAIN` の受理。SQL-80・SQL-75・TASK-349 のポインタ。親 #3533。#3549・#3550 の残件）

依存・`unsafe`・公開 API・CI 構成の変更なし。PostgreSQL 17 の実機照合は、DROP の後の `EXPLAIN`・`EXPLAIN INSERT ... SELECT` の受理か否かと SQLSTATE を `scripts/pg17_compare/txn_ddl/explain_after_ddl.scn` で照合済み（計画の本文は比べない。結果は「PG17 との差（Issue #3698）」節）。

- **原則**: 表・索引を DROP した Tx（`dropped`）の `EXPLAIN`・`EXPLAIN ANALYZE` を、#3550 で結線済みの形（`explain_allowed_after_ddl`）に限って受理する。
  `check_post_ddl_statement` の EXPLAIN の腕から `!txn.ddl_dropped()` を外しただけで、形の列挙・`removed`・`schema_changed` の拒否は変えない。
  `dropped` の Tx の読み取り源は常に `Writer`（write txn）で、#3550 と同じ経路を通る。
- **「計画が一致する」の定義**: 主オラクルは、同じ DROP を autocommit で確定させた別 DB の、DDL を積んでいない Tx の `EXPLAIN`
  （出力と `wire_code`）。例外（V4）は集計（確定済みでは `visible_bitmap_cache`）・スカラー索引・HNSW を表示しうる形で、`Writer` の実行器は
  brute-force のため `full_scan`／`plain_scan` を表示する。基準は「DROP を積んでいない DDL 済みの Tx（#3550）と一致」。
  世代を鍵にするキャッシュには write txn の内容を載せない（確定済みの計画に合わせるための引き込みはしない）。
- **消えたもの**: 消えた表・CASCADE で消えたビューは解析段の重ね見で `42P01`。消えた一意索引は write txn のスキーマから制約が外れ、
  `ON CONFLICT (列)` は `42P10`、`ON CONSTRAINT <索引名>` は `42704`。消えた GIN 索引の宣言は表示から消え、`ROLLBACK`・DROP 前への `ROLLBACK TO` で復活する。
- **トリガ判定**: `EXPLAIN ANALYZE <DML>` は実行経路（`execute_in_active_txn_inner`）が `check_post_ddl_statement`・`check_post_ddl_triggers`
  を書き込みの前に再適用するため、トリガ付きの表への実行は `0A000`（受け皿 #3692）。静的な `EXPLAIN INSERT／UPDATE／DELETE` は書き込まず、
  計画もトリガに依存しないためトリガ判定を足さない。
- **索引名の種別判定**: 解析段の `reclassify_write_to_view_error_for` は確定済みカタログだけを見るため、同じ Tx で DROP した索引名を DML の対象にすると
  `42809` になり、DROP を確定させた世界（`42P01`）と食い違った。補正は `reclassify_dropped_index_in_parse` の 1 か所に寄せ、`WrongObjectType` を受けたとき、
  確定済みに索引が在り write txn に索引・ビュー・SEQUENCE のいずれも無い場合だけ `42P01` へ写す（`reclassify_dropped_index_name`。
  `NonTableProbe::index_presence` の点照会でエラー経路のみ・走査は増やさない。照会の失敗は既存の写像で返す。点照会の窓口が無い autocommit・DDL なしの Tx は不変）。
  適用する入口は、簡易クエリの `parse_tokens_gated`（PREPARE・カーソル・トリガ本体・ルーチン本体・`DO` も同じ入口を通る）と、拡張クエリの Parse
  （`parse_sql_prepared_for_tenant_in_session`。Describe・`refresh_prepared_in_txn`・Bind の再 Parse はこの Parse の結果か、DROP の前に成功した文の再 Parse）。
  当初は簡易クエリの入口だけに入れていたため、拡張クエリの Parse は `42809` のままだった（codex の指摘）。`EXPLAIN` なしの DML も同じ応答になる。
- **残す拒否**: DROP の後の `COPY`・`EXPLAIN (VERBOSE)`・`UPDATE ... FROM`／`DELETE ... USING`／`MERGE`・具体化経路・再帰 CTE・CTE 入力 JOIN の `EXPLAIN`・
  `USING PLAN` を伴う `SELECT` 本体は #3694、拡張クエリの `COPY` は #3696、`removed` の Tx は #3693。
- **テスト**: `tests/sql_t40_up/sql3721_txn_explain_after_drop.rs`（差分表・`42P01`・GIN・`ON CONFLICT`・索引名・トリガ・`removed`・集計・3 テナント）、
  `sql3550`・`sql3551` の拒否固定テストを受理へ更新。
- **追加テスト（監査後）**: `sql3721` に、`EXPLAIN ANALYZE` の `UPDATE`／`DELETE`／`INSERT`（トリガの無い表の実行・行数・ROLLBACK・COMMIT 後の中身をオラクルと一致、
  一意索引を DROP した Tx だけ重複が通る）、トリガ付きの表への 3 イベントの `0A000`（実行前。拒否後に表の中身が不変）、`ROLLBACK TO`（DROP の後の savepoint へ
  戻っても DROP は有効、DROP の前へ戻すと DROP 前の計画・索引・`23505` が見える）、`search_path = public, s` の同名の表・索引（自テナントの SCHEMA に有る／無い、
  他テナントの SCHEMA に同名が有る／無い core で出力・文言が同一）、索引名の再利用（表で再利用した Tx は `removed` 相当で全 DML が `0A000`、索引で再利用した
  場合はオラクルと一致）、集計・スカラー索引・GIN・HNSW 宣言の形、他接続（同テナント・他テナント）の `EXPLAIN` を足した。`sql3551` に拡張クエリの再 Parse
  （DROP の前に Parse した文の Bind／Execute と DROP の後に Parse した文が簡易クエリ・オラクルと一致、`EXPLAIN ANALYZE INSERT` の ROLLBACK／COMMIT）を足した。
  `sql3550` の `copy_is_rejected_after_drop` は `DROP INDEX`・`DROP TABLE` の両方の後の `COPY`（`TO`・`FROM` とも `0A000`・Tx は `Failed`）を旧テストの範囲へ戻した。
- **「DDL を積んでいない Tx と一致」の扱い**: 計画の表示が変わる形は 3 種類で、いずれも DROP を積まない DDL 済みの Tx（#3550）と表示まで一致し、
  オラクル（DROP を確定させた DB）との差は表示（と HNSW の近似）に限った。
  - 集計（`count`・`sum` 等）: オラクルは `visible_bitmap_cache`、`Writer` の実行器は `full_scan`（`access_path` の 1 行）。結果行・実行行数は一致。
  - スカラー索引（等価・積集合）・HNSW 宣言を持つ表（`--hnsw-scope declared`）: `ann_plan:`・`scalar_plan:` が `plain_scan_engine`／`plain_scan` になり、
    `ANALYZE` の `hnsw_index_cache:`・`hnsw_exact_scan:` の 2 行が出ない。その行以外と `actual_rows` は一致。結果行は、HNSW 宣言が残る確定済みの世界の
    近似結果ではなく、HNSW 宣言も消した世界（厳密な全走査）と一致する（`Writer` の実行器は常に厳密。近似より良い側で、#3550 から既存の V4）。
  - 非 UNIQUE のスカラー索引を持たない単純な述語（`WHERE grp = 1`）はオラクルでも `plain_scan` で、差はない。
- **束縛ロールの権限**: DDL 権限を持つセッションは所有者相当で ACL を飛ばす設計のため、DROP を積んだ Tx の `EXPLAIN`・`EXPLAIN ANALYZE`（SELECT・INSERT・UPDATE・DELETE、
  他ロールの表・列）はオラクルと同じ結果（受理）になる。ACL が効くロール（DDL 権限なし）は DROP 自体が `42501` で `dropped` に到達しないため、「DROP の後の ACL 拒否」は
  現状の設計では到達できない（その事実を `acl_enforced_role_cannot_reach_the_dropped_state` が固定する）。拒否後の表の中身の不変は、Tx 内の savepoint 巻き戻しでも
  消えるため「実行前の拒否」の直接の証明ではない。
- **比較していない形**: `USING PLAN` を伴う `SELECT`・`EXPLAIN (VERBOSE)`・`EXPLAIN INSERT ... SELECT`・`UPDATE ... FROM`／`DELETE ... USING`・`COPY` は拒否のまま（上の受け皿）。
  `DROP VIEW` の後の `EXPLAIN` は #3720（#3733）の結線で受理され、下の「DROP VIEW の後」で固定した。
- **DROP VIEW の後（#3720 の結線後）**: 追加で固定した範囲は、消えたビュー（`public.` 修飾も）への `EXPLAIN`・`EXPLAIN ANALYZE`（SELECT・INSERT・UPDATE・DELETE）と実行が
  DROP 確定後の世界と文言まで一致した `42P01`、`search_path` の後順位に同名の表があればその表の計画・結果、基表の `EXPLAIN`・`EXPLAIN ANALYZE`・実行の一致、
  CASCADE の連鎖（`42P01`・基表は受理）と matview を道連れにした CASCADE（`removed` のまま基表の `EXPLAIN` も `0A000`。受け皿 #3693）、`ROLLBACK`・DROP の前後の
  savepoint への `ROLLBACK TO`、DROP の前後に Parse した拡張クエリと簡易クエリの一致、他テナントの SCHEMA の `hidden.v` の有無で応答が同一であること。
  `view_definition_overlaid`（書き込み先の分類）と `reclassify_dropped_index_name`（索引名の再分類）は、前者が write txn のカタログに無いビュー名を `None` とし、
  後者は `WrongObjectType` を受けたときだけ働くため、二重に適用されず判定順も衝突しなかった（消えたビュー名は `42P01`、消えた索引名は従来どおり `42P01`）。
- **生存ビューは閉じたまま**: `DROP VIEW`・`DROP TABLE`・`DROP INDEX` の後、残ったビュー（自動更新可・不可・INSTEAD OF トリガ付きの SCHEMA 配下）への読み取り・
  `EXPLAIN ANALYZE` を含む書き込みはすべて実行前に `0A000`（ビュー展開は #3550 から既存の拒否）。オラクルが受理する形も `0A000` で閉じ、トリガを素通りして実行される形は無く、
  COMMIT 後の基表・SCHEMA の表の中身も不変。ビューへの `EXPLAIN INSERT`／`UPDATE`／`DELETE` は DROP の有無によらずオラクルと同じ拒否。
- **監査**: security-auditor が 09fc1678 を読み取り専用で監査。P0 なし。P1 は比較基準の読み替え（上の「一致」の定義）、P2 は COPY 拒否固定の欠落と
  `EXPLAIN ANALYZE`・`search_path` のテスト不足で、いずれも上のとおり対応した。

### #3720 の実装記録（DDL 済みの Tx で DROP VIEW の後の参照を受理する。SQL-80 ポインタ）

- **印の規則**: `DROP VIEW` は `DROP TABLE` と同じ `dropped` にした。`IF EXISTS` の no-op は印を立てない。CASCADE が matview を道連れにした形だけ `removed`（`materialized_view_columns` が確定済みカタログを読むため。受け皿 #3693）。
- **DML・TRUNCATE の分類の読み取り源**: `INSERT`・`UPDATE`・`DELETE`・`INSERT ... SELECT` の書き込み先がビューかの分類と、`TRUNCATE` 等の `42809`／`55000` への読み替えは、確定済みカタログを直接引いていた。`EngineCore::view_definition_overlaid` を介し、重ね見が「消えた」とするビューは「無い」として扱う（`42P01`）。判定は write txn のカタログの有無だけで、行・ACL・トリガ・テナント別の定義に依存しない。`DROP TABLE ... CASCADE` で消えたビューへの DML も同じ修正で `42P01` になる。
- **同名の再作成の検出範囲**: `CREATE TABLE`・`CREATE VIEW`・`CREATE SEQUENCE` の明示名（#3549）に加え、`CREATE INDEX` の索引名が確定済みカタログのビューと同名の形を `removed` にする。`DROP INDEX i` → `CREATE INDEX i` は受理のまま。
- **残す拒否と受け皿**: SERIAL・IDENTITY の暗黙 SEQUENCE の自動名が消えたビューと衝突する形は #3741 で `removed` にした。`ADD UNIQUE`／`ADD PRIMARY KEY` の自動名は関係の名前空間に載らず衝突しないため据え置き（受け皿 #3693）。CASCADE が matview を消した後は `0A000`（#3693）。EXPLAIN・COPY は #3694・#3721、INSERT トリガのある表は #3692。
- **PG17 との照合**: 実機での照合は「PG17 との差（Issue #3698）」節で実施した。
- テストは `tests/sql_t40_up/sql3720_txn_after_drop_view.rs`（DDL なしの Tx との差分比較・`IF EXISTS`・RESTRICT／CASCADE・COMMIT／ROLLBACK／`ROLLBACK TO`・3 テナント）で固定している。監査後の追加分:
  - `search_path = public, s` の後順位の `s.v` への解決（SELECT・INSERT・UPDATE・DELETE・TRUNCATE。簡易クエリ・DROP の後に Parse した拡張クエリ。基表 `t` が変わらないこと）と、後順位に無いときの `42P01`。
  - ロール束縛のセッションで、GRANT 済み・未 GRANT・行ポリシー付きの基表のビューの応答が権限の有無で変わらず、自動コミットの世界と文言まで一致し、COMMIT 後の論理ダンプも一致すること。ビュー名の取り直し（表・ビュー・索引・SEQUENCE）は Tx 内で `0A000`、COMMIT 後は旧 GRANT が新オブジェクトに残らないこと。自動索引名と同名のビューはそもそも衝突せず、COMMIT 後の応答が自動コミットと一致すること（SERIAL の暗黙 SEQUENCE 名と同名の形は #3741 で Tx 内 `0A000`）。
  - 権限・行ポリシー・INSTEAD OF トリガを持てるのは SCHEMA 配下のビューだけで、その `DROP VIEW` は Tx 内で固定文言の `0A000`（受け皿 #3533）のため、これらの確定済みの状態は本経路で消えない。
  - 他接続（alice・bob・carol）の読みは、保持中の `DROP VIEW` の間も待たず自テナントの行だけを返すこと。他テナントの SCHEMA の同名ビューの有無が応答に影響しないこと。
  - トリガ本体・関数・カーソル・CASCADE の連鎖（matview を連鎖に含む形は厳格側のまま）。FROM 付きの SELECT の選択リスト・WHERE の関数呼び出しは、自動コミットでも同じ `0A000` で一致する。`CascadedObject` のうち `DROP VIEW` が作るのはビューと matview だけ（外部キーは表の DROP だけ）。
- **残す差**: DROP の前に Parse した `TRUNCATE v` の差は #3754 で解消した（下の「#3754 の実装記録」）。
- **監査**: security-auditor が head 4af36f25 を読み取り専用で監査。P0 なし。P1 は search_path の後順位・ACL 等・他接続からの不可視のテスト不足で追加済み、P2（コメント・`sibling_key` の Err）は修正済み。

## #3719 の実装記録（DDL 済みの Tx でトリガ本体が参照する表スキーマを write txn から読む）

ポインタ: SQL-80・TABLE-45。親 #3533。`UPDATE`・`DELETE`・`TRUNCATE` 起点と `dropped` 後の `INSERT` の事前拒否（`check_post_ddl_triggers`）は変えない（受け皿 #3692）。

### 確定済みカタログを読んでいた箇所の棚卸し

| 箇所 | 読み取り元 | 扱い |
| ---- | ---------- | ---- |
| `42702` 検査（`CorePlHost::check_conflicts`）・`%TYPE`・`%ROWTYPE`（`typed_relation_schema`） | 確定済みカタログ | 変更。共通の読み口 `CorePlHost::relation_schema` を新設し、トリガ発火文脈（`HostTxn::Trigger`）は `TriggerWriteHandle::relation_schema`（外側の write txn。読み取り専用）、`DO`・ルーチン（`HostTxn::Session`）は従来どおり確定済みを読む |
| 本体の SQL の解析（`parse_tokens_gated` の表の解決） | 重ね見があれば write txn 相当、無ければ確定済み | 簡易クエリ・拡張 Execute は区間全体に張り済み。`COPY FROM` の確定（`commit_copy_in_txn_unscrubbed`）は張っていなかったため、`TxnCatalogOverlayScope::enter_for_copy_commit` で書き込み区間に張る（本体が同じ Tx の表へ書く COPY が `42P01` になる再現あり） |
| `table_schema`・`function_def`・`with_read_source`・`run_write`・`run_delete` | write txn | 変更なし |
| 定義時の `WHEN`・USAGE・権限ゲート・ACL | 確定済み | 変更なし。定義・ACL の変更後は guarded（#3713）、SCHEMA の DDL 後は #3700 が閉じている |
| `invoke_trigger_function_in_txn`（Session 版。本番未使用） | 確定済み | 変更なし |

### 方式と不変条件

- 読み口はトリガ本体に限る。`DO`・ルーチンの読み取り元は変えない（DDL 後の `DO` は従来どおり拒否）。
- `TriggerWriteHandle::relation_schema` は既存の `with_read_source` と `get_table_schema_in_txn` を共有し、raw な write txn を公開しない。`snapshot()` は `None` のままで、世代を鍵にするキャッシュへ載らない。
- 不在・形式不正は区別のない `None`。中断・破損・I/O は `table_lookup_error` の固定文言で伝播し、確定済みカタログへ落とさない（fail-closed）。
- 読むキーはテナント束縛の解決器を通ったものだけ。他テナントの SCHEMA の表は不在と同じ応答（`sql3719_txn_trigger_body_schema.rs` が固定）。
- テスト（`sql3719_txn_trigger_body_schema.rs`）:
  - 表駆動: 同じ DDL を autocommit で先に済ませた世界と同じ Tx に積んだ世界を、簡易 `INSERT`・`COPY FROM STDIN`・拡張 Execute（解決テナントを束縛した接続）で比べて一致させ、各ケースに絶対値（成功の件数か SQLSTATE）も持たせる。
  - 発火位置: AFTER ROW・BEFORE/AFTER STATEMENT・`WHEN` 付き・`INSERT ... SELECT`・`ON CONFLICT DO UPDATE`（衝突の有無）を、代表 3 ケースで autocommit 先行の世界と一致させる（`INSERT ... SELECT`・`ON CONFLICT` は `COPY` の対象外）。
  - 巻き戻し: `ROLLBACK`・`COMMIT` の後の autocommit の発火、`ROLLBACK TO`（DDL の前・後の SAVEPOINT、戻した後の積み直し）で本体が読む形。
  - 越境: alice・bob・carol で、他テナントの SCHEMA の表を `%TYPE`・`%ROWTYPE`・本体 SQL の FROM（`search_path` 経由）で指しても、誰も持たない世界と SQLSTATE・文言が同一（全入口）。alice の Tx で作った表（SCHEMA 配下は COMMIT 後も、public は ROLLBACK 後）が bob の別セッションの本体から見えない。
  - `DO`・ルーチン: DDL を積んだ Tx では意図的な拒否の `0A000`（「#3854 の実装記録」）、DDL の無い Tx では確定済みを読む対照。
  - 回帰: DDL を積んだ Tx のトリガの無い表への `COPY`（DEFAULT 列・CHECK・生成列）が autocommit 先行と一致。
  - 見送り: 入れ子のトリガ（本体の `INSERT` が別表のトリガを起こす形）は、本体 SQL が SCHEMA 修飾名の `INSERT` を受理せず、トリガは SCHEMA 配下の表にしか付けられないため組めない。SCHEMA 配下に表を作った Tx の拡張 Execute は、トリガと無関係の既存の拒否が先に働くため該当ケースだけ除く。本体 SQL の FROM が `search_path` で SCHEMA 配下の表へ解決される形の `42702` の検出は #3755 が扱う（`sql3755_plpgsql_search_path_conflict`。読み取り源は本体の文と同じにそろえた）。
- 監査: security-auditor が head 31a6ef2d を読み取り専用で監査。P0 なし。P1 はテストの不足（ROLLBACK 系・3 テナントの COPY と `42702`・`DO` の不変・発火位置）で、追加済み。確認事項: `enter_for_copy_commit` が `path_active = true` を渡すのは、COPY の開始時に `removed`・`dropped` の Tx を拒否済みのため走査コストの差に留まる。

## #3741 の実装記録

> 注記: 本記録の「自動命名の取り直しを厳格側へ倒す」扱いのうち、結線済みの形は #3785 で受理へ置き換えた（「#3785 の実装記録」参照）。結線しない形は本記録のまま厳格側。

同じ Tx で消した関係の名前を、自動命名（暗黙 SEQUENCE）が取り直す形を厳格側（`removed`・後続の非 DDL 文は固定文言の `0A000`）へ倒した（SQL-80・TABLE-24 のポインタ。受け皿は #3693）。

### 自動命名の一覧と扱い

| 作成の形 | 名前 | 関係の名前空間に載るか | 扱い |
| -------- | ---- | ---------------------- | ---- |
| `CREATE TABLE` の SERIAL・IDENTITY | `<表>_<列>_seq`（使用中は `seq1`…。SCHEMA 配下は内部キーの接頭辞つき） | 載る（SEQUENCE） | 検出して `removed` |
| `ADD COLUMN` の SERIAL・IDENTITY（単独・複数アクション） | 同上 | 載る | 検出して `removed`（追加した採番列だけを読む） |
| `UNIQUE`（`CREATE TABLE`・`ADD UNIQUE`） | `<表>_<列..>_key`（表ごとの制約名の集合で衝突回避） | 載らない | 据え置き（受理） |
| `PRIMARY KEY` | `<表>_pkey`（導出名。永続化しない） | 載らない | 据え置き（受理） |
| `EXCLUDE`・名前省略の `CREATE INDEX` | 文法に無い | — | 該当なし |

- 判定: `EngineCore::auto_names_reuse_dropped`。`dropped` の Tx に限り、本体成功後の write txn から表スキーマを読み、採番 DEFAULT の SEQUENCE 名を `reuses_dropped_name`（確定済みカタログの関係名）に照らす。読み取りの失敗は固定文言の内部エラー（fail-closed）。
- 据え置き: `Storage::relation_name_exists` は SEQUENCE を見ない。確定済み SEQUENCE の DROP は `DROP SEQUENCE` が `removed`（所有 SEQUENCE を道連れにする `DROP TABLE` は #3780 で `dropped` に変わった。matview を道連れにする CASCADE は `removed` のまま）。`DROP COLUMN` は `dropped` を立てず、`DROP COLUMN n, ADD COLUMN n SERIAL` は受理のまま。`DROP INDEX i` → `CREATE INDEX i` も受理のまま。
- 既存テスト `sql3720_txn_after_drop_view.rs` の SERIAL の行は、後続文 `0A000`・COMMIT 後は自動コミットと一致、に更新した（UNIQUE・PRIMARY KEY の行は受理のまま）。
- テスト: `sql3741_txn_auto_name_reuse.rs`（消し方 3 種 × SERIAL・IDENTITY ×後続文、`ADD COLUMN`、受理のまま固定する形、SAVEPOINT、ROLLBACK・COMMIT、他テナントの SCHEMA）と `sql80_txn_object_ddl.rs`（psql 形）。判定ヘルパーを常に偽にすると拒否系が失敗することを確認した。
- 未実施（受け皿）: 束縛ロール・拡張クエリの主体別の実測表は #3696 の子で扱う。再作成名の参照の受理は #3693。自動命名と消えた関係名の衝突の形（#3741）は PG17 実機で未照合（該当するシナリオが無い。追加照合の受け皿は #3533）。

### #3741 の追補（読み取り箇所の一覧・束縛ロールの実測・DROP COLUMN の実測）

#### 判定が通るカタログの読み取り箇所

| 関数 | 読み取り元 | そう読んでよい根拠 |
| ---- | ---------- | ------------------ |
| `EngineCore::reuses_dropped_name` | 確定済みカタログの関係名（`Storage::relation_name_exists`） | 消した名前の判定。`dropped` の Tx に限り、確定済みの関係を消して取り直したかを名前の点引きだけで決める。行・テナントのデータに依存しない。失敗は固定文言の内部エラー |
| `catalog::sequence::owned_sequence_names_in_txn` | 共有 write txn の SEQUENCE 定義表（所有者で絞る） | 同じ Tx の未確定の定義を見るため write txn から読む。SEQUENCE 数が `MAX_SEQUENCES` を超えると黙って切り捨てず `Err`（共有の `owned_sequence_entries_with` の他の呼び出し元は従来どおり）。走査ループの確認点（`owned_sequence_names_scan`）で文の期限・切断を見る |
| `EngineCore::auto_names_reuse_dropped` | 上の 2 つ | 中断は 57014 のまま返し、それ以外の読み取り失敗は固定文言の内部エラー。どちらも Tx は `Failed` で `ROLLBACK TO` で復帰できる |
| `added_sequence_columns` | 検証済みの `ALTER TABLE` の構文木 | カタログを読まない（追加した採番列の名前だけを取り出す） |

#### 束縛ロールの実測（`DROP COLUMN n` → `ADD COLUMN n SERIAL` の後。消す前に `GRANT USAGE ON SEQUENCE t_n_seq TO r`・採番値 100）

基準は同じ DDL を自動コミットで先に確定した世界。DDL は常に DDL 権限を持つ `OWN` が同じ Tx に積み、後続文だけを各主体のセッションで同じ Tx に流して比べる（`sql3741_txn_auto_name_matrix.rs`・絶対値で固定）。

| 主体 | 簡易（基準 / Tx） | 拡張（基準 / Tx） |
| ---- | ----------------- | ----------------- |
| 未束縛の運用者 | 受理 / 受理（一致） | 受理 / 受理（一致） |
| 運用者権限つきの束縛ロール | 受理 / 受理（一致） | 受理 / `0A000`（#3551。厳格側） |
| 初期ロールの全権限 | 受理 / 受理（一致） | 受理 / `0A000`（厳格側） |
| ACL の対象（旧 GRANT あり・なし） | 表は受理・`nextval`/`setval` は `42501` / 基準と一致 | 同左 / `0A000`（厳格側） |

- 実接続では 1 接続 1 主体のため、DDL 権限のない主体（初期ロール・ACL の対象）は自分で取り直しを積めず、DDL の段で固定文言の `42501`（正しい拒否。`principals_without_ddl_permission_stop_at_the_ddl_stage`）。上の表の Tx の列は、DDL 済みの Tx の後続文の判定をセッションを分けて固定したもの。
- `tracked: #3696` は表のテストに残る束縛ロールの拡張クエリの `0A000`（#3696 の (b)）を指す。簡易クエリに over-rejection は無い。
- 旧い `GRANT USAGE` と採番値 100 は、取り直した SEQUENCE に基準世界でも効かない（`nextval`・`setval` は `42501`、値は 1 から）。Tx 側が基準より広く通る文は無く、Tx 側が拒否する差は厳格側に限る。
- COMMIT の後の応答は基準世界と一致する。1 文の複数アクション（`DROP COLUMN n, ADD COLUMN n SERIAL`）は旧 SEQUENCE が同じ文の中でまだ在るため `t_n_seq` を取らず、両世界とも `t_n_seq` は未定義（`42P01`）。

#### DROP COLUMN の実測

`DROP COLUMN` は `dropped` を立てず、SERIAL・BIGSERIAL・IDENTITY（ALWAYS・BY DEFAULT）の取り直しは受理のまま。受理のまま古い権限・値・定義が通る形は見つからなかった（上の表）。`DROP COLUMN` で消えた索引の名前を `CREATE INDEX` が取り直す形は基準世界と一致。消えた索引の名前を VIEW が取り直す形だけ、Tx 側が `42P01`（基準は行を返す）で厳格側。依存のあるビュー・制約・UNIQUE 付きの `DROP COLUMN` は `2BP01` で消せない。

- 破損を読み飛ばさない理由: 判定入口の SEQUENCE 走査は、無関係な 1 件の定義が破損していても内部エラー（固定文言）で失敗する。破損を読み飛ばすと所有者が分からない SEQUENCE の取り直しの判定が欠落し、厳格側へ倒せなくなる（fail-open）ため、カタログ破損時の fail-closed として受け入れる。

#### 場面別テスト（`sql3741_txn_auto_name_scenarios.rs`）と固定していない範囲

- 越境: alice の取り直し（`DROP VIEW` → SERIAL の表、`DROP COLUMN` → `ADD COLUMN` の SERIAL）の後の応答は、bob・carol（同じキーの行・SCHEMA の同名表）の有無で `to_string()` まで同じ。他テナントの SCHEMA を指す文は誰も持たない世界と同じ `3F000`。COMMIT した alice の UPDATE・DELETE は bob・carol の行に及ばず、未コミットの DDL・新しい表は別セッションから見えない。private・public の行は、可視性を SQL から設定できないため従来方式の表 `lg`（公開 API の `insert_typed_row`）で同じ id 空間に作り、alice の読み取りは自分の行と他テナントの Public 行（RLS-10 の読み取り規則）だけ、書き込みは自分の行だけで、bob・carol の Private・Public の行は書き換わらず消えないことを固定した。
- 巻き戻し: 取り直しの前の SAVEPOINT への `ROLLBACK TO` で旧い名前・SEQUENCE（採番の続き）が戻り、COMMIT の後の autocommit も何もしなかった世界と一致する。戻した後の積み直しは再び `0A000`。ROLLBACK の後の別接続の書き込み・読み取りは Tx を流さなかった世界と一致する。
- 入口: 厳格側では拡張クエリの Execute・`COPY FROM`・`COPY TO`・`EXPLAIN` が固定文言の `0A000`、Describe だけは受理。暗黙 Tx は取り直しの後の参照で全体が巻き戻り、取り直しだけなら確定する。
- 消す側 × 取り直す側の表（6 × 10）: DDL の各文の応答は基準世界と同じで、後続文の判定は `drop_side_by_retake_side_table` の `VERDICT` で固定。受理は列名が重ならない形・制約名（関係の名前空間に載らない）・索引名を取り直す索引（DROP INDEX → CREATE INDEX）など。選ばなかった組は、消す側が RENAME の形（常に `removed`。#3552 の既存テストが固定）。制約を消す側は #3740 で `DROP CONSTRAINT` が `removed` を立てなくなったため、RENAME 以外は受理（制約名は関係の名前空間に載らず、基準世界も受理）。
- 読み取り失敗の故障注入: 外から `Err` を起こせる既存の注入点が無い（SEQUENCE の定義表の破損は表を直接書く単体テストでしか作れない）ため、新設していない。超過は単体テスト、中断は掃引で固定した。
- 採番列（SERIAL・IDENTITY）の無い `CREATE TABLE` は暗黙 SEQUENCE を作らないため、取り直し判定の SEQUENCE 走査に入らない（無関係な定義の破損・走査中の中断の影響を受けない）。`create_table_without_sequence_columns_skips_the_reuse_scan` が確認点を通らないことと、採番列がある形が通ることを固定する。表名自体の取り直し（`reuses_dropped_name`）は従来どおり常に判定する。

## #3742 の実装記録（同じ Tx で RESTART した SEQUENCE の採番をトリガ・COPY・`DO` で固定する。SQL-80・SQL-31・TABLE-24 のポインタ。親 #3693。#3702 の続き）

テストと記録だけの変更（production コード・依存・`unsafe`・公開 API・CI 構成の変更なし。`src` の差分は `core.rs::with_search_path_lookup_src` の古くなったコメントの修正だけ）。
先行する Issue #3702 は直接の `nextval`・`setval`・`DEFAULT nextval` を固定した。ここではトリガ本体・COPY・`DO` の入口を固定する。挙動は調査の結果、すべて #3702 の設計どおりで、食い違いは無かった。

- **比べ方（2 種類）**: 「世界の比較」は、RESTART を発火と同じ Tx に積む世界 A と、RESTART を autocommit で先に確定して DDL の無い Tx で同じ文を流す世界 B の一致
  （応答・Tx 内の行・COMMIT 後の行・次の値）で、絶対値も併せて固定する。「絶対値のみ」は RESTART 自体を巻き戻す流れ（ROLLBACK・RESTART 前の savepoint への
  `ROLLBACK TO`）で、比べる世界が無い。各テストの doc コメントに種類を書く。
- **入口と軸**: 簡易 `INSERT`・拡張 Execute・簡易クエリの `COPY FROM STDIN` の全部に掛ける。トリガの発火位置は BEFORE/AFTER ROW・BEFORE/AFTER STATEMENT、本体の形は
  明示 `nextval`・列の `DEFAULT nextval`・併用、RESTART の形は値の省略・`RESTART WITH`・`INCREMENT BY` 併用・2 回の RESTART、併用は `setval`・RESTART 前の払い出し。
  直積はとらず、軸の主要な組を表（`CASES`）に列挙して入口を全形に掛ける。
- **意味論（#3702 と同じ。Issue の言い回しとの差）**: RESTART より後の savepoint へ戻しても採番は戻らない（行・状態は戻り、カーソルは続く）。RESTART より前へ戻すと
  RESTART ごと取り消され、RESTART 前の現在値の続きになる。RESTART 前に払い出した値は ROLLBACK でも戻らない。他テナントの採番位置は alice の Tx の途中・ROLLBACK・失敗では
  不変で、COMMIT すると public SEQUENCE の RESTART が全テナントへ効き、START から始まる（既存の決定。RESTART を autocommit で行った世界と一致）。alice が払い出した値は漏れない。
- **COPY の `DEFAULT nextval` 省略は拒否のまま（受理は #3762。#3762 で受理済み。`sequence-namespace-and-ledger.md`「Issue #3762 実装記録」）**: `DEFAULT nextval` の列（SERIAL・IDENTITY を含む）を省いた COPY は、Tx・RESTART の有無によらず
  `0A000`（`nextval and currval are not supported in this context`。`sequence-namespace-and-ledger.md` の 8.5・8.6 と #1700 の既存仕様）で、autocommit でも拒否する機能未対応で、受理への変更は
  `src` の挙動変更になり、このテスト Issue の範囲を超える。代わりに (1) 拒否そのもの（autocommit・DDL の無い Tx・RESTART 済みの Tx で SQLSTATE と文言が同一・値を消費しない）、
  (2) 実際に採番する COPY を、移行済み表の `id` 省略（#1700。同じ Tx の `RESTART WITH 100` の後に 100 から始まる）とトリガ本体の `nextval` で固定した。
- **`DO`**: DDL を積んだ Tx では固定文言の `0A000`（簡易・拡張の両方）のまま（意図的な拒否。「#3854 の実装記録」）、拒否後は Tx が失敗状態になり採番・行は不変。DDL の無い Tx の `DO` の採番は変わらない
  （未 RESTART なら共有の現在値から、autocommit で RESTART 済みなら START から。ROLLBACK しても払い出した値は戻らない）。
- **本体の形の制約**: トリガ本体の `nextval` は `INSERT ... VALUES` の要素か書き込み先の列の `DEFAULT` だけが通る。`:=`・`PERFORM nextval`・`SELECT nextval(..) INTO`・`PERFORM setval` は
  `0A000`（`nextval` 系は `nextval and currval are not supported in this context`、`PERFORM setval` は `this statement is not supported inside a PL/pgSQL body`。
  RESTART の有無によらず同じで採番を消費しない。テストで固定。受理は #3763）。
- **中断（`57014`）**: 期限切れの確認点の通過回数を 0 から成功する最初の回数まで掃引し（`install_fire_after_checks_counting_immediate`。COPY は確定だけを囲む）、各回で部分適用なし・
  Tx は失敗状態・RESTART より後の savepoint へ戻すと同じ文が通る・再実行の採番は通過回数ごとの絶対値（先頭は 0〜3 回で 10、4〜6 回で 11、7〜12 回で 12、13〜15 回で 13、16 回以降は 14。4 値は連続。3 入口で同じ。確認点を増減したら見直す）・ROLLBACK 後の共有の現在値が不変、を固定する。
  `InterruptScope` の切断は、`poll` が文の入口と `CHECK_STRIDE` 回ごとにしか呼ばれないため、入口で止める形と、600 行の INSERT・COPY で 2 回目の `poll` をトリガ本体の実行中に呼ばせる形（中断した文が採番を進めたことを再実行の先頭で確認）を固定する。拡張クエリはパラメータ上限（64）で 32 行までなので入口の停止だけ。
  wire 層での `57014` は固定しない（対応しない。理由: プローブが thread-local で時間依存になるため engine で固定）。
- **越境（P0）**: bob・carol が同じキーの行・同名の SCHEMA・表・独立の採番位置を持つ世界で、alice の発火・COPY の後に bob・carol の行・採番位置が不変（ROLLBACK）か、
  autocommit RESTART の世界と一致（COMMIT）。bob の SCHEMA のオブジェクトを指す alice の文（`INSERT`・`COPY`・`nextval`・`ALTER SEQUENCE ... RESTART`）は、誰も持たない世界と
  SQLSTATE・文言が同一で、4 文とも `3F000`・`schema does not exist: hidden` の絶対値（RESTART を積んだ Tx と、DDL の無い明示 Tx の両方）。未コミットの行は同じテナントの別セッション・bob・carol に見えない。
- **テスト**: engine は `sql3742_common.rs`（世界の構築・入口の駆動）・`sql3742_txn_restart_numbering_entries.rs`（採番・巻き戻し・COPY・`DO`）・
  `sql3742_txn_restart_boundaries.rs`（越境・不可視・中断）、wire は `wire_sql3742_txn_restart_copy.rs`（psql 形・`CopyFail`・COPY データの不正・切断・2 接続・拡張 Execute と `DO`）。
- **変異確認**（コミットしない）: Tx カーソルの分岐を外す（15 件が落ちる）、`rollback_sequence_restarts_to` を無効にする（2 件）、COMMIT 後のメモリ上の現在値の破棄を外す（6 件）で、
  新テストが落ちることを確認した。
- **対象外**: RESTART の無い `ALTER`・`RENAME`・`DROP SEQUENCE` の後の参照は #3693、SCHEMA 配下の SEQUENCE の DDL は #3699、DDL を積んだ Tx の `DO` は意図的な拒否（「#3854 の実装記録」）、拡張クエリの COPY は #3723
  （wire では DDL を積まない Tx の拡張 COPY だけが既存テストにある。RESTART 済みの Tx の拡張 COPY は固定していない）、COPY の `DEFAULT nextval` の採番の受理は #3762、PL/pgSQL 本体の単独形の `nextval`・`setval` は受理済み（#3763）。

## #3737 の実装記録（DDL 済みの Tx の UPDATE・DELETE のトリガを発火させる）

ポインタ: SQL-80・TABLE-45。親 #3692。`check_post_ddl_triggers` の `UPDATE`・`DELETE` の腕（事前の `0A000`）を外し、実行本体の発火に任せる。
`TRUNCATE` 起点と `dropped` の Tx の `INSERT` の拒否は残す（受け皿は #3738・#3692）。`UPDATE ... FROM`・`DELETE ... USING` は #3691・#3718。

### 発火経路の読み取り元の棚卸し（UPDATE・DELETE 起点）

| 箇所 | 読み取り元 | 結論 |
| ---- | ---------- | ---- |
| 発火の計画（`plan_row_triggers`・`plan_child_row_triggers`）と子表の走査（`walk_referential_children`） | write txn（`list_triggers_in_txn`・`referencing_foreign_keys_in_txn`） | 変更なし。DDL を積んだ Tx のトリガ・外部キーを見る |
| 対象表のスキーマ（`dml_table_schema`・`TriggerWriteHandle::table_schema`・`relation_schema`・`function_def`） | write txn | 変更なし |
| 参照アクション（`constraint/referential_triggers.rs`） | write txn | 変更なし |
| トリガ本体の型解決・`42702`・本体 SQL の解析 | write txn（#3719） | 変更なし。UPDATE・DELETE 起点でも同じ読み口 |
| `defer_not_null_scope_for_update`（NOT NULL 検査の延期） | 書き込み先に合わせる（`InTxn` は write txn、autocommit は確定済み。トリガ本体は外側の write txn を窓口経由） | 呼び出し元が束縛と同じ読み取り元を引数で渡す（#4019）。write txn の読み取りに失敗したら延期しない（確定済みへ落とさない）。世代キャッシュは経ない（V4）。単体は `core/not_null_deferral_source_tests.rs`、SQL 入口は `sql4019` の両世界の一致で固定する |
| `dropped` の Tx（表・索引・ビューを DROP 済み）の UPDATE・DELETE | write txn | 本体が消えた表を読む形は、DROP を確定させた世界と同じ `42P01`（古い定義で通さない）。`sql3720`・`sql3737` が固定する |
| オブジェクト権限（ACL）の判定（`parse_tokens_gated` → `privilege_gate::write::require_write_privileges`。拡張クエリは `require_write_privileges_resolved`） | 確定済み（`BEGIN` 時点のスナップショット。`acl_snapshot_for`） | 変更なし。判定は構文解析の直後・書き込みの前で、`Principal::needs_acl_lookup`（束縛済みかつ所有者相当でない主体）のときだけ ACL を引く。未束縛・運用者権限・初期ロールの全権限（所有者相当）は引かない。ACL の対象は、運用者権限を要る種別の DDL の段で `42501` となり DDL 済みの Tx に到達しない（所有者なら通る種別・束縛ロールで通る権限の変更は到達する。その後の拡張クエリは#4343 で受理へ変えた（「#4343 の実装記録」）。「#3818 の実装記録」）ため、DDL 後の Tx の ACL 判定は DDL なしの Tx と同じ入口・同じ読み取り元を通る（確認: 下の実測表）。権限の変更（GRANT・REVOKE）の後は guarded（#3713）で閉じている |
| トリガ本体の SQL の権限判定（`plpgsql_trigger_host` の本体解析 → `parse_tokens_gated`） | 確定済み（`BEGIN` 時点のスナップショットを持たないため最新の確定済みの ACL。名前解決だけ write txn の重ね見） | 変更なし。主体は発火元セッションの写し（`trigger::subject::current`）から作る派生セッションで、束縛ロールなら本体の INSERT などにも権限が要る（`42501`）。所有者相当は引かない。権限の変更は guarded で閉じているので、同じ Tx の中で確定済みと食い違う ACL を読む形に到達しない。`sql3737_sessions_and_roles.rs` の `trigger_body_privilege_check_matches_a_tx_without_ddl` が、DDL を積んだ Tx と DDL を確定させた世界の Tx の一致、付与・取り消しで結果が変わることを固定する |
| 行ポリシー（`CREATE POLICY ... USING`・`WITH CHECK`）の評価（`sql::row_policy::resolve_row_policy`・`sql::policy_eval::compile_in_txn`） | 行を読むのと同じスナップショット（`ReadSource`。DML の書き込みは write txn） | 変更なし。ポリシー定義の変更（CREATE・ALTER・DROP POLICY）の後は guarded（#3713）で閉じており、DDL を積んだ Tx で読むポリシーは確定済みの定義と一致する。各関数の doc が、ポリシーを行と同じスナップショットから 1 回だけ引くこと、再束縛の失敗・破損を `XX000` で拒否し素通しにしないことを述べる（コードで確認）。本変更の UPDATE・DELETE 経路でこの 2 関数の呼び出しは増減していない |
| トリガ本体が読むビュー（`TableLookup for Storage` の `view_definition`・`overlay_view_absent`。#3772 で棚卸し） | 確定済みカタログ。重ね見の区間では、生きているビューは固定文言の `0A000`、同じ Tx で消したビューは不在（`42P01`）、同じ Tx で作ったビューは確定済みに無く `42P01` | 変更なし。plain・`dropped` の印: DROP 済みのビューは両世界で `42P01`（古い定義で通さない）、生きているビューと同じ Tx で作ったビューは拒否（受け皿 #3769。比較対象は受理）。`removed`・guarded・`schema_changed` は起点の文が本体より前に閉じる。固定: `sql3772_body_catalog_reads` の `body_reads_match_the_committed_ddl_oracle`（`dropped-view`）・`live_view_read_in_body_after_ddl_stays_rejected` |
| トリガ関数の定義（`TriggerWriteHandle::function_def`）と、本体からのルーチン呼び出し（#3772） | 定義は write txn。ルーチン呼び出しは派生セッションの UDF 登録が空で、解析の段で不在 | 変更なし。定義の置換は #3737 の `sql3737_function_replace` が固定済み。本体の `h()` は DDL の有無によらず `42883`（両世界で一致）。固定: `body_reads_match_the_committed_ddl_oracle`（`routine-call`）。受理するかの判断は #3729 |
| トリガ本体の採番（`SequenceScope::enter`・`nextval`。#3772） | 採番器は確定済みの割り当て器。SEQUENCE の存在・定義は write txn の重ね見を通る | 変更なし。plain の印で同じ Tx で作った SEQUENCE を本体が読む形は両世界で一致（採番値 1）。`DROP SEQUENCE` は `removed` で起点の文が本体より前に固定文言の `0A000` で閉じ、採番を消費しない（受け皿 #3779）。固定: `new-sequence`・`removed_marks_close_the_tx_before_the_body_runs` |
| トリガ本体が書く ENUM 型の列と型の語彙（`TableSchema` の `EnumTypeDef`。#3772） | 表スキーマ（write txn）に語彙が埋め込まれている | 変更なし。同じ Tx で作った ENUM 型と、その列の表への本体の INSERT は両世界で一致し、語彙外のラベルは両世界で `22P02`。本体内の `'a'::mood` は比較対象の世界でも `42704`（両世界で一致。今回の範囲では変えない）。`DROP TYPE` は #3781 で受理した。固定: `enum-column`・`enum-bad-label`・`enum-cast` |
| `dropped` の `INSERT ... VALUES`・`INSERT ... SELECT` 起点（#3770・#3771。#3772 で棚卸し） | write txn（トリガの計画・本体の名前解決・子表の走査） | 変更なし。UPDATE・DELETE・INSERT VALUES・INSERT SELECT の 4 起点 × 本体 9 形 × `dropped` の有無を、簡易・拡張クエリでオラクルと一致させて固定（`body_reads_match_the_committed_ddl_oracle`） |

### 中断の確認点

- 事前判定の子表走査だけが持っていた確認点（`trigger_walk`）を、実行本体の子表走査（`inspect_referential_children`）にも入れた。走査は台帳・行の書き込みより前なので、`57014` でも部分適用は残らない。
- 中断以外の `CatalogError` の写像は従来のまま（`From<CatalogError>`）。変わるのは、自動コミットの経路でも同じ位置で中断できるようになる点だけ。
- 分割 DML・未結線の経路（`RejectAny`）は変えない。

### テスト

- `sql3737_txn_update_delete_triggers.rs`: 同じ DDL を Tx に積んだ世界と、自動コミットで確定させた世界の Tx を、簡易・拡張の両経路で比べて一致させ、発火件数は絶対値も固定（BEFORE・AFTER × ROW・STATEMENT × UPDATE・DELETE、0 件の文トリガ、`WHEN`・`UPDATE OF`、NEW の書き換えと `RETURNING`、外部キーの波及先、`EXPLAIN ANALYZE`）。巻き戻し（`ROLLBACK TO`・本体の制約違反 `23505`）、3 テナントの境界、キャンセル（`57014`）、本体が DROP 済みの表を読む形、NOT NULL の延期。
- `sql80_txn_table_ddl.rs`・`sql3720`・`sql3721`: 事前拒否を前提にしていた期待を、発火する期待（オラクル一致＋絶対値）へ更新。TRUNCATE・`UPDATE ... FROM`・`DELETE ... USING` の拒否は維持。
- wire 層（`sql3737_txn_update_delete_triggers.rs`）: psql 形の BEGIN → DDL → UPDATE／DELETE → COMMIT／ROLLBACK のコマンドタグ、複数文メッセージの暗黙 Tx の巻き戻し、別テナントからの不可視。

### 見送り・残る拒否

- 同じ Tx で対象の表自身を列変更する・`UPDATE OF` に同じ Tx で足した列・同じ Tx で作った表へのトリガは、SCHEMA 配下の表の ALTER・トリガ DDL の後の制限（Tx 内 `0A000`）で到達しないため組めない（受け皿 #3699・#3713）。
- 束縛ロール（ACL の対象）は DDL の段で `42501` となり DDL 済みの Tx に到達しない（`sql80_txn_table_ddl.rs` の `principals_subject_to_acl_cannot_stack_table_ddl_in_a_transaction`）。拡張クエリの束縛ロールは #3696（実測は「#3724 の実装記録」）。
- COPY は UPDATE・DELETE に該当しない。
- 残る拒否: TRUNCATE（#3738）・`dropped` の INSERT（#3692）・guarded（#3713）・SCHEMA の DDL 後（#3700）。PG17 実機照合は未照合（トリガ・`CREATE FUNCTION` を含むシナリオが `scripts/pg17_compare/txn_ddl` に無い。追加照合の受け皿は #3533）。

### 束縛ロールの実測表（#3737）

`sql3737_sessions_and_roles.rs` の `bound_role_matrix_after_ddl_is_pinned` が固定する。各ケースは `BEGIN` → `ALTER TABLE audit ADD COLUMN z INTEGER` →
対象の表（`s.t`。UPDATE・DELETE の行トリガあり）への `UPDATE`／`DELETE` の順で、`DDL|文|Tx の状態` を示す（トリガ本体は監査表へ INSERT する）。

| 主体 | 簡易クエリ（UPDATE・DELETE） | 拡張クエリ（UPDATE・DELETE） |
| ---- | ---------------------------- | ---------------------------- |
| 未束縛の運用者（`allow_ddl`） | ok・`UPDATE 1`／`DELETE 1`・`InTransaction` | 同じ |
| 運用者権限つきの束縛ロール | ok・`UPDATE 1`／`DELETE 1`・`InTransaction` | ok・`0A000`・`InTransaction`（受け皿 #3696。実測は「#3724 の実装記録」） |
| 初期ロールの全権限（DDL 権限なし） | `42501`（DDL の段）・`25P02`・`Failed` | 同じ |
| 初期ロールの全権限＋運用者権限 | 運用者権限つきの束縛ロールと同じ | 同じ（`0A000`） |
| ACL の対象（DDL 権限なしの束縛ロール） | `42501`（DDL の段）・`25P02`・`Failed` | `42501`（DDL の段）・`42501`（Parse の ACL 判定）・`Failed` |

- ACL の対象は DDL の段で `42501` になり、DDL 済みの Tx に到達しない（実測。到達できれば作業を止める条件だったが、到達しなかった）。
- 運用者権限つきの束縛ロールの拡張クエリは、DDL 済みの Tx の拡張クエリ共通の固定文言（`not supported ... after DDL inside a transaction block yet`）で、文の種類・対象を含まない。
- トリガ本体の権限: ACL の対象（`USAGE` ON SCHEMA・`SELECT`・`UPDATE` を持ち、監査表の `INSERT` を持たない）は DDL なしの Tx で `42501`（`permission denied for relation`）、`INSERT` を付与すると `UPDATE 1`、取り消すと再び `42501`。確定済みの DDL の有無で結果は変わらない。運用者権限の主体は DDL を積んだ Tx と確定させた世界で `UPDATE 1` に一致。

### 追加テストと到達できなかった形（#3737）

- 新規ファイル（`crates/engine/tests/sql_t40_up/`）: `sql3737_firing_semantics.rs`（名前順・BEFORE ROW の取り消し・NEW の書き換えと `RETURNING`・`WHEN`）、`sql3737_savepoints_and_cancel.rs`（途中の行の失敗・確認点を掃引する中断・DDL の前の `ROLLBACK TO`）、`sql3737_sessions_and_roles.rs`（別セッション・他テナントへの不可視、世代の再利用、束縛ロールの表）、`sql3737_fk_ddl_misc.rs`（外部キーの循環・自己参照・`Failed`、本体が読む表の DDL、NOT NULL、Describe・`EXPLAIN ANALYZE`・`USING OPERATION_ID`）、`sql3737_boundary_texts.rs`（3 テナントの行、他テナントの SCHEMA を指す形、残る拒否の固定文言、閉じたままの形）、共有部品 `sql3737_common.rs`。wire 層は拡張クエリ（Parse・Bind・Describe・Execute）の UPDATE・DELETE を追加。
- 中断のテストは、`InterruptScope` の N 回目の poll と、期限切れのプローブ（`install_fire_after_checks_counting_immediate`）の N 回目の確認で位置を決め、時間に依存しない。poll の総数は行数に依らない（1 行・3 行とも同数）ため、行ループの内側に当たる位置はプローブ側の掃引（3 行の文は 1 行の文より確認点が多い）で確かめる。
- 到達できない形: `UPDATE OF` に同じ Tx で足した列を指すトリガ（SCHEMA 配下の表への `ALTER TABLE ... ADD COLUMN` が Tx 内 `0A000`、追加前の列を指す `CREATE TRIGGER` は `42703`。受け皿 #3699）。SQL の `INSERT` が作る行は常に private のため、トリガを付けられる SCHEMA 配下の表で public 行を持つ他テナントの行は組めない（同じキーの private 行で固定）。

### 関数の置換（`CREATE [OR REPLACE] FUNCTION`）の扱い（#3737）

実測（`0a23bdc2` の src と、`txn_ddl.rs`・`plan.rs` を `a0d8dbf3` へ一時的に戻した PR 前の src）。

- `CREATE FUNCTION` は `has_ddl` を立てない。置換だけの Tx の UPDATE・DELETE・INSERT は PR の前後とも通り、置換後の本体が発火する。
- 置換 → DDL（`ALTER TABLE audit ADD COLUMN`）→ UPDATE／DELETE（行・文トリガ・外部キーの波及先）: PR 前は固定文言の `0A000`（表にトリガがある文の事前拒否）、PR 後は受理され、新しい本体だけが発火する（置換と DDL を先に確定させた世界の Tx と一致。古い本体・混在はない）。
- DDL → 置換: PR の前後とも固定文言の `0A000`（Tx は `Failed`、続く文は `25P02`）。置換 → DDL → 置換も同じ。受け皿 #3533。
- DROP FUNCTION・CREATE TRIGGER・GRANT・CREATE ROLE の後の UPDATE・DELETE は、置換の有無にかかわらず `0A000`（guarded。#3713）。
- 読み取り元: 発火時の関数定義は `TriggerWriteHandle::function_def` が発火元の write txn から `get_function_in_txn` で引く。関数定義を保持するキャッシュも世代を鍵にする経路も無く、ROLLBACK・`ROLLBACK TO` で取り消した本体は write txn とともに消える。別セッションの文は確定済みの定義だけを読む。
- 置換の受理・拒否（引数つきの別シグネチャ・戻り値の型の変更は `42P13`）は autocommit・DDL なしの Tx と同じ。壊れた本体（存在しない表）は置換では通り、発火の時点で `42P01`、Tx は `Failed`。
- 権限: 置換は DDL 権限が要る。ACL の対象・初期ロールの全権限（DDL 権限なし）は置換の段で `42501`。運用者権限・運用者権限つきの束縛ロール・初期ロールの全権限＋運用者権限は置換でき、DDL を積んだ Tx と DDL なしの Tx（置換だけ）で結果が一致する（UPDATE・DELETE・INSERT）。
- テスト: `sql3737_function_replace.rs`。取り消した本体を保持するキャッシュを模した変異（初回に読んだ定義を以後返す）では、`rolled_back_replacement_never_fires_from_another_session_and_commit_publishes_it` と `savepoints_around_replace_and_ddl_restore_each_definition` が失敗する。

### 世代を鍵にするキャッシュの固定（#3737）

- 書き込み txn 由来の読み取りは `ReadSource::snapshot()` が `None` で、`sql::exec` の `execute_statement_with_cache` は先頭でキャッシュ群（`SqlArenaCache`・`SparseIndexCache`・`HnswIndexCache`・`ScalarIndexCache`）を `None` に落とす。`SqlArenaCache` の参照は世代の一致（`built_table_generation == current_generation`）を条件にする。
- `sql3737_arena_cache_reuse.rs`: 行トリガつきのベクトル表を DDL 済みの Tx で更新・削除し、Tx の中の検索（順位つき）、Tx を持ったままの別セッション・別テナントの検索、ROLLBACK の後に同じ世代を再利用する別の書き込みを COMMIT した後の検索、COMMIT の場合の検索を絶対値で固定する。変異（世代の一致判定を無効にする、書き込み txn 由来の読み取りへキャッシュを渡す）のどちらでも、このテストだけが失敗する（`sql3550`・`sql3551` は落ちない）。HNSW・スカラー索引のキャッシュは opt-in（`--hnsw-scope`）の core が要るため、この固定の対象外（同じ構造的ゲートの下にある）。

### 子表走査の中断の確認点（#3737）

- 実行本体の子表走査（`walk_referential_children`）は常に中断できる（`trigger_walk`・`referencing_fks_scan`・`referencing_fks_decode`）。autocommit・DDL なしの Tx の同じ文も `57014` になりうるが、中断以外の応答は変えない（`FireRow` の中断以外の失敗は従来の `From<CatalogError>` の写像のまま）。
- `sql3737_walk_interrupt.rs` が確認点を 0 から全回数まで掃引し、どの位置でも `57014`・Tx は `Failed`・部分適用なし・`ROLLBACK TO` で復帰・全回数で完了、を DDL 済みの Tx（簡易・拡張）・DDL なしの Tx・autocommit で固定する。

## #3739 の実装記録

- ポインタ: SQL-80・TABLE-45（親 #3692）。#3719 が結線した「DDL 済みの Tx の INSERT トリガ本体が write txn の表スキーマを読む」ことを、中断・暗黙 Tx・wire 層の `COPY` の入口で固定した。**実装は変えていない**（`crates/*/src` は無変更。テストのみ）。
- 受け皿: 拡張クエリの `COPY` の受理は #3723、`UPDATE`・`DELETE`・`TRUNCATE` 起点と `dropped` の Tx の INSERT は #3692・#3737・#3738、定義・権限の変更後は #3713、SCHEMA の DDL 後は #3700。

### 固定した範囲

- テスト:
  - `crates/engine/tests/sql_t40_up/sql3739_txn_insert_trigger_entries.rs`
  - `crates/wire-server/tests/wire_sql/wire_sql3739_txn_trigger_copy.rs`
- 共通の比較: 「DDL を同じ Tx に積む世界（A）」と「同じ DDL を先に autocommit で確定させた世界（B）」を、応答（件数・SQLSTATE・文言）・Tx 内の行の値・Tx の状態で比べ、全ケースに絶対値も持たせる。確認点の通過回数は A と B で異なりうる（重ね見の走査がある）ので比べない。
- 世界の形: 対象表は SCHEMA 配下の `s.tt`、本体の書き込み先・読み取り元は public の `audit`・`p`（トリガは SCHEMA 配下の表にしか付けられず、本体は SCHEMA 修飾の書き込み先を受けない）。積む DDL は public の表への `ADD COLUMN`・`CREATE TABLE` に限る（SCHEMA 配下の `ALTER` は Tx 内で `0A000`）。
- 中断（engine のみ）:
  - 確認点の総当たり: `install_fire_after_checks_counting_immediate(n)` を `n = 0` から動かし、最初に成功する `T(N)` の手前の全 `n` で `57014`・Tx `Failed`・`ROLLBACK TO` 後に行が中断前と同一・確定済みに痕跡なし、を確かめる。プローブは `COPY` では確定の呼び出しだけを囲む（開始前に張ると期限が `feed` に取り込まれ、確定の途中の検証にならない）。
  - 本体の途中の証明: ループの外の確認点は合計 `T(0)` 以下なので、`T(0) <= n < T(N) - T(0)` の `n` は必ずループの内側。`T(N) > 2 * T(0)` になるループ回数を選び、assert する。その範囲の中央を名指しで固定する。`checks_seen()` では較正しない（`COPY` の確定の内側で期限スロットが戻るため数えが欠ける）。
  - 利用者キャンセル・切断（`InterruptScope`）: `N = 0` の poll 回数 `P0` を測り、ループ回数を `1024 * (P0 + 4)`、発火を `P0 + 2` 回目にして、必ずループの内側で発火させる。
  - 期限切れ（`DeadlineScope`、時間待ちなし）: INSERT は文の区間、`COPY` は確定の区間と、開始から張った区間（`feed` が `57014`・何も書かれない）。十分先の期限は期限なしと同じ結果。
  - 巻き戻し 5 形（`COMMIT`・`ROLLBACK`・DDL の前／後の SAVEPOINT への `ROLLBACK TO`・戻した後の別 DDL の積み直し）を、Tx の中と Tx 後の autocommit の両方で確かめる。積み直しは `audit.c` を足さない形にして、古い DDL が見えれば成功してしまうようにしてある。
- 暗黙 Tx（engine・wire）: `ALTER ...; INSERT ...` の複数文メッセージが同じ文列の明示 Tx と一致。失敗した形は DDL・行・監査がすべて消え、Tx は `Idle`、次の autocommit の発火が DDL 前の形になる。末尾が `COPY` の形と、その `CopyFail`・重複キーも固定。
- wire の `COPY`: psql 形の明示 Tx（タグ・`ReadyForQuery` の状態・本体が書いた値）、`CopyFail`（`22000`・`E`・`COMMIT` は `25P02`）、切断（別接続の DDL を同期点にし、sleep を使わない）、接続間の不可視（alice の 2 本目・bob は読み取りと `COPY (SELECT ...) TO STDOUT` と未コミット表への `COPY FROM`〔`42P01`・`CopyInResponse` なし〕だけ。bob の書き込みは alice の終了後）、拡張クエリの `COPY`（#3723 で受理へ更新。簡易クエリと応答の列が一致し、トリガも発火する）。
- 3 テナント（engine）: alice の応答は、bob・carol が同名の SCHEMA・表・同じキーの行を持つ世界と誰も持たない世界で、中断・暗黙 Tx・`COPY` の各入口で同一。他テナントの SCHEMA の表を本体が `%TYPE`・`%ROWTYPE`・`search_path` 経由の FROM で指す形は不在と同じ `42P01`（alice 自身が持つ陽性対照あり）。従来方式の public 表の Public 行・Private 行（公開 API で同じ id 空間に作る）は、alice の本体の更新・削除で書き換わらず消えない。

### 追補（codex 指摘・不足分の追加）

- 越境の入口: 暗黙 Tx・末尾 `COPY` の入口が `search_path` を引き継いで他テナントの SCHEMA を探すことを、alice 自身が持つ世界（陽性対照。全形・全入口で通る）と、`search_path` を外した世界（`from_bob` が `42P01 undefined table: secret`）の対で固定した。入口ごとの絶対値（最初の確認点だけ `57014`、他は `42P01`。文言は `%TYPE`・`%ROWTYPE` が `relation`、FROM が表名）を持ち、「本体に届いた入口が 1 つでもある」だけの判定は除いた。
- 他テナントの SCHEMA を指す文: `INSERT INTO hidden.secret`・`COPY hidden.secret FROM STDIN`・`ALTER TABLE hidden.secret ADD COLUMN` を、DDL 済みの明示 Tx・暗黙 Tx（engine・wire）・autocommit（`COPY` を除く）で、誰も持たない世界と SQLSTATE（`3F000`）・文言・Tx の状態が一致、bob の行・定義と alice の DDL が不変であることを固定した。wire は `CopyInResponse` を送らない。陽性対照（alice 自身の SCHEMA）では INSERT・`COPY` は通り、`ALTER` は Tx 内の SCHEMA 配下の DDL として既知の拒否（注記 `tracked: #3533`）。
- 部分適用: 先行文（発火して成功）→ `SAVEPOINT` → 文の途中で止まる文（本体の途中の中断・2 行目のキー重複・2 行目の本体の書き込みの重複）→ `ROLLBACK TO` の形を、`INSERT` の複数行・`COPY`・1 行 `COPY` で固定した。`Failed` の間は失敗した文の行を読めないため、戻した後に先行文の値だけが残ることを Tx の中・COMMIT 後の別セッション・その後の autocommit の発火で絶対値で確かめる。中断の位置は先行文つきの前置きで測り直す。
- 確認点の比例: ループの確認点は 1 周あたり一定（`T(N) - T(0)` と `T(2N) - T(N)` がともに `1 周あたり * N`）で、「本体の途中」の範囲の根拠にした。恒真だった通過数の assert は置き換えた。
- 巻き戻しの追加形: 完全な DDL の積み直し → 発火 → COMMIT → autocommit の発火（engine・wire）。不完全な積み直しの後の autocommit の発火は `42703`（engine・wire）。キャンセル・切断・期限切れ・本体の途中の中断・1 行 `COPY` の後に `ROLLBACK TO` で戻すと同じ文が通り、COMMIT の後の値も絶対値で固定した。
- wire の越境: bob が同名の SCHEMA・表・同じキーの行を持つ世界と持たない世界で、alice の `COPY` の応答（成功タグ・重複 `23505`・状態）が一致し、bob の行は不変。

### 検証の確認

- 変異確認（コミットしない。確認後に `git diff` で `src` が無変更に戻ったことを確かめた）:
  - `enter_for_copy_commit` を `Ok(None)` にすると、落とした列・変数との衝突の形の `COPY` で A と B が食い違い、`every_body_shape_agrees_with_committed_ddl_at_every_entry` が落ちる。追加列の形は重ね見が無くても通ったため、この表駆動が `COPY` の網羅の要になる。
  - 行ループの `interrupt::check`（PL/pgSQL の文・反復の確認点）を外すと、中断の 4 テストが落ちる。
  - 追補の群（再現: 該当の `src` を編集して `cargo test -p fandhe-db-engine --test sql_t40_up sql3739`・wire は `-p fandhe-db-wire-server --test wire_sql sql3739` を流し、`git checkout -- crates/engine/src` で戻す）:
    - `plpgsql/interp.rs` の `tick_statement`・`tick_iteration` の末尾 `interrupt::check()` を `Ok(())` にすると、部分適用・中断後の再試行・総当たり・比例の確認など 6 テストが落ちる。
    - `catalog/namespace.rs` の `schema_id_in_txn` が、自テナントに無い名前を別テナントの SCHEMA から引く（越境を許す）形にすると、他テナントの SCHEMA を指す文・本体の越境の engine のテストと、wire の他テナントの SCHEMA を指す文のテストが落ちる。
    - wire のデータ不正・積み直し・同名の定義の群は、個別の変異を取っていない（`schema_id_in_txn` を全面的に壊した変異では wire の全テストが落ちる）。

### 見送り・既知の差

- wire での中断の固定: 対応しない（理由: thread-local のプローブがサーバースレッドへ届かず時間依存になるため。engine 側で固定済み）。
- SAVEPOINT の無い暗黙 Tx: 複数文メッセージに SAVEPOINT は含まれない前提のため該当しない。
- SCHEMA 配下の表の Public 行: 公開 API で作れないため、従来方式の public 表で固定した。
- engine で `COPY` の `feed` が失敗した後の Tx の状態遷移は wire 層の責務で、engine では書き込みが残らないことだけを固定した。wire 層は `CopyFail` に加え、データ不正（列不足 `22000`・型不正 `22P02`。2 行目で止まる形を含む）を DDL を先に確定した世界と一致させ、`ReadyForQuery` が `E`・`ROLLBACK` で `I`・DDL と行が残らないこと、`ROLLBACK TO` の後に正しい `COPY` が通ることを固定した。

## #3740 の実装記録

`ALTER TABLE ... DROP CONSTRAINT` の後の参照を受理する（SQL-80 のポインタ。依存・`unsafe`・公開 API・CI 構成の変更なし）。

- 方式: `execute_table_ddl_in_txn_inner` の `AlterTable` の腕で `removes_name` から `DropConstraint` を外した。`removed` も `dropped` も立てず、`ADD CONSTRAINT`・`ADD COLUMN` と同じ plain な DDL 済み Tx として扱う。制約の削除は表・列・ビューの名前も ACL・ポリシー・トリガの対応先も変えないため、RENAME を拒否する理由は当てはまらない。
- `dropped` を選ばなかった理由: `dropped` は COPY とトリガつきの表への INSERT を `0A000` にし、入口ごとの受理を満たせない。
- 実行・解析は write txn／重ね見（`alter_table_in_shared_txn` が表世代を進め、対象表は dirty になる）を読む。`ADD UNIQUE`・`ADD PRIMARY KEY` は `user_uniq` の実表を消して遅延再構築するため、外して足し直しても古い索引を有効と誤認しない（テストで固定）。
- `DROP CONSTRAINT IF EXISTS`・`CASCADE`・`RESTRICT` は構文段で未対応（`42601`）。no-op の経路は無い。
- 残る拒否: RENAME との併用は従来どおり `0A000`（受け皿 #3693）。`IF EXISTS`・`CASCADE`・`RESTRICT` は DDL の無い autocommit でも `42601`（構文未対応）で、Tx 内も同じ応答。構文の対応は本 Issue の対象にしない（Tx に固有の拒否ではなく、`IF EXISTS` の no-op の受入基準はオーナー判断で外した）。

### 制約・索引を名前で引く箇所の一覧（着手時の棚卸しと、印の扱い）

印は、どの箇所も立てない（plain な DDL 済み Tx）と決めた。外した制約が表スキーマの制約宣言から消えるだけで、表・列・ビューの名前も ACL・ポリシー・トリガの対応先も変わらないため、名前の入れ替えで古い権限のまま別の行を読む経路（`removed` の根拠）が無い。`dropped` にしない理由は上の方式のとおり。

| 箇所（関数・モジュール） | 読み取り元 | そう読んでよい根拠 | 印・テスト |
| ------------------------ | ---------- | ------------------ | ---------- |
| `ON CONFLICT (列)` の推論（`42P10`）・`ON CONSTRAINT 名` の列解決（`sql::parser` の bind） | 解析に渡る表スキーマ（DDL 済み Tx は重ね見 `sql::txn_overlay`／write txn。`alter_table_in_shared_txn` が書いた制約宣言）。〔確認済み: `42P10` の発生箇所は `sql/allowlist.rs:2552`。推論が読む表スキーマの出所（重ね見／write txn）は未確認（テストの結果だけが根拠）〕 | 外した制約は同じ表スキーマから消えており、解析は確定済みの宣言を別に引かない。外した後は `42P10`・`42704`（DROP を先に確定させた世界と一致） | 立てない。`sql3740_drop_constraint_matrix` の制約 × 文の表・足し直し |
| `reject_index_derived_conflict_constraint`（core.rs） | writer あり: `catalog::unique_index_def_for_table_in_txn`（write txn）。writer なしで重ね見が有効: 固定文言の `0A000`（確定済みを読まない）。それ以外: 確定済み。〔確認済み: `core.rs:22525`（writer あり `core.rs:22539` → `catalog.rs:2229`、writer なしで重ね見が有効な分岐 `core.rs:22543`）〕 | DDL 済み Tx の実行は writer あり。writer なしの重ね見は fail-closed で、古い宣言を読む経路が無い | 立てない。ON CONSTRAINT の行（`42704`）・`EXPLAIN` の行 |
| `reclassify_dropped_index_name`（core.rs。#3721） | 確定済み `Storage::index_exists` と write txn の非表の関係の点照会。〔確認済み: `core.rs:6839`（確定済みの `index_exists` の点照会。`core.rs:6849` 付近）〕 | 制約の名前は関係名でも索引名でもない（DROP の前から `42P01`）ため補正の対象外。`CREATE INDEX` の索引名だけが対象 | 影響なし。`writes_to_a_dropped_constraint_index_name_match_oracle` |
| UNIQUE・PK の重複検査（`constraint/unique_index.rs` の `schema_signature`・`marker_matches`） | write txn の `user_uniq` の実表と宣言マーカー。〔確認済み: 関数の存在（`constraint/unique_index.rs:199`・`:234`、`catalog.rs:14359`）のみ。「実表を消して遅延再構築」と署名の更新時点は未確認〕 | マーカーは宣言済み一意キーの構成の署名。制約を外す・足し直すと署名が変わり、古い実表を有効と誤認しない（`ADD UNIQUE` は実表を消して遅延再構築） | 立てない。外した後の重複の受理・足し直しの `23505`・`ROLLBACK` 後の復元 |
| CHECK の評価 | 同じ表スキーマ。〔確認済み: `constraint.rs:939`（`write_txn` と `schema` を引数に取る）。`schema` を呼び出し側がどこから読むかは未確認〕 | 同上 | 立てない。外した CHECK の受理・残した CHECK の `23514` |
| FK の子側の存在検査・親側の参照アクション（`catalog` の `referencing_fks_scan`・`referencing_fks_decode`。`constraint.rs`） | write txn の全表スキーマの走査。〔確認済み: 走査が write txn の `CATALOG_TABLE` を開く（`catalog.rs:20804`）、確認点 `catalog.rs:20812`・`:20831`。子側の存在検査（`constraint.rs`）の読み取り元は未確認〕 | 外した FK は走査結果に現れない。走査は間引き付きの確認点を持つ | 立てない。CASCADE・SET NULL・NO ACTION の行。`57014` の掃引（確認点 `referencing_fks_scan`・`referencing_fks_decode`・`ddl_final`）で部分適用なし |
| 遅延 FK の COMMIT 時検査（`constraint.rs` の `FkCheckMode`・`is_initially_deferred`） | COMMIT 時点の write txn のスキーマ。〔確認済み: `constraint.rs:4123`（write txn からスキーマを読む `constraint.rs:4128`）、呼び出し `sql/transaction.rs:2949`。COMMIT 時に呼ばれるかの文脈は未確認〕 | 外した遅延 FK は検査されず、残した遅延 FK は `23503` で COMMIT が失敗する | 立てない。遅延制約の行 |
| スカラー・GIN・HNSW の索引宣言と計画 | 索引カタログ（制約ではない索引宣言）。〔未確認（索引カタログの読み取り箇所は読んでいない。テストの結果だけが根拠）〕 | `DROP CONSTRAINT` は索引宣言を変えない。UNIQUE の裏の索引は宣言ではなく `user_uniq` | 影響なし |
| 世代キーのキャッシュ（`SqlArenaCache`・`ScalarIndexCache`・`VisibleBitmapCache`・`SparseIndexCache`・`PrefilterCache`・`IndexCatalogGateCache`・HNSW） | 確定済みスナップショットだけ。〔確認済み: write txn 側の `snapshot()` は `None`（`storage/read_source.rs:168`・`:237`）。sparse・arena・hnsw・scalar は `sql/exec.rs:1438-1442`、`relation_snapshot` は `sql/relation_snapshot.rs:292`、HNSW ゲートは `core.rs:16380` で、`snapshot()` が `None` ならキャッシュを使わない。`PrefilterCache`・`VisibleBitmapCache`・`IndexCatalogGateCache`・`DictionaryCache` の個別の使用箇所は未確認〕 | DDL 済みの Tx の読み取りは共有 write txn から行い、これらに lookup も insert もしない（`ReadSource::snapshot()` が `None`。V4・P0）。ROLLBACK 後に世代が再利用されても、確定済みの内容からだけ作り直す | 立てない。`rolled_back_drop_constraint_leaves_no_state_in_generation_keyed_caches` |

「読み取り元」の列の〔確認済み〕はファイル:行（本 PR の head 時点）まで実コードで確かめた範囲、「未確認」は読んでいない範囲。「そう読んでよい根拠」の列は、未確認の部分ではテストの結果に基づく。監査（main 側の security-auditor）で未確認の行を確かめる。

世代の再利用そのものは結合テストから観測できない（`Storage::table_generation` が crate 内限定）。結合テストは「再利用が起きる形」（Tx の ROLLBACK・`ROLLBACK TO` の後に、同じ表へ別の書き込みを COMMIT）で、別接続の一意検査・SELECT・ベクトル検索・件数を、Tx を流さない世界と比べる。再利用の前提を直接固定する単体テストは src の変更になるため追加していない。HNSW の opt-in core での再利用は未固定（既定の core は総当たりの `SqlArenaCache` 経路）。

### 実測で分かったこと

- DROP の前に Parse・Bind した portal を DROP の後に Execute すると、DDL を積んだ Tx に共通の固定文言の `0A000`（portal が DDL の前に束縛された）で拒否され、古い索引・推論で成功しない（fail-closed）。DROP の後に Bind し直した形は、DROP を先に確定させた世界と全文一致する。DROP の前（DDL の開始前）に SAVEPOINT を張って `ROLLBACK TO` で戻した場合に限り、その前に Bind した portal はそのまま使え、制約が再び効く。DDL を積んだ Tx で張った SAVEPOINT へ `ROLLBACK TO` すると版が進み、その前に Bind した portal は同じ固定文言の `0A000` で拒否される（fail-closed。`portal_bound_before_a_savepoint_taken_after_ddl_is_rejected_after_rollback_to`）。DROP を積んだ状態で Bind した portal を `ROLLBACK TO` の後に Execute すると同じ `0A000`（DROP を流さない世界は受理するため過剰な拒否。fail-closed 側）。
- `BEGIN` の前・DROP の前に Parse だけ済ませ、DROP の後に Bind・Execute する形（ドライバの形）は、DROP を先に確定させた世界と全手・COMMIT・表の中身まで一致する（`ON CONFLICT (列)` は `42P10`、`ON CONSTRAINT` は `42704`、外した制約は効かず残した制約は効く）。Bind は `refresh_prepared_in_txn` が DROP 後のスキーマで解析し直すため、古い推論・古い索引で成功する経路は無い。
- 束縛ロールの拡張クエリは、解決テナントを束縛した接続（wire-server の handshake と同じ）で、運用者権限つきの束縛ロールが DDL を積んだ Tx に入ると全文が固定文言の `0A000`（受け皿 #3696。DROP を流さない世界は受理するため過剰な拒否で fail-closed 側）。解決テナントを束縛しないテスト用セッションでは `42501` になる別の経路があり、実測表は束縛した形で取り直した。
- SQL 水準の `PREPARE`・`EXECUTE` は DROP の有無と無関係に構文が受理されない（`42601`）。`FETCH` は DDL を積んだ Tx で固定文言の `0A000`（DROP の前に DECLARE した形も後の形も。受け皿 #3533）。
- 温めた後の追従: 同じセッションで DROP の前にトリガを 1 回発火させて本体を温め、DROP の後にもう一度発火すると、DROP を先に確定させた世界と一致する（簡易・拡張）。`ROLLBACK TO` の後・ROLLBACK して別の書き込みを COMMIT した後は、DROP を流さない世界と一致し制約が復元している。FK の親側の CASCADE も同じ（`warmed_*` の 3 テスト）。SQL 関数・PL/pgSQL 関数の呼び出しは、DDL を積んだ Tx で固定文言の `0A000`（受け皿 #3533。DROP を先に確定させた世界は 2 を返すので過剰な拒否で、古い定義の値は返らない）。
- 依存するビュー・matview があっても `DROP CONSTRAINT` は拒否されず（autocommit・DDL の無い Tx・DDL を積んだ Tx で同じ応答）、制約へ依存するビューという概念は無い。外した後のビュー・matview の読み取りは、DDL を積んだ Tx で固定文言の `0A000`（受け皿 #3533）。`GROUP BY id` で他の列を出す形は、PK の有無・DROP の有無に関わらず集計項目の無い SELECT 句として `42601` で、主キーへの関数従属の判定が無い。
- 行ポリシーつきの表: ポリシーが隠す行（id 9・n = 9）は、読み取り・件数・UPDATE・DELETE・INSERT・`ON CONFLICT` のどれにも現れない。隠す行と衝突する形は `42501`（USING 式）で、DROP を先に確定させた世界と一致する。
- 共有の public 表にはトリガを置けない。SCHEMA 配下の表のトリガ本体は、同じ Tx の `t_code` の有無を読む（外せば本体の重複 INSERT は通り、残せば `23505`）。
- `EXPLAIN ANALYZE` の DML は同じ Tx で実行され、COMMIT で確定する（PostgreSQL と同じ）。

### 束縛ロールの実測表（`sql3740_drop_constraint_boundaries::ROLE_TABLE`）

ロールは `ra`（ID 1・表の所有者）・`rb`（ID 2）・`rc`（ID 3）。接続は解決テナントを束縛する。文は SELECT・重複 INSERT・UPDATE・DELETE・TRUNCATE・`ON CONFLICT (code)`・`SELECT ... WHERE code`（DROP は `t_code`）。拡張クエリは各文を Parse・Bind・Execute した結果。

| 主体 | 入口 | DROP | Tx 内（DROP 済み） | DROP を先に確定 | DROP なし |
| ---- | ---- | ---- | ------------------ | ---------------- | --------- |
| 未束縛の運用者 | 簡易・拡張 | 受理 | ok・ok・ok・ok・ok・`42P10`・ok | 同左 | ok・`23505`・ok・ok・ok・ok・ok |
| 運用者権限つきの束縛ロール `rb` | 簡易 | 受理 | 運用者と同じ | 同左 | 運用者と同じ |
| 同上 | 拡張 | 受理 | 全文 `0A000`（固定文言。受け皿 #3696） | 運用者と同じ | 運用者と同じ |
| 初期ロールの全権限 `rc`（DDL 権限なし・所有者ではない） | 簡易・拡張 | `42501` | 簡易は全文 `25P02`・拡張も全文 `25P02` | ok・ok・ok・ok・ok・`42P10`・ok | ok・`23505`・ok・ok・ok・ok・ok |
| ACL の対象 `rb`（権限なし） | 簡易 | `42501` | 全文 `25P02` | 全文 `42501` | 全文 `42501` |
| 同上 | 拡張 | `42501` | 全文 `42501` | 全文 `42501` | 全文 `42501` |
| ACL の対象 `rb`（SELECT のみ付与） | 簡易 | `42501` | 全文 `25P02` | ok・`42501`×5・ok | 同左 |
| 同上 | 拡張 | `42501` | `25P02`・`42501`×5・`25P02` | ok・`42501`×5・ok | 同左 |

DDL 権限を持たない主体（初期ロール・ACL の対象）は DDL の段で `42501` になり、DDL 済みの Tx に到達しない（到達した場合は止めて報告する取り決めだったが、到達しなかった）。権限の判定は DROP を確定させても変わらない（権限なし・SELECT のみ付与で、確定済みの世界と DROP なしの世界が一致）。運用者権限つきの束縛ロールの簡易クエリは所有者相当で ACL を飛ばし、DROP の有無で変わらない。

### テスト

- `sql3740_drop_constraint_matrix.rs`（engine）: 制約 × 文の表（PRIMARY KEY・UNIQUE の列・複合・列制約・CHECK・FOREIGN KEY の CASCADE・SET NULL・NO ACTION・遅延 × SELECT・INSERT・INSERT ... SELECT・UPDATE・DELETE・TRUNCATE・`ON CONFLICT`）を簡易・拡張の両入口で、DROP を先に確定させた世界と全手・COMMIT・表の中身まで一致させる。DROP の前に Bind した portal の拒否、DROP の後に Bind し直した形、`ROLLBACK TO` の復元、`COPY`、`EXPLAIN`・`EXPLAIN ANALYZE`、暗黙 Tx、同名の足し直し。
- `sql3740_drop_constraint_boundaries.rs`（engine）: 3 テナントの越境、別接続からの未コミットの不可視、巻き戻し 4 形と積み直し、失敗した文の後の `ROLLBACK TO` による復元（文単位の原子性は外から観測できないため対象外）、残る拒否の文言の不変、束縛ロールの実測表、行ポリシー・トリガつきの表、世代キャッシュ、`57014` の確認点の掃引。
- `sql3740_txn_after_drop_constraint.rs`（engine）: 既存の観点を DROP の寄与が現れる形へ強化（制約名の解決は `ON CONFLICT ON CONSTRAINT`、失敗した DROP の印は DDL 済みの Tx で拒否される `FETCH` の受理、RENAME との併用の文言）。
- `wire_proto/sql3740_txn_drop_constraint.rs`（wire-server）: 文末 `;` の明示 Tx（psql 形）・暗黙 Tx・拡張クエリ。
- 既存 `sql3552` の拒否固定は RENAME のみへ更新済み。
- PG17 実機照合: `DROP CONSTRAINT` の後の `INSERT`・`COMMIT` の基本形だけ照合済み（「PG17 との差（Issue #3698）」節の系統 4）。
- 未実施: HNSW の opt-in core での世代の再利用、`DROP NOT NULL`（制約ではなく列の属性。本 Issue の対象外）。

## #3738 の実装記録

Issue #3738（親 #3692。SQL-80・TABLE-45 のポインタ）。DDL を積んだ Tx の `TRUNCATE` の事前拒否（#3546）を外し、TRUNCATE の文トリガ（BEFORE・AFTER。`CASCADE` で加わる表を含む）を実行本体の発火に任せた。

### 変更の要点

- `check_post_ddl_triggers`（`core/txn_ddl.rs`）から `TRUNCATE` の腕を削除した。残る事前拒否は `dropped` の Tx の INSERT だけ（受け皿 #3692）。
- 実行本体 `tenant::truncate_tables_unchecked` は、閉包・トリガの分類・スキーマ・台帳・発火をすべて同じ Tx の write txn から読むため、同じ DDL を autocommit で先に確定させた世界の Tx と同じ結果になる。
- 中断の確認点の移動: 旧事前判定が閉包の走査（`truncate_closure` と逆参照の走査）と表ごとに持っていた確認点を、実行本体へ移した。
  - 閉包は確認点つきの 1 つの版（`truncate_closure_in_txn`）にまとめた（中断できない版・`truncate_closure_interruptible_in_txn` は削除）。
  - `CatalogError::Interrupted` は `TenantWriteError::TriggerFailed(QueryCanceled)`（`57014`）へ写像する。ほかの `CatalogError` の写像は変えない。写像を足さないと `map_write_error` の既定（`XX000`）へ落ちる。
  - `plan_truncate` のループも表ごとに確認する（台帳・行の書き込みより前なので部分適用は残らない）。
  - 波及: autocommit・DDL なしの Tx・一時表の TRUNCATE も同じ位置で `57014` になりうる。中断以外の応答は変わらない（#3737 の子表走査の確認点と同じ扱い）。経路で版を分ける案は、確認点を持たない本体が残るため採らなかった。

### 発火経路のカタログ読み取り箇所

| 箇所 | 読み取り元 | 根拠 |
| ---- | ---------- | ---- |
| `truncate_closure_in_txn` | write txn | `referencing_foreign_keys_*_in_txn` が同じ Tx の FK 宣言を読む |
| `RelationPrivilegeRecheck::check_in_txn` | write txn の ACL | 台帳・削除より前。権限の変更の後は guarded（#3713） |
| `owned_sequences_for_tables_in_txn` | write txn | InTxn の `RESTART IDENTITY`（所有 SEQUENCE あり）は `0A000` |
| `require_table_schema_write_any_identity` | write txn | 同じ Tx で変えた表のスキーマを見る |
| `plan_truncate`（`any_triggers_exist`・`list_triggers_in_txn`） | write txn | 同じ Tx のトリガ定義を見る |
| `ledger::record_in_txn` | write txn | 台帳は書き込み側 |
| `fire_statement`・`TriggerWriteHandle`（本体の解析・名前解決） | write txn（#3719） | #3737 の表と同じ |
| `enforce_referencing_rows_in_txn`（FK の事後検査） | write txn | 変更なし |

### テスト

- `sql3738_txn_truncate_triggers.rs`（engine）: DDL を Tx に積んだ世界と確定させた世界の Tx を簡易・拡張の両方で比べて一致させ、絶対値も固定（BEFORE・AFTER、空の表、複数表の列挙、`CASCADE` の子、COMMIT、`ROLLBACK TO`）。残る拒否（`RESTART IDENTITY` とトリガ、`RESTRICT` の参照元）の一致と部分適用なし。3 テナントの越境（bob の行・トリガに触れず、bob の有無で応答が変わらない）。確認点を 0 から全回数まで掃引する中断（`truncate_closure` の確認点を含む）。
- 既存の `sql80_txn_table_ddl.rs`・`sql3737_boundary_texts.rs` の TRUNCATE の拒否の期待を、発火の期待へ更新した。`sql3740` の中断の掃引の `TRUNCATE t` の確認点数は 4 から 20 へ増えた（閉包の走査の確認点が加わったため）。
- wire 層（`sql3738_txn_truncate_triggers.rs`）: psql 形のタグ（`TRUNCATE TABLE`）、暗黙 Tx の巻き戻し、拡張クエリ、別テナントからの不可視。

### 見送り・残る拒否

- `removed`（名前が消える DDL の後）・SCHEMA の DDL の後の TRUNCATE は `check_post_ddl_statement` で `0A000` のまま（受け皿 #3533・#3700）。
- `dropped` の INSERT は #3692、トリガ定義の変更の後は #3713。PG17 実機照合は、TRUNCATE の基本形（タグ）だけ照合済みで、TRUNCATE トリガの発火は未照合（トリガを含むシナリオが無い。追加照合の受け皿は #3533）。
- 束縛ロール: 下の「束縛ロールの実測表」のとおり測定済み（本節の初版は未測定と書いていた）。DDL を所有者のセッションで積んだ場合は、ACL の対象も DDL 済みの Tx に到達する。自分で DDL を積む形は DDL の段で `42501` になり到達しない。
- COPY は TRUNCATE に該当しない。

### 追加テスト（受入基準の補強）

- `sql3738_tenant_boundaries.rs`: 3 テナント（alice・bob・carol。SCHEMA の同名の表・従来方式の表の private・public の行〔`insert_typed_row` で作成〕）で、alice の `TRUNCATE`（`CASCADE`・複数表・従来方式の表）が bob・carol の行・定義・トリガに及ばないこと、他テナントの SCHEMA・表を指す拒否（`3F000` `schema does not exist: bs`・`42P01` `undefined table: s.bonly`）が誰も持たない世界・DDL を積まない Tx と一致すること、bob・carol の有無で alice の応答が変わらないこと。未コミットの `TRUNCATE` が同じテナントの別セッション・他テナントから見えず、COMMIT の後にだけ alice の別セッションから見えること（ROLLBACK では現れない）。bob・carol の見え方は、alice の公開行が消える分（従来方式の表）だけが変わる。
- `sql3738_roles_matrix.rs`: 束縛ロールの表（下記）と、DDL 権限のない主体が自分で DDL を積むと DDL の段で `42501`・後続は `25P02`（簡易）になること。
- `sql3738_same_txn_forms.rs`: 同じ Tx で足した列（`pt.q`）・足した外部キー（`pt.pid → pr`。`RESTRICT` は `0A000`、`CASCADE` で閉包に加わる）・外した外部キー（`pc.pid → pp`。`RESTRICT` が通る）・作った公開の表（`pn`・`pk → pr`）で、簡易・拡張とも DDL を確定させた世界の Tx と一致すること。巻き戻し（DDL の前の `ROLLBACK TO`・戻した後の積み直し〔ちょうど 1 回分〕・DDL の後の `ROLLBACK TO`・失敗した文の部分適用なし〔`RESTRICT` の拒否・AFTER の本体の `23505`〕。Tx の中と COMMIT・ROLLBACK の後の autocommit の両方）。同じ Tx で足した外部キーを閉包に含む `TRUNCATE` の中断の掃引（確認点 `truncate_closure` を含む）。
- wire 層（`sql3738_txn_truncate_triggers.rs`）に、psql 形の `ROLLBACK TO`（DDL の前後・積み直し）と、失敗後の `E` → `ROLLBACK TO` → `T` の復帰を追加。

### 束縛ロールの実測表（`TRUNCATE`）

DDL（`ALTER TABLE audit ADD COLUMN z`・`CREATE TABLE pubx`）は所有者（運用者権限つきの束縛ロール）のセッションで積み、後続の `TRUNCATE` だけを各主体で流した。基準は同じ DDL を確定させた世界の Tx。表中の「同」は基準と一致、`0A000*` は固定文言（`not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet`）。`s.t`・`s.par`（`CASCADE` で `s.chi` が加わる）の文トリガが発火する世界。

| 主体 | 簡易 `TRUNCATE s.t` | 簡易 `s.par CASCADE` | 拡張 `s.t` | 拡張 `s.par CASCADE` |
| ---- | ---- | ---- | ---- | ---- |
| 運用者（未束縛） | 受理（同） | 受理（同） | 受理（同） | 受理（同） |
| 運用者権限つきの束縛ロール・初期ロールの全権限（DDL 権限の有無を問わない） | 受理（同） | 受理（同） | `0A000*`（基準は受理） | `0A000*`（基準は受理） |
| ACL: `s.t` の TRUNCATE と audit の INSERT あり | 受理（同） | `42501`（同。`s.chi` の権限なし） | `0A000*`（基準は受理） | `42501`（同） |
| ACL: `s.par`・`s.chi` の TRUNCATE と audit の INSERT あり | `42501`（同） | 受理（同） | `42501`（同） | `0A000*`（基準は受理） |
| ACL: `s.par` のみ | `42501`（同） | `42501`（同） | `42501`（同） | `0A000*`（基準は `42501`） |
| ACL: `s.t` のみ（audit の INSERT なし） | `42501`（同。本体の書き込み） | `42501`（同） | `0A000*`（基準は `42501`） | `42501`（同） |
| ACL: 付与後に確定済みの `REVOKE` | `42501`（同） | - | `42501`（同） | - |
| ACL: 付与なし | `42501`（同） | `42501`（同） | `42501`（同） | `42501`（同） |

- DDL 済みの Tx が基準より広く通る形は無い。固定文言の `0A000*` になるセルのうち 2 セル（ACL の `s.par` のみの拡張 `CASCADE`・ACL の `s.t` のみの拡張 `s.t`）は、基準が `42501` で、SQLSTATE が `42501` から `0A000` に変わる（どちらも拒否のまま。受け皿は #3696）。
- 簡易クエリの `42501` は文が Tx を `Failed` にし、拡張クエリの `42501` は Parse・Bind の段で止まり Tx の状態を変えない（基準も同じ）。
- 古い権限・他人の権限では通らない（`REVOKE` の後は拒否。`CASCADE` の閉包の `s.chi` は権限を再判定する）。
- 注: 所有者が積んだ DDL の後に ACL の主体が TRUNCATE する形は DDL 済みの Tx に到達するが、結果は基準と一致した（Issue の「到達したら止めて報告」に該当するため main へ報告する）。

### 変異確認

- 変異 1: 事前拒否の復活（pre-PR の `check_post_ddl_triggers`〔TRUNCATE の閉包の判定つき〕を戻した）。engine で新規 10 件・既存 8 件（`sql3738_txn_truncate_triggers` 4 件・`sql80_txn_table_ddl` 4 件）が落ち、wire の 5 件すべてが落ちた（同じ Tx の公開の表の形・中断の掃引を足す前に実施。前者は文トリガ `s.t` を含むので同様に落ちる見立てだが再実施していない）。新規の落ちた先: 同じ Tx の形（列追加・外部キー追加・SCHEMA 配下の新表・巻き戻し 4 件）・越境・可視性・束縛ロール表。トリガのない形（外部キーを外す・SCHEMA 配下の子表の `CASCADE`）は事前拒否が働かないので落ちない（想定どおり）。
- 変異 2: `truncate_closure_in_txn` の確認点 `truncate_closure` を除いた。新規の中断の掃引（同じ Tx の外部キーの閉包）・既存の `cancellation_sweep_during_truncate_after_ddl_...`・`sql3740_...deadline_during_dml_after_drop_constraint...` が落ちた。`dependency.rs` の単体テストは未実行。
- 補強した各テストは期待値を 1 つ変えて落ちることを確認し、戻した。src は変異のたびに退避した原本へ戻し、PR の元の差分と一致することを確認した。

### 固定できなかった形

- 同じ Tx で足す SCHEMA 配下の表への DDL（`ADD COLUMN`・`ADD CONSTRAINT`・`CREATE TRIGGER`）の後の `TRUNCATE`: DDL 自体が `0A000`（SCHEMA 配下の関係への DDL は未対応）か、トリガ DDL の後が固定文言で、閉包・発火の判定まで届かない。公開の表の DDL と、SCHEMA 配下の表の `CREATE TABLE`（簡易のみ）で代替した。受け皿 #3747（SCHEMA 配下の `ALTER TABLE`）・#3713（トリガ DDL の後）。
- 同じ Tx で作った SCHEMA 配下の表の拡張クエリの `TRUNCATE`: 固定文言の `0A000`（受け皿 #3700）。
- 公開の表（SCHEMA なし）にはトリガを付けられない（`triggers on shared public tables are not supported`）ので、同じ Tx で足した列・外部キーの表では、発火ではなく閉包（対象集合・拒否・行の削除）と、同じ文に並べた `s.t` の発火で固定した。

## #3722 の実装記録（DDL 済みの Tx の `EXPLAIN INSERT ... SELECT`。SQL-80・SQL-75 のポインタ。親 #3694）

- **原則**: `INSERT ... SELECT` 本体が DDL 後に受理される（#3548）ので、`EXPLAIN INSERT ... SELECT`・`EXPLAIN ANALYZE INSERT ... SELECT`・`EXPLAIN (FORMAT JSON)` も受理する。
- **入口の判定**（`txn_ddl.rs` の `explain_allowed_after_ddl`）: 「内側が本体と同じ判定（`post_ddl_read_allowed`）を通る」かつ「`EXPLAIN SELECT` 側の判定（`explain_target_allowed`）を通る」の積。本体より受理範囲が広がらない。許可する形を広げるのは #3695。
- **読み取り源の切り替え**（`insert_explain_exec.rs` の `insert_select_explain_node`）: `schema_txn` が `Some` のとき、次の 3 か所を共有 write txn から読む。`None`（DDL を積んでいない経路）は従来のまま。
  - 束縛: `bind_insert_select` に writer を渡す（本体と同じ読み取り源・判定順。`wire_code` が本体と一致する）。
  - `ON CONFLICT` の形: `dml_table_schema(WriteTarget::InTxn)` でスキーマを得る。
  - 内側の計画: `execute_explain_in_writer`（世代を鍵にするキャッシュに載せない）。暗黙 `LIMIT` の上限は従来どおり `ExplainLimitsScope` で張る。
  - 多重防御として置いていた拒否の腕は、writer への切り替えに置き換えて外した。
- **ANALYZE**: 実行段の `InsertSelect` が `check_post_ddl_statement`・`check_post_ddl_triggers` を再び通るため、書き込みの前にトリガ判定が再適用される（#3692 の拒否は維持）。
- **「一致」の定義**: DDL を autocommit で確定させた別 DB の Tx の出力・`wire_code` と一致すること。所要時間の行は除く。
- **残る拒否**: 内側が許可外の形（`USING PLAN`・ルーチン呼び出し・再帰 CTE 等）は `0A000`（#3695）、`removed` の Tx は #3693、`schema_changed`・guarded は #3533。
- **テスト**: `tests/sql_t40_up/sql3722_txn_explain_insert_select.rs`（差分表・同じ Tx のオブジェクトの解決と本体との一致・拒否・`42P01`・ANALYZE の COMMIT／ROLLBACK・`ROLLBACK TO`・キャッシュに残らないこと・3 テナント）。`sql3550` の拒否固定を受理へ更新し、`sql3551` の簡易／拡張の一致表に点を追加した。
- **テストの補強**（同じファイルへ追記。期待値は計画の全行・行の内容・SQLSTATE・文言の絶対値）:
  - ANALYZE のトリガ判定の再適用: `dropped` の Tx は INSERT のトリガを持つ表（`ON CONFLICT DO UPDATE` では UPDATE のトリガだけの表も）で、本体と同じ `0A000`・文言になり、行も監査も残らない（`ROLLBACK TO` で復帰）。トリガなしの表・UPDATE のトリガだけの表への `DO NOTHING` は受理される（対照）。`dropped` でない DDL 済みの Tx は受理されて発火し、計画・行・監査が DDL を確定させた世界と一致する。素の `EXPLAIN` は行もトリガの副作用も残さない。
  - 本体が拒否する形（ルーチン呼び出し・評価後射影形ビュー・集合返却関数・再帰 CTE）は、`EXPLAIN`・`EXPLAIN ANALYZE`・本体が同じ SQLSTATE・文言で拒否される（`dropped` の Tx も同じ）。集合返却関数・再帰 CTE は構文の段の拒否で DDL の有無に依らない。ルーチン・ビューは DDL を確定させた世界では素の `EXPLAIN` が受理（ルーチン）・`42601`（ビュー）で本体と食い違うため、対照として固定した。
  - 中断: `EXPLAIN ANALYZE INSERT ... SELECT` を確認点の通過回数 0〜全回数で掃引する（#3737 と同じ形。DDL 済みの Tx・`dropped` の Tx・DDL を確定させた世界、トリガ付きの表とトリガなしの表）。素の `EXPLAIN` は確認点を 1 回も通らないため掃引は置けず、通らないことを固定した。
  - 越境: 他テナントだけが持つ SCHEMA・表を挿入先・内側で指しても、誰も持たない世界と `3F000` が文言まで一致する。
  - 内側が HNSW・スカラー索引の形: 同じ Tx の素の `EXPLAIN SELECT` と内側の行が一致し、確定済みの世界とは索引の使用を示す 2 行だけが違う（`Writer` の実行器は全走査のため。#3550 から既存）。差分表に集計（`GROUP BY`）の形を足した。
  - 既存テストの受理確認（`ROLLBACK TO`・キャッシュ・COMMIT 後・`sql3550`）は、計画の全行と書かれた行の内容へ強めた。
- **固定していない形**: 別テナントが作った public の表は定義が共有のため、alice からも見える（既存の設計。越境の固定は SCHEMA の表で行った）。素の `EXPLAIN INSERT ... SELECT` の確認点の掃引は、確認点が無いため置いていない。
- **PG17 実機照合**: 「PG17 との差（Issue #3698）」節で実施済み。

## #3695 の実装記録（DDL 済みの Tx の `INSERT ... SELECT` の内側が許可リスト外だった形。SQL-80 のポインタ。親 #3533）

- **原則**: 内側 SELECT の各形の結果・SQLSTATE・文言を、同じ DDL を autocommit で先に確定させた世界の Tx（オラクル）とそろえる。
- **判定**（`txn_ddl.rs` の `post_ddl_insert_select_inner_allowed`）: 最上位の読み取りと共有する `post_ddl_read_allowed` に内側専用の形を足した。最上位の読み取りには使わない（最上位のビュー・matview・集計＋窓の読みは閉じたまま）。`INSERT ... SELECT` の本体と `EXPLAIN INSERT ... SELECT` の両方がこの判定を使う。
  - ルーチンを呼ぶ `ConstSelect`: ゲートの固定文言ではなく、本体の段（`const_select::run`）がオラクルと同じ文言（`calling a LANGUAGE sql or plpgsql function is not supported in this context`）で拒否する。素の `EXPLAIN` は束縛だけで受理される（オラクルと同じ）。
  - matview の葉（`origin: View` で本文が `MaterializedView`）: 実行は既存の `BufferedView` の腕が write txn 上で行い、`matview::execute_read` が読み手の文脈の実体だけを読む。
  - 集計 SELECT に窓関数をかける経路（`GroupedWindow`）: 本文が許可する形のときだけ受理する。`sql3551` の `grouped_window_insert_select_after_ddl_sees_tx_local_tables_and_columns` が、Describe の列メタ・挿入した行・簡易クエリとの一致で固定する（Describe の writer ゲート `wired` から `GroupedWindow` の腕を外すと落ちる。`BufferedView` の腕の `body_writer` は重ね見が同じ表・列を引くため、この形では外しても結果が変わらず観測できない防御の層）。
  - 列挙した形だけを `true` にし、新しい variant は `false`（fail-closed）に倒す。
- **Describe**: `describe_parsed_in_session_src` の writer ゲートに matview の葉と `GroupedWindow` を足し、`BufferedView` の腕は照合順序の検査と本文の列導出に writer を通す。`describe_parsed_in_txn_unscrubbed` は、DDL を積んだ Tx（`removed`・`schema_changed`・guarded でない）の `INSERT ... SELECT` を `bind_insert_select(writer = write txn)` で束縛する。これで `ON CONFLICT ON CONSTRAINT` の Describe が重ね見の区間でも通り、簡易クエリと同じ結果になる（主キー制約名は受理、一意索引名・存在しない名前は `42704`）。`reject_index_derived_conflict_constraint` の重ね見での `0A000` は防御の層として残す。
- **DDL に依らない拒否**（形・SQLSTATE が DDL の有無で変わらず、DDL 済みの Tx は DDL なしの Tx と一致する。SQL-80 の結線の対象外）: 内側の `USING PLAN`（`0A000`。`insert-select.md` が設計として記録）、FROM の集合返却関数（`42601`）、再帰 CTE（`0A000`）。autocommit でも同じ拒否のため、DDL 済みの Tx は比較対象の世界（DDL を先に確定させた世界の Tx）と同じ拒否（SQLSTATE・文言）を `intentional:` で固定する（autocommit の挙動を変えるかどうかは別の設計判断で、本件では変えない）。
- **結線しなかった形（#3769 で受理に変えた。経緯は「#3769 の実装記録」）**:
  - 評価後射影形ビュー・単純形ビュー経由の内側: 解析の段の `Storage::view_definition` の重ね見のゲート（固定文言 `reading a view after DDL ...`）が全文種で共有されており、最上位の読み取り・DML・COPY・DECLARE が範囲外のまま開くため外していない。内側の解析だけを write txn に向ける案（`ViewWriteSnapshot` を `SessionRelationLookup` に渡す）は、解析の入口から検証・再 Parse の経路まで引数を通す変更で範囲が大きく、権限判定が確定済みの ACL を読む点の確認も要るため見送った。
  - 同じ Tx で作った matview・ビューの名前: 解析の段が確定済みカタログから引くため `42P01`（オラクルは受理）。
- **テスト**: `tests/sql_t40_up/sql3695_txn_insert_select_inner_forms.rs`（形 × DDL の種類〔`ALTER TABLE ADD COLUMN`・`CREATE TABLE`・`DROP TABLE`〕× 本体・`EXPLAIN`・`EXPLAIN ANALYZE` を、オラクルとの一致と絶対値で固定。部分適用なし・別テナントの実体が混ざらないこと）と、`sql3551` の拡張クエリの固定。拒否の注記は、DDL に依らない拒否（`USING PLAN`・集合返却関数・再帰 CTE）を `intentional:`、結線しなかったビュー系を `tracked: #3769` にした。`sql3551` には、一時カタログを持つセッションの Describe(S)・Bind、`RETURNING` つき `ON CONFLICT ON CONSTRAINT`、`GroupedWindow` の Describe の固定も足した。Describe の 2 経路（Bind 側・Describe(S) 側）は `insert_select_writer_target` で永続側の取り出し（`SessionRouted` の永続側の包みを外し、一時側の文は従来経路へ）を共有する。一時表に触れる `INSERT ... SELECT` は Parse の入口が `0A000` で拒否するため、一時側の文がこの取り出しへ届くことは無く、`None` の腕は防御の層である。
- **Parse 時の基準列の保存**（レビュー指摘への追加の src 変更）: DDL 済みの Tx の重ね見の区間で Parse した `INSERT ... SELECT` は、Parse の入口が write txn を持たず公告列を導けなかった。そのため後続の DDL で版が古くなった後の再解決（Describe(S)・Bind）が、列が変わらなくても固定文言の `0A000` になっていた（`RETURNING` つきの `ON CONFLICT ON CONSTRAINT` を含む）。`parse_sql_prepared_with_declared_in_txn_unscrubbed` が、Describe と同じ読み取り源（共有 write txn）から基準の列を刻印へ保存する。導けない文（束縛エラー等）は基準なしのままで、再解決が `RETURNING` なしなら通し、`RETURNING` つきは固定文言の `0A000` に倒す。ただし再検証エラー（`42704` 等）を返す場合は、基準の有無に依らず簡易クエリと同じ SQLSTATE をそのまま返す（`refresh_prepared_src_view`）。
- **未実施**（PG17 実機照合は「PG17 との差（Issue #3698）」節で実施済み）: 確認点の掃引（`57014`）・権限の主体別の表・拡張クエリの portal の再計画（#3697）。トリガ本体の読み取り元は #3692。

## #3743 の実装記録（DDL 済みの Tx の `SELECT ... USING PLAN`。SQL-80 のポインタ。親 #3533）

- **原則**: V5 を `SELECT ... USING PLAN` 本体へ広げる。DDL を積んだ Tx（`has_ddl`）では、表スキーマ・世代の照合（計画開始時と I/O 完了後の両方）・
  辞書・行の読みをすべて共有 write txn から行い、世代キーのキャッシュ（`DictionaryCache`・HNSW・sparse・arena・scalar・`relation_snapshot`）に載せない。
  基準は「同じ DDL を先に確定させた世界の、DDL を積んでいない Tx」と結果・SQLSTATE・文言が一致すること。
- **入口の判定の分割**: `post_ddl_top_level_read_allowed` を新設し、最上位の読み取りだけ `USING PLAN` の `SELECT` を受理する。
  `INSERT ... SELECT` の内側は内側専用の判定（`post_ddl_insert_select_inner_allowed`。#3695）、`EXPLAIN INSERT ... SELECT` は旧判定（`post_ddl_read_allowed`）のままで、内側の `USING PLAN` は構文の段で autocommit と同じ意図的な `0A000`（`insert-select.md`）。
  `removed`・`schema_changed`・`guarded` の Tx は従来どおり `0A000`。`dropped` は素の `SELECT`・`EXPLAIN ... USING PLAN`（#3721）と揃えて受理し、消えた表は `42P01`。
- **読み取り源の切り替え**: `read_only_in_active_txn` の `Writer` の腕が `has_ddl` のとき `execute_validated_with_dict_catalog(.., catalog_in_writer = true)` を呼び、
  `run_using_plan_select` の `catalog_txn` に write txn を渡す。NoSQL・autocommit・DDL なしの dirty Tx は `None`（従来どおり）。世代照合は
  `check_using_plan_generation`（不一致は固定文言の `Internal`）を両経路で共有する。
- **カタログ読み取り箇所**（監査用の一覧。DDL を積んだ Tx＝`has_ddl` の `USING PLAN` の `SELECT` が通る箇所）:

  | 関数 | 読み取り元 | そう読んでよい根拠 |
  | ---- | ---------- | ------------------ |
  | `post_ddl_top_level_read_allowed`（`txn_ddl.rs`） | 読まない（文の形の分類だけ） | 最上位の `USING PLAN` の `SELECT` だけを許可し、`INSERT ... SELECT` の内側・`removed`・`schema_changed`・`guarded` は旧判定のまま拒否する。権限・ポリシーの判定は後段の読み取りゲートが行う |
  | `read_only_in_active_txn`（`core.rs`）の `read_source()` | Tx の状態 | `has_ddl` が真なら `TxnReadSource::Writer` しか返さない（`!ddl.started && dirty なし` のときだけ `Committed`）。`BeginSnapshot` は writer 未取得のときだけで、DDL は writer を要するため到達しない（`has_ddl` と writer 未取得は両立しない）。DDL を積んだだけで書き込みの無い Tx も `Writer` になることをテストで固定 |
  | `execute_validated_with_dict_catalog`（`catalog_in_writer = true`） | write txn（`dict_txn`） | `has_ddl` のときだけ真。NoSQL・autocommit・DDL なしの dirty Tx は偽で従来どおり |
  | `run_using_plan_select` の事前照合（`table_schema_in`・`using_plan_generation_in`） | write txn | 同じ Tx で作った表・足した列を見るため。writer を保持しているので世代を進めうるのは自分だけ |
  | `plan_using_plan_expansion` → `dictionary_from_write_txn` | write txn | 可視行（RLS 適用後）だけから辞書を作る。ポリシーの適用表は `reject_if_policies_apply(write_txn)` で拒否（`XX000`・固定文言。`DictionaryCache` には載せない） |
  | `run_using_plan_select` の事後照合（`table_schema_in`・`check_using_plan_generation`） | write txn | 事前と同じ読み取り源。不一致は固定文言の `Internal`（autocommit と共有する関数。DDL 済みの Tx は writer 保持で割り込めず起こせない。autocommit 側でフックにより固定） |
  | `run_select_plan`（行の読み） | write txn | `ReadSource::snapshot()` が `None` のため疎索引・arena・scalar・HNSW・`relation_snapshot` の世代キーのキャッシュを構造的に使わない |

- **writer を保持したままの LLM 呼び出し**: #1353 の dirty Tx と同じ既存経路。LLM 呼び出し中は中断の確認点が無いため、`statement_timeout`・Tx の持続時間上限・LLM 呼び出しの上限は
  呼び出しの後の最初の確認点で効く。
- **`EXPLAIN ANALYZE ... USING PLAN`**: DDL の有無によらず構文の段で固定文言の `0A000`（LLM・embedder の I/O を伴うため。`explain-search-engine-exposure.md` の #2054 節）。
  DDL 済みの Tx もオラクルと一致するこの拒否のまま残す。受理へ広げるのは #2054 の設計判断の変更で、本 Issue の範囲外（オーナー判断待ち）。
  `explain_target_allowed` の `analyze` 腕は多重防御として残す。
- **束縛ロール・拡張クエリ**: 権限ゲートは既存のまま（緩める変更なし）。拡張クエリの束縛ロールは #3696、表と主体の実測は「#3724 の実装記録」。
- **束縛ロールの実測**（着手時。#3724 の実測は「#3724 の実装記録」）。DDL は所有者（運用者権限つきの束縛ロール）が積み、後続の `SELECT ... USING PLAN` だけを各主体が流す。
  基準（同じ DDL を確定させた世界の Tx）と DDL を積んだ Tx は、簡易クエリで全主体一致する。拡張クエリは束縛ロールだけ DDL 済みの Tx で固定文言の `0A000`（#3696 まで。基準より広く通らない）。

  | 主体 | 簡易クエリ（基準 = DDL 済み） | 拡張クエリ 基準 | 拡張クエリ DDL 済み |
  | ---- | ---------------------------- | --------------- | ------------------- |
  | 未束縛の運用者 | 行を返す | 行を返す | 行を返す |
  | 運用者権限つきの束縛ロール | 行を返す | 行を返す | `0A000`（Tx は保たれる） |
  | 初期ロールの全権限（DDL 権限なし） | 行を返す | 行を返す | `0A000` |
  | 初期ロールの全権限＋運用者権限 | 行を返す | 行を返す | `0A000` |
  | ACL の対象（`SELECT` 付与済み） | 行を返す | 行を返す | `0A000` |
  | ACL の対象（付与なし） | `42501`（Tx `Failed`） | `42501`（Bind の段。Tx は保たれる） | 基準と同じ `42501` |
  | ACL の対象（付与後に確定済みの `REVOKE`） | `42501` | `42501` | 基準と同じ `42501`（古い権限で通らない） |

  ACL の対象が自分で DDL を流すと DDL の段で `42501` になり、DDL 済みの Tx へは到達しない（停止条件には該当しない）。
- **`INSERT ... SELECT` の内側の `USING PLAN`**: DDL を積んでいない autocommit でも固定文言の `0A000`（`insert-select.md`）。DDL 済みの Tx も基準の世界と一致する
  意図的な拒否として固定した（`intentional:` 注記。#3695 の方針）。
- **世代の食い違い**: 共有関数の固定文言（`XX000`）は autocommit で LLM のフックから書き込んで固定した。DDL 済みの Tx は writer を保持しているため割り込めず、構造的に起こせない。
- **テスト**: `sql3743_matrix.rs`（CREATE TABLE・ALTER TABLE・CREATE INDEX の後の表駆動。入口は簡易・拡張・暗黙 Tx・`EXPLAIN`・`EXPLAIN ANALYZE`。プラン失敗 7 種・ポリシー適用表・DDL だけの Tx・世代の食い違い）・
  `sql3743_rewind.rs`（COMMIT・ROLLBACK・DDL の前後の `ROLLBACK TO`・積み直しと、ROLLBACK 後の世代の再利用でキャッシュ・プロンプトに漏れないこと）・
  `sql3743_tenants.rs`（alice・bob・carol の越境）・`sql3743_roles.rs`（束縛ロールの表）・`sql3743_rejections.rs`（残る拒否の固定文言）・
  `sql3743_cancel.rs`（確認点・poll・期限切れの中断と文数の上限）・`tests/sql3743_txn_duration.rs`（持続時間の上限。実時間のため単独）。
  `sql3550_txn_explain_copy.rs` の `EXPLAIN ANALYZE ... USING PLAN` は基準の世界と一致する拒否として固定（`intentional:`）。
- **キャッシュの固定範囲**: `DictionaryCache`・疎索引（arena を含む）・`relation_snapshot` を介して ROLLBACK 後の世代の再利用で別セッションの結果に漏れないことを固定した。
  プランのキャッシュはエンジンに存在せず、HNSW は非ハイブリッドの kNN だけが使う（`USING PLAN` は常にハイブリッド）ため、この経路では独立に固定できない。世代番号そのものの再利用は公開 API から観測できないため、結果・プロンプトの一致で固定している。

## PG17 との差（Issue #3698。SQL-80・TASK-349 のポインタ。親 #3533）

Tx 内 DDL の実装（#3546〜#3554 ほか）が「未検証」のまま残していた PostgreSQL 17 実機との照合を、使い捨ての `postgres:17` で 1 回にまとめて実施した記録。差を揃える実装は本節の対象外で、差ごとの受け皿を「扱い」の列に書く。

### 環境

| 項目 | 値 |
| ---- | -- |
| PG17 | `postgres:17.11`（`PostgreSQL 17.11 (Debian 17.11-1.pgdg13+2)`）。イメージ ID `sha256:ff87138949ad9a46f32ff23bd6852b52ce024a13dffe9b4087be98292cdd3b4f` |
| 本実装 | 照合時点の main（`77adbc3f`）の wire-server（release）。`--ddl-allowed-users` つき・単一テナントのユーザー |
| 隔離 | 件（シナリオ 1 ファイル）ごとに PG は `CREATE DATABASE ... TEMPLATE template0`、本実装は新しい `--db` で起動し直す。コンテナは loopback の一時ポートだけに公開する使い捨て。パスワードは実行ごとの乱数で、ファイル・出力に残さない |
| 決定性 | 全シナリオを 2 回流し、両側の記録が完全に一致することを確かめた |
| #3815 の実測 | 同じ `postgres:17.11`（同じイメージ ID）と、main の `a1c5f71b` の wire-server（release）。新しい 7 ファイル（`param_type_change`・`result_column_type`・`vanished_column`・`rewind_positions`・`autocommit_after_commit`・`update_from`・`bound_portal`）だけを流し、PG17 と本実装の記録（`PG17_KEEP_OUT`）を 2 回流して完全に一致することを確かめた。既存シナリオは流し直していない |
| #3711 の実測 | 同じ `postgres:17.11`（同じイメージ ID）、docker 29.10.0。新しい 1 ファイル（`default_acl_implicit_sequence`）だけを流し、PG 側の記録を 2 回流して一致することを確かめた。終了コードは 1（本実装側が `has_sequence_privilege` 未対応のため。実行失敗ではない） |
| #3855 の実測 | 同じ `postgres:17.11`（同じイメージ ID `sha256:ff87138949ad9a46f32ff23bd6852b52ce024a13dffe9b4087be98292cdd3b4f`）、docker 29.10.0、main の `65209d1d` の wire-server（release）。新しい 9 ファイル（`quoted_reserved_` の `true`・`false`・`null`・`user`・`current_user`・`session_user`・`current_date`・`current_timestamp`・`control`）だけを流し、PG17 と本実装の記録（`PG17_KEEP_OUT`）を 2 回流して完全に一致することを確かめた。既存シナリオは流し直していない。終了コードは両回とも 1（差あり）で、実行失敗ではない |
| #4330 の実測 | 同じ `postgres:17.11`（同じイメージ ID `sha256:ff87138949ad9a46f32ff23bd6852b52ce024a13dffe9b4087be98292cdd3b4f`）、docker 29.10.0、main の `0563765b` の wire-server（release）。新しい 5 ファイル（`joined_dml_view_source`・`merge_after_ddl`・`view_write_after_ddl`・`drop_rename_recreate_refs`・`add_column_backfill`）だけを 1 ファイルずつ流し、PG17 と本実装の記録（`PG17_KEEP_OUT`）を 2 回流して 10 件すべて完全に一致することを確かめた。既存シナリオは流し直していない。終了コードは 4 ファイルが 1（差あり）、`add_column_backfill` が 0（全件一致）で、2（実行失敗）は無い。レビュー指摘で `view_write_after_ddl` の列の `DROP`（依存による `2BP01` の形と `CASCADE` の形に分けた）と基表の改名の後の読み取り（新名 `u2` へ直した）を直し、同じイメージと `3df1b159` の wire-server（release）でこの 1 ファイルだけを 2 回流し直して記録が完全に一致することを確かめた（終了コードは両回とも 1） |

### 手順

```bash
# 前提: docker・python3・cargo、ローカルに postgres:17.11 のイメージ
scripts/pg17_compare.sh scripts/pg17_compare/txn_ddl          # ディレクトリまたは .scn ファイル
PG17_KEEP_OUT=/path/to/dir scripts/pg17_compare.sh <シナリオ>   # 両側の記録を保存する場合
```

- `scripts/pg17_compare.py`（標準ライブラリだけの pg wire ドライバ）が同じシナリオを両側へ流し、正規化した記録を `diff` する。シナリオの書式はドライバ冒頭のコメントにある（`Q`・`Q!`・`P`・`B`・`D`・`E`・`C`・`S`・`H`・`Q2`・`@pg`・`@fandhe`）。
- 比べるもの: コマンドタグ・結果行の値・ErrorResponse の SQLSTATE・ReadyForQuery の Tx 状態・Describe の引数 OID と列名・型 OID。比べないもの: エラー文言、`EXPLAIN` の計画本文（`Q!` で受理されたかと SQLSTATE だけ）。
- 終了コード: 0 全件一致、1 差あり（調査結果であって失敗ではない）、2 実行失敗・使用法の誤り。
- docker とイメージを要する手動専用ツールのため、Make ターゲット・CI には載せない（`scripts/check_issue_closeout.sh` と同じ位置づけ）。単体テストは `scripts/tests/test_pg17_compare.py`（`make scripts-test`）。
- 照合しなかった形: テナント境界・束縛ロールの主体別の表（単一テナントのユーザーでは作れない。受け皿 #3696）、HNSW・GPU・`USING PLAN` の計画本文。

### 扱いの規則

- (a) 既存の open の受け皿 Issue へ割り当てる。
- (b) 意図的な差として理由つきで記録する。
- (c) どちらにも当たらないものは新しく起票した Issue へ割り当てる（ユーザー承認のうえ #3797〜#3800 を起票した）。

### 結果

PG17 の列は実測値。「同」は本実装も同じ。差の後続（同じ Tx の中断状態 `25P02`）は表に載せない。

#### 系統 1: ENUM の語彙外 DEFAULT

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| 同じ Tx で作った ENUM 型の列に語彙外の DEFAULT を付けた `CREATE TABLE` | `22P02` | 同 | 一致 |
| 確定済みの型で `CREATE TABLE`・`ADD COLUMN`（空表・行のある表）の語彙外 DEFAULT | `22P02` | 同 | 一致 |
| 語彙内の DEFAULT・語彙外の `INSERT` | 成功・`22P02` | 同 | 一致 |
| 同じ Tx で作った SCHEMA の中への `CREATE TYPE s.mood AS ENUM` | 成功 | `3F000` | (a) #3699・#3700 |
| ENUM 列の結果列の型 OID | 型固有の OID | `25`（text） | (b) 据え置き（#3797 で判断。型固有の OID は #3562 の U7。`wire-type-oid-mapping.md`「Issue #3797 追記」） |

#### 系統 2: `DROP SCHEMA ... CASCADE` の後の拡張クエリ

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| DDL より前に Parse した `SELECT` を、`DROP SCHEMA s CASCADE` の後に Bind・Execute | **`42P01`**（`3F000` ではない。予想は外れた） | `0A000`（再計画の fail-closed） | (a) #3697 |
| 同上で Parse 済みの `INSERT` | 中断後の `25P02`（先の `42P01` で Tx が中断） | 同 | 一致 |

旧記録の「本実装は `42P01`、PG は `3F000`」は、今の実装では `0A000` と `42P01` の差になっている。

親 #3533 の F5 の SQLSTATE の項目（`DROP SCHEMA ... CASCADE` の後の参照が `42P01` か `3F000` か）は、本系統の実測（PG17 は `42P01`）で解消済み。本実装との差（`0A000`）の扱いは #3697 の記録に従う。

#### 系統 3: 拡張クエリの再計画

| 形（Tx 内の DDL の後） | PG17 | 本実装 | 扱い |
| ---------------------- | ---- | ------ | ---- |
| `ADD COLUMN` の後に `Describe` した `SELECT *` の文 | `ParameterDescription` の後に `0A000` | `0A000`（`ParameterDescription` 無し） | (a) #3697 |
| `ADD COLUMN` の後に Bind・Execute した `SELECT *` の文 | `0A000` | 同 | 一致 |
| `ADD COLUMN` の後の `INSERT`（`$n`） | 再計画して `INSERT 0 1` | `0A000` | (a) #3697 |
| `ALTER COLUMN TYPE` の後に Describe した `INSERT` | 引数 OID は Parse 時のまま（`23,23`） | `0A000` | (a) #3697 |
| `ALTER COLUMN TYPE` の後に Bind・Execute した `INSERT` | 再計画して `INSERT 0 1` | `0A000` | (a) #3697 |
| `DROP COLUMN` の後に Bind・Execute した `SELECT *` の文 | `0A000` | 同 | 一致 |
| `DROP COLUMN` の後に、消えた列を指す `INSERT` を Bind・Execute | `42703` | 固定文言の `42703`（#3824） | 一致（#3824） |
| `CREATE INDEX` の後に Bind・Execute した `SELECT *` の文 | 成功 | `0A000` | (a) #3697 |
| Bind した名前つき portal がある状態での `ALTER TABLE`（ADD COLUMN・ALTER TYPE） | `55006`（利用中の表への DDL） | 成功（後の Execute が `0A000`） | (b)（#3822） |
| `SAVEPOINT` 後に Bind した portal がある状態での `ALTER TABLE` | `55006`。`ROLLBACK TO` 後の Execute は `34000` | 成功。`ROLLBACK TO` 後の Execute は行を返す | (b)（#3822） |
| 別 Tx で `ADD COLUMN` を `COMMIT` した後に、先に Parse した `SELECT *` の文を Bind・Execute | `0A000`（結果型の変更） | 成功（列が増えた結果を返す） | (a) #3697 |
| 確定済みの表の `ADD COLUMN`・`ROLLBACK TO` の後の Bind（portal 無し） | 成功 | 同 | 一致 |

最後から 2 行目の本実装は fail-open 側（PG より寛容）に見えるが、返すのは現在のスキーマでの正しい結果で、テナント境界・権限には影響しない。

#### 系統 4: `ALTER TABLE`

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| 既存行に違反する `ADD CONSTRAINT`（UNIQUE・CHECK・FK） | 一致する SQLSTATE（`23505`・`23514`・`23503`） | 同 | 一致 |
| `ADD CONSTRAINT CHECK` の後の違反する `INSERT` | `23514` | 同 | 一致 |
| `ALTER COLUMN TYPE text` の後の値・`USING v::text`・`COMMIT` 後の値 | 一致 | 同 | 一致 |
| 重複列の追加・存在しない列・制約の `DROP` | `42701`・`42703`・`42704` | 同 | 一致 |
| `DROP CONSTRAINT` の後の違反する `INSERT`・`COMMIT` | 成功 | 同 | 一致 |
| `RENAME TO` の後の旧名（`42P01`）・`ROLLBACK` による復元 | 同 | 同 | 一致 |
| `RENAME TO` の後の新名の `SELECT` | 成功 | `0A000` | (a) #3693 |
| `RENAME COLUMN` の後の新列名の `SELECT` | 成功 | `0A000` | (a) #3693 |

#### 系統 5: SERIAL・IDENTITY・SEQUENCE

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| Tx 内 `CREATE TABLE` の SERIAL・IDENTITY の採番、`ROLLBACK` の後の参照（`42P01`）、作り直した後の採番 | 一致 | 同 | 一致 |
| IDENTITY ALWAYS への明示値（`428C9`）・BY DEFAULT への明示値と採番 | 一致 | 同 | 一致 |
| 表を作った後の `SAVEPOINT` へ戻る `ROLLBACK TO` の後の採番・`IF NOT EXISTS`・不正なオプション | 一致 | 同 | 一致 |
| `ADD COLUMN ... GENERATED ALWAYS AS IDENTITY` の既存行への埋め戻し | 直前の `serial` の拒否に続く中断状態に隠れ、照合できなかった | 同上 | 解消（#4330 で 1 形 1 Tx に分けて再照合し一致。「後続の記録（#4330）」の埋め戻しの表） |
| 既存行のある表への `ADD COLUMN ... serial` | 成功 | 成功（#3800） | 解消（#4330 で実測し一致。「後続の記録（#4330）」の埋め戻しの表。列名 `id` の構文段の予約は #3800 の記録のまま） |
| Tx 内の `SELECT nextval('seq')`（`CREATE SEQUENCE` の後・`ALTER SEQUENCE RESTART` の後・`setval` の後） | 成功（`5`・`100`・`501`） | 受理（#3798。engine・wire のテストが同じ絶対値を固定） | 解消（#3798。再照合で一致） |
| `ROLLBACK` の後の `ALTER SEQUENCE RESTART` の取り消し、`COMMIT` の後の `nextval` | `5`・`100` | `5`・`100`（#3798。engine のテストが固定） | 解消（#3798。再照合で一致） |

#### 後続の記録（#3546・#3548・#3549・#3554・#3720・#3721・#3722・#3695）

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| DDL 済みの Tx の `UPDATE`・`DELETE`・`INSERT ... SELECT` のタグ | 一致 | 同 | 一致 |
| `ON CONFLICT ON CONSTRAINT`（主キー制約名・存在しない名前） | 一致 | 同 | 一致 |
| `DROP TABLE`・`DROP INDEX` の後の参照・二重 `DROP` | `42P01`・`42704` | 同 | 一致 |
| `CREATE VIEW` を同じ Tx で読む | 成功 | 成功（#3769 で受理） | 一致 |
| `CREATE OR REPLACE VIEW` の列の削除 | `42P16` | `0A000` | (a) #3701 |
| `DROP` の後の `EXPLAIN`・`EXPLAIN INSERT ... SELECT`（受理か否かと SQLSTATE） | 一致 | 同 | 一致 |
| `INSERT ... SELECT` の内側の集合返却関数（`generate_series`） | 成功 | 成功（#3799 で受理） | 一致 |
| `INSERT ... SELECT` の内側の再帰 CTE | 成功 | `0A000` | (a) #3533（内側の形の拡張。専用の Issue は無い） |
| `INSERT ... SELECT` の内側の組み込み関数（`abs`）・ビュー経由 | 成功 | 成功（#3799 で式つき列のビュー定義を受理） | 一致 |
| Tx 内の `CREATE MATERIALIZED VIEW` を同じ Tx で読む | 成功 | 成功（#3769 で受理） | 一致 |

#### 後続の記録（#3815）: 型変更・列削除・Bind 済み portal・`UPDATE ... FROM` の拡張クエリ

P1（#3822）・P3（#3823）・P4（#3824）・#3827 が参照する期待値の正本はこの小節の表である。PG17 の列は 7 ファイル（`scripts/pg17_compare/txn_ddl/` の `param_type_change`・`result_column_type`・`vanished_column`・`rewind_positions`・`autocommit_after_commit`・`update_from`・`bound_portal`）の実測値だけを書く。1 形 1 Tx で、Describe(S) の観測と Bind・Execute の観測は別の Tx にした。「同」は本実装も同じ。

PG17 の観測の要点:

- Describe(S) は、DDL の後も **Parse 時の引数 OID をそのまま返す**（`ALTER COLUMN TYPE`・`DROP COLUMN`・`ROLLBACK TO` のどれでも）。再計画で失敗する形（`WHERE` の型の食い違い）だけが `ParameterDescription` の後に `ErrorResponse` を返す。結果列の型が変わる文は `ParameterDescription` の後に `0A000`。
- 再計画は Bind の時点で起き、**引数の型は Parse 時に確定した OID のまま**再解析される。そのため、宣言なしで Parse した文の PG17 の応答は、同じ OID を宣言した Parse の応答と同じ扱いにできる（下の「宣言つきの行」）。
- 本実装の拡張クエリは、DDL を積んだ Tx で再 Parse の照合に外れる形を Describe・Bind の段で `0A000` にする（#3745 の実装記録）。

**宣言つきの行の根拠**: ドライバの `P` は宣言 OID を送れない（宣言なしの Parse）。#3745 が固定した宣言型（`id` 系は Int8、対象列は変更前の型、消えた列・足し直しは Text）と、宣言なしの Parse 直後の Describe(S) の引数 OID を全形で比べた。一致したので、宣言ありの行の PG17 の期待値には宣言なしの PG17 の応答を使う。一致した OID は INTEGER 列が `23`、BIGINT 列が `20`、TEXT 列・消えた列が `25`、`id` が `20`。ドライバは変更していない。

##### `param_type_change`: `ALTER COLUMN TYPE` の後の引数型（位置 × 列。宣言なし）

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| `ni` INTEGER→BIGINT の `INSERT`・`UPDATE SET`・`WHERE` の Describe | 引数 OID は Parse 時のまま（`20,23`・`23,20`・`23`） | 同（`wire_proto` の `sql3745_txn_param_type_change` が OID を固定。#3823） | 一致（#3823） |
| 同上の Bind・Execute | 受理（`INSERT 0 1`・`UPDATE 1`・`SELECT 0`）。値は新しい型の列に入る | 同（Parse 時の型で再解析して受理。#3823） | 一致（#3823） |
| `st` TEXT→BIGINT（`USING`）の `INSERT`・`UPDATE SET` の Describe | 引数 OID は `20,25`・`25,20` | Bind と同じ `42804`（`ParameterDescription` 無し） | (b) 意図的（#3823。「#3823 の実装記録」） |
| 同上の Bind・Execute（宣言なし） | `42804`（Bind の段。`BindComplete` が出ない） | `42804`（#3824 で揃えた） | 一致 |
| 同上の Bind・Execute（`Text` 宣言。本実装は #3745 の固定値） | `42804` | `42804` | 一致 |
| `st` TEXT→BIGINT の `WHERE` の Describe | 引数 OID `25` の後に `42883` | Bind と同じ `42883`（`ParameterDescription` 無し） | (b) 意図的（#3823） |
| 同上の Bind・Execute（宣言なし・`Text` 宣言とも） | `42883` | `42883`（宣言の有無を問わない） | 一致 |
| `bt` BIGINT→TEXT の `INSERT`・`UPDATE SET` の Describe | 引数 OID は `20,20`・`20,20` | 同（Parse 時のまま。#3823） | 一致（#3823） |
| 同上の Bind・Execute | 受理（`INSERT 0 1`・`UPDATE 1`）。列は TEXT で `COLS id:20,bt:25` | 同（Parse 時の型 int8 で値を検証してから文字列として置換する。#3823） | 一致（#3823） |
| `bt` BIGINT→TEXT の `WHERE` の Describe・Bind・Execute | Describe は引数 OID `20` の後に `42883`。Bind は `42883` | Describe・Bind とも `42883`（宣言の有無を問わない） | Bind は一致。Describe は `ParameterDescription` の有無だけの差で意図的（#3823） |
| 簡易クエリの対照: `bt` BIGINT→TEXT の `INSERT ... VALUES (2, 5)`・`UPDATE SET bt = 5` | 受理（整数リテラルは代入キャストで TEXT へ） | `22000` | (a) 簡易クエリの整数リテラルの代入キャストは再 Parse の照合ではなく #3823 の対象外（受け皿は未定。「#3823 の実装記録」の対象外） |
| 簡易クエリの対照: 他の型変更の `INSERT`・`UPDATE`・`WHERE` | 受理または `42883`（`bt` の `WHERE`） | 同 | 一致 |
| `ON CONFLICT ... SET col = t.col + $n`（修飾あり） | `ni` は Parse が通り、`INSERT 0 1`。`st` は Parse で `42883`、`bt` は DDL の後の Bind で `42883` | Parse の段で `42601`（修飾つきの列を `$n` と使う形。簡易クエリのリテラルは同じ結果） | (a) #3697 |
| `ON CONFLICT ... SET col = col + $n`（修飾なし。#3745 の形） | 列名が曖昧で Parse が `42702`（INSERT 先の列と `excluded` の列） | Parse は通り、`ni` は `0A000`、`bt` は `42883`、`st` は Parse で `42883` | (a) #3697 |
| 簡易クエリの対照: 修飾なしの `ON CONFLICT ... SET col = col + 5` | `42702` | 受理（`bt` は `42883`） | (a) #3697 |

`RETURNING` 句の `$n` は本実装が Parse の段で `42601` になる既知の差で、この表には入れていない（受け皿 #3697）。修飾なしの `ON CONFLICT` の形は、PG17 が列名の曖昧さで拒否するため、#3745 の `ON CONFLICT`（`col + $n`）の行は PG17 の期待値としては使えない。上の「修飾あり」の行を使う。本実装が PG17 より寛容な行（修飾なし・受理）は、同じ表の同じテナントの列だけを使う算術で、テナント境界・権限には影響しない。

##### `result_column_type`: 結果列の型が変わる文

| 形（`ni` INTEGER→BIGINT の後） | PG17 | 本実装 | 扱い |
| ------------------------------ | ---- | ------ | ---- |
| `SELECT ni FROM t`・`SELECT * FROM t` の Describe | `ParameterDescription`（引数なし）の後に `0A000` | `0A000`（`ParameterDescription` 無し） | `ParameterDescription` の有無だけの差。(b) 意図的（#3823。「#3823 の実装記録」） |
| `INSERT ... RETURNING ni`・`UPDATE ... RETURNING ni` の Describe | 引数 OID（`20,23`・`25,20`）の後に `0A000` | `0A000`（`ParameterDescription` 無し） | 同上 |
| 上の 4 文の Bind・Execute | `0A000` | 同 | 一致 |
| 型の変わらない列だけを読む `SELECT id, st` | Describe は `COLS id:20,st:25`。Bind・Execute は受理 | 同 | 一致 |
| `INSERT ... (id, st) ... RETURNING id` | Describe は `PARAMS 20,25` と `COLS id:20`。Bind・Execute は受理 | 同 | 一致 |

##### `vanished_column`: 消えた列を指す `INSERT`・`UPDATE`

消え方は `DROP COLUMN`・`DROP COLUMN` の後の足し直し（BIGINT）・列を足した後の `ROLLBACK TO`・同じ後の足し直し（BIGINT）の 4 種。文が指す列は TEXT で Parse した。`INSERT`・`UPDATE` で結果は同じ。

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| 4 種の Describe | 引数 OID は Parse 時のまま（`20,25`・`25,20`）で成功 | Bind と同じ `42703`・`42804`（#3824） | (b) 意図的（#3824。「#3824 の実装記録」） |
| `DROP COLUMN`・`ROLLBACK TO` の後（足し直し無し）の Bind・Execute | `42703` | 固定文言の `42703`（Bind で拒否し Execute へ進まない） | 一致（#3824 で揃えた） |
| 足し直し（BIGINT）の後の Bind・Execute（TEXT で Parse） | `42804` | `42804`（宣言の有無を問わない） | 一致（#3824 で揃えた） |
| 簡易クエリの対照（足し直し無し・足し直しあり） | `42703`・`22P02` | 同 | 一致 |
| 上の失敗の後の Tx | `25P02` | 同 | 一致 |

##### `rewind_positions`: `ROLLBACK TO`・`ROLLBACK` の位置（`ni` INTEGER→BIGINT の `INSERT`）

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| DDL より前の SAVEPOINT へ `ROLLBACK TO` した後の Bind・Execute | 受理（列は INTEGER のまま） | 同 | 一致 |
| DDL より後の SAVEPOINT へ `ROLLBACK TO` した後 | 受理（列は BIGINT。`COLS id:20,ni:20`） | 同（#3823） | 一致（#3823） |
| 戻した後に再び DDL を積んだ後 | 受理 | 同（#3823） | 一致（#3823） |
| `ROLLBACK` の後の autocommit | 受理（列は INTEGER のまま） | 同 | 一致 |
| Execute の失敗（重複キー）の後に `ROLLBACK TO` | Bind は成功し Execute が `23505`。`ROLLBACK TO` の後に部分適用は無い | 同（#3823 で受理に変わり、Execute が `23505`） | 一致（#3823） |
| Parse を DDL の窓で行い、`ROLLBACK`・`ROLLBACK TO` の後に Bind・Execute | 受理（`INSERT 0 1`。行は書かれる） | 同（int8 を宣言して INTEGER の列へ入れる狭める形。範囲内の値は受理、範囲外は行を書かない。#3823） | 一致（#3823） |

##### `autocommit_after_commit`: COMMIT の後の autocommit（Parse の位置は BEGIN の前・後）

形ごとに専用の表を使った。Describe は COMMIT の前後とも引数 OID が同じで、両側が一致した。

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| `ni` INTEGER→BIGINT の `INSERT` | 受理 | 同 | 一致 |
| `bt` BIGINT→TEXT の `INSERT`（値 `5`） | 受理（`bt` は `5`） | Bind は成功し Execute が `22000`。行は書かれない | (b) 意図的（#3823。版を持たない autocommit の Bind は再 Parse の照合の対象外。「#3823 の実装記録」） |
| `st` TEXT→BIGINT の `INSERT`（値 `abc`） | Bind の段で `42804` | Bind は成功し Execute が `22P02` | 失敗の段と SQLSTATE の差。(b) 意図的（#3823。上と同じ理由） |
| `DROP COLUMN k` の後の `k` への `INSERT` | Bind の段で `42703` | Bind は成功し Execute が `42703` | 失敗の段だけの差。(b) 意図的（#3824。「#3824 の実装記録」） |

PG17 は、再計画が要る形をいずれも Bind の段で失敗させる（`BindComplete` が出ない）。本実装は COMMIT の後の autocommit の形を Execute の段で失敗させる。

##### `update_from`: DDL 済みの Tx の `UPDATE ... FROM`

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| 簡易クエリ: 同じ Tx で作った表を FROM に・`ADD COLUMN` した列を参照・`RETURNING` つき | 受理 | 同（結果・タグとも一致） | 一致 |
| 拡張クエリ: DDL の後に Parse した文の Describe | 引数 OID `23,23` で成功 | 同（#3827 で受理） | 一致（#3827） |
| 拡張クエリ: DDL の後に Parse した文の Bind・Execute | `UPDATE 1`。行が書かれる | 同（#3827 で受理） | 一致（#3827） |
| 拡張クエリ: DDL の前に Parse した文の Describe・Bind・Execute | 同上（受理） | 同（#3827 で受理。`RETURNING` つきで Parse 時に列を導けなかった文だけ、Bind の再解決が固定文言の `0A000`。下の #3827 の記録） | 一致（`RETURNING` の例外は (b) 厳しい側） |
| 拡張クエリ: `RETURNING` つきの Bind・Execute | 受理（行を返す） | 同（#3827 で受理） | 一致（#3827） |
| 対照: DDL の無い Tx の同じ拡張クエリ | 受理 | 同 | 一致 |

##### `bound_portal`: Bind 済み portal の Execute（`55006`・`34000` の再確認）

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| (a) SELECT の portal を Bind した後の `ADD COLUMN`・`ALTER COLUMN TYPE`・`DROP COLUMN`・`CREATE INDEX` | DDL が `55006`。後の Execute は `25P02` | DDL は成功。後の Execute が `0A000` | (b) 意図的な差（「#3822 の実装記録」）。PG17 は DDL の段で拒否し、本実装は Execute で拒否する |
| (b) INSERT の portal（未 Execute）を Bind した後の DDL | DDL は成功（`55006` にならない）。`ADD COLUMN`・`ALTER COLUMN TYPE` とも Execute が `42804` | DDL は成功。Execute が `0A000` | (b) 意図的な差（「#3822 の実装記録」）。本実装が厳しい側 |
| (c) UPDATE の portal（未 Execute）を Bind した後の DDL | DDL は成功。Execute は `ADD COLUMN` で `UPDATE 1`、`ALTER COLUMN TYPE` で `42804` | DDL は成功。Execute が `0A000` | (b) 意図的な差（「#3822 の実装記録」）。本実装が厳しい側 |
| (d) `E pX 1` で途中まで読んだ（PortalSuspended の）SELECT の portal の後の `ADD COLUMN` | DDL が `55006`。後の Execute は `25P02` | DDL は成功。続きの行を返す | (b) 意図的な差（「#3822 の実装記録」）。本実装が寛容な側 |
| (e) SELECT の portal を Bind した後の、別の表 `o` への `ADD COLUMN` | DDL は成功。Execute は全行を返す | DDL は成功。Execute が `0A000` | (b) 意図的な差（「#3822 の実装記録」）。本実装が厳しい側 |
| (g) `SAVEPOINT` の後に Bind した portal を、DDL なしの `ROLLBACK TO` の後に Execute | `34000` | 全行を返す | (b) 意図的な差（「#3822 の実装記録」）。本実装が寛容な側 |
| (h) `SAVEPOINT` の前に Bind した portal。savepoint の中の DDL の後に `ROLLBACK TO` して Execute | DDL が `55006`。`ROLLBACK TO` の後の Execute は全行を返す | DDL は成功。`ROLLBACK TO` の後の Execute は全行を返す | DDL の段だけの差。(b) 意図的な差（「#3822 の実装記録」） |
| (i) `SAVEPOINT` → Bind → DDL → `ROLLBACK TO` → Execute | DDL が `55006`。`ROLLBACK TO` の後の Execute は `34000` | DDL は成功。Execute は全行を返す | (b) 意図的な差（「#3822 の実装記録」）。本実装が寛容な側 |

- (a)・(i) は、#3698 の系統 3 の「Bind した名前つき portal がある状態での `ALTER TABLE`」と「`SAVEPOINT` 後に Bind した portal がある状態での `ALTER TABLE`」の行と同じ値だった。系統 3 の表は直していない。
- 名前なしの portal は、ドライバの `B` が portal 名を必須とするため表せず、照合しなかった。#3822 でもドライバは変えない（扱いは「#3822 の実装記録」の「名前なしの portal」）。
- 本実装が PG17 より寛容な (g)・(i) の Execute と (d) の続きの読み出しは、同じ portal が元の Bind の時点の計画で返す行で、テナント境界・権限には影響しない。

#### 後続の記録（#3855）: 引用符つきの予約語の表名

SCHEMA 配下に作れない引用符つきの予約語の表名（`tracked: #3533` の `quoted_reserved_word_table_names_resolve_to_the_earlier_path_table_after_ddl` が読み飛ばす名前）の PG17 との差を、実機で名前ごとに確かめた記録（親 #3729。SQL-80 のポインタ）。production・既存テストの注記・アサーションは変えていない。実装するか意図的な拒否にするかの決定は #3729 でオーナーが行う。

シナリオ（`scripts/pg17_compare/txn_ddl/quoted_reserved_<名前>.scn`。名前だけを差し替えた同一の雛形）の節:

| 節 | 内容 |
| -- | ---- |
| A | `search_path` を `s, public` にして autocommit で `CREATE TABLE "N"`。続けて INSERT・UPDATE・DELETE・SELECT・TRUNCATE・SELECT・INSERT |
| B | `s2, public` で `BEGIN` の直後（Tx の最初の DDL）に `CREATE TABLE "N"`。ROLLBACK |
| C | `BEGIN` → 無関係な `CREATE TABLE side_c`（DDL 済みにする）→ `CREATE TABLE "N"`。ROLLBACK |
| D | `public, s` で `BEGIN` → `CREATE TABLE "N"`（public へ）→ INSERT・SELECT・UPDATE・DELETE・INSERT・TRUNCATE → COMMIT。その後 public と `s` の `"N"` を SELECT |
| E | `s, public` で `BEGIN` → `CREATE TABLE side_e` → `"N"` への INSERT・UPDATE・SELECT・DELETE → ROLLBACK |

結果（PG17 の列は保存した記録の値。同は一致）:

| 名前 | 字句のクラス | A: autocommit の作成と DML | B・C: Tx 内の作成 | D: public の表への DML | E: DDL 済みの Tx の確定済みの表への DML |
| ---- | ------------ | -------------------------- | ----------------- | ---------------------- | ---------------------------------------- |
| `plain_t`（対照） | `Ident` | 同 | 同 | 同 | 同 |
| `true`・`false` | `QuotedBoolWord` | 同（作成・DML とも成功） | 同（成功） | 同 | 同 |
| `user`・`current_user`・`session_user` | `Ident`（`is_value_function_keyword` の一覧に無い） | 同 | 同 | 同 | 同 |
| `null` | `QuotedNull` | PG17 は作成・DML とも成功。本実装は作成が `0A000`、後続の DML は表が無く `42P01`（RFQ は `I`） | PG17 は成功（RFQ `T`）。本実装は `0A000` で RFQ が `E` | 同（public へは作れる） | PG17 は `s` の行 1 と 6 が見える。本実装は `s` に表が無く public の行 6 だけ |
| `current_date`・`current_timestamp` | `QuotedNull`（値関数語） | `null` と同じ | `null` と同じ | 同 | `null` と同じ |

- 測った 8 名のうち、`true`・`false`・`user`・`current_user`・`session_user` の 5 名は全節で PG17 と一致し、`QuotedNull` になる `null`・`current_date`・`current_timestamp` の 3 名だけに差が出た。この結論は測った 8 名の範囲に限る。`is_value_function_keyword` の一覧にある残りの 3 語（`current_time`・`localtime`・`localtimestamp`）は未測定で、同じく `QuotedNull` になる見込みだが確かめていない。#3729 で扱いを決めるときの確認事項とする。
- 差は SCHEMA 配下への作成に限る。public への作成（節 D）と、public の表への DML は PG17 と同じ。
- `0A000` は autocommit（節 A。RFQ `I`）と Tx 内（節 B・C。RFQ `E`）のどちらでも同じ文言で出る。Tx の DDL 済みか否か（節 B と C）で結果は変わらず、Tx 内の判定が出どころではない。`search_path.rs` の `resolve_creation_name` が `Token::Ident` でない作成名を書き換えず（`None`）、裸の名前のまま実行腕へ届いた作成を `core.rs` の `require_creation_target` が、作成先が SCHEMA のときに固定文言で拒否する（fail-closed）経路と整合する。
- 節 A の後続の DML が `42P01` になるのは作成が失敗したためで、別の差ではない。

差の扱い: (a) #3729（扱いを決める Issue）。

選択肢（決定は #3729 でオーナーが行う）:

| 案 | 内容 |
| -- | ---- |
| 実装する | (1) `resolve_creation_name` が `QuotedNull` を作成名として受け、内部キー `#<id>.<name>` へ書き換える（`collides_with_syntax_word` との兼ね合いを確かめる）。(2) 未修飾名の解決（`relation_positions`・DML の表名の読み取り）が引用つきの `QuotedNull` を表名として受ける。(3) DDL 済みの Tx の重ね見で同じ名前が解決できることを確かめる。(4) 引用つきの修飾名 `s."x"` の字句解析は別件で、扱うなら #3729 で切り出し方を決める。(5) 統合テストの読み飛ばしを外し、名前ごとに検証する。見積りは字句・解決で 4〜6h、テスト 2〜3h（未検証の見積り） |
| 意図的な拒否にする | 根拠の案: fail-closed の `0A000` で黙って public へ作らず、他テナント・他 SCHEMA の存在情報も漏らさない。予約語の表名は実運用で稀で、public へは作れる（節 D で実測）。決めた場合は固定文言を設計記録へ書き、既存テストの `tracked: #3533` を `intentional:` へ切り替える（別 PR） |

#### 決定（#3729。2026-12-03 オーナー）: 意図的な拒否（fail-closed）

上の選択肢のうち「意図的な拒否にする」を採る。実装しない。

| 項目 | 内容 |
| ---- | ---- |
| 拒否する形 | 字句解析で `QuotedNull` になる引用符つきの名前（`"null"`・`"current_date"`・`"current_timestamp"` など）を、`search_path` の先頭が SCHEMA のときに未修飾の表名として作る `CREATE TABLE "null"`（autocommit・Tx 内とも） |
| 対象外（別の構文制約） | 引用つきの修飾名 `CREATE TABLE s."null"` は字句解析を通らず、`require_creation_target` に届く前に拒否される。この決定の `0A000` の対象ではない（上の「実装する」案の (4) と同じく別件） |
| SQLSTATE・固定文言 | `0A000`: `creating relations inside a schema is not supported for this statement`（`core.rs` の `require_creation_target`） |
| PG17 との差 | PG17 は受理する（#3855・PR #3890 で実測）。本実装が厳しい側の意図的な差 |
| 意図的である理由 | (1) 予約語を引用符で表名にする形は実運用でまれで、`public` へは作れる（節 D）。(2) 拒否は fail-closed で、`public` へ黙って作らず、他テナント・他 SCHEMA の存在情報も漏らさない。(3) 受理するには字句解析（`QuotedNull`）と未修飾名の解決を変える必要があり、他の経路へ波及しうる |
| 変更する場合 | 受理に変えるかは別 Issue でオーナーが判断する。その際は上の「実装する」案の (1)〜(5) を使い、テストの注記を外して名前ごとに検証する |

`quoted_reserved_word_table_names_resolve_to_the_earlier_path_table_after_ddl`（`sql80_txn_table_ddl.rs`）の注記は、この決定に合わせて `intentional: docs/design/explicit-transaction.md` へ付け替えた。

追記（#4636）: 引用付きの日時の 5 語は `QuotedNull` でなく `Ident` になり、SCHEMA 配下に作れる。上の拒否の対象は `"null"` など `QuotedNull` のままの名前に限る。

実測にない記述は書いていない。docker を使えなかった項目は無い。

### 新しく起票した受け皿

照合時点で受け皿の無かった差は、ユーザー承認のうえ次のとおり起票した。

1. ENUM 列の結果列の型 OID（本実装は `25`）: #3797 で据え置きと判断（型固有の OID の公告は #3562 の U7）
2. `SELECT nextval('seq')` の形（起票時は Tx 内・自動コミットともに `0A000`）: #3798 で単独形を受理（テナントの SCHEMA の修飾名は解決器を通して受理済み。`currval` の単独形・式位置・`$n`・`public.`・組み込み SCHEMA・`pg_temp` の修飾は #4211 で受理。`FROM` つきで行に依存しない形は #4280、行に依存する式などは #4587 で受理、残りは #4587）
3. `INSERT ... SELECT` の内側の集合返却関数（`42601`）・式つき列のビュー定義（`42601`）: #3799（受理に変えた。下の「後続の記録（#3799）」）
4. 既存行のある表への `ADD COLUMN ... serial`（`42601`）: #3800（解消。列名 `id` の予約が原因で、採番方式の表では受理）

（2〜4 は、照合に使った形が本実装で未対応なだけの可能性があり、各 Issue の着手前に最小の再現を確かめる。）

### 後続の記録（#3799）: `INSERT ... SELECT` の内側の `generate_series` と式つき列のビュー（SQL-80・SQL-67・TABLE-18 のポインタ）

再現（着手前）: 照合の形が未対応なだけで、Tx 固有ではなかった。autocommit・`BEGIN` 直後・DDL を積んだ Tx のどれでも同じ SQLSTATE だった。

| 形 | 結果（変更前） | 原因 |
| -- | -------------- | ---- |
| `SELECT * FROM generate_series(1,2)` | `42883`（DDL 済みの Tx は `0A000`） | 組み込みの集合返却関数が無い |
| `SELECT 10 + g, g FROM f(1,2) AS g`（`f` は SETOF の UDF） | `42601` | FROM の関数の外側が式項目を持てない |
| `INSERT INTO dst SELECT ... FROM <関数>` | `42601` | 内側の検証が FROM の関数を通さない |
| `CREATE VIEW sv AS SELECT id + 300 AS id, v FROM src` | `42601` | 評価後射影形の本文が式項目・暗黙上限を拒否 |

変更:

- 組み込みの整数 `generate_series`（2・3 引数。全部 `integer` なら `integer`、1 つでも `bigint` なら `bigint`）。同名のルーチンがあればルーチンを先に引く（既存の同名 UDF の挙動を変えない）。件数は確保の前に求め、結果行数上限を超えたら `54000`、刻み 0 は `22023`、NULL 引数は空集合。
- FROM の関数の外側に限り、組み込み関数だけの式項目を受理する（評価は外側 WHERE と同じ式プログラム）。ビュー・CTE の外側は従来どおり `42601`。
- `INSERT ... SELECT` の内側の `generate_series` を受理する（Tx・DDL 済みの Tx・SAVEPOINT を含む）。ルーチンの集合返却関数は従来どおり内側では `42601`。同名ルーチンを持つテナントが内側で呼ぶと固定文言の `0A000`。
- 式つき列の `CREATE VIEW` を、単純形ではなく評価後射影形として受理する（式の列をあらゆる位置へ置換する単純形は広げない）。本文は組み込み関数だけ・ウィンドウ・`COLLATE` なし、`LIMIT` 省略時は `ORDER BY`／`OFFSET` なし（明示 `LIMIT` つきは受理）。本文は参照のたびに結果行数上限で評価し、超えたら黙って切り詰めず `54000`。

PG17 実測（`scripts/pg17_compare.sh scripts/pg17_compare/txn_ddl/srf_expr_view.scn`、`postgres:17.11`）: 行の値・件数・タグ・列型 OID・Tx（COMMIT・ROLLBACK・DDL の前後の `ROLLBACK TO`）・式つき列のビューの読み取りは一致した。記録の差は 1 件だけ（下表の先頭）。

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| `generate_series(1, 5, 0)` の簡易クエリ | 列の RowDescription を返したあと `22023` | RowDescription なしで `22023` | (b) 意図的な差（SQLSTATE は一致。実行前に列を公開しない） |
| 同名の UDF を持つテナントの `generate_series` | 組み込みが先 | ルーチンが先 | (b) 意図的な差（既存 UDF の互換性） |
| `generate_series` の数値・時刻型の引数 | 成功 | `0A000` | (a) 未対応（#3160。整数だけ実装。拒否固定は `tracked: #3160`） |
| DDL 済みの Tx の単独 `SELECT ... FROM generate_series` | 成功 | `0A000` | (a) 未対応（#3533。`INSERT ... SELECT` の内側だけ開けた） |
| `generate_series` の行数が結果行数上限を超える | 成功（上限なし） | `54000` | (b) 意図的な差（DoS を避ける fail-closed の安全弁。`intentional:` 注記済み） |
| 式つき列のビューが表の行数上限超過 | 成功 | `54000` | (b) 意図的な差（fail-closed） |
| 式つき列のビュー経由の書き込み | 計算列（式の列）への書き込みは `55000`。計算列を含まない列だけの書き込みは更新可（PG の自動更新ビューの規則。本作業では PG17 実測していない） | 計算列への書き込みは `55000`。ビューが自動更新の対象外のため、計算列を含まない列だけの書き込みも `55000` | 計算列への書き込みは一致。列の部分集合の書き込みは (a) 未対応（#3691） |
| `EXPLAIN INSERT ... SELECT ... generate_series` | 成功 | 従来の拒否のまま | (a) 未対応（#3533） |

テナント境界: 他テナントの同名ルーチン・行の有無で、件数・タグ・文言は変わらない（結合テスト `sql3799_insert_select_srf_expr_view`）。旧方式（疑似列 `id`）の表を本文にした式つき列のビューは、直接の `SELECT` と同じ結果になることを `computed_column_view_over_legacy_pseudo_id_table` で固定した（結果の型は本実装が `Double`、PostgreSQL 17 は `bigint` の既存の差。#3160）。wire-server 側の RowDescription の個別テストは置かない（`ColumnMeta` から組み立てる共通の経路を通るため）。

### 後続の記録（#3711）: 既定 ACL の暗黙 SEQUENCE への効き

`ALTER DEFAULT PRIVILEGES`（全体と `IN SCHEMA`）を autocommit で設定した後に、SERIAL・IDENTITY の暗黙 SEQUENCE を autocommit と Tx で作り、COMMIT 後の観測で比べた（SQL-80・SQL-40・TABLE-24 のポインタ）。PG17 は `has_sequence_privilege(bob・cindy, seq, 'USAGE')`、本実装は bob・cindy の明示 `nextval` の結果（`ok` か SQLSTATE）。全体の既定は bob、`IN SCHEMA s` の既定は cindy へ付ける。

| 形 | PG17 (bob, cindy) | 本実装の autocommit | 本実装の Tx | 扱い |
| -- | ----------------- | ------------------- | ----------- | ---- |
| public の `CREATE TABLE` の SERIAL・IDENTITY | (t, f) | (ok, 42501) | 同 | 一致 |
| SCHEMA 配下の `CREATE TABLE` の SERIAL・IDENTITY | (t, t) | (ok, ok) | 同 | 一致 |
| public の空の表への `ADD COLUMN` の SERIAL・IDENTITY | (t, f) | (42501, 42501) | 同 | (b) 意図的な差 |
| SCHEMA 配下の空の表への `ADD COLUMN` の SERIAL・IDENTITY | (t, t) | (42501, 42501) | 同 | (b) 意図的な差 |
| Tx を `ROLLBACK` した `CREATE TABLE` の SEQUENCE | `42P01` | 同 | 同 | 一致 |

- **結論**: `CREATE TABLE` の形は PG17 と一致し、autocommit と Tx の結果も一致する。`ADD COLUMN` の暗黙 SEQUENCE は既定 ACL を受けない。PG17 は受けるため差だが、権限を広げない側（fail-closed）へ倒す意図的な差として残す（オーナー判断。Issue #3711）。暗黙の採番は表の INSERT 権限だけで通るので、利用者が困るのは明示の `nextval`・`currval`・`setval` に限り、回避は `GRANT ... ON SEQUENCE` の明示付与。
- **揃える実装**: 別 Issue の候補だが未起票（起票は承認が要る）。
- **固定したテスト**: `crates/engine/tests/table_rls/sql40_default_privileges_txn_sequence.rs`（autocommit と Tx の一致・`ADD COLUMN` の不適用・既定なしの全拒否・明示 GRANT の陽性対照・3 テナントの越境・ROLLBACK と内部 ID の再利用）。`ADD COLUMN` の不適用の固定には `intentional` の注記を付けた。
- **照合環境**: 照合シナリオ `scripts/pg17_compare/txn_ddl/default_acl_implicit_sequence.scn`。`postgres:17.11`（イメージ ID `sha256:ff87138949ad9a46f32ff23bd6852b52ce024a13dffe9b4087be98292cdd3b4f`）、docker 29.10.0。PG 側の記録を 2 回流して完全に一致した。本実装側はハーネスのユーザーがカタログのロールに束縛されず、`has_sequence_privilege` も未対応（`42883`）のため観測できない。本実装の列は engine の結合テストを正とする。
- **系統 5 の埋め戻し**: 既存行のある表への `ADD COLUMN ... GENERATED ALWAYS AS IDENTITY` は、今回も照合していない（PG17 実機照合の受け皿は #3533）。

### 後続の記録（#4330）: 結合 DML・`MERGE`・ビュー書き込みと DROP・RENAME・作り直しの後の参照（SQL-80・SQL-53・SQL-79・TABLE-43 のポインタ。親 #3533）

DDL 済みの Tx の結合 DML・`MERGE`・ビュー書き込みと、DROP・RENAME・作り直しの後の参照を、#3698 と同じ使い捨ての `postgres:17.11` で実測した。本小節は、旧い節（#3718・#3735・#3736・#3827〜#3829・#3971〜#3976・#3978・#3779〜#3787・#4235〜#4237・#3800・#3712）の「PG17 の実機照合は未実施」の記述の正とする（旧い節は書き換えない）。差を揃える実装は対象外で、差ごとの受け皿を「扱い」の列に書く。本番コード・ドライバ（`scripts/pg17_compare.py`）は変えていない。

**流したシナリオ**（`scripts/pg17_compare/txn_ddl/`。環境と手順は上の「環境」「手順」）

| ファイル | 投入した SQL の要旨 |
| -------- | ------------------- |
| `joined_dml_view_source.scn` | 表 `u`・`src`・無関係の `z`、`src` を読む単純形・連鎖・WHERE つき・列別名つきのビューと matview を autocommit で作る。Tx 内で `ALTER TABLE z ADD COLUMN ... DEFAULT`（基表への `ADD COLUMN`・`DROP VIEW`・Tx 内の `CREATE VIEW`・`CREATE TABLE` の形もある）をした後に `UPDATE ... FROM`・`DELETE ... USING`（元は実表・ビュー・matview・部分クエリ）とデータ変更 CTE を流す |
| `merge_after_ddl.scn` | 同じ前提に、対象用のビュー（単純形・`WITH CHECK OPTION`・集約）を足す。DDL の後に `MERGE`（対象と元の組み合わせ・`MATCHED` の `UPDATE`・`DELETE`・`NOT MATCHED` の `INSERT`）を流す |
| `view_write_after_ddl.scn` | 単純形・`CHECK OPTION`・集約・列別名のビューと matview。確定済みのビュー・基表に `ADD COLUMN` した後・同じ Tx で作ったビューへの `INSERT`・`UPDATE`・`DELETE`（`RETURNING` を含む）、`DROP VIEW`・作り直し・基表の `RENAME`・`DROP COLUMN`（依存による拒否と `CASCADE`）・`DROP TABLE ... CASCADE` の後の書き込み、INSTEAD OF トリガつきビュー、Bind の後に DDL を挟んだ portal の Execute |
| `drop_rename_recreate_refs.scn` | `DROP VIEW`・`DROP SEQUENCE`・`DROP TYPE`・所有 SEQUENCE を道連れにする `DROP TABLE`・`RENAME TO`・`RENAME COLUMN`・`DROP CONSTRAINT`・同名の作り直し・自動名の取り直し・matview を道連れにする `CASCADE`・改名の入れ替え・戻し・消した名前への改名・`RENAME` の後の CTAS を、Tx 内の DDL の後の `SELECT`・`INSERT`・`nextval` で確かめる。matview は `BEGIN` の前に作る |
| `add_column_backfill.scn` | 3 行ある表へ `ADD COLUMN ... GENERATED ALWAYS AS IDENTITY`・`BY DEFAULT AS IDENTITY`・`serial` を足し、`COMMIT` の前後の値・続く `INSERT` の採番・`ROLLBACK` の後・所有 SEQUENCE の `nextval`・同じ Tx での `DROP COLUMN`・空の表を、形ごとに表を作り直して流す |

- **方針**: 1 形 1 Tx（`BEGIN` から `ROLLBACK`・`COMMIT` で閉じる。先行する拒否の `25P02` が後続の形を隠さない。#3698 で IDENTITY の埋め戻しが未照合になった原因への対処）。表・ビュー・matview・行は Tx の外で準備し、受理された形は後続の `SELECT` で行の値まで比べた。DDL は結線済みの種別（無関係の表への `ADD COLUMN`、または対象の基表への `ADD COLUMN`）を使い、差が DDL の種別でなく照合したい形に出るようにした。
- **拡張クエリの 2 形**: (i) DDL の後に Parse・Bind・Execute、(ii) `BEGIN` の前に Parse し、DDL の後に Describe(S)、別の Tx で Bind・Execute（#3815 の流儀）。表の「簡易」は簡易クエリ、「(i)」「(ii)」は上の 2 形。表に書かない段は両側が一致している。(ii) の Parse が本実装で拒否される形は、後続の Describe・Execute が `08P01`（宣言なし）になるので、表では Parse の段の拒否だけを書く。
- **照合しなかった形**: テナント境界・束縛ロールの主体別の表（単一テナントのユーザーでは作れないため対応しない。#3698 と同じ理由）。宣言 OID の要る引数の形（ドライバが宣言 OID を送れないため未照合）。DROP・RENAME・作り直しの拡張クエリは、DDL の前に Parse した `SELECT` の代表形に限った。
- **件数**: 照合した形は結合 DML 30・`MERGE` 20・ビュー書き込み 36・DROP/RENAME/作り直し 59・埋め戻し 16（いずれも簡易と拡張の別段は 1 形に数える）。一致 15・11・25・38・16、差 15・9・11・21・0。差は下の表のとおり、すべて受け皿の番号か意図的な差の記録に割り当てた（新しい Issue は起票していない）。
- **fail-open の疑い**: 本実装が PG17 より寛容な形（PG17 が拒否し本実装が受理）は見つからなかった。差はすべて、本実装が受理しない（`0A000`・`42601`・`2BP01`）か、拒否の段・SQLSTATE が違う側。INSTEAD OF トリガつきビューは、本実装が `CREATE TRIGGER` の段で `0A000` を返しトリガが作られないため、PG17 と同じ前提を作れず照合できていない（下の表）。

#### 結合 DML（`joined_dml_view_source.scn`）

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| `UPDATE ... FROM`・`DELETE ... USING` の元が実表・単純形ビュー・連鎖ビュー・WHERE つきビュー、`RETURNING`、元の基表への `ADD COLUMN`、Tx 内で作った表・ビュー（簡易・(i)・(ii)） | 受理（`UPDATE 1`・`DELETE 1`。値も一致） | 同 | 一致 |
| `DROP VIEW` した後にそのビューを元にする（簡易・(i)・Execute） | `42P01` | 同 | 一致 |
| 同上の (ii) の Describe(S) | 成功（`PARAMS 23`・`NODATA`。古い計画で答える） | `42P01` | (a) #4355（拒否の段の差） |
| 元が matview | 受理（`UPDATE 1`・`DELETE 1`） | `0A000` | (a) #4355 |
| 元が列別名つきビュー | 受理 | `0A000` | (a) #4333 |
| 元が部分クエリ（実表・内側が matview） | 受理 | `42601`（Parse の段） | (a) #4355 |
| 元が部分クエリ（内側が単純形ビュー） | 受理 | `42601`（Parse の段） | (a) #4333 |
| データ変更 CTE の主クエリがビュー（`DELETE`・`INSERT` の CTE。簡易） | 受理（行 `1・2・4`） | `42601` | (a) #4333 |
| データ変更 CTE の主クエリが実表（対照。簡易） | 受理 | `0A000` | (a) #4333 |

#### `MERGE`（`merge_after_ddl.scn`）

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| 対象・元とも実表（`UPDATE`・`INSERT`・`DELETE`）、元の表への `ADD COLUMN`、元が単純形・連鎖ビュー・実表の部分クエリ、Tx 内で作った表・ビューが元、対象が単純形ビュー（実表の元・`DELETE`）（簡易・(i)・(ii)） | 受理（`MERGE 3`・`MERGE 2`） | 同 | 一致 |
| 対象ビューの `WITH CHECK OPTION` 違反 | `44000` | 同 | 一致 |
| 元が matview | 受理（`MERGE 3`） | `0A000` | (a) #4355 |
| 元が部分クエリ（内側が単純形ビュー） | 受理 | `0A000` | (a) #4333 |
| 元が部分クエリ（内側が matview） | 受理 | `0A000` | (a) #4355 |
| 対象が単純形ビューで元が部分クエリ（実表） | 受理 | `0A000` | (a) #4355 |
| 対象・元がともにビュー | 受理 | `0A000` | (b) 意図的な差（#3978 の記録。`intentional:` 注記済み） |
| `DROP VIEW` した元・対象（簡易・(i)・Execute） | `42P01` | 同 | 一致 |
| 同上の (ii) の Describe(S) | 成功（`NODATA`） | `42P01` | (a) #4355 |
| 自動更新不可のビューが対象 | `55000`（Parse の段） | `55000`（簡易・(i)・Execute は一致。(ii) は Describe の段） | (a) #4355（拒否の段の差） |
| matview が対象 | `0A000`（Parse の段） | `0A000`（簡易・(i)・Execute は一致。(ii) は Describe の段） | (a) #4355（拒否の段の差） |

#### ビュー書き込み（`view_write_after_ddl.scn`）

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| 単純形ビューへの `INSERT`・`UPDATE`・`DELETE`（`RETURNING` を含む）。確定済み・基表への `ADD COLUMN` の後・同じ Tx で作った・列別名つき（簡易・(i)・(ii)） | 受理（値も一致） | 同 | 一致 |
| `CHECK OPTION` 違反の `INSERT`・`UPDATE`、範囲内の `INSERT` | `44000`・受理 | 同 | 一致 |
| `DROP VIEW` して同名で作り直した後の書き込み、基表を `CASCADE` で `DROP` した後の `INSERT`（`42P01`） | 同左 | 同 | 一致 |
| ビューが依存する基表の列の `DROP COLUMN`（`CASCADE` なし） | `2BP01`（依存による拒否。後続の文は `25P02`） | 同 | 一致 |
| 基表の列を `DROP COLUMN ... CASCADE` した後のビューへの `INSERT`・基表の読み取り | `ALTER TABLE` が成功し依存するビューも消える。`INSERT` は `42P01`、基表の読み取りは残る列で成功 | `ALTER TABLE` が `2BP01`（`CASCADE` を受理しない） | (a) #4355 |
| `DROP VIEW` の後の `INSERT`・`UPDATE`・`DELETE`（簡易・(i)・Execute） | `42P01` | 同 | 一致 |
| 同上の (ii) の Describe(S) | 成功（`PARAMS 23`・`NODATA`） | `42P01` | (a) #4333 |
| 自動更新不可のビューへの `INSERT`・`DELETE` | `55000`（Parse の段） | `55000`（簡易・(i)・Execute は一致。(ii) は Describe の段） | (a) #4355（拒否の段の差） |
| matview への `INSERT`・`DELETE` | `42809` | `42809`（簡易・(i)・Execute は一致。(ii) は Parse の段） | (a) #4355（拒否の段の差） |
| 基表を `RENAME` した後のビューへの `INSERT`（ビューが基表の改名に追随する）と新名の読み取り | `ALTER TABLE` が成功し `INSERT 0 1`、新名の `SELECT` に挿入した行が見える | `ALTER TABLE ... RENAME TO` が `0A000` | (a) #4355 |
| INSTEAD OF トリガつきビューへの `INSERT` | `CREATE TRIGGER` が成功しトリガが発火（ログ表に 1 行） | `CREATE TRIGGER ... INSTEAD OF` が `0A000`。トリガ無しのビューへ書き込まれ、ログ表は 0 行 | (a) #4355（`CREATE TRIGGER` の段の未対応。トリガ発火後の書き込みは未照合） |
| Bind の後に DDL を挟んだ portal の Execute | 成功（`INSERT 0 1`） | `0A000` | (b) 既知の意図的な差（#3822） |

#### DROP・RENAME・作り直し（`drop_rename_recreate_refs.scn`）

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| `DROP VIEW` の後の消したビューの読み取り（`42P01`）・基表の読み取り・同名の作り直し | 同左 | 同 | 一致 |
| `DROP SEQUENCE` の後の `nextval`（`42P01`）・それを DEFAULT に持たない表への `INSERT`・同名の SEQUENCE の作り直しと `nextval` | 同左 | 同 | 一致 |
| `DROP TYPE` の後の型名の参照・`CREATE TABLE` での使用、作り直した型での `CREATE TABLE` | 同左（拒否・受理とも） | 同 | 一致 |
| serial・IDENTITY の所有 SEQUENCE を道連れにする `DROP TABLE` の後の `nextval`、自動名の取り直し（`t_sid_seq`）後の `nextval`・`INSERT` の採番 | 同左 | 同 | 一致 |
| `RENAME TO`・`RENAME COLUMN` の後の新名・旧名の `SELECT`・`INSERT`（`42P01`・`42703` を含む）、`DROP CONSTRAINT` の後の違反する `INSERT`・ビューの読み取り、制約が残る表への違反（`23514`）、二重の `DROP CONSTRAINT`（`42704`） | 同左 | 同 | 一致 |
| 表から表・ビューからビューの作り直しの後の新旧の列の参照 | 同左 | 同 | 一致 |
| `DROP TABLE ... CASCADE`・`DROP VIEW ... CASCADE` の後の matview の `SELECT` | `42P01` | 同 | 一致 |
| 元の名前を経由した名前の参照（`42P01`）・消した名前への改名の後の旧名・既存の名前への改名（`42P07`） | 同左 | 同 | 一致 |
| `DROP VIEW`・`DROP SEQUENCE`・`RENAME TO`・`RENAME COLUMN` の後に、DDL の前に Parse した文の Describe(S)・Execute | Describe は `ParameterDescription` を返してから `42P01`・`42703`（`DROP SEQUENCE` の後の `nextval` も `42P01`） | `ParameterDescription` なしで `42P01`・`42703`。ただし `DROP SEQUENCE` の後の `nextval` は Describe が成功する。Execute は一致 | (a) #4355（Describe の応答の差） |
| `DROP SEQUENCE` の後の `currval` | `42P01` | `0A000` | (a) #4355 |
| `DROP TYPE` して同名で作り直した後の旧ラベルの参照（`'a'::mood`） | `22P02` | `42704` | (a) #4355 |
| `DROP TABLE ... CASCADE` の後の `REFRESH MATERIALIZED VIEW` | `42P01` | `0A000` | (a) #4355 |
| 種類違いの作り直し（ビューを消して同名の表、表を消して同名のビュー、SEQUENCE を消して同名の表）の後の参照 | 受理・受理・`42809` | `0A000` | (a) #4335 |
| 改名の入れ替え（a→tmp、b→a、tmp→b）・元の名前への戻し・消した名前への改名の後の新しい名前の `SELECT`・`INSERT`（簡易）と DDL の前に Parse した `SELECT`（(i)・(ii)） | 受理（行・列とも入れ替わる）、旧名の参照は `42703`・`42P01` | `0A000` | (a) #4335 |
| `RENAME TO` の後の CTAS（新名・旧名） | 新名は受理、旧名は `42P01` | どちらも `0A000` | (a) #4336 |
| 複数名の `DROP VIEW`（存在しない名前を含む） | `42P01`（存在する名前を含めて失敗） | `42601`（複数名の `DROP VIEW` が未対応） | (a) #4355 |

> **現状（#4335 で改めた）**: 「種類違いの作り直し」の行は PG17 と一致（受理・受理・`42809`。`postgres:17.11` で再実測。`42809` の形は PG17 だけが先に `RowDescription` を返す）。「改名の入れ替え等」の行は意図的な差（「#4335 の実装記録」）。

#### 埋め戻し（`add_column_backfill.scn`）

3 行ある表（`k` = 10・20・30）で、形ごとに表を作り直して流した。PG17 の値はすべて本実装と一致した（照合した 16 形に差なし）。

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| `ADD COLUMN gid int GENERATED ALWAYS AS IDENTITY`・`GENERATED BY DEFAULT AS IDENTITY`・`ADD COLUMN sid serial` の `COMMIT` の前後の既存行の値 | `1・2・3`（行順に埋め戻す） | 同 | 一致 |
| 続く `INSERT`（同じ Tx の中・`COMMIT` の後）の採番 | `4` | 同 | 一致 |
| `ROLLBACK` の後の列の参照 | `42703`（`k` だけの読み取りは成功） | 同 | 一致 |
| 埋め戻しの後の所有 SEQUENCE の `nextval`（`<表>_<列>_seq`） | `4` | 同 | 一致 |
| 同じ Tx で `ADD COLUMN` して `DROP COLUMN` した後の読み取り | 成功（`k` の 3 行） | 同 | 一致 |
| 空の表への `ADD COLUMN ... IDENTITY` の後の `INSERT` の採番 | `1・2` | 同 | 一致 |

## #3723 の実装記録（DDL 済みの Tx の拡張クエリの `COPY`。SQL-80 のポインタ。WIRE-17・WIRE-20・WIRE-21 は関連。親 #3696）

- **変更の要点**: 拡張クエリの `COPY` の入口 `EngineCore::arm_copy_target` が、DDL 済みの Tx でも portal の版を照合して受理する。#3550 は `check_post_ddl_copy(txn, true)` で一律 `0A000` にしていた。
- **ゲートの構成**（`arm_copy_target`。引数に Bind 時の準備済み文 `Option<&PreparedSql>` を足した。wire-server の `COPY` 分岐が `portal.prepared_snapshot` を渡す）:
  1. `txn_ddl::check_prepared_portal_after_ddl`: 通常の文の入口（`execute_prepared_in_txn_unscrubbed`）の判定を切り出した共有関数。版の食い違い（Bind の後の DDL・`ROLLBACK TO`・DDL の前の Bind）・束縛ロールの ACL 判定・SCHEMA 配下の関係を作った Tx（#3607）のどれかなら `0A000`。準備済み文を持たない portal は、DDL 済みの Tx では食い違い扱い（fail-closed）。文言は #3551 の 3 種のまま。
  2. `txn_ddl::check_post_ddl_copy`（`extended` 引数を撤去）: `guarded`・`schema_changed`・`removed`・`dropped` の Tx は簡易クエリと同じく拒否。
  3. 宛先の照合 `require_copy_target_current` を、DDL 済みの Tx では重ね見の区間の中で行う（Bind 時の記録と読み取り源をそろえるため）。
- **同じ宛先になる根拠**: DDL 済みの Tx の Execute は、Bind 時の記録（pin）を捨てて重ね見の下で元 SQL を再解決する（`begin_copy_in_txn_unscrubbed`。既存の挙動）。ゲートを通った portal では再解決の結果が Bind 時と同じになる。
  版が一致する（Bind の後にこの Tx の DDL・`ROLLBACK TO` が無い）・DDL 済みの Tx は writer を保持するため他の接続の確定でカタログが変わらない（#3743 の記録と同じ論拠）・`search_path` と一時カタログの世代は wire 側の `require_session_current` が照合済み。
  Bind の後に `search_path` の先順位へ同名の表を作ると、版の不一致（加えて SCHEMA 配下の作成の印）で `0A000` になり、別の表へ書かない。
- **残る拒否と受け皿**: `guarded` は #3713、`schema_changed`・SCHEMA 配下の関係の作成は #3700、`removed` は #3693、`dropped` は #3694、束縛ロールは #3696（ACL の対象の拡張クエリは#4343 で受理へ変えた（「#4343 の実装記録」）。「#3818 の実装記録」）。一時表の経路は #4341 で受理した（「#4341 の実装記録」）。
- **重ね見の区間の変異確認**: 区間を外しても、本リポのテストの形では結果が変わらなかった（宛先の再計算が非表の照会経路〔`probe_of`〕を通るため）。Bind 時の読み取り源と同じにそろえる多重防御として残す。
  版の食い違いの判定を外すと `0A000` の portal テスト（Bind 後の DDL・`ROLLBACK TO`・DDL 前の Bind・準備済み文なし）と #3551 の既存テストが落ちる。SCHEMA 配下の関係の判定を外すと同形のテストが落ちる。`check_post_ddl_copy` と束縛ロールの判定は `begin_copy_in_txn_unscrubbed`・Bind 段の判定と二重になっているため、入口単独の外しは観測されない。
- **テスト**: engine `sql3723_txn_extended_copy.rs`（簡易クエリとの一致の行列〔索引・列の追加・同じ Tx で作った表・一意索引の重複 × COMMIT・ROLLBACK〕・従来どおりの拒否・版の食い違う portal・同名の表の後作成・陽性対照・`search_path` 越しの宛先・他テナント）。
  wire `wire_sql3723_txn_extended_copy.rs`（応答の列の一致・`CopyFail`・拒否・名前付き portal の版の食い違い・他テナントの存在を漏らさない）。既存の拒否固定を受理へ更新: `sql3550_txn_explain_copy.rs`（wire）・`wire_sql3739_txn_trigger_copy.rs`（トリガの発火が簡易クエリと一致）。

## #3725 の実装記録（Tx 内の SCHEMA 配下の索引 DDL と、write txn での SCHEMA 再判定の共通化。SQL-80・TABLE-27・TASK-349 のポインタ。親 #3699。#3607 の続き）

- 受理する形: SCHEMA 配下の表（修飾名、または `search_path` で解決された未修飾名）への `CREATE [UNIQUE] INDEX [IF NOT EXISTS]` と、SCHEMA 配下の索引の `DROP INDEX [IF EXISTS]`。表・索引ともにこれまで `0A000`（`schema_scoped_ddl_unsupported`）だった。DROP TABLE（Issue #3746 で受理）・ALTER TABLE・VIEW・SEQUENCE・DROP TYPE・SET SCHEMA は #3699 の後続の子の範囲で、従来の `0A000` のまま。
- 判定順: DDL 権限（`42501`）→ writer の取得 → 共通再判定（SCHEMA の生存 → USAGE）→ 名前衝突の判定 → DDL 印 → 本体。再判定の失敗は印の前に返るため、`ROLLBACK TO` で戻れる。
- 共通関数: `EngineCore::recheck_schema_target_in_write_txn`（`core/txn_ddl.rs`）。要求は `SchemaTargetRecheck`（CREATE ビットを要るか、不在の写像）。`recheck_schema_creation_in_write_txn`（`CREATE TABLE`・`CREATE TYPE`）は USAGE と CREATE、不在は表作成の写像を渡す薄い包みにして挙動を変えない。索引 DDL は USAGE のみ、不在は `42P01`（CREATE）または `42704`・`IF EXISTS` なら no-op（DROP）。所有者ゲートは持たない（autocommit の索引 DDL も DDL 権限だけを要求し、足すと権限を縮める）。ACL は自テナントの行だけを引く。
- 名前解決の修正（P0）: 従来 `DropIndex` の腕の `0A000` が隠していた穴を塞いだ。`with_search_path_lookup_src` の存在判定が索引名を確定済みカタログで引くと、同じ Tx で作った `s.i` を飛ばして `public.i` を消す（`search_path = s, public`）、逆順では同じ Tx で作った `public.i` を飛ばして確定済みの `s.i` を消す。DDL 済みの Tx（重ね見が張られた区間）では、索引名の存在を write txn への点照会（`txn_overlay::overlay_index`。`NonTableProbe::index_presence`）で決める。窓口が無いまま重ね見が張られた経路は固定文言の `0A000`（fail-closed。関係・SEQUENCE と同じ）。
- 印: SCHEMA 配下の `CREATE INDEX` の成功は `schema_relations_created` を立て（拡張クエリの Bind の再解決の穴を塞ぐ。`IF NOT EXISTS` の no-op は対象外）、SCHEMA 配下の `DROP INDEX` の成功は `removed` に倒して後続の非 DDL 文を閉じる（後続文の受理の拡大は #3693・#3700 の範囲）。public の `DROP INDEX` は従来どおり `dropped`。
- 一意索引の既存行の検査: SCHEMA 配下の表のキーはテナント固有の SCHEMA ID を含み、解決器は自テナントでしか ID を引かないため、他テナントの行は対象に入らない。`23505` の文言は固定（値・テナント・件数・内部キーを含まない）。
- REVOKE の結合テストの限界: DDL 権限のあるセッションは所有者相当で SCHEMA の ACL を引かないため、同じ Tx の REVOKE の後に索引 DDL が `42501` になることは SQL 経由で観測できない（#3609 と同じ既知の穴）。束縛ロールを持つ非所有者のセッションと、REVOKE・GRANT を積んだ write txn を共通関数へ直接渡す単体テストで固定した（`core/txn_ddl/schema_recheck_tests.rs`）。 REVOKE の後の DDL は、DDL 権限が所有者相当のため引き続き SQL 経由では観測できない。名前解決（SELECT・DML・EXPLAIN・COPY）の側は #4041 で、所有者以外の REVOKE により固定した。
- テスト: `crates/engine/tests/sql_t40_up/sql3725_txn_schema_index.rs`（matrix・名前解決の両方向・一意索引・`IF [NOT] EXISTS`・印・SCHEMA の消失・再オープン・3 テナントの有る世界と無い世界の差分・他テナントの SCHEMA 参照が不在と同一）、`core/txn_ddl/schema_recheck_tests.rs`、`crates/wire-server/tests/wire_proto/sql80_txn_table_ddl.rs`（psql 形）。`sql80_txn_schema_table.rs` の拒否の固定から `CREATE INDEX` を外し、受理の検査へ移した。変異確認として、索引名の存在判定を確定済みカタログへ戻すと名前解決の 2 テストが失敗することを確かめた。
- 残る拒否と受け皿: SCHEMA 配下のほかの DDL は #3699 の後続の子。後続文の受理の拡大は #3693・#3700。
- 入口別・主体別・同じ Tx の `REVOKE` の後の観測の固定は「#4029 の実装記録」。

## #3717 の実装記録（DDL 済みの Tx の 4 形の Describe の拒否。SQL-80 のポインタ。親 #3697）

- **原則**: `MERGE`・`UPDATE ... FROM`・`DELETE ... USING`・データ変更 CTE（`RETURNING` の有無を問わない。簡易クエリの受理は #3967）の Describe を、DDL 済みの Tx では Execute と同じ判定関数（`check_post_ddl_statement`）で拒否する。SQLSTATE（`0A000`）と固定文言を共有し、判定を 2 か所に持たない。受理の範囲は広げない（受理は #3691）。
- **ゲート**: `txn_ddl::check_post_ddl_describe`（4 形に限り Execute の判定へ委ねる。他の形・DDL 済みでない Tx・autocommit は従来どおり）。置く位置は 3 か所で、いずれも名前解決の後・列の導出と権限の再検査の前（簡易クエリの Parse → 許可リストと同じ順）。
  - `describe_parsed_in_txn_unscrubbed`（Bind 側の Describe と Describe(S) の使い回し）: `coarse_temp_gate` の直後。
  - `describe_prepared_in_txn_observed`（Describe(S)）: `check_prepared_for_session` の直後。
  - `refresh_prepared_src_view`（版が古い文の再 Parse の直後・列の導出の前。引数 `describe_gate`）: 4 形が束縛エラー（`42703` 等）や基準列の不一致に化けず、簡易クエリと同じ `0A000` になる。Tx 外の呼び出し元は `None` を渡す。
- **各段の結果**（4 形・DDL 済みの Tx）: Parse は従来どおり成功（基準列は `.ok()` で保存。利用者からは観測できない）→ Describe(S)・Bind は `0A000`（wire では ErrorResponse の後 Sync で `ReadyForQuery` `E`）→ Execute を engine から直接呼んでも `0A000`。
- **一時表の経路**: 包みは `peel_session_route` で外して判定する。拡張クエリの Execute は一時表の経路だと版の不一致の文言になる既存の差があるが、SQLSTATE の `0A000` は一致する。
- **#3691 への申し送り（消化済み）**: 許可リストが 4 形を受理すると `check_post_ddl_describe` は `Ok` を返し、列の導出は呼び出し側に戻る。`UPDATE ... FROM`・`DELETE ... USING` は重ね見での導出（#3827・#3828）、`MERGE` は共有 write txn からの束縛（#3829）、データ変更 CTE は共有 write txn からの導出（#3969）へ置き換えた。
- **#3978 で整理済み**: 本節の #3691 を受け皿とする記述（コード内の注記・コメントを含む）は #3978 で解消した。参照先は「#3978 の整理記録」。
- **テナント境界**: 返す文言は固定で、名前・存在・テナントを含まない。他テナントが作った表を対象にしても簡易クエリ・拡張クエリで同じ文言（`sql3717` のテスト）。
- **テスト**: `crates/engine/tests/sql_t40_up/sql3717_txn_describe_rejected_forms.rs`（DDL 5 種 × 8 文の行列で簡易クエリの Execute と各入口を比較・DDL の前に Parse した文・`$n` つき・DDL なしの対照・同じ Tx で足した列や作った表を使う形 12 種・Parse が失敗する行の SQLSTATE と文言の一致・存在しない表・他テナントの行を入れたうえでのテナント）と `crates/wire-server/tests/wire_proto/sql3717_txn_describe_rejected_forms.rs`（実ソケット）。
- **ゲート位置の確認**: 同じ Tx で足した列・作った表を参照する形でも、簡易クエリの Execute と拡張クエリの全入口は `(0A000, 固定文言)` で一致した。束縛の前へゲートを移す必要はなく、src は変えていない。
- **対象外**: `LockingSelect`・ビュー経由の DML・`DO` など他の形の Describe と Execute の食い違い（受け皿 #3533・#3691）。PostgreSQL 17 の実機での照合は #3698。

## #3724 の実装記録（束縛ロールが同じ Tx で作った表へ触れる経路の現状固定。SQL-80 のポインタ。親 #3696）

実装は変えず、主体・経路・操作の組を実測して絶対値でテストへ固定した（`crates/engine/tests/sql_t40_up/sql3724_bound_role_same_txn_table.rs`）。
見立てと違う結果が停止条件（ACL の対象が同じ Tx の表に成功で触れる、運用者権限つきの束縛ロールの簡易クエリが拒否される、
拡張クエリの束縛ロールが受理される、文言にテナント・表名・件数が混ざる）に当たれば作業を止める計画で、いずれにも当たらなかった。

- **測る形は 2 つ**。(1) 自分で DDL を積む形: 1 セッションが `BEGIN` → `CREATE TABLE` → 後続文（実接続で起こりうる唯一の形）。
  `SET ROLE` は `BEGIN` の前に流した。(2) セッションを分けた形: 所有者が同じ `SessionTransaction` へ表を積み、主体が後続文を流す
  （1 接続 1 主体の実接続では起こらない、テスト上の形。`sql3738`・`sql3743` と同じ手本）。
- **判定の根拠**: 表の DDL の可否は運用者権限だけで決まり、運用者権限が効いている主体は所有者相当（`owner_equivalent`）で ACL を引かない。
  よって ACL の対象は自分で DDL を積めず、DDL 済みの Tx に自分では到達しない。
- **実測（自分で DDL を積む形。後続は `INSERT`・`UPDATE`・`DELETE`・`TRUNCATE`・`SELECT`）**

  | 主体 | 簡易クエリ | 拡張クエリ |
  | ---- | ---------- | ---------- |
  | 未束縛の運用者 | 全段 ok（`UPDATE 1`・`DELETE 1`・`SELECT 1`）・`InTransaction` | 同じ |
  | 運用者権限つきの束縛ロール | 同じ。基準（表を確定させた世界）と一致 | 作成は ok。行の投入以降は固定文言の `0A000`（Tx は `InTransaction`）。基準は受理なので基準より厳しい側 |
  | 初期ロールの全権限＋運用者権限 | 運用者権限つきの束縛ロールと同じ | 同じ（`0A000`） |
  | 初期ロールの全権限（DDL 権限なし。`SET ROLE` の後を含む） | 作成で `42501`・Tx は `Failed`・後続は `25P02` | 作成で `42501`・Tx は `Failed`・後続は `42P01`（表は作られていない） |
  | ACL の対象（DDL 権限なし） | 同じ | 同じ |

  `SET ROLE rb` を前置すると、どの束縛ロールも ACL の対象の行と同じになる（改訂: 運用者権限は当時 `SET ROLE` で外れなかったが、#4676 で、
  切り替えている間は外れるようにした）。
  DDL の後の `SET ROLE` は、所有者相当の主体でも固定文言の `0A000`（Tx は `Failed`。受け皿 #3533。`SET ROLE` の後続文は #3696 の範囲外なので、
  この拒否の注記は `tracked: #3533`）。
- **実測（セッションを分けた形）**: 運用者相当の主体（初期ロールの全権限を含む）は簡易クエリで全段 ok、拡張クエリは束縛ロールで固定文言の `0A000`。
  付与の無い ACL の対象は、簡易・拡張とも `42P01`（同じ Tx の表は確定済みのカタログに無い。簡易は `Failed`、拡張は Tx を保つ）。
  **当初の想定（`42501`）との差**: 表が見えないので「権限が無い」ではなく「表が無い」になる。成功する経路は無く、fail-closed のまま。
  基準（確定済みの表）は存在する表への `42501`（`committed_table_without_grant_is_denied_for_acl_subject`）で、
  同じ Tx の未確定の表は存在を示さない側に倒れる。越境の存在オラクルにはならない（自テナント内の、別セッションが積んだ未確定の表の話）。
  同じ Tx で `GRANT` を積んだ後の後続文は guarded の `0A000`（既存の `sql3738`・`sql3737` 系が固定済みの契約。本 Issue では重複させない）。
- **PR #3594 の対象外 7 との関係**: 対象外 7 の「運用者権限のセッションだけが表を作れ、ACL 照会の対象外なので DML は成功する」は、
  自分で DDL を積む形の簡易クエリにあたり、実測と一致する。旧想定（ACL の対象が同じ Tx の表へ触れる場合の `42501`）は
  セッションを分けた形でしか起こらない。対象にした形が違い、矛盾しない。
- **残る拒否と受け皿**: 拡張クエリの ACL の対象（`0A000`）は #3533 の残件（「#3818 の実装記録」。運用者権限つきの束縛ロールは #3744 で受理）。DDL の後の `SET ROLE` は #3533。
  `sql3551_txn_extended_after_ddl.rs` の `bound_role_extended_statement_after_ddl_is_rejected` の注記を `tracked: #3533` から `tracked: #3696` に付け替えた（本体は変えない）。
- **PG17 との照合**: 未実施（受け皿 #3698）。
- **テスト**: `sql3724_bound_role_same_txn_table.rs`（5 本。自分で積む形の運用者相当・DDL 権限なし、セッションを分けた形、基準の ACL の対象、DDL の後の `SET ROLE`）。

## #3726 の実装記録（Tx の SCHEMA の DDL の印を「追加のみ」と「削除・改名」に分ける。SQL-80 のポインタ。親 #3700）

- **目的**: #3748（空の SCHEMA を足しただけの Tx の SELECT・DML 等を受理）と #3749（`CREATE SCHEMA` 直後の `CREATE TABLE`・`CREATE TYPE`）の前段。
  「空の SCHEMA を足しただけ」と「名前が消える・変わる、または SCHEMA 配下に関係を作る」Tx を区別できるようにする。**受理・拒否の範囲は変えない**
- **印**（`TxnDdlState`。どちらも単調に立ち、`WriteMarks`・`DdlMarkSnapshot` に入れず `ROLLBACK TO` でも戻さない）:
  - `schema_added`: 要素なしの `CREATE SCHEMA` で SCHEMA を新しく作った。
  - `schema_reshaped`: `DROP SCHEMA`・`ALTER SCHEMA ... RENAME TO`・要素つきの `CREATE SCHEMA`。
- **要素つき作成を厳格側に入れる理由**: SCHEMA の追加でもあるが、配下の関係・ビュー・SEQUENCE を作るので「空の SCHEMA」ではない。#3748 は空であることを前提に緩めるため、
  誤って緩めない向きに倒した。
- **`schema_changed` の呼称**: 他の節の `schema_changed` は、2 つの印の和（`SessionTransaction::ddl_schema_changed()`）を指す総称として残す。
- **印を立てる箇所**（条件・位置は変えていない。本体成功後・no-op と `MatviewBlocked` では立てない）:

  | 箇所 | 文 | 印 |
  | ---- | -- | -- |
  | `txn_ddl_objects.rs` の `CreateSchema` | `CREATE SCHEMA s`（`created` のときだけ） | `schema_added` |
  | `schema_elements.rs` の `execute_create_schema_with_elements_in_txn` | `CREATE SCHEMA s CREATE ...` | `schema_reshaped` |
  | `txn_ddl_objects.rs` の `DropSchema`（`Dropped` のときだけ） | `DROP SCHEMA` | `schema_reshaped` |
  | `txn_ddl_objects.rs` の `AlterSchema` | `ALTER SCHEMA ... RENAME TO` | `schema_reshaped` |

- **印を読む箇所**（本 Issue ではすべて和を見る。後続で変わる見込みを併記）:

  | # | 読み手 | 用途 | 見る印 | 後続 |
  | - | ------ | ---- | ------ | ---- |
  | R1 | `txn_ddl.rs` `check_post_ddl_statement` | 簡易クエリ・照合済み準備文の許可リストの早期拒否 | 和 | #3748 で追加のみのとき SELECT・DML・EXPLAIN 等を開く |
  | R2 | `txn_ddl.rs` `check_post_ddl_copy` | `COPY` 開始の可否 | 和 | #3748 |
  | R3 | `txn_ddl.rs` `check_extended_execute_after_ddl` | 拡張クエリの版が無い・食い違う文の安全弁 | 和 | #3748 |
  | R4 | `core.rs` `insert_select_writer` | `INSERT ... SELECT` の Describe・Bind を write txn から読むか | 和 | #3748 |
  | R5 | `core.rs` `writer_path_src` | 拡張クエリの未修飾名の解決元に write txn を使うか | 和 | #3749 |
  | R6 | `core.rs` `execute_sql_in_txn_unscrubbed` の `path_src` の選択 | 簡易クエリの同上 | 和 | #3749 |

- **`ROLLBACK TO` で戻さない理由**: 取り消した SCHEMA の DDL の後に古いカタログで後続文を通す fail-open になりうる。戻さない側に倒すと、後続文の拒否が増えるだけ。
- **整理しなかったもの**: `check_post_ddl_statement`・`check_extended_execute_after_ddl` の早期拒否の後にある冗長な `!schema_changed` の腕は、#3748 で印ごとの判定に組み替えるときに扱う。
- **固定したテスト**: `sql3726_txn_schema_marks.rs`（3 パターン × 3 種の形。savepoint を DDL の前後に置く形・積み直す形で、`ROLLBACK TO` の後も固定文言の `0A000` が残ること。対照・Tx をまたがないこと）と、
  `transaction.rs` の単体テスト（`schema_marks_survive_rollback_to` ほか）。要素つき作成を `schema_added` に分類しても和を見る限り観測できないため、分類そのものは単体では固定していない（#3748 が緩める際に固定する）。

## #3744 の実装記録（運用者権限つきの束縛ロールの拡張クエリを DDL 済みの Tx で受理する。SQL-80 のポインタ。親 #3696）

- **変更**: DDL 済みの Tx の拡張クエリを拒否する条件を、`object_privileges_enforced()`（現在ロールが束縛済み）から `Principal::needs_acl_lookup()`（束縛済みで所有者相当でない）へ狭めた。判定は `txn_ddl.rs` の `extended_after_ddl_needs_acl` 1 か所に寄せ、各段で現在のセッションから導く（Parse と Execute の間の `SET ROLE` を反映する）。呼び出し元（Parse・Bind・Describe(S)・Execute・`COPY` の portal）は共通ゲート `check_extended_enforced_after_ddl` を呼ぶだけで、判定を複製していない。
- **主体の分類**（`txn_ddl.rs` の単体テスト `needs_acl_tests` で固定）:

  | 主体 | 拡張クエリ（DDL 済みの Tx） |
  | ---- | -------------------------- |
  | 未束縛（運用者権限の有無を問わない） | 受理 |
  | 運用者権限つきの束縛ロール（`SET ROLE` の後も） | 受理 |
  | 初期ロールの全権限（現在ロール = セッションのロール） | 受理 |
  | 初期ロールの全権限で `SET ROLE` の後 | 拒否（`0A000`。#3533 の残件。「#3818 の実装記録」） |
  | ACL の対象 | 拒否（`0A000`。#3533 の残件。「#3818 の実装記録」） |
  | 現在ロール ID が 0 | 拒否（fail-closed） |

- **監査表（`object_privileges_enforced()` の読み手。DDL 済みの Tx の拡張クエリで、所有者相当の主体が新たに通る経路）**:
  共通の根拠は 2 つ。(1) 権限ゲートは `Principal::needs_acl_lookup()`（束縛済みで所有者相当でない）が偽なら ACL を引かずに結果を決める
  （`require_read_privileges`・`require_read_privileges_resolved`・`copy.rs` の `require_copy_privileges` は冒頭で早期 return し、
  `recheck_prepared_schema_usage_snap` は `acl_checked_principal` が `None` で早期 return する）。(2) DDL 済みの Tx は write txn を保持する。
  これは redb の write txn の排他（single-writer）による。別セッションの DDL・GRANT・REVOKE・`ALTER ROLE` は writer 待ちで確定できず、
  確定済みカタログは Tx の間動かない（観測は下の「Parse と Execute の間の割り込み」）。

  | 箇所 | 入口 | 主体 | 読み取り元 | 所有者相当で通ってよい根拠 |
  | ---- | ---- | ---- | ---------- | -------------------------- |
  | `core.rs` Parse の `gate_tokens`（`require_read_privileges`） | Parse | 所有者相当 | 読まない | `!needs_acl_lookup` で早期 return。`Some(0)` の拒否だけがここで決まる |
  | `core.rs` Describe(S) の `extra`（`reads_begin && enforced` で最新の確定済みを開く） | Describe(S) | 所有者相当 | 開くが判定に使わない | `reads_begin` は writer 取得前の Tx だけ（DDL 済みでは偽）。開いても `acl_checked_principal` が `None` の再検査は ACL を引かない |
  | `temp_route.rs` 永続 hit の `require_read_privileges` | Parse | 所有者相当 | 読まない | 同上（`!needs_acl_lookup`） |
  | `temp_route.rs` `require_prepared_read_privileges_acl`（`require_copy_privileges` を含む） | Parse・Bind・Describe | 所有者相当 | 読まない | `!needs_acl_lookup` で早期 return |
  | `temp_route.rs` `recheck_prepared_read_privileges_in_txn` の `latest` | Execute 前 | 所有者相当 | 最新の確定済み（開くが判定に使わない） | 開いた先の USAGE・表権限の再検査が ACL を引かない。DDL 済みの Tx では確定済みが動かない |
  | `temp_route.rs` Bind の `latest` | Bind | 所有者相当 | 最新の確定済み（同上） | 同上 |
  | `temp_route.rs` `prepared_relation_identity_in_txn`・`check_prepared_relation_identity` | Bind 前後・Execute 前 | 束縛済みの所有者相当 | 確定済みカタログ | Bind 前後と Execute 前で同じ読み取り元を引くので一致する。確定済みが Tx の間動かないのは single-writer による。同じ Tx で作った表は `Missing` として材料に入るだけでエラーにならない。Bind の後に DDL が入った portal は Tx の版の照合が先に拒否する |
  | wire-server `extended_query.rs` `needs_session_revalidation` | Parse | 所有者相当 | 読まない | 検証のやり直しを選ぶ分岐。検査が増える側に倒れるだけで、判定は engine の関数が行う |
  | wire-server `extended_query.rs` Bind の再検証の分岐 | Bind | 所有者相当 | 読まない | 同上（世代つきの包みを作って engine の再検査へ渡す） |
  | wire-server `extended_query.rs` Execute 前の再検査 | Execute | 所有者相当 | 上の engine 関数を呼ぶだけ | `check_prepared_relation_identity`・`recheck_prepared_read_privileges_in_txn` を呼ぶ。上の行と同じ |

  対象外: `core.rs` の `execute_bound_delete_in_session` は NoSQL（HTTP）の単一行 DELETE で、Tx を引数に取らない autocommit の経路。
  DDL 済みの Tx の拡張クエリからは到達しないので、本 Issue の変更の影響を受けない（確定済みの表を `read_txn_with_schema` で引くだけ）。

- **実測**（`sql3744_owner_equivalent_extended_after_ddl.rs`・`wire_sql3744_owner_equivalent_extended_after_ddl.rs`）: 運用者権限つきの束縛ロール・初期ロールの全権限＋運用者権限で、同じ Tx で作った表・追加した列への INSERT・UPDATE・DELETE・TRUNCATE・SELECT が、拡張クエリの 4 段（wire と同じ順）・再 Bind・簡易クエリ・基準（同じ DDL を autocommit で確定させた世界）で一致する。DROP した表は `42P01`。誤拒否（`42P01`・同一性の不一致・陳腐化）は出なかったため、`prepared_relation_identity_in_txn` は変えていない。
- **残る拒否**: Bind の後に DDL・`ROLLBACK TO` が入った portal（`the portal was bound before DDL ...; bind it again`。失敗した Execute は Tx を `Failed` にする。Bind し直せば受理。意図的な差。「#3822 の実装記録」）、guarded・`schema_changed`・`removed`・SCHEMA 配下の関係を作った Tx、ACL の対象。固定文言で、対象の名前・存在・件数を含まない。
- **越境・可視性（固定した範囲）**: alice・bob・carol の 3 テナントで次を絶対値で固定した（`sql3744_owner_equivalent_extended_after_ddl.rs`）。
  - 書き込み: 同じキー `n = 1` を 3 人が共有の公開表に持つ配置で、alice の拡張クエリ・簡易クエリの UPDATE・DELETE・TRUNCATE（自分の行・他テナントのキー）が流れても、bob・carol の行は COMMIT の後に行全体で不変。alice の SELECT は自分の行だけを返す。SQL の INSERT が作る行は private だけなので、private・public の公開範囲を分けた行の配置は NoSQL 経路の範囲で、本節では固定していない。
  - SCHEMA の同名の表: alice・bob が同名の SCHEMA・表 `sc.x` を別の値で持ち、各自が自分の値だけを読む。carol（持たない）は、誰も持たない世界と同じ `3F000`・文言（`schema does not exist: sc`）。
  - 他テナントの SCHEMA を指す文: bob・carol が `bs.t` を持つ世界の alice の応答は、誰も持たない世界・基準（DDL を先に確定させた世界）・簡易クエリと `3F000: schema does not exist: bs` に完全一致する（wire 層の `\bind` 形も同じ値）。
  - 未コミットの可視性: Tx で作った表・追加した列・挿入した行は、同じテナントの別セッション・bob・carol のどれからも見えない（`42P01: undefined table: tb`・`42703: column does not exist: k`）。COMMIT の後は alice の別セッションにだけ行が見え、bob・carol には表の定義だけが見えて行は見えない（wire 層も同じ）。
  - ACL の対象の残る拒否: Parse・Describe(S)・Bind・Describe(P)・Execute の各段と SELECT・INSERT・UPDATE・COPY の形を表駆動で固定した。ACL を通る主体（付与済み）の拒否は固定文言の `0A000`（対象の名前を含まない）で、付与済みと付与なしで後段の文言は一致する。Parse は ACL → 解決の順なので、付与なしは `42501`・存在しないは `42P01` で、DDL を積まない Tx と同じ（DDL 済みの Tx が判定を変えない）。この差は主体自身の権限による既存の挙動で、他テナントの情報ではない。Describe(P) は Bind が作った portal の列情報を返すだけの段で拒否しない（関門は Parse・Bind・Execute）。
- **Parse と Execute の間の割り込み**（`tests/sql3744_acl_change_between_parse_and_execute.rs`。待機上限の経過に依存するので束ねず単独のバイナリ）: DDL 済みの Tx が write txn を保持する間、別セッションの `REVOKE`・`ALTER ROLE` は待機上限の後に `55P03`（`write lock not available: timed out waiting for writer`）で拒否され、所有者相当の拡張クエリは簡易クエリと同じ結果を返す。Tx を閉じた後は確定できる。writer を取る前（DDL の前）に別セッションの REVOKE が確定した場合は、ACL の対象の古い準備済み文は DDL の後に固定文言の `0A000` で通らず、所有者相当の古い準備済み文は ACL を引かないので簡易クエリと同じ結果になる。運用者権限は現在のセッションの属性で、`ALTER ROLE` では外れない。
- **巻き戻し**: COMMIT、ROLLBACK、DDL の前・後の SAVEPOINT への `ROLLBACK TO`（後の場合は追加した列と行だけが消え `42703` になる）、戻した後の積み直しを、Tx の中と Tx の後の autocommit（絶対値）で固定した。
- **既存の拒否固定の更新**: 所有者相当の主体のセルを受理（基準と一致）へ書き換え、ACL の対象の拒否は `tracked: #3713` に付け替えた（#3818 で `sql3551`・`sql3723`・`sql3744_owner_equivalent_extended_after_ddl` の 3 本は `intentional:` へ切り替えた）（`sql3551`・`sql3723`・`sql3724`・`sql3737_*`・`sql3738_roles_matrix`・`sql3740_drop_constraint_boundaries`・`sql3741_txn_auto_name_matrix`・`sql3743_roles`）。#3724 の節の「受理への書き換えは #3744」は本節で完了した。
- **受け皿**: ACL の対象は#4343 で受理へ変えた（「#4343 の実装記録」）（#3533 の残件。「#3818 の実装記録」）、一時表の経路は #4341 で受理した（「#4341 の実装記録」）、再 Parse の入力を持たない文は意図的な拒否（「#3817 の実装記録」の (3)）、portal の再計画は #3697、DDL の後の `SET ROLE` は #3533。PostgreSQL 17 実機との照合は #3698。

## #3745 の実装記録（`ALTER COLUMN TYPE` で `$n` の推論型が変わる文と、列が消えた INSERT・UPDATE の現状固定。SQL-80 のポインタ。親 #3697）

production コードの変更なし。DDL 済みの Tx の拡張クエリ（V7）で、列の型が変わった・列が消えた文が、別の型として黙って通る経路も行を書く経路も持たないことを、段・SQLSTATE・文言・Tx の状態・行の有無の絶対値で固定した。再計画して通す実装は #3697 が担う。

- **段と Tx の状態**: engine で Tx を `Failed` にするのは Execute の失敗だけで、Parse・Bind・Describe の拒否では `InTransaction` のまま。wire-server は拡張クエリのエラーの後に Sync で `Failed` に落とし、ReadyForQuery は `E` になる。engine の観測と wire の観測を 2 層で固定した（`sql3745_txn_param_type_change.rs`）。
- **段ごとの現状**（Describe(S)・Bind はどちらも再 Parse の照合を受け、同じ拒否になる。Execute へは進まず、行は書かれない。同じ文の簡易クエリと、再 Parse・再 Bind の対照は新しい型で通る）。

| 形 | 宣言 | Describe(S)・Bind | Execute | PG17 |
| -- | ---- | ----------------- | ------- | ---- |
| INTEGER→BIGINT の INSERT・UPDATE・WHERE・ON CONFLICT（`col + $n`） | なし・旧型 | 固定文言の `0A000` | 進まない | 再計画して受理（INSERT・UPDATE・WHERE。#3698 の系統 3 と #3815 の `param_type_change`）。`ON CONFLICT` は #3815 の表を参照 |
| TEXT→BIGINT の INSERT・UPDATE・WHERE | なし | 固定文言の `0A000`（#3745 の時点。#3824 で INSERT・UPDATE は `42804`、WHERE は `42883` へ） | 進まない | INSERT・UPDATE は `42804`、WHERE は `42883`（#3815） |
| TEXT→BIGINT の INSERT・UPDATE・WHERE | `Text` 宣言 | 型の食い違いの `42804`（INSERT・UPDATE）・`42883`（WHERE）。文言に名前を含まない | 進まない | 同じ SQLSTATE（#3815。宣言なしの PG17 の引数 OID が宣言型と一致） |
| BIGINT→TEXT の INSERT・UPDATE | なし・旧型 | 固定文言の `0A000` | 進まない | 受理（代入キャスト。#3815） |
| BIGINT→TEXT の WHERE | `Int8` 宣言 | `42883`（`text and bigint`） | 進まない | 同じ SQLSTATE `42883`（#3815） |
| BIGINT→TEXT の ON CONFLICT（`col + $n`） | なし・旧型 | `42883`（`+` が使えない列型） | 進まない | 修飾ありは `42883`、修飾なしは Parse が `42702`（#3815） |
| 結果列の型が変わる `SELECT`・`SELECT *`・`RETURNING` | なし | 固定文言の `0A000` | 進まない | `0A000`（Bind・Execute）。Describe は引数 OID の後に `0A000`（#3815 の `result_column_type`） |
| 型の変わらない列だけを読む文 | なし | 受理 | 実行される | 受理（一致。#3815） |
| 消えた列（`DROP COLUMN`・列を足した後の `ROLLBACK TO`）を指す INSERT・UPDATE | なし・`Text` 宣言 | 固定文言の `0A000`（#3745 の時点。#3824 で固定文言の `42703` へ） | 進まない | Bind で `42703`（`DROP COLUMN`・`ROLLBACK TO` とも。#3698 の系統 3 と #3815） |
| 同名の列を BIGINT で足し直した INSERT・UPDATE | なし | 固定文言の `0A000`（#3745 の時点。#3824 で `42804` へ） | 進まない | `42804`（#3815） |
| 同上 | `Text` 宣言 | `42804` | 進まない | 同じ SQLSTATE `42804`（#3815） |
| COMMIT の後の autocommit（版が `None`）で、DDL より前に Parse した INSERT | なし・旧型 | 受理 | INTEGER→BIGINT は受理されて行を書く。BIGINT→TEXT は `22000`、TEXT→BIGINT は `22P02`、列の削除は `42703`。いずれも行を書かない | INTEGER→BIGINT は受理（一致）。BIGINT→TEXT は受理（本実装は `22000`）、TEXT→BIGINT は Bind で `42804`（本実装は Execute で `22P02`）、列の削除は Bind で `42703`。表は #3815 の `autocommit_after_commit` |

- **COMMIT の後の拡幅の受理**: 列が INTEGER から BIGINT へ拡がる INSERT だけは、COMMIT の後の autocommit で古い公告型のまま Execute が受理し、行を書く。既存の挙動を固定したもので、意図的な差としては記録しない（PG17 の再計画・暗黙の型変換と同じ結果になる見込み）。この形以外に、別の型として受理される経路や行を書く経路は観測されなかった。
- **`$n` を置けない位置**: `RETURNING` 句の式の `$n`、TEXT 列への `ON CONFLICT ... SET col = col + $n` は Parse の段（ALTER の前）で `42601`・`42883` になる。ALTER の後の再 Parse の照合には届かない。
- **巻き戻し**: DDL より前の SAVEPOINT への `ROLLBACK TO` は列型が戻り、Parse 時の型で通る。DDL より後の SAVEPOINT への `ROLLBACK TO`・戻した後の積み直しは拒否のまま。ROLLBACK の後の autocommit は ALTER が取り消されているので受理され、行を書く。Execute の失敗（重複キー）は Tx を `Failed` にし、`ROLLBACK TO` で戻した Tx に行・列の型の部分適用が残らない。
- **テナント境界**: alice の文は bob・carol の同じキーの行を読み書きしない。他テナントの SCHEMA `s` を指す文は、誰も `s` を持たない世界と同じ `3F000` と文言になる。bob・carol の行・SCHEMA の有無で alice の観測（段・文言・状態・行）は変わらない。
- **拒否の文言**: 再 Parse の照合の拒否は固定文言で、表名・列名・SCHEMA 名・値・件数を含まない。対象の有無で文言は変わらない（`to_string()` の完全一致で固定）。
- **固定したテスト**: engine は `sql3745_param_type_matrix.rs`（位置 × 型 × 宣言の 30 セル）・`sql3745_scenarios.rs`（結果列・消えた列・COMMIT の後の autocommit・巻き戻し・`Failed` の後の `ROLLBACK TO`）・`sql3745_tenants.rs`、共有部品は `sql3745_common.rs`。wire-server は `sql3745_txn_param_type_change.rs`。`sql3551_txn_extended_after_ddl.rs` の 2 テストの注記は `tracked: #3697` へ付け替えた。
- **PG17 との照合**: 上の表の形は #3815 で PG17 の実機と照合した（「PG17 との差」節の「後続の記録（#3815）」。期待値の正本はその表）。残る未照合の形は、`RETURNING` 句の `$n`（本実装は Parse で `42601`。受け皿 #3697）と、ENUM を列型にする `ALTER COLUMN TYPE`（#3714 で受理済み。PG17 との照合は未実施）。

## #3718 の実装記録（DDL 済みの Tx の `UPDATE ... FROM`。実表・簡易クエリのみ。SQL-80 のポインタ。親 #3691）

- **原則**: 対象表も FROM 側もすべて実表の `UPDATE ... FROM` を、DDL 済みの Tx の簡易クエリ（複数文メッセージの暗黙 Tx を含む）で受理する。結果・コマンドタグ・SQLSTATE・文言・事後の状態は、同じ DDL を自動コミットで先に確定させた世界の、DDL なしの Tx（オラクル）と一致する。
- **読み取り元の切り替え**: 束縛（`dml_from_schemas`）は従来、確定済みスナップショットから表スキーマを読んだ。実行器は共有 write txn から再読込して照合するため、同じ Tx で作った表は `42P01`、足した列は束縛と実行のスキーマの食い違い（`22000`）になっていた。`execute_update_from_in_txn` は、`txn.has_ddl()` のときだけ共有 write txn（writer 保持済み）から読んで束縛する（`dml_from_schemas_in`。`plan_update_from_stmt_in_writer`）。DDL を積んでいない Tx・Describe・EXPLAIN・一時コア・`DELETE ... USING` は従来のまま（束縛 → writer 取得の順序と優先順位も不変）。write txn が無ければ固定文言の `Internal`（fail-closed）。write txn の `ReadSource::snapshot()` は `None` のため、世代キーのキャッシュには載らない（V4）。
- **受理条件**（`check_post_ddl_statement`）: `!removed && !schema_changed`、一時表の経路でない（包みを外す前に非永続の `SessionRouted` を判別）、すべての source が実表。`dropped`（`DROP TABLE`・`DROP INDEX`）の後は素の `UPDATE` と同じく受理し、消えた表は `42P01` になる。`guarded`（権限・ポリシー・ロール・トリガの DDL を積んだ後）・`schema_changed` は上の分岐で従来の文言のまま閉じる。
- **同じコミットで閉じる 3 か所**（どれか 1 つでも欠けると fail-open になる）:
  - 許可リストの `UpdateFrom` の腕。
  - `check_post_ddl_triggers` の `UpdateFrom`: `dropped` に依らずすべての DDL 済みの Tx で、対象表と外部キーの参照アクション（`ON UPDATE CASCADE`・`SET NULL`・`SET DEFAULT`）で波及する子表に UPDATE のトリガがあれば、書き込みの前に固定文言の `0A000`（行数・行の内容に依らず 0 件でも拒否。カタログだけで判定）。素の `UPDATE`（#3737）と違い、結合実行器でのトリガ発火は受理していない（受け皿は #3692）。
  - 拡張クエリ: `check_simple_query_only_after_ddl` が Describe（`check_post_ddl_describe`）と Execute・COPY の portal の共通ゲート（`check_prepared_portal_after_ddl`）で `UPDATE ... FROM` を固定文言の `0A000` に閉じる（先に `check_post_ddl_statement` を通すため、SCHEMA・guarded・removed の文言は簡易クエリと同じ）。受け皿は #3697。
- **残る拒否と受け皿**: 対象表・波及先に UPDATE トリガ（#3692）、拡張クエリの Describe・Bind・Execute（#3697）、ビュー source・一時表だけの形（#3691 → #3970 で受理）、`removed`・`schema_changed`・`guarded` の Tx（#3533・#3311）、`EXPLAIN [ANALYZE] UPDATE ... FROM`（#3777・#3694）、`MERGE`（#3736）。`DELETE ... USING` は #3735 で受理した（下の #3735 の実装記録）。
- **カタログ読み取り箇所の確認**（受入基準の「実行本体が確定済みカタログを読まないこと」）:

  | 関数・経路 | 読み取り元 | 根拠 |
  | ---------- | ---------- | ---- |
  | 束縛・変換（`plan_update_from_stmt_in_writer`） | 共有 write txn | 本 Issue で切り替え |
  | source のスキーマ照合（`require_table_schema_write_any_identity`） | 共有 write txn | 実行器 `dml_join_exec.rs` は read txn・storage を直接開かない |
  | 走査（`JoinedProbe`）・書き込み（`update_rows_joined_unchecked`） | 共有 write txn（`WriteTarget::InTxn`） | 同上 |
  | 台帳の事前照合・記録 | 共有 write txn | `USING OPERATION_ID` の再利用・再送を結合テストで固定 |
  | トリガの判定（`check_post_ddl_triggers`） | 共有 write txn | カタログだけで判定 |

  同じ Tx で作った表・足した列・索引・消した表を使う行列で、オラクルと一致することを結合テストで確かめた（上の表の根拠）。
- **束縛ロールの実測**: ACL の対象になる主体は表の DDL を積めない（`42501`。#3724）ため、同じ Tx で作った表への ACL 判定は到達不能。運用者権限つきの束縛ロールの `UPDATE ... FROM` はオラクルと一致する。`privilege_gate::write`（対象表に UPDATE と SELECT、FROM 側に SELECT）は緩めておらず、束縛ロールの拡張クエリは `check_extended_enforced_after_ddl` で閉じたまま（#3696）。
- **入れ子の入口**: `DO`・`CALL` は DDL 済みの Tx の許可リストで拒否される（`DO` 内の `UPDATE ... FROM` も `0A000`。結合テストで固定）。`EXPLAIN ANALYZE UPDATE ... FROM` は外側の許可で拒否。トリガ本体の許可リストは `UpdateFrom` を含まない。
- **テナント境界**: FROM 側の走査は従来どおり `PolicyContext`（RLS の暗黙適用）で行う。3 テナントで、他テナントの結合相手・行・存在・エラー文言が見えないことを固定した。
- **テスト**: `crates/engine/tests/sql_t40_up/sql3718_txn_update_from.rs`（受理の行列 16 種のオラクル一致・行の更新の実効・COMMIT／ROLLBACK／SAVEPOINT・世代の再利用・トリガ・残る拒否・拡張クエリ・3 テナント・束縛ロール）と `crates/wire-server/tests/wire_proto/sql3717_txn_describe_rejected_forms.rs`（実ソケットの簡易クエリの受理・複数文メッセージ）。更新した固定: `sql80_txn_table_ddl.rs`（`dml_forms_still_rejected_after_ddl`・トリガ行列）・`sql3551_txn_extended_after_ddl.rs`（簡易は受理・拡張は `0A000` の 2 列）・`sql3717_txn_describe_rejected_forms.rs`。
- **対象外**: PG17 実機の照合シナリオへの `UPDATE ... FROM` の追加（受け皿 #3533）。→ #3815 で追加・実測した（`scripts/pg17_compare/txn_ddl/update_from.scn`。簡易クエリは一致、拡張クエリは PG17 が受理・本実装が `0A000` で、受け皿は #3827）。

## #3728 の実装記録（VIEW の事前検査を write txn の読み取り元でも行えるようにする。SQL-80 のポインタ。親 #3701）

挙動を変えないリファクタ。Tx 内で受理する範囲は広げない。後続（#3750 の列別名・CHECK OPTION、#3701 配下の `CREATE OR REPLACE VIEW`）が DDL 済みの Tx で受理するための土台である。

- **対象の事前検査**: `CREATE VIEW` の列別名の突合（`check_create_view_column_aliases`）、`WITH CHECK OPTION` の宣言検査（`view_check::check_declaration`）、`CREATE OR REPLACE VIEW` の計画（`plan_replace_view`。旧定義・自己参照と循環の `42P17`・参照スキーマの指紋・旧新の出力列の互換 `42P16`）。従来は確定済みカタログ（呼び出しごとに開く read txn）だけを読んだ。
- **D1 読み取り元の渡し方**: `writer: Option<&redb::WriteTransaction>` で渡す（`describe_parsed_in_session_src` と同じ規約）。`None` は確定済みカタログ、`Some(w)` は共有 write txn。入口は `check_create_view_column_aliases_src`・`view_check::check_declaration_src`・`plan_replace_view_src`。従来の入口は `None` を渡す包みで、結果は同じ。
- **D2 本番の呼び出し元はすべて `None`**: 自動コミットの腕・Tx の `CreateView` の腕・`execute_create_or_replace_view_in_txn` の前の計画（DDL を積む前の Tx を含む）。理由は、`writer = Some` の Describe が未結線の形（評価後射影形ビュー・`USING PLAN`・再帰 CTE・集合返却関数など）を `0A000` にするため。DDL 前の Tx を write txn へ切り替えると、今受理している形が拒否へ変わる。`0A000` の門（`has_ddl`・`has_function_ddl`）と固定文言はそのまま残す。write txn の経路を通るのは単体テスト（`core/view_precheck_source_tests.rs`）だけで、後続が DDL を積んだ後の腕から `Some(w)` を渡す。
- **D3 write txn 側の照会は読み取り専用**: `catalog::view_definition_in`・`view_body_reaches_self_in`・`replace_view_fingerprint_in`（`ReadSource` で総称化。`Storage` の既存メソッドはこれへ委ねる包み）、`ViewWriteSnapshot::over(w)`、`get_table_schema_in_txn`。`ReadSource::open_table` は表を作らず、`snapshot()` が `None` のため世代キャッシュにも載らない。指紋の計算本体は置換時の write txn 内と同じ `replace_fingerprint`（第 2 実装なし）。
- **D4 write txn の経路が見ないもの（後続への申し送り）**: (a) 同じ Tx で作った関数（`has_function_ddl`。UDF はセッションのレジストリを使う）。(b) 確定済みカタログに頼る `TableLookup for Storage` の、DDL 済みの Tx のビュー読みを `0A000` にする門。`ViewWriteSnapshot` はこの門を持たず write txn のビュー定義をそのまま返す。同じ Tx のビューを本文が参照する形を受理してよいかは #3750 が決める（#3693 と関連）。
- **テスト**: `core/view_precheck_source_tests.rs`。write txn と確定済みで差が出る形（足した列・Tx で作った表・Statement 形の本文・更新できない基底への CHECK OPTION・旧定義・循環・指紋の照合）、DDL を積んでいない Tx での両読み取り元の同値、DDL 後の `0A000` と文言の固定、3 テナント（alice・bob・carol）で他テナントの行・SCHEMA・オブジェクトの有無が結果・文言を変えないこと。検査はカタログだけを読み行を読まない。
- **対象外**: Tx 内の受理は #3750 と #3701 の子。

## #3750 の実装記録（DDL を積んだ Tx の列別名つき・`WITH CHECK OPTION` つき `CREATE VIEW`。SQL-80・TABLE-41・TABLE-43 のポインタ。親 #3701）

Issue #3728 で用意した write txn の読み取り元（`check_create_view_column_aliases_src`・`view_check::check_declaration_src`）に、DDL を積んだ Tx の `CREATE VIEW` が `Some(w)` を渡して受理する。

- **D1 受理の条件**: 列別名・CHECK OPTION のどちらかを持つ `CREATE VIEW` について、writer を取る前に、関数の DDL（`has_function_ddl`）・権限等の DDL（`guarded`）・`removed`・SCHEMA の DDL の後を従来の固定文言の `0A000` で拒否する（受け皿は #3713・#3693）。DDL を積んでいない Tx は従来どおり確定済みカタログ（`None`）で検査する。それ以外の DDL 済みの Tx（`dropped` を含む）は、writer を取り作成先を再判定した後に write txn の上で検査し、失敗は `mark_ddl_started` の前に返る（`ROLLBACK TO` で復帰できる）。
- **D2 本文がビューを指す形**: write txn 上の列別名の突合・宣言検査にそのまま流す（#3826 で門を撤去）。matview を指す形だけは固定文言の `0A000`（受け皿は #3533）。
- **D3 残る拒否**: 関数・guarded・`removed` の後、本文が matview を指す形・Describe が未結線の本文（#3533）、`CREATE OR REPLACE VIEW`（#3701）。文言は対象の有無・名前に依存しない。
- **観測**: 列が DROP された基表への別名は、オラクル（DDL を確定した世界）と同じ結果になる（テストはオラクルとの一致で固定）。

カタログの読み取り箇所:

| 関数 | 読み取り元 | 根拠 |
| ---- | ---------- | ---- |
| `require_creation_target`（writer の取得後に再判定） | 既存どおり | 判定順を変えない |
| `check_view_body` | 字句だけ | カタログを読まない |
| `relations_read_a_matview_in_txn` | write txn（`materialized_view_definition_in`） | 最新の確定状態＋同じ Tx の変更 |
| `view_body_output_names` | write txn（`ViewWriteSnapshot`・Describe の writer） | 同上。Describe 未結線の形は `0A000` |
| `check_declaration_src` | write txn（`ViewWriteSnapshot`・`get_table_schema_in_txn`） | 同上 |
| `create_view_in_txn` | write txn | 作成本体 |
| `list_triggers` | 経路に無い | `view_check`・`view_updatable` から呼ばれない |

DDL を積んだ Tx は writer を排他的に保持するため他者は commit できず、write txn は最新の確定状態に同じ Tx の変更を重ねたものに等しい。検査はカタログだけを読み、行・ACL・テナント別の状態を読まない。

束縛ロール: 本変更は `require_ddl`・`require_creation_target` の順と writer 取得後の再判定を変えず、権限の無い主体を受理へ広げない。主体ごとの結果の表（簡易・拡張）と ACL の対象が事前検査へ届く場合の扱いは「#3821 の実装記録」で固定した。

## #3706 の実装記録（Tx 内の名前解決の残る内部表の走査・存在確認を共有する）

親 #3533。SQL-80 のポインタ。#3633・#3673 が対象外とした 3 経路。挙動・SQLSTATE は変えない（内部の存在確認の回数だけを減らす）。
依存・`unsafe`・公開 API・CI 構成の変更なし。共有するキャッシュはすべて 1 回の名前解決・1 回の enter の呼び出しのローカルで、
Tx・セッション・文の実行段へ持ち上げない（書き込みを挟むと無い表を「在る」と誤認し、読み取り専用ハンドルの open が表を作りうるため）。

| 経路 | 変更前の `list_tables` | 変更後 | 共有の仕方 |
| ---- | ---------------------- | ------ | ---------- |
| (a) 重ね見の非表のキーの走査（enter） | 3 回（表ごとの `open_table`） | 1 回 | `catalog::non_table_relation_keys_split_in_txn` が `internal_tables_in` 1 回で 3 表の有無を決め、在る表だけ読み取り専用で開く |
| (b) 修飾名の SCHEMA 解決（Parse の `Writer`） | 修飾名の数 N に比例（N=1 で 1、N=32 で 32。search_path が SCHEMA を含む文では 2 と 33） | 定数（N によらず 1。search_path つきも N によらず同数） | Parse ローカルの `TableExistenceCache` を、修飾名の解決と `with_search_path_lookup_src_cached` で共有 |
| (c) ENUM 内部表の存在確認 | 文内の `Cell` が 2 系統（名前解決と DDL の事前検査・型解決） | `TableExistenceCache` に一本化 | `exists_with_site` が確認点（`table_listing_enum`）の有無を呼び出しごとに指定する |

- **共有しない部分と理由**
  - (a) のキーの反復そのもの: `TableLookup::view_definition` は writer を受け取れない。スレッドローカルに借用を持たせる案は
    `unsafe` と寿命の問題があり #3633 で退けた。ビュー本体が入れ子で別のビューを指すと、文のトークンだけでは引かれる名前の集合を決められない。
  - (a) の `InternalTables` を同じ文の `CachedProbe` へ渡す案: enter の後、実行段（トリガ本体・PL/pgSQL ホストの名前解決）が write txn へ
    書き込んだ後にも名前解決が走るため、寿命の条件を満たせない。拡張クエリの Parse・Bind・Describe・Execute をまたぐ共有も、メッセージの間に
    他の文が write txn を変えうるため採らない。
  - (b) の `ResolvedTokens::resolve_in_txn`: 総称関数で関数内では共有できない。本番の呼び出し元も無い（結線は #3340）ので、
    doc comment に「共有 write txn から呼ぶ側が `ExistenceCachedWriteTxn` で包む」契約を書き、包んだ場合に N によらず 1 回であることを
    単体テストで固定した。#3340 の結線時にこの契約を守ることは、#3340 の受入基準への追記が要る（要対応事項）。
  - (c) の名前解決（確認点なし）と DDL の事前検査・型解決（`table_listing_enum` あり）のキャッシュ: 共有すると後で走る DDL 側の確認点が
    発火せず、中断の確認点の一覧（`catalog/rename_interrupt_tests.rs`）が変わる。名前解決から事前検査の間に書き込みを挟みうる点でも
    寿命の条件を満たせない。
- **テスト**: `core/txn_name_resolution_share_tests.rs`（新設。回数・総称版との集合の一致・中断の確認点・表を作らないこと・確定済みスナップショットとの
  結果の一致）。`rename_interrupt_tests.rs` は引数の型だけ差し替え、アサーションは不変。

## #3707 の実装記録（Tx の `DROP TABLE`・`DROP SCHEMA CASCADE`・matview の連鎖削除・`ALTER SEQUENCE RENAME` の中断確認。SQL-80 のポインタ。親 #3533。#3647 の対象外 1・3 の受け皿）

- 構造: #3552 の ALTER 系と同じく、共有本体は commit_log のフレームへの DDL 印（`note_ddl`。取り消せない）を記録せず、候補（表名の一覧）を返すだけにした。対象は `drop_tables_collecting_sequences`（`DropTablesOutcome::ddl_notes`）・`apply_cascaded_objects_in_txn`（戻り値の第 2 要素）・`drop_view_in_txn`（`notes` の引数）。各入口が、自分の最後の書き込みの後に最終確認と一括記録を 1 回だけ行う。共有 write txn の `drop_tables_in_shared_txn` と、`drop_schema_cascade_gated_in_txn`（`interruptible = true`）は `confirm_ddl_records_then_note`（最終確認 `ddl_final` → `apply_ddl_records`）。自動コミットの `drop_tables`・一時表の `drop_tables_in_txn`・自動コミットの `DROP SCHEMA CASCADE`・`DROP MATERIALIZED VIEW`・`DROP VIEW` は、確認なしで `apply_ddl_records`（従来どおり中断しない）。`dropped == 0`（全件 `IF EXISTS` で skip）は何も書いていないため、最終確認も印も置かない。
- 確認点の置き方: 本体に `interruptible: bool` を渡し、偽は確認点を 1 つも通らない（従来と同じ）。真は共有 write txn の入口だけ。追加した確認点は、`DROP TABLE` の解決・関数依存・RESTRICT の依存走査（`drop_deps_views`・`drop_deps_catalog`・`drop_deps_fk`）・CASCADE の閉包列挙（`drop_closure_load`・`drop_closure_walk`）・連鎖削除（`cascade_apply`・`cascade_fk_children`）・表ごとの掃除（`drop_table_each`。台帳・ジョブ・採番状態・トリガ・ポリシー・行セキュリティ・ACL・所有者・キー索引は既存の `*_with(.., true)` の確認点）・版の物理表の列挙（`drop_table_revision_listing`）・索引宣言（`drop_table_index_defs_*`）・所有 SEQUENCE（`drop_seq_owned_*` など既存）。matview の削除は `drop_materialized_view_with`（`matview_meta_*`・`matview_index_defs_*`・ACL・所有者）。`DROP SCHEMA CASCADE` は配下の走査（`schema_objects_scan`）・matview・ビュー・残りの SEQUENCE（`schema_drop_*`）・ENUM 型の走査（`schema_enum_scan`）・索引宣言（`schema_index_defs_*`）・トリガ・関数の接頭辞削除（`schema_trigger_*`・`schema_function_*`）。同期点 `DropTableBeforeCommit` は本体の末尾（全書き込みの後）のままで、発火回数・位置は変えていない。
- `ALTER SEQUENCE ... RENAME`: 現状この文は DDL 印を記録していない（Issue の前提と異なる。自動コミットも同じ）。印を足すと自動コミットの挙動が変わるため足さない。Tx 入口 `rename_sequence_checked_in_txn` が、依存確認の走査（`seq_dependents_*`）の確認と、キーの付け替えの後の最終確認 `rename_sequence_final`（即時）を 1 回だけ置く。自動コミットの `Storage::rename_sequence` は従来版のまま。
- エラー写像: `map_drop_table_error`・`map_schema_error` に `Interrupted` の腕を足し、固定文言の `57014` へ写す（従来は `XX000` に落ちる経路だった。自動コミットは確認点を通らず到達しない）。
- Tx から matview を消す経路は #3703 で `DROP MATERIALIZED VIEW`・`DROP SCHEMA CASCADE`・SCHEMA 配下の `DROP TABLE/VIEW ... CASCADE` も加わった（当時の記録は `DROP TABLE ... CASCADE` だけ）。matview の他テナント分の実体の扱いは #3555・#3703 のポインタに従う。
- 対象外: `DROP VIEW`（自動コミット・Tx）の連鎖削除の走査には確認点を足していない（候補を返す形への付け替えだけ。入口は本体の後に `apply_ddl_records` を呼ぶ）。`ReadSource::open_table` の列挙の中断は #3708。
  > **現状（#4329 で改めた）**: Tx 内の `DROP VIEW ... CASCADE` は確認点を通る（根と道連れのビューの掃除も中断できる）。自動コミットは従来どおり通らない。「#4329 の実装記録」を参照。
- タイミング: 全テナント分の ACL・トリガ・ポリシー・台帳・matview のメタの掃除量は他テナントのデータ量に比例するため、Tx 内の期限の成否が他テナントの量に左右されうる。#3552・#3647 で受け入れた先例と同じ扱いで、応答は件数・テナントを含まない `57014` に限る。
- テスト: `crates/engine/src/catalog/drop_interrupt_tests.rs`。ストレージ層の `storage_sites_leaving_no_mark` が、発火位置ごとに、文の前に積んだ別の表の印だけがフレームに残る（印も水位も不変）こと・txn を破棄した後に fixture が何も失っていないこと・成功時の DDL 印の集合が従来と同じ（連鎖削除したビュー・matview・FK 子表を含む）ことを確かめ、確認点の全集合を `assert_eq!` で固定する。SQL 層は Tx 内の 4 つの文が `57014`・`Failed`・ROLLBACK 後に元のままであることを固定する。最終確認が 1 回だけで最後にあること（切断を最終確認が検出し、書き込みはすべて済んでいる）も固定する。自動コミット・一時表・Tx 内の `DROP VIEW ... CASCADE` が確認点を 1 つも通らないことも固定する（受入基準 3）。fixture で到達しない確認点（`schema_trigger_*` など）は、理由をテストのコメントに書いた。
  > **現状（#4329 で改めた）**: Tx 内の `DROP VIEW ... CASCADE` は確認点を通るようになり、固定は反転した（「#4329 の実装記録」）。
- 構造テスト: `tests/table_rls/table_generation_bump_coverage.rs` の許可リストの行番号を追随させた。

### #3709 の実装記録（`ROLLBACK TO` が変更ログのキー・上限超過と commit 記録の足跡を savepoint 時点へ戻す。SQL-69・SQL-80 ポインタ）

- **問題**: 変更ログの frame（`CaptureFrame`）は、`max_keys`・`max_key_bytes`・`max_events` のどれかを超えると `overflow` を立て、積んだキー・
  イベントを捨てた。`ROLLBACK TO` が戻すのは表イベントだけだったため、savepoint より後の文で上限を超えて取り消しても、COMMIT は
  `CommitFootprintUnrecordable`（`54000`）で拒否され、savepoint より前の書き込みも確定できなかった。commit 記録の frame
  （`commit_log::Frame`）も、`max_per_commit` を超えると足跡を捨て、`rollback_ddl_to` は DDL 印の列を戻すだけで `overflow` も要素数も戻さなかった。
  どちらも拒否側（fail-closed）の過剰で、記録の誤りも欠落も無かった
- **上限超過で中身を捨てない**: 「`ROLLBACK TO` で `overflow` を下ろす」だけでは fail-open になる。上限超過のときに savepoint より前の情報
  （`Dropped` イベント・DDL 印）が捨てられているため、下ろすと同名の DROP と再作成が検出できず、ビュー定義の変更の DDL 印が `prepare` の
  記録に載らず並行 Tx の `40001` が漏れる。そこで上限による超過では積んだ内容を捨てない。超過の時点で積んだ量は各上限以下に収まり、
  超過の後は積まないため、メモリの上限は変わらない（早めに解放しなくなるだけ）
- **戻せる原因と戻せない原因**: 変更ログは `overflow` を `limit_overflow`（キー数・キーのバイト数・表イベント数の上限。戻せる）と
  `broken`（ロック汚染・公開表の満杯・取り消した表名の上限超過。戻せない。従来どおり積んだ内容も捨てる）に分けた。
  commit 記録は `overflow`（`max_per_commit`。戻せる）を戻し、`unrecordable`（ヘッダを読めない行・ロック汚染）は戻さない。
  戻すのは「savepoint の時点で超過していなかった」ときだけで、水位に超過済みかを控える（savepoint より前に超過した Tx は拒否のまま）
- **水位**: `WriteMarks` の `change_log`（`CaptureMark`: 表イベントの個数・次に積むキーの通番・超過済みか）と `commit_log`（`FootprintMark`:
  取り消しの記録の長さ・超過済みか）。writer が未取得なら default（全消去と同じ）。
  - 変更ログのキーは、表ごとの `BTreeMap<キー, 最初に積んだ通番>` と表の最大通番を持つ。通番は単調増加で戻さない（入れ子・複数回の戻しでも意味が保たれる）。
    戻しは水位以上の通番のキーだけを外し、件数とバイト数を `checked_sub` で減らす（不整合は `broken`）。水位の後にキーが無い表は走査しない。
    savepoint の前後で同じキーを書いた場合は前の通番で残る。`rolled_back` は戻さない（上位集合。後段の表現選択の候補が増えるだけ）
  - commit 記録は、新しく立った要素（表・Public・Private）と DDL 印の取り消しの記録（`Undo`）を積み、水位より後を逆順に取り消す。
    長さは要素数＋DDL 印の数以下で、上限超過の後は積まないため約 2×(`max_per_commit`+1) で止まる
- **commit 記録の行の足跡も戻す（#3622 からの方針変更）**: `max_per_commit` の超過を戻すには、savepoint より後に足した要素（表・行の足跡）を
  すべて外す必要がある（要素数は DDL 印を数えず、行の足跡と表を数える）。取り消した書き込みは redb の復元で確定せず、足跡から外しても
  並行 Tx の偽陰性は生まない。書き込み表の結線検査（足跡の無い書き込み表は拒否）は、復元後の書き込み表が savepoint 時点の dirty な表の集合と
  一致し、その要素が savepoint より前に積まれているため成り立つ（欠けていても拒否側に倒れる）。`restarts`（#3702）は別の水位のまま
- **キーを外しても記録が欠けない根拠**: (1) 基底の savepoint は writer 取得直後に取り、基底より前に捕捉される書き込みは無い。writer 未取得の savepoint
  （水位 0）では frame のキーはすべて savepoint より後で、全消去が正しい。(2) `restore_at` の後の redb は savepoint 時点の状態に等しく、後の通番のキーの値は
  savepoint 時点の値へ戻っている。それが基底と異なる理由は #3644 の 1〜3 のどれか（前の通番で残る・イベントが水位より前に残る・Tx 内で作った表）。
  (3) 水位の適用は、復元・再適用・世代の突き合わせがすべて成功した後に 1 回だけ行い、その中で捕捉つきの書き込みをしない（`table_image::apply` は #3639・#3644 のとおり）。
  (4) 最終の砦は変更ログのオラクル試験（各 commit の記録を実差分と突き合わせ、再生結果を最終状態と照合する）
- **コスト**: 追加メモリは、変更ログがキーごとに通番 8 バイトと表ごとの最大通番、commit 記録が最大約 2×1025 件の取り消しの記録。`ROLLBACK TO` 1 回の費用は、
  変更ログが水位の後にキーが積まれた表の走査（上限は `max_keys`。無ければ O(1)）、commit 記録が取り消す件数。繰り返しは Tx の文数・持続時間の上限で抑えられ、
  writer は単一で他テナントの資源を使う経路は増えない。PL/pgSQL の内部 savepoint は書き込み後は `Unrestorable` でループの戻しは繰り返せない
- **採らなかった案**: 追記順のキーの記録（キーのバイト列を二重に持ちメモリが最大 2 倍）、savepoint ごとのキー集合の複製（最大 `max_keys` 件 × savepoint 数）
- **テスト**: 変更ログの単体は `storage/change_log.rs`（`rollback_capture_to_*`）、SQL 経路の境界は `storage/change_log/oracle_tests.rs`
  （`rollback_to_releases_the_*`・`rollback_to_keeps_*`・`rollback_to_nested_*`・`rollback_to_recovers_*` ほか。参照手順が通る最小の上限 `M0` で通り `M0 - 1` で `54000`、
  取り消さない手順は `M0` で `54000`）、commit 記録の単体は `storage/commit_log.rs`（`rollback_footprint_to_*`）、SQL 経路は `core/commit_log_tests.rs`（`rollback_to_*`）
- **対象外**: 変更ログのレコード形式の変更（形式は変えない）

## #3735 の実装記録（DDL 済みの Tx の `DELETE ... USING`。実表・簡易クエリのみ。SQL-80 のポインタ。親 #3691）

- **原則**: #3718 の `UPDATE ... FROM` と同じ。対象表も USING 側もすべて実表の `DELETE ... USING` を、DDL 済みの Tx の簡易クエリ（複数文メッセージの暗黙 Tx を含む）で受理する。結果・タグ・SQLSTATE・文言・事後の状態は、同じ DDL を自動コミットで先に確定させた世界の DDL なしの Tx（オラクル）と一致する。
- **読み取り元の切り替え**: `execute_delete_using_in_txn` は `txn.has_ddl()` のときだけ共有 write txn から束縛する（`plan_delete_using_stmt_in_writer`。`dml_from_schemas_in` を共用）。write txn が無ければ固定文言の `Internal`（fail-closed）。DDL を積んでいない Tx は従来どおり確定済みスナップショットで束縛する。
- **受理条件**: `!removed && !schema_changed`、一時表の経路でない、すべての source が実表（`dml_sources_are_tables`。`UPDATE ... FROM` と共用）。
- **同じコミットで閉じる 3 か所**:
  - 許可リストの `DeleteUsing` の腕。
  - `check_post_ddl_triggers` の `DeleteUsing`（DELETE のビット）: 対象表の DELETE トリガ、外部キーの CASCADE で波及する子表の DELETE トリガ、SET NULL・SET DEFAULT で波及する子表の UPDATE トリガがあれば、書き込みの前に固定文言の `0A000`（0 件でも拒否）。結合実行器でのトリガ発火は受理していない（受け皿は #3692）。
  - 拡張クエリ: `simple_query_only_after_ddl_form` に `DeleteUsing` を足し、Describe と Execute・COPY の portal を固定文言の `0A000` に閉じた。拡張クエリは #3828 で受理し、本ゲートは `Merge` だけになった。
- **残る拒否と受け皿**: トリガ（#3692）、拡張クエリは #3828 で受理、ビュー source・一時表だけの形（#3691 → #3970 で受理）、`removed`・`schema_changed`・`guarded`（#3533・#3311）、`EXPLAIN [ANALYZE] DELETE ... USING`（#3694）、`MERGE`（#3736）。
- **カタログ読み取り箇所**:

  | 関数・経路 | 読み取り元 | 根拠 |
  | ---------- | ---------- | ---- |
  | 束縛・変換（`plan_delete_using_stmt_in_writer`） | 共有 write txn | 本 Issue で切り替え |
  | source の照合・走査・削除（`execute_joined_dml_with_limits`） | 共有 write txn（`WriteTarget::InTxn`） | #3718 と同じ実行器で、read txn を直接開かない |
  | 台帳の事前照合・記録 | 共有 write txn | `USING OPERATION_ID` の再送を結合テストで固定 |
  | トリガの判定（`check_post_ddl_triggers`） | 共有 write txn | カタログだけで判定 |

- **入れ子の入口**: `DO` 内の `DELETE ... USING`・`EXPLAIN [ANALYZE] DELETE ... USING` は `0A000` のまま。
- **テナント境界**: USING 側の走査は従来どおり `PolicyContext`（RLS の暗黙適用）。他テナントの同じキーの行は削除されず、他テナントの定義の有無で応答が変わらない。
- **SQLSTATE の実測**: WHERE の部分クエリ・派生表は DDL の有無に依らず構文の段で拒否される（DDL なしの Tx と同じ。本 Issue は構文の段を変えない）。
- **テスト**: `crates/engine/tests/sql_t40_up/sql3735_txn_delete_using.rs`（オラクル一致の行列・実効・SAVEPOINT・トリガ・残る拒否・拡張クエリ・3 テナント）、`crates/wire-server/tests/wire_proto/sql3717_txn_describe_rejected_forms.rs`（簡易クエリの受理・複数文メッセージ）。更新した固定: `sql80_txn_table_ddl.rs`・`sql3717_txn_describe_rejected_forms.rs`（engine）。

## #3746 の実装記録（Tx 内の SCHEMA 配下の `DROP TABLE`。SQL-80・TABLE-27 のポインタ。親 #3699）

注: SCHEMA 配下の `DROP`・改名・`SET SCHEMA` と空の SCHEMA の `DROP SCHEMA` の後の閉じ方は、「#4338 の実装記録」で受理に改めた。

- **受理する形**: 対象に SCHEMA 配下の表（修飾名、または `search_path` で解決された未修飾名）を含む `DROP TABLE` を、明示 Tx・暗黙 Tx で受理する。1 表・複数・`public` との混在・`IF EXISTS`（全部不在・一部不在）・`RESTRICT`（`2BP01`）・`CASCADE`（ビュー・外部キー）・同じ Tx で作った表。結果・タグ・SQLSTATE・文言・COMMIT 後の各表の状態は、同じ文を autocommit で流した世界と一致する（テストで固定）。#3725 の「`DROP TABLE` は従来の `0A000`」は本 Issue で受理に変えた。
- **判定順**（`EngineCore::execute_table_ddl_in_txn_inner` の `DropTable` の腕）: 一時表の振り分け → `require_ddl`（`42501`。カタログ読み取りより前）→ `ensure_writer` → SCHEMA ごとの再判定（`recheck_drop_table_schemas_in_write_txn`。#3725 の共通関数で生存と USAGE を write txn 上で判定し直す）→ matview を道連れにする `CASCADE` の事前拒否 → `mark_ddl_started` → 本体（`execute_drop_table_in_txn`。中断は #3810 の写像のまま `57014`）→ 印。事前判定は何も書かないため、失敗しても `ROLLBACK TO` で戻れる。
- **所有者**: autocommit の `DropTable` の腕は DDL 権限（`require_ddl`）だけを要求し、表・SCHEMA の所有者ゲートを持たない。Tx 内でも足さず、autocommit に合わせる（Tx 内だけ権限を広げも縮めもしない）。受入基準の「所有者の再判定」は、DDL 権限と SCHEMA の USAGE の再判定で満たす。DDL 権限のあるセッションは所有者相当で ACL を引かないため、同じ Tx の `REVOKE` の後の `42501` は SQL 経由では観測できず、共通関数を直接呼ぶ単体テスト（`schema_recheck_tests.rs`）が固定する。REVOKE の後の DDL は、DDL 権限が所有者相当のため引き続き SQL 経由では観測できない。名前解決（SELECT・DML・EXPLAIN・COPY）の側は #4041 で、所有者以外の REVOKE により固定した。
- **SCHEMA の不在**: `DropIndex` のような早期 return はしない。不在は USAGE を判定せずに本体へ渡す（整合したカタログでは消えた SCHEMA の表も消えており、本体の解決が autocommit と同じ `42P01` か `IF EXISTS` の skip を返す。複数対象のエラーの優先順位も一致する）。不在の SCHEMA に属する対象が write txn に残っていれば、書く前に内部エラー（fail-closed）。内部キーとして読めない名前も内部エラー。
- **新しい印 `schema_relations_dropped`**: SCHEMA 配下の対象を含む DROP が成功し、全件 skip でなかったときに、`removed` と一緒に立てる（`dropped` は立てない）。混在・一部 skip も常に厳格側。理由: `search_path = s, public` で `s.t` を消すと、後続文の未修飾の `t` が `public.t` へ解決され、別の表を読み書きしうる（P0）。`removed` だけでは表・索引・VIEW・SEQUENCE・型・権限系の DDL が通るため、立っている間の受理は Tx 制御・セッション変数の `SET`/`SHOW` だけにする（固定文言の `0A000`。名前・存在・件数を含まない）。`check_post_ddl_statement`（簡易クエリ）・`check_extended_execute_after_ddl`（拡張 Execute）・`check_prepared_portal_after_ddl_inner`（portal。起動条件に印を追加）・`check_post_ddl_describe`（形によらず）・`check_post_ddl_copy` に結線した。`schema_relations_created` と違い `ROLLBACK TO` で戻す（`WriteMarks`。write txn の内容も同じ時点へ戻るため、戻しても解決は食い違わない。受入基準の「戻した後の積み直し」）。後続文の受理は #3693。
- **matview を道連れにする `CASCADE`**: 閉包に matview が入る形は、印の前に固定文言の `0A000` で拒否する（`Storage::drop_tables_cascade_reaches_matview_in_txn`。読み取り専用で、本体と同じ `enumerate_drop_dependents_with` を中断確認つきで使う）。事後検査にしないのは、本体が書いた後の拒否だと Tx を基底へ戻すしかなくなるため。理由: Tx 内の matview DDL の受理（#3703）が未決で、先取りしない。`RESTRICT` と `conservative` な閉包は本体の `2BP01` に任せる。
- **所有 SEQUENCE**: 従来どおり `evict_sequences` に積み、COMMIT 成功後だけ採番器から捨てる。`ROLLBACK`・失敗・`ROLLBACK TO` では捨てない（`ddl_evict_len` まで切り詰める）。新しい経路は足していない。
- **この変更が通るカタログの読み取り箇所**:

  | 関数・経路 | 読み取り元 | 根拠 |
  | ---------- | ---------- | ---- |
  | `schema_resolver_for` | 確定済みの SCHEMA の ID と ACL（自テナントだけ） | 解析時の解決。再判定が write txn 側を引き直す |
  | `with_search_path_lookup_src` の `PathSnap::Writer` | write txn と重ね見の点照会 | DDL 済みの Tx の未修飾名の解決 |
  | `ensure_key_schema_alive_in_txn` | write txn の SCHEMAS_TABLE | 生存の再判定 |
  | `schema_privileges_in_txn` | write txn の ACL（自テナントの行だけ） | USAGE の再判定 |
  | `relation_name_exists_in_txn` | write txn | 不変条件の検査 |
  | `drop_tables_cascade_reaches_matview_in_txn` | write txn の依存の閉包 | matview の事前拒否 |
  | `drop_tables_collecting_sequences` | write txn のビュー・索引・matview・SEQUENCE・カタログ・ACL・ポリシー・トリガ・所有者 | 本体（autocommit と共通） |

- **既知の限界（受け皿）**: 同じ Tx の `GRANT USAGE` の後に `s.t` を指す形は、解析時の解決器が確定済みカタログの ACL を読むため `42501` のままで比較世界と食い違う（#3700）。後続文の受理は #3693、matview の道連れは #3703、ほかの種別の DDL（ALTER TABLE を含む）は #3699。
- **テスト**: `crates/engine/tests/sql_t40_up/sql3746_matrix.rs`（形・依存・matview・解決・全入口・Parse 済み文・巻き戻し・所有 SEQUENCE）・`sql3746_boundaries.rs`（3 テナント・他テナントの同名・束縛ロール・文言の一致・並行する `DROP SCHEMA`）・`sql3746_common.rs`、`core/txn_ddl/schema_recheck_tests.rs`（写像・キー抽出の単体）、`crates/wire-server/tests/wire_proto/sql80_txn_table_ddl.rs`（簡易クエリ・暗黙 Tx・拡張クエリの `ReadyForQuery` の状態バイト）。更新した固定: `sql80_txn_schema_table.rs`（`DROP TABLE t` を受理へ。残る ALTER・GRANT の注記を `tracked: #3699` に付け替え）、`table_generation_bump_coverage.rs`（行番号の許可リスト）。変異確認: 印を立てる呼び出しを外すと `later_statements_are_closed_and_never_touch_the_public_table` が落ちる。
- **対象外**: DROP の後の参照の受理（#3693）、matview を道連れにする DROP（#3703）、ほかの種別の SCHEMA 配下の DDL（#3699）、`GRANT USAGE` の直後の解決（#3700）。中断（`57014`）は #3810 の `DropTable` の確認点をそのまま通る（新しい確認点は足していない）。
- 入口別・主体別・同じ Tx の `REVOKE` の後の観測の固定は「#4029 の実装記録」。

## #3736 の実装記録（DDL 済みの Tx の `MERGE`。対象・元とも実表、簡易クエリのみ。SQL-80 のポインタ。親 #3691）

- **原則**: #3718（`UPDATE ... FROM`）・#3735（`DELETE ... USING`）と同じ。DDL を積んだ Tx は writer を保持しているため、束縛・実行器とも共有 write txn からスキーマを読む。受理は対象・元がどちらも実表の簡易クエリに限る。結果・タグ・SQLSTATE・事後の状態は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」と一致する（テストで固定）。
- **読み取り元の切り替え**: `execute_merge_in_txn` の手順 1（束縛）を `txn.has_ddl()` で分岐する。真なら新設の `EngineCore::bind_merge_stmt_in_writer`（`ViewWriteSnapshot::over(write_txn)` から `resolve_from`・`table_schema` を引き、束縛規則は共有の `bind_merge`）。偽なら従来どおり。対象・元のどちらかが `Resolved::Table` 以外（ビュー・`Buffered`・部分クエリ）なら固定文言の `0A000`。INSTEAD OF の照会・ビューの指紋・部分クエリの Describe（確定済みカタログを読む）には到達させない。判定順（束縛 → `23502` → `ensure_writer`）は変えない。
- **同じコミットで閉じた 3 か所**（どれかが欠けると fail-open になる）:
  1. `check_post_ddl_statement` の許可リストに `Merge`（元が `MergeSource::Table`、`!removed && !schema_changed && !temp_routed`）。構文の段では実表とビューを区別できないため、実表の最終判定は writer 束縛が持つ（多重防御）。
  2. `check_post_ddl_triggers` に `Merge`。WHEN 句に現れたイベント（`merge_trigger_event_bits`。DO NOTHING は足さない）のトリガを、対象表と参照アクションの波及先で数え、書き込みの前に固定文言の `0A000`（受け皿は #3692）。文に現れないイベントのトリガでは拒否しない。
  3. `simple_query_only_after_ddl_form` に `Merge`。Describe・Bind・Execute・COPY の portal は固定文言の `0A000`（受け皿は #3697）。
- **残る拒否**: ビュー対象・ビュー元（#3691）、部分クエリ元は #3972 で受理（内側の形に制限あり）、`EXPLAIN [ANALYZE] MERGE`（#3694）、removed・schema_changed（#3533）、guarded（#3713）、`DO` ブロック内の `MERGE`（範囲外）。いずれも固定文言で、名前・存在・件数を含まない。未存在の表名は構文の段の名前解決が先に走り `42P01` になる（他の DML と同じ）。
- **カタログの読み取り箇所**:

  | 関数・経路 | 読み取り元 | 根拠 |
  | ---------- | ---------- | ---- |
  | 構文の段の検証（`validate_merge_tokens_with_limits`） | Tx の lookup（重ね見） | DDL 済みの Tx の名前解決。本 Issue は変えない |
  | `check_post_ddl_statement` | 読まない（構文木だけ） | 形の判定 |
  | `check_post_ddl_triggers` | write txn（`any_triggers_exist`・`list_triggers_in_txn`・`reject_referential_child_triggers_interruptible`） | トリガ・波及先の事前拒否 |
  | `bind_merge_stmt_in_writer` | write txn（`resolve_from`・`table_schema`） | 同じ Tx で作った表・足した列の束縛。`snapshot()` は `None` で世代キャッシュに載らない |
  | 実行器（台帳の事前照合・候補列挙・書き込み・外部キー検査） | write txn | 従来から共有 write txn を読む |
  | 到達しない経路（Describe の `bind_merge_stmt`・`merge_explain_outcome`・ビュー対象の指紋と INSTEAD OF 照会・`merge_subquery_schema`） | 確定済みカタログ | 拡張クエリゲートと writer 束縛の拒否で到達しない |

- **テナント境界**: 候補列挙・元の走査は従来どおり `PolicyContext`。他テナントの同じキーの行は読まれず書かれず、他テナントの行の有無で応答が変わらない。
- **テスト**: `crates/engine/tests/sql_t40_up/sql3736_txn_merge.rs`（オラクル一致の行列・実効・SAVEPOINT・未コミットの不可視・トリガ・残る拒否・拡張クエリ・3 テナント）、`crates/wire-server/tests/wire_proto/sql3717_txn_describe_rejected_forms.rs`（簡易クエリの受理・複数文メッセージ）。更新した固定: `sql3717_txn_describe_rejected_forms.rs`（engine・wire）。
- **対象外**: 中断（`57014`）の確認点の掃引・束縛ロールの行列・世代キャッシュの ROLLBACK 後再利用の KNN は #3977 で固定した（下の「#3977 の実装記録」）。ACL の対象・guarded の後は #3713。

## #3816 の実装記録（ブートストラップ済みテナントの永続 DDL フラグを通した束縛ロールの拡張クエリ。SQL-80 のポインタ。親 #3696）

- **目的**: #3744 の wire 側テストは `CREATE ROLE` でロールを先に作り `bootstrap_users_file` を通さずに起動するため、`handshake.rs` の `catalog_role.bootstrapped == false` の腕（列挙だけで判定）しか通らない。本 Issue は、ブートストラップ済みテナントで使われる合成条件（`--ddl-allowed-users` の列挙 ∧ カタログの永続の DDL フラグ。#2238）を、実接続のまま DDL 済みの Tx と拡張クエリで固定する。production コードは変えていない。
- **フィクスチャの組み方**: `main.rs` と同じ順序（列挙の適用 → `sync_login_names` → `bootstrap_users_file` → 同じ `UserStore` で listen）で「起動」を再現し、同じ DB に対して複数回起動する。
  - 永続フラグは 1 回目の起動の列挙だけで決まる（ロール 0 件のテナントへの投入時だけ書かれる）。2 回目以降の列挙は合成条件の片側だけを動かす。
  - in-process の投入は 1 回目の起動の後に行う。先に `CREATE ROLE` するとロール表だけがある legacy 扱いになり、投入が見送られる。
  - 起動時の警告（`DdlNotApplied`・`DdlNarrowed`）を assert し、合成条件の腕を本当に通っていることを固定する。警告は行番号だけを含み、tenant_id・PHC を含まない。
- **構成**: 1 回目の列挙を alice・carol、2 回目の列挙を alice・bob・dave とする。

  | ロール | テナント | 永続フラグ | 2 回目の列挙 | 観測 |
  | ------ | -------- | ---------- | ------------ | ---- |
  | alice | a | 真 | あり | DDL 可。拡張クエリ・`COPY` が簡易クエリ・基準の世界と一致 |
  | dave | a | 偽 | あり（後から追加） | `42501 permission denied`・状態 `E`。同じテナントの alice のフラグは広がらない |
  | bob | b | 偽 | あり（後から追加） | 同上 |
  | carol | c | 真 | なし（外した） | 同上。再び列挙に入れると DDL 可 |

- **固定した範囲**:
  - 受理側: `INSERT`・`SELECT`・`UPDATE`・`DELETE` を `\bind` 形・名前付き形・簡易クエリで、`COPY FROM STDIN`・`COPY TO STDOUT` を拡張クエリ・簡易クエリで流した応答（`RowDescription` の有無・行・タグ・状態）が一致する。DDL を autocommit で確定させた基準の世界とも一致する。未コミットの間は他ロール・他テナントに表が見えず（`42P01`）、COMMIT の後は同じテナントにだけ行が見える。
  - 拒否側: 表の DDL（`CREATE TABLE`・`ALTER TABLE`・`CREATE INDEX`・`DROP TABLE`）は簡易クエリ・`\bind` 形・名前付き形のどれでも `42501 permission denied`・タグなし・状態 `E`。直後の拡張クエリは `25P02`。`SAVEPOINT` の内側で拒否されても `ROLLBACK TO` の後は DDL を試さない Tx と応答が一致し、DDL 済みの印は立たない。欠けているのが列挙かフラグかで応答は変わらない（3 ロールの応答の列が完全一致）。
  - 後からの列挙では広がらず、外すと狭まる。他テナントの永続フラグは自分のセッションに影響しない（alice の応答の列は、他ロールのフラグが真の世界と偽の世界で一致）。
  - 越境: 他テナントの SCHEMA・表の有無で、alice の拡張クエリ（`3F000`）も DDL 権限の無いロールの拒否（`42501`）も変わらない（存在のオラクルにならない）。
- **変異確認**: `handshake.rs` の合成条件の腕 `Some(p) if p.bootstrapped => p.ddl_flag` を一時的に常に真へ変えると、拒否側・後からの列挙・フラグの独立・越境の 4 テストが落ちる（確認後に戻した）。
- **テスト**: `crates/wire-server/tests/wire_sql/wire_sql3816_bootstrapped_ddl_flag_extended_after_ddl.rs`。時間に依存せずポート 0・一意な一時 DB で独立しているため、束ね先 `wire_sql` に入れた。
- **対象外**: ACL の対象の主体の拡張クエリは #3533 の残件（「#3818 の実装記録」）、DDL の後の `SET ROLE`（#3533）。一時表の経路は #4341 で受理した（「#4341 の実装記録」）。

## #3817 の実装記録（一時表の経路・準備済み文を持たない portal・解決テナント未束縛の Parse の `0A000` を意図的な拒否として記録する。SQL-80 のポインタ。親 #3696）

> **改訂（#4341）**: (1) の一時表の経路は、一時コアだけで完結する文を受理するようになった（「#4341 の実装記録」）。
>
> **現状（#4328 で改めた）**: 本節の (1) 一時表の経路は意図的な拒否ではなく未対応で、受け皿は #4341（#3533 のオーナー判断、2026-12-13）。wire から到達し、簡易クエリなら同じ文が通るため、「#3713 のまとめ」「#3978 の整理記録」「#4155 の整理記録」の分類に揃えた。(2)(3) は意図的な拒否のまま（`intentional:`）。wire から到達せず engine の公開 API を直接呼ぶ経路でだけ起き、照合の根拠が無い文を通さない V7 の安全弁と同じ fail-closed であり、#3978・#4155 が未対応とした形とは重ならない。以下は経緯として残し、現状は本注記と「#3713 のまとめ」「#3978 の整理記録」を正とする。(1) を固定するテストは `tracked: #4341` へ付け替えた。

DDL を積んだ明示 Tx の拡張クエリに残る固定文言の `0A000` のうち 3 形を、受け皿つき（追跡中）から意図的な拒否へ切り替えた。受理には変えない。どれも過剰拒否側（受理すべき文を拒否しうるが、誤った結果は返さない）で、テナント境界・権限の判定は緩めていない。受理へ変えるかどうかはオーナー判断の事項で、本 Issue では扱わない。

| 形 | 段 | SQLSTATE・文言 | wire から | 状態 |
| -- | -- | -------------- | --------- | ---- |
| (1) 一時表の経路の準備済み文 | Execute | `0A000`・`statements using temporary tables are not supported after DDL inside a transaction block yet` | 到達する | Tx は `Failed` |
| (2) 準備済み文を持たない portal の `COPY` | Execute の前（`arm_copy_target`） | `0A000`・`not supported inside an explicit transaction: the portal was bound before DDL in this transaction; bind it again` | 到達しない | Tx は `Failed` |
| (3) 解決テナント未束縛のセッションで Parse した文 | Bind・Describe(S)（`refresh_prepared_in_txn`） | `0A000`・`feature not supported: cached plan must not change result type or parameter types; re-prepare the statement` | 到達しない | Tx は `InTransaction` のまま（engine の API。wire は Bind の失敗で中断状態へ倒す） |

- **(1) 一時表の経路**
  - 一時表の経路の準備済み文は版を刻まない（版は常に `None`）。DDL 済みの Tx では版が常に食い違い、再 Bind しても直らない
  - 一時表の文は永続表も参照しうる。照合の根拠（永続カタログの版）なしに通さない（fail-closed）。文言は実態（再 Bind では直らない）に合わせてあり、「Bind し直せ」とは言わない
  - wire から到達する。代替は簡易クエリで、同じ文が DDL 済みの Tx でも通る（`sql80_txn_table_ddl.rs` の `temp_table_statements_are_not_subject_to_persistent_trigger_rejection`、`sql3551_txn_extended_after_ddl.rs` の `temp_table_route_statement_after_ddl_is_rejected_with_an_accurate_message` の末尾）
- **(2) 準備済み文を持たない portal の `COPY`**
  - `arm_copy_target` に準備済み文として `None` を渡した場合、版を持たない portal は照合できず、DDL 済みの Tx では拒否する。V7 の安全弁（版を持たない生の `ParsedSql` を通さない）と同じ思想
  - wire-server の Bind は、`Parsed` の portal に必ず準備済み文を持たせる（持てなければ内部エラー）。準備済み文を持たないのは `Empty` だけで、`Empty` は `COPY` にならない。したがって wire からは到達せず、engine の公開 API を直接呼ぶ経路でだけ起きる
- **(3) 解決テナント未束縛の Parse**
  - 解決テナントが未束縛のとき Parse は `path_stamp` を刻まず、再 Parse の入力を持たない。Parse の後に同じ Tx で DDL・`ROLLBACK TO` が入って版が変わると、公告済みの列・`$n` と照合できないので拒否する。文言は表名・テナント名・存在の有無を含まない
  - wire-server は認証後に必ず解決テナントを束縛する（`handshake.rs`）ため、wire からは到達しない。engine を直接使う経路でだけ起きる
  - 実測（Issue の想定と段が違う）: 拒否の段は Parse ではなく Bind・Describe(S)。Parse の後に DDL が無い、または DDL の後に Parse した文は版が一致して受理される。複数の DDL を挟んでも同じ文言になる。束縛したセッションでは同じ順序（Parse → DDL → Bind）が再 Parse の照合で受理される
  - 回避: DDL の後に再 Parse する
- **注記の切り替え**: `sql3551_txn_extended_after_ddl.rs` の `temp_table_route_statement_after_ddl_is_rejected_with_an_accurate_message` と `sql3723_txn_extended_copy.rs` の `extended_copy_without_a_prepared_snapshot_after_ddl_is_rejected` の `tracked: #3533` を `intentional: docs/design/explicit-transaction.md` にした。後者へ固定文言の完全一致を足した
- **新しいテスト**: `sql3551_txn_extended_after_ddl.rs` の `unbound_resolution_tenant_statement_parsed_before_ddl_is_rejected_with_a_fixed_message`。確定済みの表・同じ Tx で作った表の 2 文が同じ文言になること、DDL の後の Parse が受理されること、束縛済みのセッションが受理されることを固定する
- **変えていないもの**: production の挙動・文言・依存・`unsafe`・公開 API・CI 構成。`txn_ddl.rs`・`temp_route.rs` のコメントの参照先だけを書き換えた

## #3818 の実装記録（ACL の対象の主体の拡張クエリの `0A000` を意図的な拒否として記録し、DDL の種別ごとの到達性を固定する。SQL-80 のポインタ。親 #3696）

> **現状（#4328 で改めた）**: 本節の「決定」（ACL の対象に受理の経路を足さない意図的な拒否）は、未対応（受け皿は #4343。ACL 判定の write txn 対応が前提）へ改めた。「本節の意図的な拒否はその後も維持する前提」は失効し、#4343 が受理するときに該当テストを更新する。「注記の切り替え（D2）」の `intentional:` は #4327・#4328 で `tracked: #4343` へ戻った。種別ごとの到達性の実測表は今も有効。ACL の対象から同じ Tx の表が `42P01` になる形は別の形で、意図的な拒否のまま。以下は経緯として残し、現状は本注記と「#4155 の整理記録」「#3713 のまとめ」を正とする。

ACL の照会が要る主体（`Principal::needs_acl_lookup` が真。束縛済みで所有者相当でない。以下「ACL の対象」）が、DDL 済みの明示 Tx で流す拡張クエリの固定文言の `0A000` を、受け皿つき（追跡中）から意図的な拒否へ切り替えた。受理には変えない。#3744 が受理したのは、運用者権限つきの束縛ロール・初期ロールの全権限の主体（所有者相当。ACL を引かない）だけである。

- **決定**: ACL の対象には受理の経路を足さない（意図的な拒否）
- **理由（fail-closed）**
  - 確定済みカタログの ACL 判定は、同じ Tx で作った表・変えたスキーマ・変えた権限を知らない。受理すると古い判定で通す経路になる
  - 過剰拒否側（受理すべき文を拒否しうるが、誤った結果は返さない）で、テナント境界・権限の判定は緩めていない
  - ACL 判定そのものを write txn に対応させる作業は #3713 の子の範囲で、本 Issue では扱わない。本節の決定を見直すなら、その Issue で行う
- **拒否の形**
  - 段: Parse・Describe(S)・Bind・Execute（Describe(P) は portal の列情報を返すだけで拒否しない）。Parse は ACL → 名前解決の順で判定するため、付与の無い対象・存在しない対象は DDL を積まない Tx と同じ `42501`・`42P01`
  - SQLSTATE・文言: `0A000`・`not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet`（Tx が SCHEMA の DDL を積んだ後は `after SCHEMA DDL`）。対象の名前・テナント名・存在の有無・件数を含まない

### 種別ごとの到達性（実測）

「到達」は、ACL の対象が簡易クエリで DDL を積み、Tx が `InTransaction` のまま DDL 済みになること。権限ゲートの種別で決まる。世界は 2 ロール（`ra`: 運用者権限つき、`rb`: ACL の対象。`SELECT, INSERT, UPDATE` の付与済み）、拡張クエリは `SELECT n FROM tc`（Parse → Describe(S) → refresh → 同一性 → Bind → Describe(P) → 再検査 → Execute）。

| 種別 | ゲート | ACL の対象の DDL の結果 | 到達 | 拡張クエリ | 所有者相当（`ra`）の対照 |
| ---- | ------ | ---------------------- | ---- | ---------- | ------------------------ |
| 表・ビュー・索引・型・SEQUENCE・トリガ・ポリシー・ロールの CREATE・DROP・ALTER、`ALTER TABLE ... ENABLE ROW LEVEL SECURITY`、`CREATE SCHEMA`（要素つきを含む）、`CREATE FUNCTION`、`ALTER ROLE` | `ServerDdl` | 作成の段で `42501`（固定文言）・Tx は `Failed` | しない | 続く文は `25P02` | 受理（DDL を積める） |
| `DROP FUNCTION`・`ALTER TABLE ... OWNER TO`（関数は所有者になれない・対象が所有する表でも `42501`） | `ServerDdlOrOwner` | `42501`・`Failed`（対象が無ければ `42883`・`42P01`） | しない | 同上 | 受理 |
| `DROP SCHEMA`・`ALTER SCHEMA ... RENAME TO`（対象を `rb` が所有） | `ServerDdlOrOwner` | 成功・`InTransaction`（SCHEMA の DDL の印） | する | `0A000`（`after SCHEMA DDL`） | 同じ文言（拒否の段は Execute で Tx は `Failed`） |
| `DROP SCHEMA`（対象を `rb` が所有しない） | `ServerDdlOrOwner` | 所有者検査で `42501`・`Failed`（対象が無ければ `3F000`） | しない | `SAVEPOINT` まで戻せば印も戻り、拡張クエリは受理 | - |
| `GRANT`・`REVOKE`（`rb` が所有する表で実際に権限が変わる） | `bound_principal` | 成功・`InTransaction`（`guarded`） | する | `0A000`（`after DDL`） | `0A000`（`after privilege, policy, role or trigger DDL`） |
| `GRANT`・`REVOKE`（権限が変わらない・所有しない表） | `bound_principal` | 変わらない成功は印を巻き戻して成功、所有しない表は `42501` | 変わらない成功は到達しない（DDL 済みにならない） | 受理（基準と同じ） | - |
| `ALTER DEFAULT PRIVILEGES`（他ロールへの付与） | `bound_principal` | 成功・`InTransaction`（`guarded`） | する | `0A000`（`after DDL`） | - |
| `GRANT ra TO rb` 等のロールのメンバーシップ | `bound_principal` | `42501`・`Failed` | しない | - | 受理 |
| `CREATE TABLE ... AS`（#3856・#3859 で受理。DDL を積む前） | `ServerDdl` | 作成の段で `42501`（固定文言）・Tx は `Failed` | しない | 続く文は `25P02` | 受理（DDL を積める） |
| `REFRESH`/`DROP MATERIALIZED VIEW`・一時表の DDL | 許可リスト（ゲートより前） | 主体を問わず拒否・Tx は `Failed` | しない | - | 同じ結果（拒否は ACL の対象に固有でない） |

- **#3724 の実測表との関係**: #3724 は表の DDL だけを測り、「ACL の対象は作成の段で `42501`」とした。本節は種別を広げ、所有者なら通る種別（`DROP SCHEMA`・`ALTER SCHEMA ... RENAME TO`）・束縛ロールで通る権限の変更（`GRANT`・`REVOKE`・`ALTER DEFAULT PRIVILEGES`）は、ACL の対象でも DDL 済みの Tx に到達することを示した。設計記録の根拠は「到達できない」ではなく fail-closed に置く
- **到達した後の拒否の重なり**: 到達する種別は、現状 `guarded`（受け皿 #3713）・`schema_changed`（受け皿 #3700）でも閉じている。所有者相当の対照も同じ文言で拒否される。#3713・#3700 の子がこれらの Tx を開いた後は、ACL の門（`check_extended_enforced_after_ddl`）だけが障壁になる。本節の意図的な拒否はその後も維持する前提とし、開く側の Issue が `sql3818_acl_subject_ddl_reachability.rs` の該当テストを更新する
- **名前解決とゲートの順（観測。変更なし）**: 作成の段の `42501` は、対象の名前の解決が先に走る種別（`DROP SCHEMA`・`DROP FUNCTION`・`ALTER TABLE ... OWNER TO`・`GRANT`・スキーマ修飾の `CREATE TRIGGER`）では、対象が無いと `3F000`・`42883`・`42P01` になる。同じテナント内の名前解決の結果で、他テナントの情報を含まない（PG17 と同じ区別）。ゲートが先に走る種別は、対象の有無で文言が `to_string()` で完全一致する
- **注記の切り替え（D2。`tracked: #3713` → `intentional: docs/design/explicit-transaction.md`）**
  - `sql3551_txn_extended_after_ddl.rs` の `acl_subject_extended_statement_after_ddl_is_rejected`
  - `sql3723_txn_extended_copy.rs` の `extended_copy_with_an_acl_subject_after_ddl_is_still_rejected`
  - `sql3744_owner_equivalent_extended_after_ddl.rs` の `acl_subject_stays_rejected_with_a_fixed_message`
  - 前 2 本は固定文言の完全一致（`to_string()`）を追記した。所有者が DDL を積み、主体が同じ `SessionTransaction` で流す形はテスト上の形で、実接続では起きない。実接続で到達する形は新しいテストが固定する
- **新しいテスト**: `crates/engine/tests/sql_t40_up/sql3818_acl_subject_ddl_reachability.rs`（束ね先 `sql_t40_up`）
  - `acl_subject_cannot_stack_server_privilege_ddl_kinds_in_a_transaction`（到達しない種別。対象の有無で文言が一致）
  - `acl_subject_name_resolution_after_the_gate_stays_in_tenant`（名前解決が先に走る種別の絶対値）
  - `ddl_kinds_rejected_before_the_gate_do_not_depend_on_the_principal`（許可リストの拒否は主体を問わない）
  - `acl_subject_noop_privilege_ddl_keeps_extended_statements_accepted`（変わらない成功は受理）
  - `acl_subject_failed_ddl_rolled_back_to_a_savepoint_keeps_extended_statements_accepted`（`SAVEPOINT` まで戻せば受理）
  - `acl_subject_reaches_ddl_through_owner_and_grant_kinds_and_stays_rejected`（到達する種別。`tracked: #3713, #3700` と `intentional:`。所有者相当の対照・付与の無い世界・基準つき）
- **対象外**: ACL の対象の拡張クエリの受理・ACL 判定の write txn 対応は #3713 の範囲。`tracked: #3713` のまま残す他のテスト（`sql3724_bound_role_same_txn_table.rs`・`sql3744_acl_change_between_parse_and_execute.rs`・`sql3738_roles_matrix.rs`・`sql3743_roles.rs`・wire の `wire_sql3723_txn_extended_copy.rs`）は `guarded` 等の拒否と混在しうるため切り替えない
- **変えていないもの**: production の挙動・文言・依存・`unsafe`・公開 API・CI 構成。`txn_ddl.rs` の `check_extended_enforced_after_ddl` の doc コメントの参照先だけを書き換えた

## #3822 の実装記録（Bind の後に DDL・`ROLLBACK TO` が入った portal の Execute の拒否を意図的な差として記録する。SQL-80 のポインタ。親 #3697）

- **決定**: Bind の時点と Execute の時点で Tx のカタログの版が食い違う portal は、固定文言の `0A000`（`the portal was bound before DDL in this transaction; bind it again`）で拒否する。拒否は Tx を `Failed` にし、部分適用は残さない。DDL を積んだ Tx でも、Bind し直せば受理する。再計画（Execute の時点での再 Parse）は実装しない。#3827 の「#3822 の決定」はこの文を指す。判定は `crates/engine/src/core/txn_ddl.rs` の `check_prepared_portal_after_ddl_inner`
- **根拠**
  - PG17 も Bind 済み portal を Execute で透過に再計画しない。利用中の表への DDL は DDL の段で `55006`、savepoint の中で Bind した portal は `ROLLBACK TO` の後に `34000`（#3815 の実測）。再計画しない点は本実装と同じ方針である
  - wire-server の `Portal` は、束縛済みの `ParsedSql` と準備済み文のスナップショット（`prepared_snapshot`）・束縛済みバイト数（`bound_bytes`）を持ち、生の Bind 値を持たない。Execute の時点で再計画するには、wire 側に Bind 値の保持と上限管理（`MAX_BOUND_PARAM_BYTES_PER_SESSION` 系）を足す必要があり、規模が大きい
- **形ごとの差**（PG17 の値は「後続の記録（#3815）」の `bound_portal` 表。記号も同じ）

| 形 | PG17 | 本実装 | どちらが寛容か | 扱い |
| -- | ---- | ------ | -------------- | ---- |
| (a) SELECT の portal を Bind した後の DDL | DDL が `55006`。後の Execute は `25P02` | DDL は成功。Execute が `0A000` | 同じく拒否。段だけが違う | 意図的。古い portal を実行しない |
| (b) INSERT の portal（未 Execute）の後の DDL | DDL は成功。Execute は `42804` | Execute が `0A000` | 本実装の方が厳しい | 意図的（過剰拒否側） |
| (c) UPDATE の portal（未 Execute）の後の DDL | `ADD COLUMN` は `UPDATE 1`、`ALTER COLUMN TYPE` は `42804` | Execute が `0A000` | 本実装の方が厳しい | 意図的（過剰拒否側） |
| (e) 別の表への `ADD COLUMN` の後の Execute | 全行を返す | `0A000` | 本実装の方が厳しい | 意図的（過剰拒否側。版は表ごとでなく Tx のカタログ全体で見る） |
| (d) `E pX 1` で途中まで読んだ SELECT の portal の後の `ADD COLUMN` | DDL が `55006` | DDL は成功。続きの行を返す | 本実装の方が寛容 | 意図的。返すのは最初の Execute の時点で計算済みの行（`PortalState::Suspended` の `PortalRows`）で、続きの読み出しは版の照合を通らない。新しい計画は実行しない |
| (g) `SAVEPOINT` の後に Bind した portal を、DDL なしの `ROLLBACK TO` の後に Execute | `34000` | 全行を返す | 本実装の方が寛容 | 意図的。版が一致する portal の行を返す |
| (h) `SAVEPOINT` の前に Bind。savepoint の中の DDL の後に `ROLLBACK TO` して Execute | DDL が `55006`。Execute は全行 | DDL は成功。Execute は全行 | DDL の段だけの差 | 意図的。版が戻れば一致する |
| (i) `SAVEPOINT` → Bind → DDL → `ROLLBACK TO` → Execute | DDL が `55006`。Execute は `34000` | Execute は全行を返す | 本実装の方が寛容 | 意図的。版が一致する portal の行を返す |

- 寛容側の (d)・(g)・(h)・(i) が返すのは、同じテナント・同じ権限で Bind した portal が元の Bind の時点の計画で返す行である。テナント境界・権限の判定には影響しない
- 厳しい側の (a)〜(c)・(e) は fail-closed で、受理すべきものを拒否しうるが、誤った結果は返さない。固定文言は表名・列名・SCHEMA 名・値を含まない
- **COPY の portal**: `arm_copy_target` も同じ判定を共有する。`sql3723_txn_extended_copy.rs` が 3 形（Bind の後に DDL が入った portal・`ROLLBACK TO` が入った portal・DDL の前に Bind した portal）を `0A000` で固定し、宛先に行は残らない。wire 越しの同じ形は `wire_sql3723_txn_extended_copy.rs`
- **同名の表を後から作る形**: Bind の後に `search_path` の先順位の SCHEMA へ同名の表ができても、別の表へ書かず `0A000`。fail-closed の安全弁で、「Bind し直せば通る」とは限らない（SCHEMA 配下の関係を作った Tx の門 `ddl_schema_relations_created` が別に効く）。`extended_copy_never_writes_to_a_same_named_table_created_after_bind` が固定する
- **名前なしの portal**: 照合しない。本実装の判定は portal 名に依らず、版だけを見る。PG17 は名前なしの portal を次の Parse・Bind や簡易クエリで破棄する。ドライバ（`scripts/pg17_compare.py`）は変えない
- **対応しない案**（採るならオーナー判断で別 Issue）: DDL の段で `55006` を返す案、`ROLLBACK TO` で savepoint の中の portal を破棄して `34000` にする案
- **注記の切り替え**
  - `tracked:` → `intentional: docs/design/explicit-transaction.md`: `sql3551_txn_extended_after_ddl.rs` の `portal_bound_before_ddl_is_rejected_at_execute`・`rollback_and_rollback_to_invalidate_statements_parsed_in_the_ddl_window`、`sql3744_owner_equivalent_extended_after_ddl.rs` の `portal_bound_before_ddl_is_rejected_until_bound_again`、`sql3723_txn_extended_copy.rs` の `extended_copy_portal_bound_at_another_version_is_rejected`・`extended_copy_never_writes_to_a_same_named_table_created_after_bind`、wire-server の `wire_sql3723_txn_extended_copy.rs` の `extended_copy_portal_bound_before_more_ddl_is_rejected_over_the_wire`（受入基準の列挙外だが、engine の同じ形を wire 越しに固定するテスト）
  - `#3697` → `#3691`（受け皿の親の付け替え。子は #3827・#3828・#3829）: sql3718・sql3735・sql3717（engine・wire）の拡張クエリの受理待ちの注記と、sql3551 の `extended_and_simple_paths_agree_after_ddl`
  - `rewind_positions` の「Parse を DDL の窓で行い、`ROLLBACK`・`ROLLBACK TO` の後に Bind・Execute」の行は、Bind 済み portal ではなく再 Parse の照合の形なので、受け皿を #3822 から #3697 へ付け替えた
- **変えていないもの**: production の挙動・文言・依存・`unsafe`・公開 API・CI 構成。`txn_ddl.rs` のコメントの参照先を足しただけ

## #3824 の実装記録（DDL 済みの Tx で消えた列を指す INSERT・UPDATE の SQLSTATE を PG17 の実測に揃える。SQL-80 のポインタ。親 #3697）

- **決定**: 再 Parse の照合（`refresh_prepared_src_view`）が `$n` の型の食い違いを見つけたとき、Tx の版が食い違う場合（`view_stale`）に限り、拒否の SQLSTATE を次の順で細かくする。拒否の地点は変えず、比較を緩めることも Execute へ通すこともしない（受理は広げない）。実装は `crates/engine/src/core/refresh_param_diag.rs`
  1. Parse 時に列へ解決していた `$n` が再 Parse で列に解決できなくなった（`Text`・`Declared`・`VectorText` へ倒れた）なら、名前を含まない固定文言の `42703`（`SqlSurfaceError::PreparedColumnVanished`。文言は `column referenced by the prepared statement no longer exists; re-prepare the statement`）。列の改名でも同じ判定になる（PG17 も `42703`）
  2. Parse 時の型（宣言があれば宣言、無ければ公告した型を `DeclaredParamType` へ写したもの。PG17 の「引数の型は Parse 時の OID のまま再解析」に当たる）を宣言として再 Parse し直し、`42804`・`42883` の型の食い違いが返ればそれをそのまま返す。文言は `$n` と型名だけで名前を含まない
  3. 上のどちらでもなければ従来の `0A000`。再解析が成功する形（拡がる型変更など）の受理は #3823 の担当で、ここでは受理しない。宣言へ写せない型（ベクトル系・配列・ENUM 等）も `0A000`
- **fail-closed と境界**: 判定に使うのは再 Parse が自テナントの重ね見で計算した結果だけで、新しいカタログ照会を足さない。束縛ロールの `0A000` と刻印テナントの照合より後に置く。エラーは既存の scrub の出口を通る。3 テナントの結合テスト（`sql3824_vanished_column.rs`）で、他テナントの行・SCHEMA の有無で alice の応答が変わらないことを固定した
- **形ごとの差**

| 形 | PG17 | 本実装 | 扱い |
| -- | ---- | ------ | ---- |
| 足し直し無しの消えた列（`DROP COLUMN`・`ROLLBACK TO`）の Bind・Execute | Bind で `42703` | Bind で固定文言の `42703` | 一致 |
| 足し直し（BIGINT）の後の Bind・Execute（TEXT で Parse。宣言の有無を問わない） | `42804` | `42804` | 一致 |
| 4 種の Describe(S) | Parse 時の引数 OID のまま成功 | Bind と同じ `42703`・`42804` | 意図的な差 |
| COMMIT の後の autocommit で `DROP COLUMN k` の後の `k` への INSERT | Bind で `42703` | Bind は成功し Execute が `42703` | 意図的な差（段だけ） |

- **意図的な差の理由**
  - Describe(S): Execute できない文の `ParameterDescription` を公告しない（fail-closed）。直後の Bind で同じ SQLSTATE になり行は書かない。返す情報はセッション自身のカタログに閉じ、名前を含まない。Describe だけを成功させると Describe と Bind の照合を分けることになり、#3717 の「判定を 2 か所に持たない」原則と衝突する。#3823 が Describe の公告方針を変えたときは同じ扱いへ寄せうる
  - autocommit の段の差: SQLSTATE は一致し、行は書かない。Bind で揃えるには版を持たない autocommit の Bind すべてで再 Parse するか、スキーマの世代を照合する必要があり、Tx 外の拡張クエリ全体に効く広い変更になるため行わない
- **#3823 の範囲への波及**: 手順 2 は機構として汎用で、足し直しと `ALTER COLUMN TYPE` を区別できない（カタログは列の同一性を持たない。PG17 も両者で同じ `42804`）。このため `sql3745_param_type_matrix.rs` の宣言なしの `st`（TEXT→BIGINT）の INSERT・UPDATE（`42804`）・WHERE（`42883`）と、宣言なしの `bt`（BIGINT→TEXT）の WHERE（`42883`）の 4 セルも `0A000` から PG17 の実測値へ変わった（拒否から別の拒否への変化で、受理は増えない）。`0A000` のセルが残るので同テストの `tracked: #3697` は外していない。#3823 が受理を足すときは、`diagnose_param_type_change` の再解析が成功した場合を受理へ広げればよい
- **注記の切り替え**: `sql3551_txn_extended_after_ddl.rs` の `insert_naming_a_rolled_back_or_dropped_column_fails_and_writes_nothing` と `sql3745_scenarios.rs` の `simple_query_and_reparse_naming_a_vanished_column_fail_with_42703` は `tracked:` を外した。`insert_and_update_naming_a_vanished_column_are_rejected_and_write_nothing`（Describe の拒否を固定）は `intentional: docs/design/explicit-transaction.md` へ切り替えた。wire-server の `sql3745_txn_param_type_change.rs` は、消えた列の autocommit の形を専用テスト（`intentional`）へ切り出し、Tx の中の消えた列（`E` と `ROLLBACK TO` の復帰）のテストを足した
- **PG17 照合**: `scripts/pg17_compare.sh scripts/pg17_compare/txn_ddl/vanished_column.scn` の再実行は未検証（この実装環境では実行していない）。上の表は #3815 の実測値に基づく
- **対象外**: 型変更の再解析での受理と Describe の引数 OID を Parse 時のままにすること（#3823）、`RETURNING` 句の `$n` と修飾の有無による `ON CONFLICT` の差（#3697）、Bind 済み portal（#3822 で意図的として決着済み）

## #3854 の実装記録（DDL 済みの Tx の `DO`・最上位のルーチン呼び出しの `0A000` を意図的な拒否として記録する。SQL-80 のポインタ。親 #3729）

DDL を積んだ明示 Tx の `DO` と最上位のルーチン呼び出しは、受理せず `0A000` で拒否する。オーナーの決定（#3729 の Issue コメント、2026-12-02）。追跡中の注記（`tracked: #3533`・`tracked: #3729`）を `intentional: docs/design/explicit-transaction.md` へ切り替えた。受理には変えない。

- **理由（fail-closed）**: `DO` とルーチンの本体は、確定済みのカタログを読む（`%TYPE` の解決・`42702` の検査・表のスキーマ・権限・ポリシー）。同じ Tx の DDL を本体に読ませると、確定済みの権限・ポリシーとの境界が崩れうる。拒否は過剰拒否側（受理すべき文を拒否しうるが、誤った結果は返さない）で、テナント境界・権限の判定は緩めていない。PG17 は受理するので、PG17 との既知の差である。トリガ本体だけが同じ Tx の DDL を読む（#3719）のとは、この点が違う
- **拒否する形**: 判定は `check_post_ddl_statement`（許可リスト。`txn_ddl.rs`）。許可リストに入らない形は最後の腕で拒否される。

| 形 | 入口 | SQLSTATE | 文言 |
| -- | ---- | -------- | ---- |
| `DO` | 簡易クエリ・拡張クエリ | `0A000` | 接頭辞 `not supported inside an explicit transaction:`（コロンの後に空白）の後に Tx の状態で 4 種（下記） |
| FROM の無い最上位の `SELECT f(...)`（`ConstSelect` でルーチンを呼ぶ形） | 簡易クエリで固定。拡張クエリも同じ判定を通る | `0A000` | 同上 |
| `CALL` | 最上位の `CALL` 文を解析する経路が無い（コード読みで確認。DDL に依らない拒否で、本節の判定経路ではない） | - | - |

- 文言の本文は Tx の状態で変わる。通常（表・索引・VIEW・SEQUENCE 等の DDL の後）は `this statement is not supported after DDL inside a transaction block yet`、SCHEMA の DDL の後は `... after SCHEMA DDL inside a transaction block yet`、SCHEMA 配下の表の DROP の後は `... after dropping a table inside a schema in a transaction block yet`、権限・ポリシー・ロール・トリガの DDL の後は `... after privilege, policy, role or trigger DDL inside a transaction block yet`
- 拒否した Tx は `Failed` になる。文言は名前・テナント・存在・件数を含まない。新しい文言は作っていない
- 将来 `CALL` を受理する場合も、DDL 済みの Tx では本節の決定に従う
- **対照**: DDL の無い Tx の `DO`・ルーチン呼び出しは、確定済みカタログを読んで従来どおり実行する（`sql3719_txn_trigger_body_schema.rs` の `do_block_and_routine_without_ddl_read_the_committed_catalog`、`sql3742_txn_restart_numbering_entries.rs` の `do_block_in_a_plain_txn_numbers_from_the_shared_position`）
- **線引き**
  - UPDATE・DELETE の WHERE のルーチン呼び出しは別の形で、#3857（調査 #3852）が扱う。本節の対象外
  - FROM・WHERE つき SELECT のルーチン呼び出しは autocommit でも同じ拒否で、DDL に依らない（`sql3720` の `same = true` の形）
  - `INSERT ... SELECT` の内側のルーチン呼び出しは #3695 で本体の段の文言にそろえた
  - `DO`・PL/pgSQL 本体の中の DDL は別の決定（`tests/table_rls/sql80_txn_security_ddl.rs` の `ddl_inside_do_blocks_stays_unsupported`）
- **注記の切り替え**（`intentional: docs/design/explicit-transaction.md`）
  - 付け替え: `sql3719` の `do_block_and_routine_after_ddl_stay_rejected`（`tracked: #3729` から）、`sql3742_txn_restart_numbering_entries.rs` の `do_block_after_restart_stays_rejected_and_leaves_numbering_untouched`、`sql3740_drop_constraint_boundaries.rs` の `routine_calls_after_drop_constraint_are_gated_not_stale`、wire の `wire_sql3742_txn_restart_copy.rs` の `wire_extended_insert_numbers_and_do_stays_rejected_after_restart`（いずれも `tracked: #3533` から）
  - 追加（ほかの形の `tracked:` は残す）: `sql3720` の `trigger_bodies_routines_and_cursors_never_read_the_dropped_view`（カーソルの `FETCH` は #3533 のまま）、`sql3718`・`sql3735`・`sql3736` の `forms_that_stay_rejected_after_ddl`（`DO` の行）、`sql3549_txn_after_drop.rs` の `unwired_forms_after_drop_stay_rejected_with_0a000`
  - 既に意図的な拒否だった `sql80_txn_ddl_savepoint.rs` の `do_block_after_ddl_is_still_rejected_with_0a000` の根拠も本節
  - 古い記録（#3719・#3742・#3772・#3717）の `DO`・ルーチンの受け皿の記述は、本節で意図的な拒否に改めた
- **受け皿の付け替え**（#3729 の受入基準 3）: `sql80_txn_table_ddl.rs` の `routine_call_in_update_or_delete_after_ddl_is_rejected` を #3857、`quoted_reserved_word_table_names_resolve_to_the_earlier_path_table_after_ddl`（予約語の名前は決定まで）を #3729 へ
- **見直す場合**: 別 Issue で行う（本体の読み取り元を write txn に切り替える方式。ACL・ポリシーの判定の扱いは #3713 と関係する）
- **変えていないもの**: production の挙動・文言・依存・`unsafe`・公開 API・CI 構成。テストの本体・アサーションも変えていない

## #3770 の実装記録（`dropped` の Tx の `INSERT ... VALUES` のトリガ発火。SQL-80・TABLE-45 のポインタ。親 #3692）

- **目的**: 表・索引・ビューを DROP した Tx（`dropped`）の `INSERT ... VALUES`（`ON CONFLICT DO UPDATE` を含む）は、対象表に INSERT（`DO UPDATE` なら UPDATE も）のトリガがあると `check_post_ddl_triggers` が書き込みの前に固定文言の `0A000` で拒否していた。この腕を外し、実行本体の発火に任せる。`EXPLAIN ANALYZE INSERT ... VALUES` は内側の DML が同じ判定を通るため一緒に開く。
- **根拠**: INSERT 起点のトリガの計画（`plan_insert`・`plan_upsert_triggers`・`plan_row_triggers`）・型解決・衝突検査・本体の名前解決は、同じ Tx の write txn を読む（#3719）。`ON CONFLICT DO UPDATE` が波及させる子表の走査は実行本体の 1 回だけになり、事前判定の走査との重なりは無くなる。`dropped` でない DDL 済みの Tx の INSERT は元から判定しない。
- **残した腕**: `INSERT ... SELECT`（#3771）・`UPDATE ... FROM`・`DELETE ... USING`・`MERGE`（#3692）は、結合実行器・MERGE の発火を検証していないため事前拒否のまま残す（外すと検証の無い fail-open になる）。`COPY FROM` の `dropped` の拒否は #3773 で外した（「#3773 の実装記録」）。子表の STATEMENT トリガは autocommit と同じ固定文言の `0A000`（注記の仕分けは #3772）。
- **要対応**: #3771 は `check_post_ddl_triggers` を関数ごと撤去する計画だが、`UPDATE ... FROM`・`DELETE ... USING`・`MERGE` の発火を担う open の受け皿は #3692 のみ。撤去の前に 3 形の発火の検証が要る。
- （追記: #3983 で解消）3 形の発火は #3979〜#3981 で検証・受理し、関数・呼び出しは #3983 で撤去した。
- **テナント境界・権限**: トリガは自テナントの定義だけを引く。権限ゲート（`42501`）が先に作用する順序は変えていない。未コミットの INSERT・監査行は別テナントに見えない。
- **テスト**: `crates/engine/tests/sql_t40_up/sql3770_txn_dropped_insert_triggers.rs`（3 種の DROP × BEFORE・AFTER × ROW・STATEMENT、`ON CONFLICT DO UPDATE` の発火件数、NEW の書き換え・DO NOTHING・同 Tx の再送、トリガ無しの回帰、ROLLBACK・SAVEPOINT、失敗した文、3 テナント。簡易・拡張クエリを DROP 確定済みの世界のオラクルと突き合わせる）、`crates/wire-server/tests/wire_proto/sql3770_txn_dropped_insert_triggers.rs`（psql 形の COMMIT・ROLLBACK のタグ、暗黙 Tx の巻き戻し、別テナントの不可視）。更新した固定: `sql3549_txn_after_drop.rs`（INSERT トリガ付きの拒否の段を削除）、`sql3721_txn_explain_after_drop.rs`（`EXPLAIN ANALYZE INSERT` を発火・オラクル一致へ）。
- **対象外**: 束縛ロールの行列・中断（`57014`）の確認点の掃引・世代キャッシュの ROLLBACK 後再利用・poll 回数の一致の固定は本 PR では未実装（受け皿は #3692）。
- （追記: #3983 で解消）束縛ロール・中断・世代キャッシュ・poll 回数は #3982 と #3983（`trigger_walk_overlap`）で固定した。

## #3773 の実装記録（`dropped` の Tx の `COPY ... FROM STDIN`。簡易クエリのみ。SQL-80 のポインタ。親 #3694）

- **変更**: `txn_ddl::check_post_ddl_copy` が入口と方向（`PostDdlCopyEntry`）を受け取る。`dropped`（表・索引・ビューの DROP）の Tx を開けるのは、簡易クエリの開始（`begin_copy_in_txn_unscrubbed`）で字句列から `COPY <名前> [(<列>)] FROM` と肯定的に確定できたときだけ。トリガは #3770 と同じ規則で、commit 時の実行本体（`commit_copy_in_txn_in_session` → `enter_for_copy_commit` の重ね見の下）で発火する。
- **ゲートの分割**: (1) 入口の肯定判定 `is_copy_from_stdin_form`（未解決の字句列。修飾名は `QualifiedIdent` のまま読む。字句解析の失敗・`COPY (` の問い合わせ形・未知の形は偽）。解決済みの字句列を前提とする `is_copy_to_statement` の否定では、修飾名の `COPY ... TO` が通る（fail-open）ため使わない。(2) 拡張クエリは `arm_copy_target` が `Extended` を渡し、`dropped` は従来どおり `0A000`（受け皿は親 #3694）。(3) 多重防御として、開始が `from_stdin` でないのに `dropped` の Tx で通った場合は結果を返さず固定文言の `0A000` にする。
- **残した拒否**: `dropped` の `COPY ... TO` は #3774 で受理（方向の字句判定 `is_copy_from_stdin_form` はそこで撤去）。拡張クエリの `dropped`（#3694）・`removed`（matview を道連れにした DROP。#3787。所有 SEQUENCE の道連れは #3780 で `dropped`）・SCHEMA 配下の DROP（#3700）・権限等の guarded（#3713）は、固定文言の `0A000` のまま（名前・存在を含めない）。
- **実測**: `dropped` の Tx の `COPY FROM` は、DDL を先に確定させた世界のオラクルと、件数・SQLSTATE・Tx の状態・終端後の行が一致する。消えた表・ビューへの `COPY FROM` は `42P01`。`search_path = public, s` で `public.t` を DROP した後の `COPY t` は、オラクルと同じく後順位の `s.t` へ解決する（同じ Tx で作った `public.t` へ書く場合は `s.t` は不変）。一時表への `COPY FROM` は `dropped` でない DDL 済みの Tx と同じ経路を通る（専用のテストは未実装）。
- **走査コスト**: `enter_for_copy_commit` は `path_active = true` の定数のまま。`dropped` の Tx では `may_lose_views` が真になり、commit 区間ごとに非表の関係のキーの走査が 1 回走る。応答は変わらず、差は走査コストと中断の確認点の数だけ。
- **テナント境界・権限**: guarded・SCHEMA の DDL の拒否は変えない。他テナントの SCHEMA を指す `COPY` の SQLSTATE・文言は、誰も持たない世界と一致する。未コミットの行・監査行は別テナントに見えない。
- **テスト**: `crates/engine/tests/sql_t40_up/sql3773_txn_dropped_copy_from.rs`（3 種の DROP × トリガ 4 形 × `USING OPERATION_ID` の有無、既定値・CHECK・生成列、同 Tx の再送、消えた表・ビュー、`search_path`、失敗と `ROLLBACK TO` からの復帰、巻き戻しの各形、同 Tx で作った表へ書くトリガ本体、3 テナント、拒否の固定）と単体テスト `is_copy_from_stdin_form`、`crates/wire-server/tests/wire_proto/sql3773_txn_dropped_copy_from.rs`（psql 形の COMMIT・ROLLBACK、`CopyFail`、切断、暗黙 Tx の原子性、拡張クエリの拒否）。`sql3550_txn_explain_copy.rs` の拒否固定を `COPY TO`（#3774）と `COPY FROM`（受理）に仕分けた。`sql3737_common` に `COPY` を流す `copy_in` を足した。
- **対象外**: 中断（`57014`）の確認点の掃引・世代キャッシュの ROLLBACK 後再利用・束縛ロールの行列・一時表の `COPY FROM` の専用テスト・拡張クエリの `dropped` の受理は本 PR では未実装（受け皿は親 #3694）。
- （追記: #4047 で固定）中断（開始段・確定段の確認点・poll・期限切れと、取り込み中の実時間の期限切れ）・世代キャッシュの ROLLBACK 後再利用・束縛ロールの結果表・一時表の `COPY FROM`／`COPY TO` の専用テストは #4047 で固定した。拡張クエリの `dropped` の受理は #4046 で済み。

## #3771 の実装記録（`dropped` の Tx の `INSERT ... SELECT` のトリガ発火。SQL-80・TABLE-45 のポインタ。親 #3692）

- **目的**: `dropped` の Tx の `INSERT ... SELECT`（`ON CONFLICT DO UPDATE`・`EXPLAIN ANALYZE` を含む）は、対象表に INSERT（`DO UPDATE` なら UPDATE も）のトリガがあると `check_post_ddl_triggers` が書き込みの前に固定文言の `0A000` で拒否していた。この腕を外し、実行本体の発火に任せる。
- **根拠**: `insert_select_exec` の書き込みは `WriteTarget::InTxn(write_txn)` で、トリガの計画・本体の名前解決・子表の走査は同じ Tx の write txn を読む（#3719・#3770）。`ON CONFLICT DO UPDATE` の子表走査は実行本体の 1 回だけになる。
- **撤去しなかったもの（意図的に未達の受入基準）**: `check_post_ddl_triggers` の関数・呼び出し、`reject_referential_child_triggers_interruptible`、`catalog/dependency.rs` の単体テストは残す。`UPDATE ... FROM`（#3718）・`DELETE ... USING`（#3735）・`MERGE`（#3736）の腕は、結合実行器・MERGE の発火を検証しないまま足した事前拒否で、外すと検証の無い fail-open になる（P0）。3 形の発火の検証と関数の撤去の受け皿は #3692。
- （追記: #3983 で解消）関数・呼び出し・`reject_referential_child_triggers_interruptible` は #3983 で撤去し、`dependency.rs` の単体テストは `trigger/plan_walk_tests.rs` へ移した。
- **テナント境界・権限**: トリガは自テナントの定義だけを引く。権限ゲート（`42501`）の順序は変えていない。未コミットの挿入・監査行は別テナントに見えない。
- **テスト**: `sql3771_txn_dropped_insert_select_triggers.rs`（3 種の DROP × BEFORE・AFTER × ROW・STATEMENT、0 行の文トリガ、`DO UPDATE` の発火件数、NEW の書き換え、ROLLBACK・SAVEPOINT、失敗した文、3 テナント、子表への波及。簡易・拡張クエリを DROP 確定済みの世界のオラクルと突き合わせる）。更新した固定: `sql3549_txn_after_drop.rs`・`sql3722_txn_explain_insert_select.rs`（拒否から発火・オラクル一致へ。`tracked:` を外した）。
- **対象外**: 3 形の発火の検証と関数の撤去（#3692）、トリガ本体のカタログの棚卸しと子表の STATEMENT トリガの注記の仕分け（#3772）、`COPY FROM`（#3773）、中断（`57014`）の確認点の掃引・世代キャッシュ・wire の補強（#3692）。
- （追記: #3983 で解消）3 形の発火は #3979〜#3981 で検証・受理し、関数・呼び出し・`reject_referential_child_triggers_interruptible` は #3983 で撤去した。`dependency.rs` の単体テストは `trigger/plan_walk_tests.rs` へ移した。中断・世代キャッシュ・wire の固定は #3982、走査の重なりの固定は #3983（`trigger_walk_overlap`）。

## #3772 の実装記録（トリガ本体・参照アクションが読むカタログの棚卸しと固定、トリガ系の拒否の注記の仕分け。SQL-80・TABLE-45・RLS のポインタ。親 #3692）

- **目的**: DDL 済みの Tx で発火するトリガの本体が、同じ Tx の DDL の後の列・表・ビュー・SEQUENCE・ENUM 型・関数を読むことを棚卸しして固定し、トリガ系の拒否固定テストの `tracked: #3533` を仕分ける。#3737 の棚卸し表（「発火経路の読み取り元の棚卸し」）へ 5 行を足した。
- **棚卸しの結論: 食い違いなし（src は変更しない）**。起点 4 種（UPDATE・DELETE・INSERT VALUES・INSERT SELECT）× 本体 9 形（同じ Tx で足した列・落とした列・DROP 済みの表・DROP 済みのビュー・同じ Tx で作った SEQUENCE・同じ Tx で作った ENUM 型と列の表・語彙外のラベル・本体内の ENUM キャスト・ルーチン呼び出し）× `dropped`（DROP TABLE を足した形）の全組み合わせで、簡易・拡張クエリとも、比較対象の世界（同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx）と結果・タグ・SQLSTATE・Tx 内の観測・終端後の状態が一致した。古いカタログを読んで受理する経路は見つからなかった。確認として、`overlay_view_absent` を常に偽にする変異で `body_reads_match_the_committed_ddl_oracle` が落ちることを確かめた（コミットしない）。
- **比較対象と一致しない形（拒否側。受け皿つきで固定）**: 生きているビューを読む本体（固定文言の `0A000`。比較対象は受理）と同じ Tx で作ったビューを読む本体（`42P01`）は #3769、`DROP SEQUENCE` の後は #3779（いずれも `removed` で起点の文が本体より前に `0A000` で閉じ、部分適用・採番の消費なし）。`DROP TYPE` の後は #3781 で受理した。
- **実測で分かったこと**: PL/pgSQL の本体の埋め込み SQL は、スキーマ修飾名（`INSERT INTO s.par ...`）と `nextval('bs.sq')` を `CREATE FUNCTION` の段で拒否する。他テナントの SCHEMA を指す本体は、`search_path` に SCHEMA を足した未修飾名で書く（`sql3719` の作法と同じ）。本体内の ENUM キャスト（`'a'::mood`）は DDL の有無によらず `42704`。`BEFORE ROW` トリガ本体が `RETURN NULL` だと行の更新が取り消される（テストの本体は `NEW` を返す）。
- **注記の仕分け**（`tracked: #3533` の付け替え。Issue 本文が受け皿に挙げた #3718・#3735 は close 済みのため、`UPDATE ... FROM`・`DELETE ... USING` の発火の受け皿は #3718・#3735 の実装記録どおり #3692 を使う）:

| テスト | 旧 | 新 | 理由 |
| ------ | -- | -- | ---- |
| `sql80` の `triggers_firing_from_update_delete_after_ddl_match_the_committed_ddl_oracle` | `tracked: #3533, #3692` | 注記なし（受理側） | 拒否と受理が混在していたため、2 形（`update-from`・`delete-using`）を別テストへ分けた |
| `sql80` の `update_from_and_delete_using_with_triggers_after_ddl_stay_rejected`（新設） | — | `tracked: #3692` | 結合実行器の発火の検証が #3692 の受け皿 |
| `sql80` の `referential_actions_propagate_trigger_events_after_ddl` | `tracked: #3533` | 注記なし（受理側） | 子表の文トリガの 1 形を別テストへ分け、受理側の `0A000` の語彙を除いた |
| `sql80` の `statement_trigger_on_a_cascade_child_is_rejected_in_both_worlds`（新設） | — | `intentional: docs/design/trigger-execution-model.md` | PG の RI の内部クエリごとの文トリガの回数を再現できない（「PostgreSQL との差分」）。DDL の有無によらず書き込みの前に拒否 |
| `sql80` の `trigger_firing_after_ddl_is_tenant_scoped_and_recoverable_in_a_savepoint`・`trigger_firing_uses_the_search_path_resolved_table`・`cancellation_during_trigger_rejection_is_57014_and_recoverable_with_rollback_to` | `tracked: #3533` | 注記なし | 本体の非コメント行に拒否の語彙が無く、拒否を固定していない |
| `sql80` の `temp_table_statements_are_not_subject_to_persistent_trigger_rejection` | `tracked: #3533, #3738`（#3738 は close 済み） | `intentional: docs/design/temp-table.md` | 一時・永続の混在 `TRUNCATE` の固定文言の `0A000` を絶対値で固定。根拠は「一時表と永続の関係の混在」 |
| `sql3737_fk_ddl_misc` の `statement_trigger_on_a_referential_child_fails_the_tx_without_partial_effects` | `tracked: #3533` | `intentional: docs/design/trigger-execution-model.md` | 上と同じ根拠 |
| `sql3737_boundary_texts` の `fixed_rejection_texts_do_not_vary_with_the_target` | `tracked: #3533` | `intentional: docs/design/trigger-execution-model.md, docs/design/trigger-statement-truncate.md` | 子表の文トリガは前者、`RESTART IDENTITY` と TRUNCATE トリガの組み合わせは後者が根拠 |
| `sql3719` の `do_block_and_routine_after_ddl_stay_rejected` | `tracked: #3533` | `tracked: #3729` | `DO`・ルーチンの読み取り元の判断は #3729 |

（追記: #3983 で確認）上の表の `update_from_and_delete_using_with_triggers_after_ddl_stay_rejected`（`tracked: #3692`）は #3979・#3980 で受理側へ更新済みで、現在の `crates/` に `tracked: #3692` の注記は無い。

- **根拠の文書の確認**: `trigger-execution-model.md`「PostgreSQL との差分」の子表の文トリガの行に、DDL の有無によらず書き込みの前（対象が 0 行でも）に固定文言で拒否し部分適用を残さない旨を追記した。
- **越境・巻き戻し・中断**: `sql3772_tenants_rewind_cancel.rs`。alice の本体は bob・carol の行・定義（同名の SCHEMA・表・ビュー・SEQUENCE・ENUM 型・関数）を読み書きせず、他テナントの SCHEMA のオブジェクトを指す本体の応答（`42P01`・`42883` と文言）は誰も持たない世界と一致する。巻き戻し 6 形（COMMIT・ROLLBACK・DDL の前の SAVEPOINT への `ROLLBACK TO`・DDL の後の SAVEPOINT への `ROLLBACK TO`・積み直し・起点が途中で失敗する形）を Tx の中と終端後の autocommit の両方で固定。中断は確認点・poll の全位置と既に過ぎた期限で `57014`・部分適用なし・`ROLLBACK TO` で復帰。
- **guarded・`schema_changed` の印**: トリガ・関数・権限・ポリシーの DDL の後と SCHEMA の DDL の後は、起点の文が本体より前に `check_post_ddl_statement` で閉じる（#3713・#3700）。固定は `sql3737_boundary_texts` の `statements_after_trigger_privilege_role_and_schema_ddl_stay_closed` と `sql3737_function_replace` が担い、本変更では足さない。
- **テナント境界・権限**: 権限ゲート・RLS・テナント境界の検査は変えていない（src 無変更）。固定文言は名前・件数を含まない。
- **対象外**: ビュー経由の読み取りの受理（#3769）、トリガ・関数・権限・ポリシーの定義変更の後の本体の読み取りと `defer_not_null_scope_for_update`（#3713）、SCHEMA の DDL の後（#3700・#3699）、PL/pgSQL の本体の式位置の `nextval`・`setval`（#3763）、`DO`・ルーチンと非トリガ系の `tracked: #3533`（WHERE のルーチン呼び出し・引用付きの予約語の名前）（#3729）、DROP SEQUENCE の後の参照（#3779）、`removed` 印の形の後の参照（#3693）、`UPDATE ... FROM`・`DELETE ... USING`・`MERGE` のトリガ発火と `check_post_ddl_triggers` の撤去（#3692）、PG17 の実機照合（#3698）。

## #3774 の実装記録（`dropped` の Tx の `COPY ... TO STDOUT`。簡易クエリのみ。SQL-80 のポインタ。親 #3694）

- **変更**: `txn_ddl::check_post_ddl_copy` から `dropped` の条件と入口・方向の引数（`PostDdlCopyEntry`）を撤去した。簡易クエリの `dropped` の Tx は、`COPY ... FROM`（#3773）も `COPY ... TO` も受理する。判定は `has_ddl`・guarded・`schema_changed`・`removed`・`schema_relations_dropped` の順のままで、固定文言も変えない。
- **拡張クエリの拒否の移設**: 拡張クエリの `dropped` は、入口 `arm_copy_target` が `check_post_ddl_copy` の後に `check_extended_copy_after_drop` を呼んで閉じる（文言・順序は不変。guarded と重なった Tx は guarded の文言が先）。固定文言は `POST_DDL_COPY_UNSUPPORTED` に一元化した。受け皿は親 #3694。
- **撤去したもの**: 方向の字句判定 `is_copy_from_stdin_form`（と単体テスト）と、実行後の多重防御（`!from_stdin && ddl_dropped`）。後者を残すと `COPY TO` は走査の後に `0A000` になる。方向を見る必要が無くなったため、否定形が修飾名で fail-open になる問題も構造上消えた。
- **読み取り源**: `COPY TO` は読み取りで、トリガ・外部キーに関わらない。DDL 済みの Tx は常に writer を持つので、検証・走査とも共有 write txn（`TxnReadSource::Writer`）と重ね見（`TxnCatalogOverlayScope`）を読み、消えた表・ビューは「無い」（`42P01`）になる。`TxnReadSource::Committed` × `has_ddl` は到達しない不変条件だが、確定済みカタログを読む fail-open を塞ぐため、検証の段に `COPY FROM` 側と対称な fail-closed（`Internal`）の腕を足した。
- **V4（世代キャッシュ）**: write txn は `ReadSource::snapshot()` が `None` で、世代を鍵にするキャッシュ（`visible_cache`・`arena_cache`・`scalar_index`）を素通りする。集計形（`COPY (SELECT count(*) ...) TO`）で、索引を DROP した Tx の結果を ROLLBACK した後に、別セッションが世代を再利用する commit をしても、確定済みの内容のままであることを固定した。
- **中断（`57014`）の確認点**: `COPY s.t TO STDOUT` の確認点は DDL 済みの Tx で 4 回・poll 1 回、DDL を先に確定させた世界で 3 回・1 回（集計形は 2 回・2 回と 1 回・1 回）。DDL 済みの Tx は重ね見を張るぶん確認点が多い。どの位置・poll・期限切れでも `57014`・`Failed`・`ROLLBACK TO` で復帰し、復帰後に同じ文が通る。wire の「出力中」は、結果が `begin_copy_in_txn_armed` で実体化済み（`ImplicitFinal` は `CopyOutResponse` の前に commit）のため、engine の確認点で代表させた。
- **実測**: 3 種の DROP × 形（表・列リスト・`WITH` オプション・問い合わせ形・集計形）で、比較対象の世界と結果・タグ・Tx の状態・終端後の状態が一致する。消えた表・ビューは `42P01`、残るビューは `42809`。ビューを読む問い合わせ形（`COPY (SELECT ... FROM <view>) TO`）は DDL の有無によらず受理。一時表（Tx の前に session で作ったもの）の `COPY TO` も一致する。
- **残した拒否**: 拡張クエリの `dropped`（#3694）・`removed`（#3787）・SCHEMA 配下の DROP と SCHEMA の DDL（#3700）・権限等の guarded（#3713）は固定文言の `0A000` のまま。文言は対象の有無で一致する。
- **テナント境界**: 走査は自テナントの行に絞る（読み取り源が write txn でも同じ）。他テナントの行・SCHEMA の有無で alice の応答は変わらず、未コミットの変更は別セッション・別テナントから見えない。
- **テスト**: `crates/engine/tests/sql_t40_up/sql3774_txn_dropped_copy_to.rs`（形の表駆動、同 Tx の行、消えた表・ビュー、`search_path`、一時表、巻き戻し、可視性、3 テナント、V4、中断、残る拒否）と `crates/wire-server/tests/wire_proto/sql3774_txn_dropped_copy_to.rs`（psql 形、csv のバイト列、`42P01`、暗黙 Tx、拡張クエリの拒否）。`sql3550_txn_explain_copy.rs`・`sql3773_txn_dropped_copy_from.rs` の `tracked: #3774` を受理側へ更新した。`sql3737_common::copy_in` が `COPY TO` の結果を簡約表示する。
- **対象外**: 拡張クエリの `COPY`（親 #3694）、`removed`（#3787）、SCHEMA・権限の DDL の後（#3700・#3713）。
- （追記: #4047 で固定）簡易クエリの `COPY FROM` の中断・世代キャッシュ・束縛ロール・一時表の `COPY TO` は #4047 のテストで固定した。拡張クエリの `COPY` は #4046 で受理済み。

## #3779 の実装記録（`DROP SEQUENCE` と RESTART・RENAME の無い `ALTER SEQUENCE` の後の参照。SQL-80・SQL-31・TABLE-24・TABLE-27・TASK-349 のポインタ。親 #3533。#3693 の分割）

依存・`unsafe`・公開 API・CI 構成の変更なし。

- **印の変更**（`core/txn_ddl_objects.rs`）: `DROP SEQUENCE` は `removed` をやめて `dropped` を立てる（`ddl_evict` は従来どおり commit 成功後に採番器を捨てる）。
  `dropped` にする理由は、`reuses_dropped_name`・`auto_names_reuse_dropped`・`CREATE INDEX` の再作成の検出が `dropped` を前提にするため。印を何も立てないと
  `DROP SEQUENCE s` の後の `CREATE SEQUENCE s`・`CREATE TABLE s`・SERIAL の自動名の取り直しが開いてしまう（#3784 の担当で、厳格側に保つ）。
  `ALTER SEQUENCE` は `RENAME TO` だけ `removed`（受け皿 #3782）。RESTART・オプション変更は印なし（名前が消えないため `dropped` も立てない）。
- **SEQUENCE 名の取り直しの検出**: `Storage::relation_name_exists` は SEQUENCE を見ない（据え置きの記録）ため、`reuses_dropped_name` と `CREATE INDEX` の
  再作成の判定に `Storage::sequence_name_exists`（確定済みカタログの点照会）を足した。これが無いと SERIAL の自動名・索引名の取り直しが fail-open になる。
- **読み取り箇所の表**（write txn を正とする根拠）:

| 関数 | 読み取り元 | 根拠 |
| ---- | ---------- | ---- |
| `with_search_path_lookup_src` の `exists` | `overlay_sequence`・`overlay_relation`（write txn の点照会） | #3608・#3633 で結線済み |
| `assign_sequence_values` | `sequence_definition_with_owner_in_txn`・`sequence_privileges_in_txn` | write txn の定義・ACL |
| `nextval_recorded`・`next_value_in_txn` | 共有カーソル（RESTART 済みの ID だけ Tx カーソル） | 非トランザクション性 |
| `setval_in_txn` | write txn の定義 | #3702 |
| `sequence_fn::lastval` | `sequence_id_exists_in`・`sequence_privileges_in_txn` | 下の `lastval` |
| `flush_restart_cursors_in_txn` | DROP 済みの ID は書き戻さない | #3702 |
| `reuses_dropped_name`・`auto_names_reuse_dropped` | 確定済みカタログ（意図して。再作成の検出） | 厳格側 |
| `insert_select_writer`・`CreateView` の事前検査・`may_lose_views`・`check_post_ddl_copy`・`check_post_ddl_describe` | write txn（`removed` の門が外れる箇所） | 既存の `dropped` と同じ読み方 |

- **採番状態の非トランザクション性と PG17 との差**: RESTART の無い ALTER の後の `nextval`・`setval` は、共有メモリのカーソルを write txn の新しい定義で進める。
  ROLLBACK の後も払い出し済みの値は戻らず、定義だけが元へ戻る。PG17 は ALTER がシーケンスの実体を作り直すため ROLLBACK で現在値も戻る。この差は値を再発行しない側（fail-safe）として受け入れ、対応しない。
- **`lastval`**: Tx 内で不在と判定されても（未コミットの DROP のことがある）セッションの履歴を捨てない。ROLLBACK で SEQUENCE が戻れば DROP 前の値が返る（PG17 と同じ）。
  COMMIT 後は世代の回収と次回の確認が捨てる。
- **`dropped` の副作用**: 拡張クエリの `COPY` は `0A000` のまま（#3694）、`may_lose_views` の走査が文ごとに増える（応答は不変）。
- **残す拒否**: `RENAME TO`（#3782）、同名の再作成（#3784）、DDL の前に Bind した portal（#3697）。
- テスト: `sql3779_txn_after_sequence_ddl.rs`（新設。比較対象の世界との一致・巻き戻し・`lastval`・再作成の拒否・3 テナント）。`sql3702`・`sql3717`・`sql3718`・`sql3735`・`sql3736`・`sql3741`・`sql3772` の拒否の代表を仕分けた。
- **対象外**: #3782（RENAME）・#3780（道連れ DROP TABLE）・#3784（同名の再作成）・#3699（SCHEMA 配下）・#3763・#3762・#3697・#3694。中断（`57014`）・wire の psql 形の固定は未着手。

## #3780 の実装記録（SERIAL・IDENTITY の所有 SEQUENCE を道連れにする `DROP TABLE` の後の参照。SQL-80・SQL-31・TABLE-24・TABLE-27・TASK-349 のポインタ。親 #3693）

依存・`unsafe`・公開 API・CI 構成の変更なし。

- **印の変更**（`core/txn_ddl.rs` の `DropTable` の腕）: 厳格側（`removed`）にする条件から「`evict` が空でない（所有 SEQUENCE の道連れ）」を外し、CASCADE が matview を道連れにした形だけにした。
  `public` の表の DROP は、所有 SEQUENCE の有無によらず `dropped` を立てる（`evict` は従来どおり commit 成功後に採番器を捨てる。ROLLBACK・`ROLLBACK TO` では現在値を変えない）。
  `dropped` にする理由は #3779 と同じで、`reuses_dropped_name`・`auto_names_reuse_dropped` が `dropped` を前提にするため。印を立てないと `CREATE SEQUENCE sq_id_seq`・`CREATE TABLE sq (id SERIAL)` が開く。
- **`OWNED BY`**: `CREATE SEQUENCE`・`ALTER SEQUENCE` とも `0A000` で未受理のため、所有 SEQUENCE は SERIAL・IDENTITY の暗黙 SEQUENCE だけ。
- **読み取り箇所**: 新しい読み取りは足していない。#3779 の表（`overlay_sequence`・`assign_sequence_values`・`nextval_recorded`・`setval_in_txn`・`sequence_fn::lastval`・`reuses_dropped_name`・`auto_names_reuse_dropped`・`sequence_name_exists`・`insert_select_writer`・`check_post_ddl_describe`・`check_post_ddl_copy`・`check_extended_copy_after_drop`・`may_lose_views`）と同じ経路を通り、`commit_active` の `evict` の後始末は不変。
- **別表の DEFAULT が参照する場合**: RESTRICT・CASCADE とも `2BP01`（DDL の失敗。Tx は `Failed`、部分適用なし、`ROLLBACK TO` で復帰）。autocommit の DROP と同じ。PG17 は CASCADE で DEFAULT を外すが、この差は既存の挙動で本件では変えない。
- **残す拒否**（固定文言の `0A000`）: matview を道連れにする CASCADE（#3786）、SCHEMA 配下の対象を含む DROP（#3693・#3700）、同名の再作成（#3784）、自動名の取り直し（#3785）、DDL の前に Parse・Bind した portal（#3697）、拡張クエリの `COPY`（#3694）。
- **変異確認**: 厳格側の条件へ `!evict.is_empty()` を戻すと比較対象の世界との一致テストが落ちる（フリップ時に既存の 3 件が落ちたことでも確認）。
- テスト: `sql3780_txn_drop_owned_sequence.rs`（engine・wire-server。新設。比較対象の世界との一致・絶対値・依存 DEFAULT の `2BP01`・`search_path`・巻き戻し・3 テナント・未コミットの不可視・旧カタログを引かないこと・V4・残す拒否）、`catalog/drop_interrupt_tests.rs`（中断から `ROLLBACK TO` で復帰し積み直す）。`sql3549`・`sql3773`・`sql3774` の拒否の代表を `ALTER TABLE ... RENAME TO`（#3782）等へ仕分けた。
- **対象外**: #3786（matview の CASCADE）・#3693・#3700（SCHEMA 配下）・#3784・#3785（再作成）・#3697・#3694・#3763・#3787。PG17 の実機照合は行わない。

## #3781 の実装記録（`public` の ENUM 型の `DROP TYPE` の後の参照。SQL-80・SQL-23・TABLE-14・TABLE-27・TASK-349 のポインタ。親 #3693）

依存・`unsafe`・公開 API・CI 構成の変更なし。

- **印の変更**（`core/txn_ddl_objects.rs` の `DropType` の腕）: `removed` をやめ、`removed` も `dropped` も立てない（`CREATE TYPE` と同じ）。`IF EXISTS` で何も消さない場合に DDL の印を巻き戻す処理は従来どおり。
  - 印なしにする理由: ENUM 型は `ENUM_TYPES_TABLE` にあり、関係（表・ビュー・SEQUENCE・索引）と名前空間が別。`dropped` が働かせる検出（`reuses_dropped_name`・`auto_names_reuse_dropped`・索引の再作成判定）は関係名と SEQUENCE 名しか照会しないので、立てても型名には効かず、拡張クエリの `COPY` を閉じる副作用だけが出る。同名の型の再作成は受理する（新しい定義を指す）。
- **型名の解決**: 後続の型名の解決は #3547・#3552・#3621 で write txn を読む結線が済んでおり、本件で足した読み取りは無い。表スキーマのデコードは、dirty な表は write txn（`get_enum_type_in_write_txn`）、未変更の確定済みの表は確定済みカタログを読む。成功した `DROP TYPE` の後に消えた型へ依存する列は無い（依存があれば `2BP01`）ので、旧定義を引く経路にならない。
- **読み取り箇所の表**（`removed` が外れて write txn を読む側に入る箇所）:

| 関数・経路 | 読み取り元 | 根拠 |
| ---- | ---- | ---- |
| `check_post_ddl_statement` が通す INSERT・UPDATE・DELETE・TRUNCATE・読み取り・EXPLAIN・`SequenceFunction` の実行本体 | write txn | 既存の印なしの DDL 済み Tx と同じ経路（#3546・#3548・#3550・#3702・#3718・#3735・#3736） |
| `check_post_ddl_copy` | write txn | #3550・#3723 |
| `insert_select_writer` | write txn | #3695 |
| `CreateView` の事前検査 | write txn | #3750 |
| `build_table_schema_with`（`EnumTypeSource::WriteTxn`） | write txn | #3547 |
| `ADD COLUMN`・`ALTER COLUMN TYPE` の目標型と型名 | write txn | #3552・#3621・#3714 |
| `search_path` の型名（`uses_writer_type_resolution` が真の文） | write txn | `CREATE TABLE`・`DROP TYPE`・`ALTER TABLE`（`ADD COLUMN`・`ALTER COLUMN TYPE`） |
| 同（それ以外の文の型名の位置） | 確定済み | キャスト等は `42704` で比較対象の世界と一致。`search_path` の後順位の SCHEMA に同名の型がある形を含めてテストで固定 |
| `EnumTypeSource::Committed`（CTAS・DDL 前の Tx の要素つき `CREATE SCHEMA`） | 確定済み | DDL 済みの Tx では到達しない（CTAS は `check_post_ddl_statement` の `_ => false`。要素つき `CREATE SCHEMA` は DDL 後に `WriteTxn` を使う。#3825） |

- **テナント**: `public` の型の名前空間はテナント間で共有される（他テナントが同名を作ると `42710`）。越境の軸は、bob・carol の行と、各テナントの SCHEMA 配下の同名の型。alice の応答は両者の有無で変わらない。
- **残す拒否**（固定文言の `0A000`）: `RENAME TO`（#3782）。SCHEMA 配下の `DROP TYPE` は #4023 で受理、matview の CASCADE（#3786）、DDL の前に Parse・Bind した portal（#3697）。文言は対象の名前・存在を含まず、対象の有無で一致する。
- **中断の確認点**: 型名の解決は `get_enum_type_in_shared_txn` の確認点 `table_listing_enum` を通る。各確認点で `57014` を起こしても `ROLLBACK TO` で復帰して積み直せる。`search_path` の存在確認には確認点を増やしていない。
- **V4**: 世代を鍵にするキャッシュへ write txn の内容を載せる経路は足していない。ROLLBACK を繰り返しても別セッションに write txn の内容が漏れないことをテストで固定した。
- **変異確認**: `DropType` の腕を `mark_ddl_done(!outcome.skipped(), ..)` に戻すと、engine の一致テスト 5 件と wire のテスト 6 件が落ちる。
- テスト: `sql3781_txn_drop_type.rs`（engine・wire-server。新設。比較対象の世界との一致・絶対値・再作成・依存列の `2BP01`・`search_path`・巻き戻し・3 テナント・未コミットの不可視・旧カタログを引かないこと・V4・残す拒否）、`catalog/drop_interrupt_tests.rs`（中断からの復帰）、`sql3772_body_catalog_reads.rs`（`DROP TYPE` を受理側へ移し、`removed` の代表は `RENAME TO` の `tracked: #3782` のみに）。
- **対象外**: #3699（SCHEMA 配下）・#3784（同名の表・ビュー・SEQUENCE の再作成）・#3697・#3694・#3782・#3786・#3787。PG17 の実機照合は #3698。

## #3827 の実装記録（DDL 済みの Tx の `UPDATE ... FROM` の拡張クエリ。SQL-80 のポインタ。親 #3691）

- **原則**: 受理の追加とゲートの解除を同じコミットで行う（片方だけで fail-open にしない）。許可リストの判定（`check_post_ddl_statement`）は Describe・Bind・Execute のすべてに残す。
- **読み取り元の切り替え**: `UPDATE ... FROM` の Describe は、結果列を `dml_from_schemas_for_describe`（`core/dml_from_exec.rs`）から導く。重ね見を持つ表は write txn 上のスキーマ、それ以外は確定済みカタログから 1 つの read txn で引く（同じ Tx で DROP した表は `42P01`）。Parse 時の基準列・Bind の再解決・Describe(S)・Describe(P) が同じ読み取り源になる。実行本体は従来どおり共有 write txn（#3718）。`DELETE ... USING` の Describe（#3828）も同じ関数を再利用できる。
- **外したゲート**: `simple_query_only_after_ddl_form`（`core/txn_ddl.rs`）から `UpdateFrom` だけを外した。`DeleteUsing`・`Merge` は残す（#3828・#3829）。
- **DDL の前に Parse した文**: Bind の再解決（再 Parse と公告列の照合）を通れば受理する。基準列を Parse 時に導けなかった文（同じ Tx で足す列・作る表を指す）は、`RETURNING` 無しなら結果列が変わり得ないので基準なしで通す（`INSERT ... SELECT` と同じ扱い）。`RETURNING` つきで基準が無い文は、固定文言の `0A000`（再 Prepare を促す。fail-closed。PG17 は受理）。この差は意図的な厳しい側として残す。
- **残る拒否**（固定文言の `0A000`）: ビュー source・一時表だけの形（#3691 → #3970 で受理）、`removed`・`schema_changed`・`guarded` の Tx（#3533・#3311・#3713）、Bind 済み portal の版の食い違い（#3822。意図的な差）、ACL の照会が要る主体（#3713）。
- **トリガ**（受け皿 #3692）: Describe(S)・Bind・Describe(P) は列を返し（トリガを判定しない。書き込み・越境は無い）、Execute は書き込みの前に簡易クエリと同じ固定文言で拒否して Tx を `Failed` にする。
- **テナント**: 他テナントの表名は存在しない名前と同じ `42P01`・同じ文言で、行・列・文言に他テナントの名前が出ない（3 テナントの結合テストで固定）。
- テスト: `sql3718_txn_update_from.rs`（拡張クエリの行列を簡易クエリ・オラクルと一致で固定、`$n`、トリガ、COMMIT・ROLLBACK・`ROLLBACK TO`、残る拒否）、`sql3717_txn_describe_rejected_forms.rs`（engine・wire。`UPDATE ... FROM` を受理側へ、残る 3 形は拒否）、`sql3551_txn_extended_after_ddl.rs`。
- PG17 実機の再照合: 未実施（docker 環境が前提の手動ツール。wire テストで同形を固定した）。
- 変えていないもの: 依存・`unsafe`・公開 API・CI 構成。
- **対象外**: #3828（`DELETE ... USING` の拡張クエリ。実装済みで「#3828 の実装記録」）・#3829（`MERGE` の拡張クエリ）、#3691、#3692、#3533、#3694。

## #3828 の実装記録（DDL 済みの Tx の `DELETE ... USING` の拡張クエリ。SQL-80 のポインタ。親 #3691）

- **原則**: #3827 と同じ。受理の追加（Describe の重ね見化）とゲートの解除を同じコミットで行う（片方だけで fail-open にしない）。`check_post_ddl_statement` は Describe・Bind・Execute のすべてに残す。
- **読み取り元の切り替え**: `plan_delete_using_stmt_for_describe`（`core/dml_from_exec.rs`）が、`dml_from_schemas_for_describe`（#3827 で導入。重ね見を持つ表は write txn 上のスキーマ、残りは確定済みカタログ）から対象表・USING 側のスキーマを引く。新しい関数・行の読み取り経路は足していない。Parse 時の基準列・Bind の再解決・Describe(S)・Describe(P) が同じ読み取り源になる。実行本体は従来どおり共有 write txn（#3735）。
- **外したゲート**: `simple_query_only_after_ddl_form`（`core/txn_ddl.rs`）は `Merge` だけになった（`DeleteUsing` を外した。受け皿は #3829）。`describe_rejected_after_ddl_form` は `DeleteUsing` を残し、Describe でも `check_post_ddl_statement` を通す（ビュー・一時表・`removed`・`schema_changed`・`guarded` を閉じ続ける）。
- **DDL の前に Parse した文**: #3827 と同じ。基準列を Parse 時に導けなかった文は、`RETURNING` 無しなら基準なしで再解決を通す（`core.rs` の基準なしの腕に `DeleteUsing` を足した）。`RETURNING` つきで基準が無い文は固定文言の `0A000`（再 Prepare を促す。fail-closed。PG17 は受理）。この差は意図的な厳しい側として残す。
- **残る拒否**（固定文言の `0A000`）: ビュー source・一時表だけの形（#3691 → #3970 で受理）、`removed`・`schema_changed`（#3533）、`guarded`（#3713）、Bind 済み portal の版の食い違い（#3822。意図的な差）、`EXPLAIN [ANALYZE] DELETE ... USING`（#3777・#3694）。
- **トリガ**（受け皿 #3692）: 対象表のトリガと、`ON DELETE CASCADE`／`SET NULL` で波及する子表のトリガのどちらも、Describe(S)・Bind・Describe(P) は列を返し、Execute が書き込みの前に簡易クエリと同じ固定文言で拒否して Tx を `Failed` にする（`audit` は 0 件・行は不変）。
- **テナント**: 他テナントの表・SCHEMA・行の有無で、拡張クエリの各段の結果・文言が変わらない（存在しない表・他テナントの SCHEMA 修飾名は `42P01` で同じ文言）。bob・carol の行は変わらない。3 テナントの結合テストで固定した。
- テスト: `sql3735_txn_delete_using.rs`（拡張クエリの行列を簡易クエリ・オラクルと一致で固定、`$n`、トリガ、COMMIT・ROLLBACK・`ROLLBACK TO`、残る拒否の拡張クエリ版、3 テナント）、`sql3717_txn_describe_rejected_forms.rs`（engine・wire。`DELETE ... USING` を受理側へ。`MERGE`・データ変更 CTE は拒否のまま）、`sql3551_txn_extended_after_ddl.rs`。
- PG17 実機の再照合: 未実施（docker 環境が前提の手動ツール。wire テストで同形を固定した）。
- 変えていないもの: 依存・`unsafe`・公開 API・CI 構成。
- **対象外**: #3829（`MERGE` の拡張クエリ）、#3691、#3692、#3533、#3694、#3777。

## #3829 の実装記録（DDL 済みの Tx の `MERGE` の拡張クエリ。SQL-80 のポインタ。親 #3691）

- **原則**: 受理の追加とゲートの解除を同じコミットで行う（片方だけで fail-open にしない）。許可リストの判定（`check_post_ddl_statement`）は Describe・Bind・Execute のすべてに残す。
- **読み取り元の切り替え**: `MERGE` の Describe・Bind の再解決・公告列の導出は、Execute と同じ `bind_merge_stmt_in_writer`（共有 write txn から束縛）を `describe_merge_writer`（`core/merge_exec.rs`）経由で使う。重ね見（表スキーマだけ）では、同じ Tx で作った・DROP したビューの判定（`resolve_from`）やビューの指紋が Execute と食い違うため採らない。束縛規則・ビューと部分クエリの拒否文言・読み取り元が Describe と Execute で一致する。差は `$n` のダミー値フラグだけ（`bind_merge_stmt_in_writer` の引数）。
- **結線**: `core.rs` の `describe_merge_in_txn_writer` を Describe(P)（`describe_parsed_in_txn_unscrubbed`）・Describe(S)（`describe_prepared_in_txn_observed`）から、`merge_writer_target` を再解決の公告列（`refresh_prepared_src_view`）から呼ぶ。Parse 時の基準列（`temp_route.rs`）は、writer 導出の結果で上書きする（汎用の刻印は確定済みカタログで成功しうるため、残すと後の再解決が誤って「cached plan」の `0A000` になる）。`RETURNING` 無しは基準なしで通す。
- **fail-closed**: DDL 済みの Tx の永続 `MERGE` で writer が無い（`removed`・`schema_changed`・`guarded`）場合は、確定済みカタログの束縛へ落とさず固定文言の `0A000`。`check_post_ddl_statement` が `MERGE` を受理する状態は、すべて writer を返す状態（`has_ddl && !guarded && !removed && !schema_changed`）に含まれる。
- **外したゲート**: `simple_query_only_after_ddl_form`（`core/txn_ddl.rs`）から `Merge` を外した。簡易クエリ専用の形は残っていない（`DeleteUsing` は #3828 で外れており、関数は常に `false` を返す）。
- **DDL の前に Parse した文**: #3827 と同じ。`RETURNING` つきで基準が無い文は固定文言の `0A000`（再 Prepare を促す。PG17 は受理）。意図的な厳しい側の差として残す。
- **残る拒否**（固定文言の `0A000`）: ビュー対象・ビュー元・一時表（#3691。部分クエリ元は #3972 で受理）、`removed`・`schema_changed`・`guarded` の Tx（#3533・#3311・#3713）、Bind 済み portal の版の食い違い（#3822。意図的な差）、ACL の照会が要る主体（#3713）。#3736 の記録の「同じコミットで閉じた 3 か所」のうち 3.（拡張クエリの拒否）は、本件で解除した。
- **トリガ**（受け皿 #3692）: Describe(S)・Bind・Describe(P) は列を返し、Execute は書き込みの前に簡易クエリと同じ固定文言で拒否して Tx を `Failed` にする。
- **テナント**: 他テナントの行は見えず・書き換わらず、存在しない表名は他テナントの定義の有無に依らず同じ `42P01`・同じ文言（3 テナントの結合テストで固定）。
- **カタログ読み取り箇所**: #3736 の表の「到達しない経路」だった Describe の確定済みカタログでの `bind_merge_stmt` は、DDL 済みの Tx では writer 導出に置き換わった。確定済みカタログの束縛は DDL を積んでいない Tx・autocommit 専用。
- テスト: `sql3736_txn_merge.rs`（拡張クエリの行列をオラクルと一致で固定、列の一致、`$n`、トリガ、残る拒否、portal の直接 Execute、COMMIT・ROLLBACK・`ROLLBACK TO`、3 テナント）、`sql3717_txn_describe_rejected_forms.rs`（engine・wire。`MERGE` を受理側へ）、`sql3551_txn_extended_after_ddl.rs`。
- PG17 実機の再照合: 未実施（docker 環境が前提の手動ツール。wire テストで同形を固定した）。
- 変えていないもの: 依存・`unsafe`・公開 API・CI 構成。
- **対象外**: #3828（`DELETE ... USING` の拡張クエリ）、#3691、#3692、#3533、#3694。

## #3853 の実装記録（DROP INDEX の後の `ON CONFLICT (列)` の索引推論。SQL-49・SQL-80 のポインタ。親 #3729）

### 推論の読み取り源（実測と棚卸し）

- 推論の本体は parser の `resolve_conflict_target`・`resolve_conflict_target_columns`・`bind_conflict_clause`。いずれもカタログを自分では読まず、呼び出し元が渡した `TableSchema` の UNIQUE 制約と主キーだけで裁定役を決める。
- 呼び出し元のスキーマの出所は次のとおりで、確定済みカタログを読む経路は無い。
  - 共有 write txn: `execute_insert_form`・`execute_insert_returning_form`（`InsertSchemaLookup::take_schema` が重ね見を先に読み、無ければ `dml_table_schema`）、`execute_insert_select`、`bind_insert_select`（writer 経由）、`insert_explain_exec`（#3721）、`reject_index_derived_conflict_constraint`。
  - 重ね見（write txn の文の開始時点の写し）: `InsertSchemaLookup::take_schema`・Describe の `describe_schema_overlaid`。
  - Describe の `ParsedSql::Insert` は `RETURNING` を束縛するだけで、`ON CONFLICT` の推論は autocommit・DDL なしの Tx でもしない（既存の挙動。足さない）。
- `drop_index_body` は式・部分索引ではない一意索引について write txn 上の UNIQUE 制約を外し、表の世代を進めて dirty に載せる。そのため同じ Tx の推論から消えた索引が見えなくなる。
- 結論: 読み取り源の変更は不要（`src` は無変更）。簡易クエリは `DO NOTHING`・`DO UPDATE`・`RETURNING`・複数行・`INSERT ... SELECT` の全形で、DROP を確定させた DB の素の Tx と一致して `42P10`。

### 固定した範囲（`sql3853_txn_on_conflict_after_drop_index`）

- 残した主キー・UNIQUE 制約、同じ Tx で作った索引、同名・同列の取り直しは裁定役に残る。同じ Tx で作って消した索引は `42P10`。
- `SAVEPOINT` 内の DROP は `ROLLBACK TO` で裁定役が戻る。`ROLLBACK` の後は裁定役あり、`COMMIT` の後は `42P10`。
- 3 テナント（alice・bob・carol）: 他テナントの行・同名索引の有無で alice の応答が変わらず、bob・carol の行は更新されない。
- `sql3549_txn_after_drop` の同名テストは `42P10` 1 つに絞り、`tracked: #3533` を外した。

### PG17 との照合（`scripts/pg17_compare/txn_ddl/drop_index_on_conflict.scn`。postgres:17.11、main の 835a4be3）

- 簡易クエリの全形は PG17 と一致（`42P10`、対照形は受理）。
- 拡張クエリ: PG17 は Bind の段で `42P10` を返し、本実装は Execute の段で返す（Bind が `BIND_OK` を返す）。DROP の前後・autocommit（DROP を確定させた後）のいずれでも同じ差で、DDL に依らない既存の段の差。最終の SQLSTATE は一致する。Describe は両者とも列なし（`NODATA`）で一致する。本 Issue では対応しない（DDL に依らず、索引推論の判断にも影響しないため）。
- 後続: Issue #3933 で拡張クエリの段を Bind へそろえた（`ON CONFLICT (列)` の VALUES 形。判断・読み取り源・行列は `docs/design/sql-upsert.md`「Issue #3933 追記」）。

## #3852 の確認記録（DDL 済みの Tx の UPDATE・DELETE の WHERE のルーチン呼び出し。SQL-80 のポインタ。親 #3729）

production コード・依存・`unsafe`・公開 API・CI 構成の変更なし。

- **問い**: 親 #3729 の判断（UPDATE・DELETE の WHERE のルーチン呼び出しは、#3695 の `INSERT ... SELECT` と同じ手順が使えると確かめてから実装する。実装は #3857）の前提を確かめる。
- **結論は (c)「DDL に依らない拒否」**: Issue が置いた前提（autocommit が WHERE で関数を呼べる）が成り立たない。autocommit でも `WHERE f(n) > 0` は `0A000`（`calling a LANGUAGE sql or plpgsql function is not supported in this context`）で拒否され、本体は起動しない。DDL なしの Tx・同じ DDL を確定させた世界の Tx・DDL 済みの Tx も同じ SQLSTATE・文言で拒否する（PL/pgSQL 関数・SQL 関数の両方、UPDATE・DELETE の両方で実測）。このため Issue の (a)（本体の読み取り源を共有 write txn へ向けられる）・(b)（確定済みの権限・ポリシーとの境界が崩れうる）のどちらにも当てはまらない。
- **拒否する層**: 束縛器（`sql::udf_call` の束縛での `get_routine`）。`check_post_ddl_statement` は `removed`・`schema_changed` でない `ParsedSql::Update`・`ParsedSql::Delete` を通すので、DDL 後のゲートは関与しない。`plpgsql-subset.md` D5 の呼び出し位置の表（表を読む文の `WHERE` は `0A000`）と一致する。
- **`INSERT ... SELECT` の内側**: `post_ddl_insert_select_inner_allowed` は `ConstSelect` を通し、本体の段（`const_select::run`）が autocommit と同じ文言で拒否する（#3695）。UPDATE・DELETE の WHERE はこの手順の対象外の位置で、同じ拒否に既にそろっている。

| 呼び出し経路 | DDL なしの Tx の読み取り元 | DDL 済みの Tx でゲートが通すか | 本体に届くか | 備考 |
| ---- | ---- | ---- | ---- | ---- |
| 最上位の `SELECT f()`（`execute_const_select_routines` → `RoutineCallHost::invoke`） | 確定済みカタログ（`HostTxn::Session`） | 拒否する（`post_ddl_read_allowed` がルーチンを呼ぶ `ConstSelect` を拒否。#3854 の実装記録） | DDL なしの Tx では届く（DDL 済みでは届かない） | 本体の読み取り（`CorePlHost::relation_schema` の `storage.get_table_schema` 等）は確定済み |
| `FROM f()`（`execute_function_scan` → `run_set_routine_active`） | 同上 | 拒否する（`post_ddl_read_allowed` が集合返却関数を拒否） | 同上 | 同上 |
| `INSERT ... SELECT` の内側 | write txn（`insert_select_writer`） | 通す | 届かない（`const_select::run` が拒否） | #3695 |
| UPDATE・DELETE の WHERE | 該当なし | 通す | 届かない（束縛器が拒否） | 4 世界で同一の拒否。本記録 |
| トリガ本体からの呼び出し | write txn（`HostTxn::Trigger`） | 該当なし | 派生セッションの UDF 登録が空で `42883` | #3772 の記録 |
| `DO` | 確定済みカタログ | #3854 の範囲 | 該当なし | #3729・#3854 |

- **位置を広げる場合の見通し**: 本体を実際に起動する経路は `HostTxn::Session` で確定済みカタログ（`relation_schema`・`typed_relation_schema`・`resolve_type`・関数の解決と ACL の判定元）を読む。DDL 済みの Tx の UPDATE・DELETE の WHERE へ広げるなら (b) と同じ境界の問題が出る。#3719 のトリガ本体と同じ形の write txn の読み口と、関数・表の権限・ポリシーの判定元の確認が要る。呼び出し位置の拡大は autocommit を含む `plpgsql-subset.md` D5 の設計事項である。
- **#3857 には着手しない**: #3857 の受入基準（オラクルと同じ結果で受理する）は、呼び出し位置を autocommit も含めて広げない限り満たせない。扱いはオーナー判断で、#3729 へ選択肢 (i) #3857 を「オラクルと同じ拒否にそろえ `intentional:` へ付け替える」へ改める、(ii) #3857 を閉じ DDL に依らない拒否として記録する、(iii) 呼び出し位置の拡大を D5 の別の設計 Issue として扱う、を報告する。
- **確認に使ったテスト**: `sql80_txn_table_ddl.rs` の `routine_call_in_update_or_delete_where_matches_the_rejection_without_ddl`（4 世界の文言の一致・絶対値・autocommit の拒否直後と各世界の ROLLBACK 後の列値（n・m）が実行前と一致すること。Tx 内の途中変更は ROLLBACK で隠れるため検証していない・許可された呼び出し位置 `SELECT f(1)` の受理の対照。注記 `tracked: #3729`）。既存の `routine_call_in_update_or_delete_after_ddl_is_rejected`（注記 `tracked: #3533`）は変えない。
- **PG17 との差**: PG17 は UPDATE・DELETE の WHERE で SQL・PL/pgSQL 関数を呼べる（どの世界でも受理）。本実装は D5 により `0A000` で、DDL に依らない差である。実機照合は未実測（PG17 の既定の挙動からの見込み）。
- **対象外**: 既存の固定の注記の付け替えと #3857 の改訂・close は、オーナーの判断の後に行う。受け皿は #3729。
- **決定（2026-12-03・オーナー判断。#3729）**: 選択肢 (ii) 相当で、受理には変えず意図的な拒否として記録する。#3857 で `plpgsql-subset.md` D5 に決定を追記し、上記 2 テストの注記を `intentional: docs/design/plpgsql-subset.md` へ付け替えた。上の「#3857 には着手しない」「対象外」は決定前の記述である。

## #3851 の実装記録（CTAS の実行本体を共有 write txn 版と autocommit の包みに分ける。SQL-52・SQL-80・TASK-349 のポインタ。親 #3729）

- **目的**: 「1 文の DDL の中で write txn を 2 つ以上開く本体は Tx 内では受理しない」（D3）に反していた CTAS を、Tx の共有 write txn に積める形へ分ける前段。**Tx 内の CTAS は引き続き `0A000` で、受理しない**。
- **構成**（`matview_exec.rs` の包みと本体の分け方に倣う。第 2 の実装は作らない）:
  - 本体 `create_table_as_body`: 呼び出し元の `redb::WriteTransaction` を受け取り、begin も commit もしない。
  - 補助 `ctas_existing_target_in_txn`: 作成先が既にあるときの `42P07`・no-op・台帳だけの記録。旧 `record_ctas_noop` と、早期判定の `operation_id` 指定時の再照合を 1 つにした（write txn は呼び出し元のもの）。
  - 包み `execute_create_table_as`: 台帳の事前照合・名前の早期判定・内側の問い合わせの検証・`23502` を writer 取得の前に行い（判定順は不変）、writer を 1 つだけ取って本体を呼び、効果に応じて commit する。
- **効果の列挙**（`CtasTxnEffect`）: `Created`（表を作った）・`LedgerOnly`（既存の表への no-op で台帳だけ書いた）・`Nothing`（何も書いていない）。包みは `Nothing` のとき commit せず破棄し、それ以外で commit を 1 回だけ行う。将来の Tx 側は `Created` のときだけ DDL の印を立てる想定。
- **V3**: 本体は表の作成の前に、write txn 上で名前の有無を確定する（`catalog::relation_name_exists_in`。表・ビュー・matview・索引の 4 種。確定済み状態の `relation_name_exists` と同じ集合で、write txn に対して表を作らず確認点も持たない）。包みの早期判定は最適化に留まる。
- **write txn は 1 つ**: 旧実装は `TableAlreadyExists` の腕で write txn を捨てて台帳用の 2 本目を開いていた。本体は失敗した作成の txn を commit せず、`IF NOT EXISTS` ＋ `operation_id` の競合は同じ txn の中で扱う。
- **autocommit の挙動は不変**: 判定順・SQLSTATE・台帳の照合順・commit 回数（経路ごとに最大 1 回）は変えない。期限・切断の確認点は呼び出し先（内側の問い合わせの評価・書き込み段）にあり、`interrupt::` の呼び出しは増減していない。
- **既存の癖（変えない）**: SEQUENCE 名と衝突する `IF NOT EXISTS` ＋ `operation_id` の CTAS は `Internal`（retry）になる。名前の判定集合に SEQUENCE を含めないため。Tx 側で扱う場合は #3859 の判断に含める。
- **本体の呼び出し前提**: `ctas_output_column_defs`・`build_table_schema` は確定済みカタログを読むため、呼び出し元は writer 保持中で、`after_ddl` が真のときは共有 write txn を読む（#3860）。
- テスト: `core/ctas_exec.rs` の単体テスト（呼び出し元の破棄で表も台帳も残らない・commit で残る・write txn 上の名前の確定・`LedgerOnly`）。既存の CTAS・Tx 内の拒否を固定するテストは無変更。
- **対象外**: Tx 内の CTAS の受理 #3856・`USING OPERATION_ID`／`IF NOT EXISTS`／`WITH NO DATA` の Tx 内 #3859・DDL 済みの Tx と確定済みカタログの読み取りの付け替え #3860・SCHEMA 配下 #3861（受理済み）・暗黙 Tx の wire 応答 #3863。

## #3856 の実装記録（DDL を積む前の Tx で `CREATE TABLE ... AS`（WITH DATA）を受理する。SQL-52・SQL-80・SQL-31・SQL-37・WIRE-16・TASK-349 のポインタ。親 #3729）

- **入口**: `core/txn_ctas.rs` の `execute_ctas_in_txn_inner`。`execute_in_active_txn_inner` の DDL の腕から `execute_table_ddl_in_txn` を経由する（Tx の持続時間の期限の張り込みと `54000` への写像を通す）。本体は #3851 の `create_table_as_body` を共有 write txn で呼ぶだけで、第 2 の実装は作らない。内側の問い合わせの実カタログ検証と台帳必須モードの `23502` は `validate_ctas_query_for_write` に切り出し、autocommit の包みと共有した。
- **判定順**: READ ONLY（`25006`。入口の前段）→ DDL 権限（`42501`）→ 作成先の検査 → 未対応の形の `0A000`（writer を取る前・カタログを読む前。文言に名前・存在を含めない）→ writer（`55P03`・`40001`）→ 名前の存在確認（`42P07`。write txn 上）→ 内側の問い合わせの検証・`23502` → `mark_ddl_started` → 本体 → `mark_ddl_done` → `mark_written`。権限の無い主体へ表の有無を返さない。名前の確認と内側の検証を writer の後に置くのは V3（確定は write txn 上）による。DDL を積む前に限るため、writer 取得後の確定済みカタログは write txn の起点と一致する。
- **未対応の形（writer を取らない `0A000`）**: `USING OPERATION_ID`・`IF NOT EXISTS`・`WITH NO DATA`（#3859 で受理）、SCHEMA 配下の作成先（#3861 で受理）、DDL を積んだ後（#3860 で受理。権限・SCHEMA・名前が消える DDL の後だけ従来の `0A000`）。一時表の CTAS は構文段、PL/pgSQL・`DO` の中は `plpgsql_host`（D6）で拒否済み。一時表の CTAS は autocommit でも未対応で、Tx 固有の欠落ではない（`ctas-column-inference.md`）。
- **`23502`**: 台帳必須モードで `operation_id` の無い `WITH DATA` は、writer の取得後・書き込みの前に拒否する。落とすと台帳なしで行が書かれる（fail-open）ため、Tx 側でも必ず通す。
- **`mark_written`**: 行を書いた表として記録する（COMMIT 時の検査範囲の導出元。省くと fail-open）。CTAS の表には FK・トリガが無く、COMMIT 時の追加コストは無い。`note_ddl`・世代 bump は本体が行い、呼び漏れを `54000` にする既存の fail-closed は緩めていない。
- **時刻（SQL-37）**: CTAS は入口の時刻の束縛対象外のため、Tx 入口で `ClockScope` に Tx 開始時刻を張る。内側の `now()` は同じ Tx の `SELECT now()`・`INSERT ... SELECT now()` と一致する。autocommit は変えない。
- **期限・行ループ**: 確認点は内側の読み取り・変換・挿入の各行ループにあり、総確認数は行数に応じて増える。全確認点（先頭・中間・最終直前）で `57014` となり表も行も残らない（`sql80_txn_ctas.rs` の `deadline_fires_inside_the_row_loop_and_leaves_nothing`。プローブは `install_fire_after_checks_counting_immediate`）。確認点の追加は不要だった。
- **テナント**: 内側の問い合わせは書き込むセッションの `PolicyContext` で既存の読み取り経路（RLS を暗黙に適用）を通る。alice・bob・carol の 3 テナントで、自分の行だけが入ること・同名 SCHEMA の `s.src` は自分のものだけを読むこと・COMMIT 前の表が他セッションに一度も作られていない名前と同じ結果になること・ROLLBACK 後に同名を別テナントが別内容で作っても Tx 内の内容が漏れないこと（V4。本体の読み取りは世代を鍵にするキャッシュを使わない）を固定した。
- **差し替えた拒否固定**: CTAS を未対応の例にしていた 4 本（`sql31_transaction.rs`・`sql31_deferred_writer.rs`・`wire16_implicit_transaction.rs`・`wire16_multi_statement.rs`）は `DROP MATERIALIZED VIEW IF EXISTS ...`（Tx 内で DDL 権限ゲートより前に `0A000`。writer を取らない）へ差し替え、注記を `tracked: #3703` に付け替えた。固定の意味（writer を取らない・暗黙 Tx のロールバック）は保つ。`sql52_ctas_exec.rs` の Tx 内拒否は受理の固定へ、`sql3818` の `create_table_as` は ゲートの後の `42501` の一覧へ移した。
- テスト: `sql_t40_up/sql80_txn_ctas.rs`（COMMIT・ROLLBACK・`ROLLBACK TO`・失敗・先行 DML の可視化・内側の形・3 テナント・判定順・READ ONLY・writer の競合・`23502`・時刻・世代の再利用・暗黙 Tx・期限、残す拒否の固定）。変更ログのオラクルを有効にして通過を確認した。
- **対象外**: #3859・#3860・#3861・#3863 のほか、Tx 内の `REFRESH`・`DROP MATERIALIZED VIEW`（差し替え先の拒否。#3703）。一時表の CTAS は open の受け皿が無く、`intentional:` で本書と `ctas-column-inference.md` に根拠を残した。

### #3860 の実装記録（DDL を積んだ後の Tx の `CREATE TABLE ... AS`）

- **読み取り源の付け替え**: `create_table_as_body` に `after_ddl` を足した。真のとき、出力列の導出（`ctas_output_column_defs` → `describe_parsed_in_session_src(.., writer: Some)`）と ENUM の解決（`EnumTypeSource::WriteTxn`）が共有 write txn を読む。偽（autocommit・DDL を積む前の Tx）は確定済みカタログのままで挙動を変えない。元から write txn を読んでいた箇所（matview の照合順序・名前の確定・投入の読み取り・書き込み段）は不変。
- **重ね見**: 内側の問い合わせの検証（`validate_ctas_query_for_write`）は Tx の重ね見の区間で動く。DDL 済みで重ね見が張られていなければ固定文言の `0A000`（fail-closed）。
- **形のゲート**: `check_post_ddl_ctas_inner` が `INSERT ... SELECT` の内側と判定（`post_ddl_insert_select_inner_allowed`）を共有する。違いは、ルーチンを呼ぶ `ConstSelect` を拒否する点だけ（CTAS の投入は本体段の拒否に頼れない経路で評価するため。DDL 済みの Tx でルーチンを呼ばない #3854 の決定に沿う意図的な拒否。`intentional:` 注記つきのテストで固定）。呼ぶ位置は検証の後（`42P01`・`42703` をオラクルと同じにする）・`mark_ddl_started` の前（`ROLLBACK TO` で戻せる）。
- **許可リスト**: `check_post_ddl_statement` に CTAS の腕を足した（`removed`・`schema_changed`・一時表の経路は拒否。`guarded`・SCHEMA 配下の表の DROP は前段の分岐で従来の固定文言）。入口の多重防御は同じ条件を再確認する。
- **`removed` の印**: 同じ Tx で DROP した名前への CTAS は `reuses_dropped_name` の結果を `mark_ddl_done` へ渡す（`CREATE TABLE` と同じ。後続の非 DDL 文は `0A000`）。
- **V2**: DDL 権限ゲートを通る主体は所有者相当で ACL を引かない。ACL の照会が要る主体が DDL 済みの Tx のこの入口へ届いたら `0A000`（構造上は到達しない防御）。
- **V4**: 本体の読み取りは write txn（`snapshot()` が無い）と writer つき Describe だけで、世代キャッシュの lookup・insert を増やしていない。ROLLBACK 後の世代の再利用でも漏れないことをテストで確認した。
- **V7（拡張クエリ）**: `check_extended_execute_after_ddl` の許可リストには足していない。DDL 済みの Tx の拡張クエリの CTAS は従来どおり固定文言の `0A000`（受け皿 #3697）。
  - #3934 で確認: wire 順の拡張 CTAS は DDL 済みの Tx でも受理される（「#3934 の実装記録」）。固定文言の `0A000` で閉じるのは、Bind の後に DDL が入った portal と刻印を持たない生の `ParsedSql` だけで、どちらも意図的（V7）。
- テスト: `sql_t40_up/sql3860_txn_ctas_after_ddl.rs`（オラクルとの一致・消えた表と列の SQLSTATE・名前・残す拒否・ルーチンの拒否・COMMIT／ROLLBACK／`ROLLBACK TO`・3 テナント）。
- **対象外**: #3861・#3863・#3769（ビュー経由の読み取り）・#3693・#3700・#3713・#3697・#3703。

## #3861 の実装記録（Tx 内の CTAS で SCHEMA 配下を作成先にする形を受理する。SQL-52・SQL-80 のポインタ。親 #3729）

- **受理する形**: 修飾名（`s.t`）と `search_path` で解決した未修飾名（内部キー `#<id>.<name>`）の作成先。同じ Tx で SCHEMA 配下に作った表を読む CTAS も通る。
- **判定順**: DDL 権限（`42501`）→ 作成先の検査 → DDL 済みで閉じる形の `0A000` → writer → SCHEMA 配下なら write txn 上の再判定（生存 → USAGE → CREATE。`recheck_schema_creation_in_write_txn`。`CREATE TABLE` の腕と共有）→ 台帳の事前照合 → 名前の確認 → 内側の検証 → 印 → 本体。再判定を台帳・名前より前に置くのは、消えた・権限の無い SCHEMA について台帳や表の有無を返さないため（台帳必須モードの `23502` にもならない）。
- **印**: `Created` のときだけ `schema_relations_created` を立てる（`ROLLBACK TO` で戻らない安全側の印）。`LedgerOnly`・`Nothing`・既存名の経路では立てない。落とすと拡張クエリの Bind の再解決が `public` の同名の表へ向く fail-open になる。
- **SQL 経由で観測できない範囲**: 同じ Tx の `GRANT`・`REVOKE` は `guarded` の印で CTAS を先に閉じ、DDL 権限ゲートを通る主体は所有者相当で ACL を引かない。この反映は共通関数の単体テスト（`core/txn_ddl/schema_recheck_tests.rs`）で担保する（CTAS は同じ関数を呼ぶ）。別セッションの確定の反映は結合テストで固定する。REVOKE の後の DDL は、DDL 権限が所有者相当のため引き続き SQL 経由では観測できない。名前解決（SELECT・DML・EXPLAIN・COPY）の側は #4041 で、所有者以外の REVOKE により固定した。
- **テナント**: 他テナントだけにある SCHEMA と存在しない SCHEMA は同じ SQLSTATE・文言・遷移。内側の問い合わせは書き込むセッションの `PolicyContext` で読む。エラー文言に内部キーを出さない。
- **残す拒否**: 同じ Tx の `CREATE SCHEMA` の直後は `CREATE TABLE` と同じ位置・同じ SQLSTATE で拒否（#3700）。SCHEMA 配下の表を作った後の拡張 Execute は固定文言の `0A000`（#3700）。権限系 DDL の後は #3713。一時表の CTAS は autocommit でも未対応（`intentional:`）。
  - #3934 で確認: 権限系 DDL の後の CTAS は固定文言の `0A000` のまま（受け皿 #3533。「#3934 の実装記録」）。
- **要件の解釈**: 許可リスト・名前解決器は緩めない。このため「同じ Tx で `CREATE SCHEMA` した SCHEMA への CTAS」は通さない（オーナー確認事項。受け皿 #3700）。
- テスト: `sql_t40_up/sql3861_txn_ctas_schema_target.rs`、`sql80_txn_ctas.rs` の `schema_scoped_target_is_accepted`（旧拒否固定を置き換え）。
- **対象外**: #3700・#3713・#3697・#3863。一時表の CTAS は autocommit でも未対応（`intentional:`）。

## #3859 の実装記録（Tx 内の CTAS で `USING OPERATION_ID`・`IF NOT EXISTS`・`WITH NO DATA` を受理する。SQL-52・SQL-80・TASK-349 のポインタ。親 #3729）

- **判定順**（`core/txn_ctas.rs`）: DDL 権限（`42501`）→ 作成先の検査 → DDL 後の `0A000`（writer を取る前。SCHEMA 配下は #3861 で受理し、writer の後に write txn 上で再判定する）→ writer（`55P03`・`40001`）→ 台帳の事前照合（`operation_id` 指定時。同じ文の再送は `23505`、別の文は `22023`。`42P07` より前）→ write txn 上の名前の確認（既存なら `ctas_existing_target_in_txn`。`42P07`・no-op・台帳だけの記録）→ 内側の検証・`23502` → `mark_ddl_started` → 本体。writer を保持するため再照合は不要。
- **効果ごとの Tx の印**: `Created`（`WITH NO DATA`・0 行を含む）は `mark_ddl_done`・`mark_written`。`LedgerOnly` は DDL の印を戻し、`mark_written` で `has_writes` だけを立てる（立てないと COMMIT が write txn を破棄して台帳が落ち、再送が二重作成になる fail-open）。`Nothing` は DDL の印を戻し何も記録しない。
- **台帳の寿命**: 台帳は表の作成と同じ共有 write txn に積まれ、COMMIT でだけ残る。ROLLBACK・`ROLLBACK TO`・失敗では表と共に残らない。
- **同じ Tx 内の再利用は `25000`**: `core.rs` の `parsed_operation_id` に CTAS を足し、`seen_operation_ids` に登録する（§4 の規則。表を問わず保守的）。同じ Tx で先に使った ID を CTAS・INSERT のどちらで再利用しても、台帳の照合や DDL 後のゲートより前に `25000`。`ROLLBACK TO` で戻した後は再利用できる。別の Tx・autocommit で確定済みの文の再送は `23505`／`22023`（autocommit と一致）。Issue 本文の「同じ Tx 内の再送も同様」は、この範囲で満たす（オーナー確認事項）。
- **並行 DROP**: Tx 内では writer を保持するため対象が消えることはなく、共有本体の単体テスト（`vanished_target_with_operation_id_fails_closed_without_ledger`）で再試行可能なエラー（台帳を書かない）を担保する。
- **所有者**: no-op の経路では所有者の guard を張らず、既存の関係の所有者は変わらない。
- **SEQUENCE 名との衝突**: `IF NOT EXISTS` ＋ `operation_id` は本体の最後の防波堤で `Internal`（retry）のまま（autocommit と同じ。#3851 の記録の「既存の癖」）。
- **テナント**: 台帳の鍵はテナント単位。alice・bob・carol で、他テナントの台帳・`operation_id` が結果に影響しないことを固定した。
- テスト: `sql_t40_up/sql80_txn_ctas_ledger.rs`。旧い拒否固定（`tracked: #3859`）は削除した。変更ログのオラクルを有効にして通過を確認した。
- **対象外**: DDL を積んだ後の CTAS #3860（受理済み）・SCHEMA 配下 #3861（受理済み）・暗黙 Tx の wire 応答 #3863・Tx 内の `REFRESH`・`DROP MATERIALIZED VIEW` #3703。一時表の CTAS は autocommit でも未対応（`intentional:`）。

## #3747 の実装記録（Tx 内の SCHEMA 配下の `ALTER TABLE`。SQL-80・TABLE-27 のポインタ。親 #3699）

- **受理する形**: SCHEMA 配下の表（修飾名、または `search_path` で解決された未修飾名）への `ADD COLUMN`（SERIAL・IDENTITY・ENUM 型の列を除く）・`DROP COLUMN`・`SET`/`DROP NOT NULL`・`SET`/`DROP DEFAULT`、単独の `ADD UNIQUE`・`PRIMARY KEY`・`CHECK`・`FOREIGN KEY`、列単位のアクションだけの複数アクション。判定は `alter_table_in_txn_target` の `Some` を流用せず、SCHEMA キー専用の正の許可リスト（`schema_alter_shape_allowed`）で行う。
- **判定順**: `require_ddl` → `check_alter_table`（同じ所属の検査）→ 行セキュリティの分岐 → 許可リスト（writer 取得前。固定文言の `0A000`。対象の有無で応答を変えない）→ `ensure_writer` → 対象表と依存先（外部キーの参照先・`nextval` の SEQUENCE）の SCHEMA の生存・USAGE の再判定（`recheck_schema_target_in_write_txn`。write txn 上）→ `mark_ddl_started` → 本体 → 印。
- **所有者ゲート**: autocommit の `AlterTable` の腕と同じく持たない（DDL 権限だけを要求）。同じ Tx の `REVOKE` の後の `42501` は `schema_recheck_tests.rs` の単体テストが固定する。
- **SCHEMA の不在**: 番兵 `UndefinedObject` を本体へ渡し、本体の `42P01` 等に任せる。不在の SCHEMA に属する関係が write txn に残っていれば内部エラー（fail-closed）。
- **印**: 新しい印は無い。`schema_relations_created`（#3607）・`schema_relations_dropped`（#3746）は立てない。`IF [NOT] EXISTS` の no-op は印を戻す。`RENAME COLUMN` は `removes_name`（`removed`）を立てる（#4024）。
- **カタログの読み取り箇所**: 対象表のスキーマは `get_table_schema_in_txn_impl`（write txn）、SCHEMA の生存は `ensure_key_schema_alive_in_txn`、USAGE は `schema_privileges_in_txn`（自テナントの行のみ）、本体は `Storage::alter_table_in_shared_txn` と各 `*_in_txn`、関係名の存在は `relation_name_exists_in_txn`。
- **残る拒否と受け皿**: `RENAME TO`・`DROP CONSTRAINT`・`SET SCHEMA`・`DROP EXPRESSION`・SERIAL/IDENTITY 列の追加は固定文言の `0A000`（#3699）。ENUM 型の列の追加は #3714（#3714 で受理済み）。ALTER の直後の `CREATE TRIGGER` 等は従来の `0A000`（#3699）。改名後の参照は #3693、GRANT 直後の解決は #3700。
- **テスト**: `sql_t40_up/sql3747_matrix.rs`（基準の autocommit との一致、巻き戻し、別セッションの `DROP SCHEMA`、3 テナント、`search_path`、残る拒否）。既存の固定は `sql80_txn_schema_table.rs`・`sql3737_fk_ddl_misc.rs`・`sql80_txn_add_column_serial.rs`・`sql80_txn_schema_enum.rs` を更新した。
- **変異確認**: 再判定の呼び出しを外すと別セッションの `DROP SCHEMA` の試験が、許可リストを緩めると残る拒否の試験が落ちる設計（本実装では未実施）。
- 入口別・主体別・同じ Tx の `REVOKE` の後の観測の固定は「#4029 の実装記録」。

## #3823 の実装記録（`ALTER COLUMN TYPE` で `$n` の推論型が変わる文を Parse 時の型で再解析して受理する。SQL-80 のポインタ。親 #3697）

PG17 は Bind で引数の型を Parse 時の OID に固定したまま再計画する（#3698・#3815 の実測）。同じ明示 Tx の `ALTER COLUMN TYPE` の前に Parse した文を、DDL の後に Bind・Describe(S) したとき、#3824 までは再 Parse の照合（`EngineCore::refresh_prepared_src_view` の `param_types` 食い違いの分岐）が型の変化を拒否していた。#3823 は、版が食い違う（同じ Tx の DDL・`ROLLBACK TO`・COMMIT・ROLLBACK で版が変わった）ときに限り、Parse 時の型を宣言にした再解析が成功すれば、その文で受理する。

- **判定**（`core/refresh_param_diag.rs` の `resolve_param_type_change`。`view_stale` が偽の経路は従来どおり `0A000`）:
  1. 消えた列は #3824 の固定文言の `42703`
  2. 型の変わったスロットにだけ、Parse 時の型を宣言として写す（`replan_declarations`）。変わっていないスロットは元の宣言のまま。全スロットを宣言にすると、型の変わらないスロットに Bind の値検証が新しく加わり、ベクトル・配列・ENUM のスロットが写せず無関係な文まで `0A000` になるため。写せない型（ENUM。受け皿は #3533）は `0A000`
  3. 自テナントの重ね見（元の再 Parse と同じ `path_src`・`probe`）で再解析する。新しいカタログ照会は足さない
  4. 再解析が `42804`・`42883` で失敗したらそのまま返す（#3824 のまま）。それ以外の失敗は `0A000`
  5. 成功しても、route が Plain・引数の件数が同じ・型の変わった各スロットが 1 つの列型へ再推論できている（`Column`）ときだけ受理する（`replan_guard_passes`）。`Text`・`VectorText`・`Declared` へ倒れた形（共有 `$n` の統合失敗など）は `0A000`。共有 `$1` が 2 列を指す形が別の型で通る経路を作らない fail-closed
- **受理した文の意味**: 受理した文は後段（Describe のゲート・公告済みの結果列との比較・刻印の列の引き継ぎ・版の刻印）をそのまま通る。結果列の型が変わる文（`RETURNING ni`・`SELECT *`）は結果列の比較で `0A000` のまま。Bind は Parse 時の型（宣言）で値を検証し、置換のリテラル種別は新しい列型で決まる。これは「DDL の後に Parse 時の OID を宣言して Parse し直した文」と同じで、INTEGER→BIGINT は int4 として検証（範囲外は Bind で拒否）して数値で置換し、BIGINT→TEXT は int8 として検証して文字列で置換する。宣言 int8 の値を TEXT 列へ置換するとき値の正規化（`05` を `5` にする等）はしない。宣言つき Parse の既存の挙動で、#3823 では広げない。
- **wire-server**: `ParameterDescription` とバイナリ値の復号は Parse 時に作った `slots` を使うため、引数 OID は Parse 時のまま、バイナリ値は Parse 時の幅で復号される。wire-server の production コードの変更は無い。

**形ごとの差**（PG17 の実測値は「後続の記録（#3815）」の表）:

| 形 | 本実装 | PG17 | 扱い |
| -- | ------ | ---- | ---- |
| INTEGER→BIGINT の `INSERT`・`UPDATE SET`・`WHERE`・修飾なしの `ON CONFLICT`、BIGINT→TEXT の `INSERT`・`UPDATE SET` | 受理。基準の世界（DDL を確定してから Parse 時の型を宣言して Parse し直した文）と Describe(S)・Bind・Execute・行が一致 | 受理 | 一致 |
| 結果列の型が変わる `SELECT ni`・`SELECT *`・`RETURNING ni` | Describe(S)・Bind とも固定文言の `0A000` | Bind・Execute は `0A000`。Describe は引数 OID の後に `0A000` | Bind は一致。Describe の `ParameterDescription` の有無だけの差で意図的（Execute できない文の公告をしない。判定を 2 か所に持たない #3717 の原則。#3824 と同じ） |
| `st` TEXT→BIGINT の `INSERT`・`UPDATE SET`（`42804`）、`st`・`bt` の `WHERE`（`42883`）、`bt` の `ON CONFLICT`（`42883`） | Describe(S) も Bind と同じ拒否 | Bind は同じ。Describe は成功するか引数 OID を返した後に拒否 | Bind は一致。Describe は上と同じ理由で意図的 |
| 共有 `$n` の統合に失敗した形（`sql3824_vanished_column` の `shared_param_over_two_columns_is_not_reported_as_vanished`） | `0A000` | 受理と見込む | 受理のガードによる fail-closed で意図的 |
| COMMIT の後の autocommit（版なし）。`bt` は Execute で `22000`、`st` は Execute で `22P02` | 変えない | `bt` は受理、`st` は Bind で `42804` | 意図的。版を持たない autocommit の Bind すべてで再 Parse またはスキーマ世代の照合が要る広い変更になる。行は書かない |
| 修飾なしの `ON CONFLICT ... SET ni = ni + $n` | 受理（基準の世界と一致） | Parse で `42702` | PG17 の値ではなく基準の世界を期待値にする。修飾の差は #3697 |
| 簡易クエリの整数リテラルを TEXT 列へ入れる形（`VALUES (2, 5)`） | `22000`（変えない） | 受理 | 再 Parse の照合ではないので対象外 |

**意図的な拒否の根拠**（`rejection-pin-annotation.md` の D9）: 拒否する形は上の表のとおり、結果列の型が変わる文（`0A000`）・型の食い違い（`42804`・`42883`）・共有 `$n` の統合失敗（`0A000`）・版なしの autocommit（`22000`・`22P02`）。いずれも「行を書かず、名前・値・件数を含まない固定文言（または `$n` と型名だけの文言）で拒否する」ことが安全側（fail-closed）の契約で、PG17 と Bind の SQLSTATE が一致するか、受理を広げない安全弁である。

- **テスト**:
  - `sql_t40_up/sql3823_param_type_replan.rs`（基準の世界との一致・ROLLBACK と COMMIT の後・型の境界・狭める変更・3 テナント）
  - `sql3745_param_type_matrix.rs`（30 セルを Parse 拒否 8・受理 12・拒否 10 へ数え直した）
  - `sql3745_scenarios.rs`・`sql3745_tenants.rs`・`sql3551_txn_extended_after_ddl.rs`・`sql3824_vanished_column.rs`
  - `wire_proto/sql3745_txn_param_type_change.rs`（Describe(S) の OID・バイナリ Bind・`E` の経路）
- **注記の切り替え**: 受理に変わった形は新しい挙動へ更新して `tracked: #3697` を外した。拒否のまま残す形（結果列の型が変わる文・共有 `$n`・版なしの autocommit・型の食い違いの行列）は `intentional: docs/design/explicit-transaction.md`（本節）へ切り替えた。
- **PG17 照合**: 本 PR では実行していない（未検証）。期待値は #3815 の実測表を使った。
- **対象外**: COMMIT の後の autocommit（版なし）の再計画（上の表の意図的な拒否。Bind で揃える要否はオーナー判断）、簡易クエリの整数リテラルの TEXT 列への代入キャスト（受け皿は未定で、起票はユーザー判断）、`ON CONFLICT` の修飾あり・なしの差と `RETURNING` 句の `$n`（#3697）、拒否のまま残る形の Describe(S) を PG17 のように成功させること（意図的）、宣言 int8 の値を TEXT 列へ置換するときの正規化（宣言つき Parse の既存挙動）。

## #3775 の実装記録（DDL 済みの Tx での `EXPLAIN (VERBOSE)`。SQL-80・SQL-76 のポインタ。親 #3694）

- **結線**: `core/explain_verbose_exec.rs` の `verbose_lines` が `writer`（DDL 済みの明示 Tx の共有 write txn）を受け取り、`output:` の列導出を write txn から読む。SELECT 系は Describe の writer 経路（`describe_parsed_in_session_src`）、述語形 `UPDATE`・`DELETE` の `RETURNING` は `dml_table_schema(InTxn)` と同じ写像。autocommit・DDL を積んでいない Tx は `writer` が `None` で従来どおり確定済みカタログを読む。
- **入口のゲート**: `txn_ddl.rs` の VERBOSE の判定は、SELECT 系（`USING PLAN` の検索を除く）と述語形 `UPDATE`・`DELETE` だけを受理する。それ以外は固定文言の `0A000`（確定済みカタログの古い列を出さない fail-closed）。`UPDATE ... FROM`・`DELETE ... USING`・`MERGE` は `verbose_lines` でも `0A000` で拒否する（多重防御）。
- **V4（世代キャッシュ）**: `output:` の導出は Describe の writer ゲートを通り、write txn の内容を世代を鍵にするキャッシュへ載せない。
- **残る拒否**: ビュー経由 #3769、具体化経路・再帰 CTE・CTE を入力にする JOIN は #4044 で受理、`removed`・`schema_changed`・guarded は #3693・#3700・#3713、結合形 DML は親 #3694 の残形、`USING PLAN` 検索の VERBOSE は #4045 で受理（「#4045 の実装記録」）。`(ANALYZE, VERBOSE)`・`(VERBOSE, FORMAT JSON)` は DDL の有無によらず構文の段で `0A000`。
- **テスト**: `sql_t40_up/sql3775_txn_explain_verbose.rs`（DDL × 形の行列で基準の世界と一致、write txn 読み取り、固定文言の拒否、`ROLLBACK TO`、別セッション・他テナントへの不可視）。
- **未検証**: 拡張クエリの Describe・wire の psql 形・中断（`57014`）の掃引（#4048 で固定。「#4048 の実装記録」）・PG17 照合は本 PR では追加していない。

## #3776 の実装記録（DDL 済みの Tx での具体化経路・再帰 CTE・CTE を入力にする JOIN の読み取りと `EXPLAIN [ANALYZE]`。SQL-80・SQL-75・SQL-76・SQL-62・SQL-35 のポインタ。親 #3694）

- **着手時の実測（見立て）**: 実装前のコード上の拒否点は、具体化経路・再帰 CTE が `explain_target_allowed`・`post_ddl_read_allowed`（素の `SELECT`）・`run_cte_explain_in`、CTE／派生表を入力にする JOIN が `run_join_explain` の `Writer` の腕と `join_explain_node`。実装後の探索実測では、次の形がすべて受理され、読み取り元は write txn（CTE の本文は同じ Tx で足した列・作った表を読む）。

  | 形 | 素の SELECT | `EXPLAIN` | `EXPLAIN ANALYZE` | `EXPLAIN (VERBOSE)` |
  | ---- | ---- | ---- | ---- | ---- |
  | インライン CTE・派生表 | 受理（従来） | 受理（従来） | 受理（従来） | 受理（#3775） |
  | 具体化 CTE（LIMIT 等で強制・集計） | 受理 | 受理 | 受理 | `0A000` 固定 |
  | 再帰 CTE（UNION ALL・UNION） | 受理 | 受理 | 受理 | `0A000` 固定 |
  | CTE／派生表を入力にする JOIN | 受理（従来） | 受理 | 受理 | `0A000` 固定 |

- **D1（素の SELECT と EXPLAIN の足並み）**: 受理は共有の述語 `post_ddl_materialized_cte_allowed`（`BufferedView` の origin が `MaterializedCte` で本文が `Scan`・`Aggregate`・`RecursiveCte`）1 つで決め、素の最上位 `SELECT`（`post_ddl_top_level_read_allowed`）と `EXPLAIN [ANALYZE]`（`explain_target_allowed`）が共有する。`INSERT ... SELECT` の内側（`post_ddl_insert_select_inner_allowed`）には開かない。ビュー・matview・集計窓関数・集合返却関数の `BufferedView` は偽のまま。
- **D2（VERBOSE）**: 当初は入口で固定文言の `0A000` にしていた。#4044 で受理に変えた（「#4044 の実装記録」）。
- **D3（読み取り元）**: `EXPLAIN` 側は `ExplainReadSource::Writer` を最後まで運び、本文の結果列の導出は `describe_parsed_in_session_src(.., writer)`、再帰 CTE の計画入力（`recursive_cte_plan_inputs`・`describe_recursive_cte`）にも `writer` を足した。素の再帰 CTE の実行側の事前検証は `writer` を `None` で呼び、重ね見（`execute_sql_in_txn` が張る区間）で write txn のスキーマを読む。同じ Tx で足した列・作った表を読む再帰 CTE を探索実測し、基準の世界と一致した（`sql3776_txn_explain_cte.rs`）。`ReadSource` の trait は変えていない。
- **D4（表示差）**: 集計・走査の `access_path` は write txn 上では全走査で表示される（V4）。比較は `visible_bitmap_cache` を `full_scan` に正規化し、それ以外は無加工で比べる（sql3721・sql3775 と同じ流儀）。
- **V4**: write txn の読み取り源は `snapshot()` が `None` で、世代キャッシュの経路は構造的に使われない。ROLLBACK の後に同じ世代が再利用されても別セッションに漏れないことをテストで固定した。
- **拒否の注記**: 受理に変えた形を拒否として固定していた既存テストは origin/main には無く、付け替えは不要だった（該当なし）。残る拒否の固定は新テストに `tracked: #3694`（VERBOSE）・`#3769`（ビュー）・`#3693`（`removed`）を付けた。
- **テスト**: `sql_t40_up/sql3776_txn_explain_cte.rs`（DDL × 形 × 文の行列で基準の世界と一致、行・件数の絶対値、`42P01`、拡張クエリの Describe・Execute、`ROLLBACK TO` と積み直し、別セッション・他テナント・SCHEMA の同名、世代の再利用、期限切れ `57014`）、`wire_proto/sql3776_txn_explain_cte.rs`（簡易クエリの psql 形・暗黙 Tx）。
- **未検証・対象外**: 他テナントとの全面的な越境行列（alice・bob・carol の public 同キー含む）は代表形のみ、PG17 実機照合は #3694、`guarded`・`schema_changed` の Tx は既存のゲートに任せ追加テストなし。ビュー・matview を含む形は #3769、`removed` は #3693、`schema_changed` は #3700、guarded は #3713。 → `EXPLAIN` の各形の 3 テナント全面行列は #4050 で固定（「#4050 の実装記録」）。

## #3970 の実装記録（DDL 済みの Tx の一時表だけの `UPDATE ... FROM`・`DELETE ... USING`。SQL-53・SQL-80 のポインタ。親 #3691）

- **閉じていた理由**: #3718・#3735 は永続側の writer が束縛・実行に使う共有 write txn のスキーマだけを検証し、一時表の経路（一時コア）を検証範囲外として `check_post_ddl_statement` の許可リストで閉じていた。
- **受理しても古いカタログを読まない根拠**: 一時表だけの形は `temp_dispatch` が一時コアの `execute_update_from_on`／`execute_delete_using_on` へ渡し、束縛・走査・書き込みとも一時 DB（別の `Storage`）だけを読む。重ね見（`overlay_schema`）は張った `Storage` の番地が違えば `None` を返すため、永続側の write txn のスキーマは一時コアへ漏れない。トリガ判定は一時表の経路を対象外にしている（一時表はトリガ・永続表からの外部キーを持てない）。
- **到達不能の組み合わせ**: 明示 Tx の中の一時表の DDL（`CREATE TEMP TABLE`・一時表の `CREATE INDEX`／`DROP INDEX`／`DROP TABLE`）は `0A000` で Tx を `Failed` にする。よって Tx の間は一時カタログが変わらず、一時表の DDL の後の結合 DML は到達しない。
- **簡易クエリ**: `UpdateFrom`・`DeleteUsing` の腕から `!temp_routed` を外した（`!removed && !schema_changed && dml_sources_are_tables` は維持。`guarded` は手前の分岐）。`MERGE`・CTAS の `!temp_routed` は残す。
- **拡張クエリ**: 一時表の経路の準備済み文は版を刻まないため、DDL 済みの Tx では常に版の食い違い扱いとなり Execute が #3817 (1) の `0A000` になっていた。`PreparedRoute::Temp` かつ非永続の `SessionRouted` の中身が `UpdateFrom`／`DeleteUsing` の場合に限り版の食い違いとみなさない（`is_temp_joined_dml`）。ACL 照会が要る主体・SCHEMA 配下の関係の作成／削除・許可リストの判定（Execute 本体）は従来どおり。一時表の `SELECT`・素の `UPDATE` は #3817 (1) の拒否のまま（改訂 #4341: 一時コアだけで完結する文として受理した。`is_temp_joined_dml` の除外は、UDF を呼ぶ結合 DML のために残る）。
- **残る拒否**（固定文言の `0A000`）: 一時表と永続表・ビューの混在・`USING OPERATION_ID` つき（振り分けの段。DDL の有無に依らない。`update-from-delete-using.md`）、一時表の `MERGE`。
- **受理に変えた状態（改訂 #4341）**: `removed`・`schema_changed`・`guarded` の Tx。UDF を呼ばない形の条件は「#4341 の実装記録」。
- **テスト**: `sql_t40_up/sql3970_txn_temp_joined_dml.rs`（DDL × 文の行列でオラクルと簡易・拡張クエリ〔DDL の前後の Parse〕が一致、件数・行の絶対値、同名の永続表、混在の拒否、閉じた Tx、一時表の DDL の `0A000`、COMMIT・ROLLBACK・SAVEPOINT、版ゲートの範囲、3 テナント）。`sql3718`・`sql3735` の `temp-table-only` の拒否行は受理側（新設テスト）へ移した。
- **未実施**: PG17 実機照合（`scripts/pg17_compare/txn_ddl/`。docker 前提の手動ツール）・wire-server の実ソケットテスト。依存・`unsafe`・公開 API・CI 構成の変更なし。

## #3967 の実装記録（DDL 済みの Tx のデータ変更 CTE。簡易クエリのみ。SQL-63・SQL-80 のポインタ。親 #3691）

- **原則**: 簡易クエリだけ受理し、同じ DDL を autocommit で先に確定させた世界（DDL なしの Tx）と、結果（行・件数・コマンドタグ）・SQLSTATE・文言・事後の状態を一致させる。受理の追加と、拡張クエリのゲート・トリガの事前拒否は同じコミットで行う（片方でも欠けると fail-open になる。P0）。
- **読み取り元の切り替え**: 実行本体 `execute_data_modifying_cte`（`core/dm_cte_exec.rs`）の副文・台帳・主クエリの読み取りはもともと共有 write txn を読む。表スキーマを確定済みカタログ（新しい read txn）から引いていた事前 3 段（外側の事前計画・`RETURNING` の事前束縛・`WHERE` サブクエリの事前解決）を、DDL 済みの Tx に限り `ddl_writer`（`Option<&WriteTransaction>`）経由で `dml_table_schema(InTxn)` に切り替えた。`None`（DDL なしの Tx・autocommit・Describe）は従来どおり。世代キャッシュは経由しない（V4）。
- **許可リスト**: `check_post_ddl_statement` の `ParsedSql::DataModifyingCte` の腕。`!removed && !schema_changed && !temp_routed` に加え、`DmMain` を網羅的に `match` する（副文を読む形は受理、実表等を読む形は最上位の読み取りと同じ `post_ddl_read_allowed`）。新しい形は黙って受理しない。ビューを読む主クエリは解析の段の重ね見のゲートで `0A000`（受け皿 #3769）。`FROM` なしの定数 `SELECT` は構文の段で全世界 `42601` のため到達しない。
- **同じコミットで閉じた 3 か所**:
  1. 許可リスト（上）。
  2. `simple_query_only_after_ddl_form`: データ変更 CTE を簡易クエリ専用の形にし、Describe・Bind・Execute（portal）を固定文言の `0A000` にする。確定済みカタログから列を公告しない（#3969 で解除し、Describe を共有 write txn からの導出へ置き換えた）。
  3. `check_post_ddl_triggers`: 副文の対象表（重複なし）と、参照アクションで波及する子表に、副文のイベント（INSERT・UPDATE・DELETE と `ON CONFLICT DO UPDATE` の UPDATE の和）のトリガがあれば、書き込みの前に固定文言の `0A000`（0 件でも拒否。他テナントの定義・行に依らない）。この事前拒否は #3968 で外した（下の「#3968 の実装記録」）。
- **カタログの読み取り箇所**:

  | 箇所 | 読み取り元 |
  | ---- | ---- |
  | 構文の段（名前解決） | 重ね見 |
  | 事前 3 段 | 共有 write txn（DDL 済みの Tx のみ。それ以外は確定済みカタログ） |
  | 副文・台帳・主クエリ | 共有 write txn |
  | Describe | 確定済みカタログ（DDL 済みの Tx ではゲートが先に拒否するため到達しない。#3969 で DDL 済みの Tx は共有 write txn に切り替えた） |

- **残る拒否**（固定文言の `0A000`）: 拡張クエリ（#3691。トリガ付きの表は #3968 で受理）、ビューを読む主クエリ（#3769）、`removed`・`schema_changed`・`guarded`・一時表の経路（既存の受け皿 #3533・#3782・#3713）。副文が 2 つ以上で参照アクションの参照先を対象にする形は、DDL なしの世界と同じ #1877 の実行形のゲートの拒否（意図的。`data-modifying-cte.md`）。
- **テナント**: 他テナントの行・同名の表・定義は結果・件数・エラーに現れず、存在しない表名は他テナントの有無に依らず同じ `42P01`（3 テナントの結合テストで固定）。未コミットの変更は他セッションから見えない。
- テスト: `sql3967_txn_data_modifying_cte.rs`（DDL × 形の行列を基準の世界と一致で固定、絶対値、`USING OPERATION_ID` の再送・再利用、SAVEPOINT・ROLLBACK TO・COMMIT・ROLLBACK、トリガ、残る拒否、拡張クエリ、3 テナント、ROLLBACK 後の読み取り）、`sql3717_txn_describe_rejected_forms.rs`（engine・wire。簡易クエリを受理側へ。拡張クエリは拒否のまま）。
- 変えていないもの: 依存・`unsafe`・公開 API・CI 構成。
- **対象外**: データ変更 CTE の拡張クエリ・トリガの発火の検証（#3691）、ビューを読む主クエリ（#3769）、`removed`・`schema_changed`・`guarded`（#3533・#3782・#3713）。

## #3969 の実装記録（DDL 済みの Tx のデータ変更 CTE の拡張クエリ。SQL-63・SQL-80 のポインタ。親 #3691）

- **原則**: ゲートの解除と Describe の writer 結線を同じコミットで行う（片方だけだと確定済みカタログの列を公告する fail-open になる。P0）。許可リスト（`check_post_ddl_statement`）の判定は Describe・Bind・Execute のすべてに残す。
- **読み取り元**: Describe の導出を、Execute の事前 3 段と同じ共有 write txn（`dm_cte_table_schema(Some(w))`。世代キャッシュを経由しない）にそろえた。`describe_data_modifying_cte` に `ddl_writer` を足し、副文を読む形は外側の事前計画と `RETURNING` の事前束縛、実表等を読む形は `describe_parsed_in_session_src` の writer 導出を通る。書き込み・台帳の照合と記録・`WHERE` サブクエリの事前解決・世代キャッシュへの登録は Describe では行わない（V4）。
- **結線 4 か所**: Describe(P)（`describe_parsed_in_txn_unscrubbed`）・Describe(S)（`describe_prepared_in_txn_observed`）・Bind の再解決の公告列（`refresh_prepared_in_txn` の内側の `refresh_prepared_src_view`）・Parse の基準列の刻印（`parse_sql_prepared_with_declared_in_txn_unscrubbed`。MERGE と同じく writer 導出の結果で上書きする）。取り出しは `dm_cte_writer_target`（永続側の包みは外し、一時側は従来経路）と `describe_dm_cte_in_txn_writer`。導出は `describe_parsed_in_session_src` の `DataModifyingCte` の腕を通し、時計・jsonpath・正規表現・sparsevec・TZ のスコープの内側で束縛する。
- **fail-closed**: writer を返さない Tx（`removed`・`schema_changed`・`guarded`）の永続データ変更 CTE は、確定済みカタログへ落とさず固定文言の `0A000`。`check_post_ddl_describe` が先に同じ状態を拒否するため多重防御になる。
- **外したゲート**: `simple_query_only_after_ddl_form` は #3829 と同じく「現在この形は無い」として `false` を返す形で残した（将来、簡易クエリだけ受理する形を足すときの結線先）。`check_post_ddl_describe` は 4 形を Execute と同じ判定に通す役割（拒否側の Tx の判定）として残した。
- **DDL の前に Parse した文**: 基準列を Parse の時点で導けなかった文（足す列を指す文など。PostgreSQL では Parse 自体が失敗する形）は、DDL の後の Bind で固定文言の「cached plan」の `0A000` になる（意図的に厳しい側の差。固定テストは 1 件）。それ以外は DDL の前後どちらに Parse しても同じオラクルと一致する。Bind 済み portal の版の食い違いは #3822 と同じ意図的な差。
- **`$n`**: DDL なしの世界と同じ受理・拒否の結果で一致させる（受理の範囲は広げない。`data-modifying-cte.md`）。
- **残る拒否**（固定文言の `0A000`）: 副文の対象表・波及先のトリガ（#3968 で簡易クエリと同じく実行本体の発火に任せて受理済み）、ビューを読む主クエリ（#3769）、`removed`・`schema_changed`・`guarded`・一時表の経路（#3533・#3782・#3713・#3691）。
- **テナント**: 他テナントの行・同名の表・定義は Describe の列・Execute の件数・エラー文言に現れない（3 テナントの結合テストで固定）。
- テスト: `sql3969_txn_dm_cte_extended.rs`（DDL × 形の行列を基準の世界と一致で固定、Describe と Execute の列の一致、`$n`、V4、COMMIT・ROLLBACK・SAVEPOINT、portal、残る拒否、トリガ、3 テナント）、`sql3717_txn_describe_rejected_forms.rs`（engine・wire。受理側へ更新）、`sql3967_txn_data_modifying_cte.rs`（拡張クエリの拒否固定を新ファイルへ移した）。
- 変えていないもの: 依存・`unsafe`・公開 API・CI 構成。
- **対象外**: トリガの発火は #3968 で受理済み。ビューを読む主クエリ（#3769）、`removed`・`schema_changed`・`guarded`（#3533・#3782・#3713）、一時表の経路（#3691）、PG17 実機照合（未実施）。

## #3968 の実装記録（DDL 済みの Tx のデータ変更 CTE の副文のトリガ発火。簡易クエリ。SQL-63・SQL-80・TABLE-45 のポインタ。親 #3691）

- **原則**: #3967 が置いた事前拒否（`check_post_ddl_triggers` の `ParsedSql::DataModifyingCte` の腕）を、発火が比較対象（同じ DDL を autocommit で先に確定させた世界の、DDL なしの Tx）と一致することを確かめたうえで外した。副文は単独の DML と同じフォーム関数（`execute_*_form`・`execute_*_returning_form`）を `WriteTarget::InTxn` で通り、いずれも `Some(&trigger_runtime.bind(self))` を渡す。トリガの計画・本体の束縛・子表の走査は共有 write txn を読む（素の UPDATE・DELETE 起点は #3737、INSERT 起点は #3719・#3770・#3771、本体の読み取り元は #3772 の棚卸しのとおり）。
- **変更**: `check_post_ddl_triggers` の腕と、その専用関数 `data_modifying_cte_trigger_event_bits` を削除した。許可リスト `check_post_ddl_statement`・`simple_query_only_after_ddl_form` は変えていない（`removed`・`schema_changed`・`guarded`・一時表は固定文言の `0A000` のまま。許可リストがトリガの判定より先に作用する）。
- **比較対象の実測**（BEFORE・AFTER × ROW・STATEMENT × INSERT・UPDATE・DELETE、副文の形 19 種、トリガの組 29 種の行列）: DDL を積んだ世界と比較対象の世界で、文の結果・Tx 内の観測・COMMIT 後の観測が全組み合わせで一致した（DDL は `ADD COLUMN`・`CREATE TABLE`・`ADD CHECK`・`DROP TABLE`〔`dropped`〕の 4 種）。主な分類は次のとおり。
  - 発火する: 対象表の ROW・STATEMENT トリガ（0 行の文トリガ・副文ごとに 1 回を含む）、複数副文は定義順、BEFORE ROW の NEW の書き換えは `RETURNING` に反映、BEFORE ROW の `RETURN NULL` は行を取り消す、参照アクション（CASCADE・SET NULL・SET DEFAULT・`ON UPDATE CASCADE`）で波及する子表の ROW トリガ、`ON CONFLICT` の `RETURNING` なしの形。
  - 比較対象も拒否する（同じ文言・部分適用なし。意図的）: `RETURNING` 付きの UPSERT 副文（トリガのある表。`trigger-execution-model.md`）、参照アクションで波及する子表の文トリガ（同）。
  - 実測の差: 旧記述（`trigger-before-insert.md`・`trigger-after-insert.md`・`trigger-execution-model.md` の「データ変更 CTE の副文は `0A000`」）は実測と食い違っていたため、実測に合わせて直した。
- **変異確認**: 腕を復活させると新設テスト 11 件のうち 10 件が落ちる（残る 1 件は許可リストが先に作用する拒否の固定で、腕の有無に依らない）。
- **巻き戻し・中断**: COMMIT・ROLLBACK・DDL の前後の SAVEPOINT への `ROLLBACK TO`・積み直し・副文の失敗・トリガ本体の `23505` の後に、トリガが書いた行・監査行が Tx の中と終端後の autocommit の両方で残らない。確認点の通過回数を 0 から全回数まで掃引した中断（`57014`）と、poll の N 回目のキャンセルでも部分適用が無く、`ROLLBACK TO` で復帰できる。
- **テナント**: トリガは自テナントの定義だけを引く。bob・carol が全イベント・全レベルのトリガを持つ世界でも alice の応答は変わらず、bob・carol の状態も変わらない。alice の未コミットの監査行は他テナントから見えない。
- **本体の読み取り元**: 本体が同じ Tx で足した列を読む・書く形、作った表へ書く形は比較対象と一致する。`DROP TABLE` 済みの表を読む本体は両世界で `42P01`。
- テスト: `sql3968_txn_dm_cte_triggers.rs`（行列・絶対値・本体の読み取り元・拒否・巻き戻し・中断・3 テナント・残る拒否）。`sql3967_txn_data_modifying_cte.rs` の事前拒否の固定は新テストへ置き換えた。
- 変えていないもの: 許可リスト・依存・`unsafe`・公開 API・CI 構成。`TriggerWrittenTablesScope` は #3968 の時点ではデータ変更 CTE の腕に張っておらず、トリガが書いた表の遅延 FK は文末に即時検査されていた（DDL の有無によらない既存の挙動）。この点は #4232 で張った（下の「#4232 の実装記録」）。
- **対象外**: 拡張クエリの受理と発火の固定は #3969、`UPDATE ... FROM`・`DELETE ... USING`・`MERGE` の腕の撤去は #3692、ビューを読む主クエリは #3769、`removed`・`schema_changed`・`guarded` は #3533・#3782・#3713。

## #3972 の実装記録（DDL 済みの Tx の `MERGE` の部分クエリの元。SQL-79・SQL-80 のポインタ。親 #3691）

- **原則**: #3736・#3829 と同じ。元が `USING (SELECT ...) AS q` の形も、結果列の束縛を共有 write txn から導く。結果・件数・タグ・SQLSTATE・事後の状態は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」と一致する（テストで固定）。実体化（`materialize_merge_subquery`）は元から共有 write txn を読んでおり、足りなかったのは束縛と Describe だけだった。
- **述語の共有**: 許可リストの `Merge` の腕と `bind_merge_stmt_in_writer` の多重防御は、同じ述語 `post_ddl_read_allowed`（最上位の読み取りと同じ判定）を呼ぶ。許可するのは `Aggregate`・`Scan`・`Join`・`SetOperation`・ルーチンを呼ばない `ConstSelect`。matview の葉・`GroupedWindow`・ルーチンを呼ぶ `ConstSelect`・列挙外の形は固定文言の `0A000`（受け皿は #3691。`INSERT ... SELECT` の内側だけが足している形は、MERGE の元では比較対象との一致を検証していないため外した）。
- **読み取り元の切り替え**: `merge_subquery_schema` が読み取り源（`Snap` は確定済みスナップショット、`Writer` は共有 write txn）を取り、合成スキーマの規則（別名・列別名・`42701`・静的な型）は 1 か所に保つ。`Writer` は `describe_parsed_in_session_src` の writer 経路（結線していない形を `0A000` にするゲート付き）で列を導く。`bind_merge_stmt_in_writer`・`describe_merge_writer`・`describe_merge_in_txn_writer` は `&self` と `session` を取る形にした。Describe(S)・Describe(P)・Bind の再解決・公告列・Parse 時の基準列・Execute が同じ入口を通る。
- **fail-closed**: writer の無い DDL 済みの Tx（`removed`・`schema_changed`・guarded）は固定文言の `0A000` のまま（確定済みカタログへ落とさない）。許可リストの開放と束縛の結線は同じコミットで行う。
- **ビュー**: ビューを読む部分クエリは、構文の段の重ね見のゲートで `0A000` のまま（受け皿は #3769）。
- **トリガ**: `check_post_ddl_triggers` の `Merge` の腕は対象表だけを見る。変えない（受け皿は #3692）。
- **テナント境界**: 元の実体化は書き込むセッションの `PolicyContext` で行う。bob・carol が同名の表・同じキーの行を持つ世界でも alice の応答・件数・事後の行は変わらず、他テナントの行は変わらない。存在しない表を読む部分クエリの応答（`42P01`）は他テナントの定義の有無に依らない。
- テスト: `sql3736_txn_merge.rs` に部分クエリの行列（簡易・拡張）・絶対値・Describe と Execute の列・`$n`・SAVEPOINT・3 テナント・トリガの事前拒否を追加。`forms_that_stay_rejected_after_ddl` 系の `subquery-source` の行は、ビュー・matview・ルーチンを読む内側の行へ置き換えた。
- PG17 実機の再照合: 未実施（手動ツール `scripts/pg17_compare/txn_ddl/`）。
- **対象外**: matview・`GroupedWindow`・ルーチンを呼ぶ `ConstSelect` の内側・一時表・ビュー対象・ビュー元は #3691、ビューを読む内側は #3769、トリガは #3692、`EXPLAIN` は #3694、`removed`・`schema_changed`・guarded は #3533・#3782・#3713。

## #3977 の実装記録（DDL 済みの Tx の `MERGE` の中断・束縛ロール・世代キャッシュの固定。SQL-79・SQL-80・TABLE-45 のポインタ。親 #3691）

- **実装は変えない**。#3736・#3829・#3972 の対象外に残っていた 3 種のテストを、新設の `sql3977_*` で固定した（束ね先 `sql_t40_up`）。実測が基準（同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx）と食い違う箇所は無かった。
- **中断**（`sql3977_cancel.rs`）: UPDATE・DELETE・INSERT の WHEN 句と `RETURNING`・`USING OPERATION_ID` を含む `MERGE` を、DDL 済みの Tx で簡易・拡張クエリの両方から流す。
  - 位置は、確認点の全位置・`InterruptScope` の poll の全位置・既に過ぎた期限。較正の総数は、元が数行の世界で確認点 28・poll 1（簡易・拡張とも同じ）、一致しない元の行を 1,100 行足した世界で確認点 2229・poll 3。大きい世界は位置が多いため、先頭・末尾と等間隔の位置だけを掃く。確認点の段別の内訳は取っていない。
  - どの位置でも `57014`（確認点・期限は `statement timeout`、poll は `user request`）で、Tx は `Failed`（拡張クエリも同じ）、`ROLLBACK TO` で `InTransaction` へ戻り、行の probe は中断前と同じ。同じ operation id の `MERGE` を中断なしで再送すると、台帳の `23505` にならず通常どおり適用される（台帳に残骸が無い）。
  - 結果は基準の世界と完全一致する。他テナントの行の有無では応答の種類が一致する。確認点の総数は他テナントの行を走査するぶん変わりうる（28 と 32）が、応答の中身には出ない。
- **束縛ロール**（`sql3977_roles.rs`）: 主体（未束縛の運用者・運用者権限つきの束縛ロール・初期ロールの全権限・その運用者権限つき・ACL の対象）× 簡易・拡張 × 基準・DDL 済みを絶対値で固定する。
  - 所有者相当は 4 主体とも簡易・拡張で受理（`MERGE 3`）。ACL の対象で `t` の全権限＋`u` の SELECT を持つ主体は、簡易は受理、拡張は DDL 済みの Tx で固定文言の `0A000`（#3818 の拒否。#4343 で受理へ変えた（「#4343 の実装記録」））。
  - 権限が足りない主体（UPDATE だけ・元の SELECT なし・付与なし・確定済みの `REVOKE`〔一部・全部〕の後）は、DDL の有無によらず簡易は `42501`（Tx は `Failed`）、拡張は Bind の段の `42501`（Tx は `InTransaction`）。UPDATE だけの付与は、UPDATE の句だけの `MERGE` を通す一方、INSERT・DELETE の句を含む文には広がらない。
  - 同じ Tx の中の `REVOKE` は guarded で固定文言の `0A000`（拡張クエリは ACL の対象の一般の拒否が先に当たる）。基準（`REVOKE` を確定させた世界）は `42501`。どちらも拒否で古い権限で通らず、差は SQLSTATE だけ（受け皿 #3713）。ACL の対象が自分で DDL を積むと `42501`・`Failed` で、DDL 済みの Tx には届かない。
- **世代キャッシュ**（`sql3977_cache_reuse.rs`）: トリガの無い公開のベクトル表を `MERGE`（UPDATE で `embedding` を書き換え・DELETE・INSERT）する。
  - ROLLBACK の後に、同じ世代を再利用する別の書き込みを COMMIT しても、KNN の順位（絶対値）は取り消した行・並びを含まない。Tx を持ったままの間も別セッション・別テナントは確定済みの順位。`ROLLBACK TO` → COMMIT の後も `MERGE` の行は現れず、DDL の列だけが確定する。同じ Tx で作った表 `n` を ROLLBACK した後、別セッションが別のスキーマで同名の表を作っても、取り消した列・行・KNN の結果は出ない（Tx を一度も流さない世界と完全一致）。
  - 変異確認（コミットしない。確認後に `src` を原本へ戻した）: `SqlArenaCache::lookup` の世代の一致判定を無効にすると、ケース A・B の 2 件が落ちる（ケース C のスキーマの固定は落ちない）。「書き込み txn 由来の読み取りへキャッシュを渡す」変異は取っていない。HNSW・スカラー索引のキャッシュは opt-in の core が要るため対象外（#3737 と同じ）。
- **テナント境界**: 公開表の定義はテナント間で共有され、行だけがテナントごとに分かれる。bob・carol が同じ表・同じキーの行を持つ世界でも、alice の応答・件数・事後の行・KNN の順位は変わらず、他テナントの行は変わらない。
- **注記**: `0A000` を含むテストには `intentional:`（#3818）・`tracked:`（#3713）を付けた（`rejection-pin-annotation.md` の D2）。
- テスト: `sql3977_cancel.rs`・`sql3977_roles.rs`・`sql3977_cache_reuse.rs`（共通部品は `sql3977_common.rs`。入口・簡約表示は `sql3743_common.rs` を再利用）。
- **対象外**: ビューの元は #3973、ビューを対象にする `MERGE` は #3976、トリガの発火は #3692、`EXPLAIN` は #3694、`removed`・`schema_changed` は #3533・#3782、ACL の対象・guarded は #3713。

## #3979 の実装記録（DDL 済みの Tx の `UPDATE ... FROM` のトリガ発火の受理。SQL-53・SQL-80・TABLE-45 のポインタ。親 #3692）

- **原則**: #3737・#3968 と同じ。発火の順序・回数・結果・SQLSTATE は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」と一致する（テストで固定）。
- **根拠**: 結合形の UPDATE も素の `UPDATE` と同じ部品（`plan_update_triggers`・`trigger_dml::update_rows_with_triggers`）を共有 write txn の上で呼ぶ。トリガの計画・束縛・本体・子表の走査・`mark_written` はすべて write txn を読み、DDL 済みの Tx の束縛は `plan_update_from_stmt_in_writer` が write txn から導く（#3718）。したがって `check_post_ddl_triggers` の事前拒否は不要だった。
- **変更**: `check_post_ddl_triggers` の `UpdateFrom` の腕を削除しただけ。許可リスト（`check_post_ddl_statement`）は変えず、`removed`・`schema_changed`・guarded・一時表の経路は固定文言の `0A000` のまま。`DeleteUsing`・`Merge` の腕は残す（受け皿は #3980・#3981・#3983）。
- **実測の分類**（比較対象の世界での実測。簡易・拡張クエリとも一致）:
  - 発火する: 対象表の BEFORE・AFTER の行トリガ（0 行・複数行・同じ行への多重一致を含む）、複数トリガの名前順、BEFORE ROW での NEW の書き換えと `RETURN NULL`（`UPDATE 0`）、`WHEN`、`UPDATE OF`（リテラルの SET・FROM 由来の SET の両方）、ON UPDATE CASCADE で波及する子表の行トリガ。
  - 比較対象の世界でも拒否する（DDL の有無によらない既存の意図的な拒否。両方の世界で同じ `0A000`・文言になることだけを固定する）: 結合形 UPDATE の文トリガ（0 行を含む。`trigger-statement-truncate.md`）、`RETURNING` 付き（`trigger-execution-model.md`）、参照アクションで波及する子表の文トリガ。
- **変異確認**（コミットしない。確認後に `src` を原本へ戻した）: 腕を戻すと、新設・更新した 10 件のテスト（`sql3979_*` の 5 件、`sql3718` の 3 件、`sql80` の行列、`sql3772` の本体読み取りの行列）が落ちる。
- **巻き戻し・中断**: COMMIT・DDL の後の `ROLLBACK TO`・DDL の前の `ROLLBACK TO`（積み直しで再発火）・途中で `23505` になる形で、監査行と行の状態を Tx の中と終端後で固定した。中断は確認点の全位置と poll の全位置（自表のトリガ・CASCADE の子表のトリガ）で `57014`・部分適用なし・`ROLLBACK TO` で復帰・全回数で完了。
- **テナント境界**: bob・carol が同名の SCHEMA・表・関数・トリガ・行を持つ世界でも、alice の応答（件数・タグ・文言・監査行）は変わらず、他テナントの確定済みの状態は変わらない。公開表 `audit` は全テナント共通の名前空間のため、他テナントは作らない。
- テスト: `sql3979_update_from_triggers.rs` を新設。`sql3718` の 2 件（`tracked: #3692`）は受理（行トリガ）と、比較対象と同じ拒否の固定（`intentional:`）へ仕分け、`sql80` の update-from を受理側の行列へ移し、`sql3772` の起点へ `UPDATE ... FROM` を足した。
- PG17 実機の再照合: 未実施（手動ツール `scripts/pg17_compare/txn_ddl/`。親 #3692）。
- **対象外**: `DELETE ... USING` は #3980、`MERGE` は #3981、`check_post_ddl_triggers` の撤去は #3983、`EXPLAIN ANALYZE` は #3694、`removed`・`schema_changed`・guarded は #3533・#3782・#3713。結合形 UPDATE の文トリガ・`RETURNING` の結線は DDL の有無によらない既存の意図的な拒否（上記の設計記録）。

## #3980 の実装記録（DDL 済みの Tx の `DELETE ... USING` のトリガ発火の受理。SQL-53・SQL-80・TABLE-45 のポインタ。親 #3692）

- **原則**: #3737・#3979 と同じ。発火の順序・回数・結果・SQLSTATE は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」と一致する（テストで固定）。
- **根拠**: 結合形の DELETE も素の `DELETE` と同じ部品（`tenant::delete_rows_where_with_triggers`・`trigger_dml::delete_rows_with_triggers`）を共有 write txn の上で呼ぶ。トリガの計画・本体・子表の走査はすべて write txn を読み、DDL 済みの Tx の束縛は `plan_delete_using_stmt_in_writer` が write txn から導く（#3735）。したがって `check_post_ddl_triggers` の事前拒否は不要だった。
- **変更**: `check_post_ddl_triggers` の `DeleteUsing` の腕を削除しただけ。許可リスト（`check_post_ddl_statement`）は変えず、`removed`・`schema_changed`・guarded・一時表の経路は固定文言の `0A000` のまま。`Merge` の腕は残す（受け皿は #3981・#3983）。
- **実測の分類**（比較対象の世界での実測。簡易・拡張クエリとも一致。結合形 UPDATE と異なり、結合形 DELETE の文トリガは発火する）:
  - 発火する: 対象表の BEFORE・AFTER の行トリガ（0 行・複数行・同じ行への多重一致を含む）、複数トリガの名前順、BEFORE ROW の `RETURN NULL`（`DELETE 0`）、`WHEN`、対象表の BEFORE・AFTER の文トリガ（0 行を含む）、CASCADE の子表の DELETE 行トリガ、SET NULL・SET DEFAULT の子表の UPDATE 行トリガ（親行が消えない形では発火しない）、他イベントだけのトリガ（発火しない）。
  - 比較対象の世界でも拒否する（DDL の有無によらない既存の意図的な拒否。両方の世界で同じ `0A000`・文言になることだけを固定する）: `RETURNING` 付き（`trigger-execution-model.md`）、参照アクションで波及する子表の文トリガ（`trigger-statement-truncate.md`）。NO ACTION の子表が参照中の親を消す形の `23503` も同じ SQLSTATE・文言で、部分適用は残らない。
- **変異確認**（コミットしない。確認後に `src` を原本へ戻した）: 腕を戻すと、新設・更新した 12 件のテスト（`sql3980_*` の 8 件、`sql3735` の 2 件、`sql80` の行列、`sql3772` の本体読み取りの行列）が落ちる。
- **巻き戻し・中断**: COMMIT・DDL の後の `ROLLBACK TO`・DDL の前の `ROLLBACK TO`（積み直しで再発火）・途中で `22012` になる形で、監査行と行の状態を Tx の中と終端後で固定した。中断は確認点の全位置と poll の全位置（自表のトリガ・親の削除が同時に波及する CASCADE と SET NULL の子表のトリガ）で `57014`・部分適用なし・`ROLLBACK TO` で復帰・全回数で完了。
- **拡張クエリ**: Parse を DDL の前・後の両方で行い、Describe(S)・Bind・Describe(P)・Execute の Describe の列・結果・発火が比較対象と一致する。
- **テナント境界**: bob・carol が同名の SCHEMA・表・関数・トリガ・行を持つ世界でも、alice の応答（件数・タグ・文言・監査行）は変わらず、他テナントの確定済みの状態は変わらない。公開表 `audit` は全テナント共通の名前空間のため、他テナントは作らない。
- テスト: `sql3980_delete_using_triggers.rs` を新設。`sql3735` の 2 件（`tracked: #3692`）は発火の比較（比較対象と一致・発火件数の絶対値）と、拡張クエリの比較（`RETURNING` 付きは比較対象と同じ拒否の固定で `intentional:`）へ書き換え、`sql80` の delete-using を受理側の行列へ移し（拒否テストは削除）、`sql3772` の起点へ `DELETE ... USING` を足した。
- PG17 実機の再照合: 未実施（手動ツール `scripts/pg17_compare/txn_ddl/`。親 #3692）。
- **対象外**: `MERGE` は #3981、`check_post_ddl_triggers` の撤去は #3983、`EXPLAIN ANALYZE` は #3694、`removed`・`schema_changed`・guarded は #3533・#3782・#3713、ビュー source は #3691。`RETURNING` 付き・参照アクションの子表の文トリガの結線は DDL の有無によらない既存の意図的な拒否（上記の設計記録）。

## #3981 の実装記録（DDL 済みの Tx の `MERGE` のトリガ発火の受理。SQL-79・SQL-80・TABLE-45 のポインタ。親 #3692）

- **原則**: #3737・#3979・#3980 と同じ。発火の順序・回数・結果・SQLSTATE は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」と一致する（テストで固定）。
- **根拠**: `MERGE` の束縛（`bind_merge_stmt_in_writer`）・文トリガの計画（`MergeStatementTriggers::plan`）・行トリガの計画と発火・参照アクションの子表の走査は、すべて共有 write txn を読む。したがって `check_post_ddl_triggers` の事前拒否は不要だった。
- **変更**: `check_post_ddl_triggers`（`core/txn_ddl.rs`）の `Merge` の腕を削除した。腕が 1 つも残らないため、関数は no-op へ縮めた（コンパイラ・clippy が要求する最小の橋渡し。関数と呼び出しの撤去は #3983）。唯一の呼び出し元を失う `merge_trigger_event_bits`（`core/merge_exec.rs`）を削除し、非テストの呼び出し元が無くなる `reject_referential_child_triggers_interruptible`（`trigger/plan.rs`）は `#[cfg(test)]` にした（`catalog/dependency.rs` の単体テストが使う。撤去は #3983）。許可リスト（`check_post_ddl_statement`）は変えず、`removed`・`schema_changed`・guarded・一時表・ビュー対象・列挙外の部分クエリの元・`EXPLAIN ANALYZE MERGE` は固定文言の `0A000` のまま。
- **実測の分類**（比較対象の世界での実測。簡易・拡張クエリとも一致）:
  - 発火する: 対象表の BEFORE・AFTER の行トリガ（UPDATE・DELETE・INSERT の各 WHEN 句と複数句）、複数トリガの名前順、BEFORE ROW の `RETURN NULL`（件数が減る）、`WHEN`・`UPDATE OF`、対象表の文トリガ（対象 0 行を含む）、CASCADE の子表の DELETE 行トリガ、SET NULL の子表の UPDATE 行トリガ、UPDATE と DELETE が同居する WHEN 句での子表の発火、ON UPDATE CASCADE の子表。文に現れないイベントだけのトリガと DO NOTHING だけの文は発火しない。
  - 比較対象の世界でも拒否する（DDL の有無によらない既存の意図的な拒否。両方の世界で同じ `0A000`・文言になることだけを固定する）: トリガを持つ表への `RETURNING` 付き（`sql-merge.md`）、参照アクションで波及する子表の文トリガ（`trigger-statement-truncate.md`）。NO ACTION の子表が参照中の親を消す形の `23503` も同じ SQLSTATE・文言で、部分適用は残らない。
- **文トリガの順序**: BEFORE STATEMENT は INSERT → UPDATE → DELETE、AFTER STATEMENT は DELETE → UPDATE → INSERT（`sql-merge.md` §11）。順序を持つ監査関数で観測し、比較対象と一致する。
- **変異確認**（コミットしない。確認後に `src` を原本へ戻した）: 腕を戻す（トリガがあれば `MERGE` を拒否する）と、新設・更新した 14 件のテスト（`sql3981_*` の 10 件、`sql3736` の 3 件、`sql3772` の本体読み取りの行列）が落ちる。
- **巻き戻し・中断・再送**: COMMIT・DDL の後の `ROLLBACK TO`・DDL の前の `ROLLBACK TO`（積み直しで再発火）・途中で `22012` になる形で、監査行と行の状態を Tx の中と終端後で固定した。中断は確認点の全位置と poll の全位置（自表の行トリガ・文トリガ、親の削除が同時に波及する CASCADE と SET NULL の子表のトリガ）で `57014`・部分適用なし・`ROLLBACK TO` で復帰・全回数で完了。`USING OPERATION_ID` は、同じ Tx の中での再送が同じ文でも別の文でも `25000`（比較対象と同じ）で、監査行は増えず、確定後の再送は `23505`。
- **拡張クエリ**: Parse を DDL の前・後の両方で行い、Describe(S)・Bind・Describe(P)・Execute の Describe の列・結果・発火が比較対象と一致する。
- **テナント境界**: bob・carol が同名の SCHEMA・表・関数・トリガ・行を持つ世界でも、alice の応答（件数・タグ・文言・監査行）は変わらず、他テナントの確定済みの状態は変わらない。公開表 `audit` は全テナント共通の名前空間のため、他テナントは作らない。
- テスト: `sql3981_merge_triggers.rs` を新設。`sql3736` の `tracked: #3692` の 3 件は、発火の比較 2 件（WHEN 句のイベント別・部分クエリの元）と、`RETURNING` 付きの拡張クエリの拒否の固定 1 件（`intentional:`）へ書き換えた。`sql3772` の起点へ `MERGE` の 3 形（UPDATE・DELETE・INSERT）を足した。
- PG17 実機の再照合: 未実施（手動ツール `scripts/pg17_compare/txn_ddl/`。親 #3692）。
- **対象外**: `check_post_ddl_triggers` の関数・呼び出しの撤去と `reject_referential_child_triggers_interruptible` の撤去は #3983、`EXPLAIN ANALYZE MERGE` は #3694、ビュー対象・ビューの元・列挙外の部分クエリの元は #3691、`removed`・`schema_changed`・guarded は #3533・#3782・#3713。`RETURNING` 付き・参照アクションの子表の文トリガの結線は DDL の有無によらない既存の意図的な拒否（上記の設計記録）。AFTER ROW の発火時期の PG17 との差は `sql-merge.md` §11 の「対応しない」。

## #3982 の実装記録（`dropped` の Tx の `INSERT`・`INSERT ... SELECT` のトリガ発火の中断・世代キャッシュ・束縛ロール・wire の固定。SQL-80・TABLE-45 のポインタ。親 #3692）

- **位置づけ**: #3770・#3771 の「対象外」（中断・世代キャッシュ・束縛ロール・wire の補強。受け皿 #3692）を消化する。テストと設計記録だけを足し、実装（`crates/engine/src`）は変えていない。
- **棚卸し**（既存の固定と、本 Issue で足した差分）:
  - 発火の行列・巻き戻し・失敗・子表 CASCADE・オラクル一致: `sql3770`・`sql3771`（3 種の DROP × BEFORE・AFTER × ROW・STATEMENT、`DO UPDATE`、NEW の書き換え、ROLLBACK・SAVEPOINT）が固定済み。重複を避け、発火の行列は足していない。
  - 中断: `sql3772_tenants_rewind_cancel` の `dropped-insert` は `INSERT ... SELECT`・簡易クエリ・AFTER ROW・単一のトリガの組だけだった。`sql3982_cancel.rs` で文 5 形（`VALUES`・`SELECT`・各 `DO UPDATE`・`DO UPDATE` が子表の行トリガへ波及する形）× 簡易・拡張 × 全トリガ種別（BEFORE・AFTER × ROW・STATEMENT、NEW の書き換え、UPDATE の行トリガ）へ広げた。
  - 世代キャッシュ（V4）: `sql3737_arena_cache_reuse`・`sql3977_cache_reuse` は UPDATE・DELETE・MERGE 起点だった。`sql3982_cache_reuse.rs` で `INSERT` 起点を固定した。
  - 束縛ロール（V2）: `sql3737_sessions_and_roles`・`sql3977_roles` は UPDATE・DELETE・MERGE 起点だった。`sql3982_roles.rs` で `INSERT` 起点を固定した。
  - wire: `sql3770` の wire テストは `INSERT ... VALUES`・簡易・alice と bob だけだった。`sql3982_txn_dropped_insert_select_triggers.rs` で `INSERT ... SELECT`（`DO UPDATE` を含む）・拡張クエリ・carol・公開表 `audit` の行の不可視を固定した。
- **中断の実測**（`dropped` の Tx の較正値。確認点の総数 / poll の総数）:
  - 簡易: `VALUES` 42 / 1、`SELECT` 61 / 1、`VALUES` の `DO UPDATE` 65 / 8、`SELECT` の `DO UPDATE` 69 / 8、子表へ波及する形 44 / 15。元が 1,100 行の `SELECT` は 1161 / 2（確認点は行ごとに増え、poll は行数に依らない）。
  - 基準の世界（DROP を先に確定。DDL を積まない Tx）は同じ形で簡易 41・60・64・68・43、元が大きい形で 1160（poll は同じ）。DDL を積んだ Tx の確認点は簡易で 1、拡張で 5 多い（計画・世代の再照合の段）。poll の総数・受理時の結果は一致する。
  - どの位置（確認点 0..総数、poll 1..総数、既に過ぎた期限）でも `57014`（確認点・期限は `statement timeout`、poll は `user request`）。部分適用（対象表・監査行・子表・親表・台帳）は残らず、`ROLLBACK TO` で復帰し、同じ operation id の再送が台帳の `23505` にならず通常どおり適用される。他テナント（bob・carol）の公開表の行・監査行は変わらない。
  - **拡張クエリの差**: DDL を積んだ Tx の拡張クエリは、Parse の段（世代の再照合）の確認点・poll で止まると Tx が `InTransaction` のまま残る（何も適用されない。簡易クエリは常に `Failed`）。基準の世界は `Failed`。57014 の文言の種類は一致し、fail-closed のまま（部分適用なし）。差は `sql3982_cancel.rs` が件数（6 位置）で固定する。
- **世代キャッシュの固定**: `INSERT` 4 形で、ROLLBACK・`ROLLBACK TO` + COMMIT の後に同じ世代を再利用する別の書き込みを COMMIT しても、取り消した行・並び・トリガが書いた行（`va`）が KNN の順位に出ない。同じ Tx で作った表のスキーマ・行は、別セッションが作った同名の表へ漏れず、Tx を一度も流さない世界と完全一致する。bob（別順位のベクトル）・carol（行なし）の順位は常に確定済みのまま。
- **束縛ロールの実測**（簡易・拡張 × 基準・DROP を積んだ Tx。他テナントの有無で不変）:
  - 運用者・所有者・初期ロールの全権限（DDL 権限の有無を問わず）: 受理。受理時の `s.t`・`audit` の読みは基準と一致。
  - ACL の対象 `rb` に全権限を付与: 簡易は受理。拡張は DDL 済みの Tx で固定文言の `0A000`（#3744・#3818 の拒否。#4343 で受理へ変えた（「#4343 の実装記録」）。基準より広く通らない）。
  - 権限不足（`s.t` の INSERT なし・元の SELECT なし・UPDATE なし・確定済みの `REVOKE`・付与なし）: DROP の有無によらず `42501`（固定文言。名前・件数を含まない）。簡易は `Failed`、拡張は Bind の段で止まり `InTransaction`。`s` の USAGE も無い主体の簡易クエリだけ関係名を含まない `permission denied`。トリガ本体の `audit` への INSERT の権限不足（invoker の権限）は実行で起きるため拡張も `Failed`、DROP を積んだ Tx の拡張は `0A000`。
  - RLS（`s.t` に INSERT の `WITH CHECK` と SELECT のポリシー）: 通る行は受理、通らない行は基準と同じ `42501`（`new row violates row-level security policy`）。所有者相当も RLS を迂回しない。
  - 同じ Tx の `REVOKE`: 公開表 `audit` への `REVOKE` の後の主体の文は guarded で固定文言の `0A000`（基準は `42501`）。`s` の中の表への `REVOKE` は、表の DDL の後は DDL の段で `0A000` になり Tx が `Failed`（主体の文へ届かない）。どちらも古い権限で通らない。ACL の対象は自分で DROP を積めない（`42501`）。
- **変異確認**（コミットしない。確認後に `src` を原本へ戻した）: `SqlArenaCache::lookup` の世代の一致判定を常に真にすると、`sql3982_cache_reuse` の ROLLBACK・`ROLLBACK TO` の 2 件が落ちる。
- **注記**: `0A000` を含む固定には `docs/design/rejection-pin-annotation.md` の D2 書式で `// intentional: docs/design/explicit-transaction.md`（束縛ロールの行列）・`// tracked: #3713`（同じ Tx の `REVOKE`）を付けた。
- テスト: `sql_t40_up` 束ね先の `sql3982_cancel.rs`・`sql3982_cache_reuse.rs`・`sql3982_roles.rs`・`sql3982_common.rs`、`wire_proto` 束ね先の `sql3982_txn_dropped_insert_select_triggers.rs`。
- PG17 実機の再照合: 未実施（手動ツール `scripts/pg17_compare/txn_ddl/`。親 #3692）。
- **対象外**: `check_post_ddl_triggers` の関数・呼び出しの撤去は #3983、`EXPLAIN ANALYZE INSERT` の中断は #3694、`removed`・`schema_changed`・guarded は #3533・#3782・#3713、HNSW・スカラー索引のキャッシュは opt-in の core が要るため対象外（#3737・#3977 と同じ）。

## #3983 の実装記録（DDL 済みの Tx のトリガの事前拒否 `check_post_ddl_triggers` の撤去と外部キー走査の重なりの固定。SQL-80・TABLE-45 のポインタ。親 #3692）

依存・`unsafe`・公開 API・CI 構成の変更なし。上の #3546・#3735・#3736・#3737・#3738・#3770・#3771・#3772 の記録にある事前拒否の記述は過去の記録として残す。事前拒否は #3737・#3738・#3770・#3771・#3968・#3979〜#3981 で外し、関数は #3983 で撤去した。

- **着手時の確認**: `check_post_ddl_triggers` は腕が 1 つも無い no-op、`merge_trigger_event_bits` は `crates/` に無く、`tracked: #3692` の注記は 0 件だった（腕が残っていれば着手しない前提）。
- **撤去したもの**: `check_post_ddl_triggers`（`core/txn_ddl.rs`）とその呼び出し（`execute_in_active_txn_inner`）、`trigger::plan::reject_referential_child_triggers_interruptible`（テスト専用になっていた）。**残したもの**: 分割実行 DML が使う `reject_referential_child_triggers`、未結線の経路の `guard_referential_children`、実行本体の `inspect_referential_children`。`walk_referential_children` の引数（`interruptible` と `mode` の冗長）は挙動不変を優先して変えない。
- **中断テストの移設**: `catalog/dependency.rs` の `referential_trigger_walk_is_interruptible_only_in_the_new_variant` を `trigger/plan_walk_tests.rs` へ移した。旧版の比較（テスト専用の組み合わせ）を、本番の唯一の中断可能な経路（`FireRow`）が `trigger_walk` で `57014` になり、分割実行専用の `reject_referential_child_triggers` は確認せず固定の `0A000` のままであることの固定へ置き換えた。子表の文トリガの `0A000` も固定した。注記は、分割実行の意図的な拒否に `// intentional: docs/design/trigger-partitioned-dml.md`、文トリガに `// intentional: docs/design/trigger-execution-model.md` を付けた。
- **走査の重なりの固定**: lib 単体テスト `core/trigger_walk_overlap_tests.rs`（`trigger_walk_overlap`）。祖父・親・CASCADE の子・SET NULL の子の 3 段に行トリガを置き、簡易クエリの 6 形（素の `UPDATE`・`DELETE`、`UPDATE ... FROM`、`DELETE ... USING`、`MERGE`〔UPDATE・DELETE の 2 腕〕、データ変更 CTE の副文〔DELETE・UPDATE〕）を、DDL（`CREATE TABLE`〔`dropped` でない〕・無関係な表の `DROP TABLE`〔`dropped`〕）を同じ Tx に積んだ世界と、先に確定させた世界の Tx とで流し、確認点（`trigger_walk`・`referencing_fks_scan`・`referencing_fks_decode`）の通過回数・文の結果・監査表の行が一致することを固定する。確認点の総数は比べない（DDL 済みの Tx は計画・世代の再照合で多い。#3982）。
- **実測値**（2 つの世界で一致。`trigger_walk` は絶対値でも固定）:

| 形 | `trigger_walk` | `referencing_fks_scan`（`CREATE`／`DROP`） |
| -- | -------------- | ------------------------------------------ |
| `UPDATE` | 4 | 32／24 |
| `DELETE` | 4 | 32／24 |
| `UPDATE ... FROM` | 8 | 64／48 |
| `DELETE ... USING` | 4 | 32／24 |
| `MERGE`（UPDATE） | 12 | 96／72 |
| `MERGE`（DELETE） | 8 | 64／48 |
| データ変更 CTE（DELETE・UPDATE） | 4 | 32／24 |

走査 1 回は祖父から孫までの 4 表を辿るので 4 回。`UPDATE ... FROM`・`MERGE` の倍数は、DDL を積まない世界でも同じ実行本体の走査の回数で、DDL による重なりではない（`referencing_fks_decode` は `referencing_fks_scan` と同数）。

- **変異確認**（コミットしない。確認後に戻した）: DDL 済みの Tx のときだけ `trigger_walk` の確認点を 1 回余分に通す呼び出しを `execute_in_active_txn_inner` へ一時的に足すと、`trigger_walk_overlap` が最初の形（`update`／`create`）で落ちる（5 回対 4 回）。
- **結合テストの不変**: 撤去の前後で `sql_t40_up` の `sql3718`・`sql3735`・`sql3736`・`sql3737`・`sql3770`・`sql3771`・`sql3772`・`sql80_txn_table_ddl` と、`sql3968`・`sql3979`〜`sql3982`、`wire_proto` の対応する束ねを流し、結果が変わらない。
- **突合**: `scripts/check_issue_closeout.sh 3692` の結果は `implementation-status.md` の #3983 の節に記録する。
- **対象外**: `EXPLAIN ANALYZE` の中断は #3694、`removed`・`schema_changed`・guarded は #3533・#3782・#3713。

## #3777 の実装記録（DDL 済みの Tx の `EXPLAIN [ANALYZE] UPDATE ... FROM`・`DELETE ... USING`。SQL-80・SQL-75・SQL-76・SQL-53 のポインタ。親 #3694）

- **ゲート**: `core/txn_ddl.rs` の `explain_allowed_after_ddl_inner` を、素の `EXPLAIN`・`EXPLAIN ANALYZE` 用（`dml_ok`）と `EXPLAIN (VERBOSE)` 用（`dml_verbose_ok`）に分けた。前者は `ExplainDml` を網羅的に `match` し、結合形は本体と同じ条件（source がすべて実表。`removed`・`schema_changed`・guarded は手前の分岐で閉じたまま）で受理する。`Merge` は `false`（受け皿 #3778）。VERBOSE は `verbose_lines` が確定済みカタログを読むため述語形のみ（受け皿 #3694。#4043 で受理）。
- **実行本体**: `run_explain_dml`（`core/explain_dml.rs`）の多重防御は `Merge` だけに狭めた。結合形は `schema_txn` が `Some` のとき `plan_update_from_stmt_in_writer`・`plan_delete_using_stmt_in_writer`（`pub(super)` に変更）で共有 write txn から計画し、`joined_explain_outcome` は `ReadSource` を受ける形へ一般化した。GIN 宣言も同じ write txn から読む。write txn は世代キャッシュに載らない（V4）。
- **ANALYZE**: 配線の追加なし。計画段は上の経路、実行段は `execute_update_from_in_txn`・`execute_delete_using_in_txn` が `check_post_ddl_statement` を再適用し、トリガは本体が発火する。多表（fold）は autocommit と同じ `0A000`（#3534）。`actual_rows` は RETURNING の可視行数。
- **拡張クエリ**: Describe は入力によらない `QUERY PLAN` の単一列で変更なし。Execute は DDL の後に Parse した portal が受理され、DDL の前に Parse した portal は既存の版ゲートの固定文言（#3822）のまま。
- **付け替えた注記・テスト**: `sql3550_txn_explain_copy`（受理の確認へ）、`sql3718`・`sql3735`（`explain`・`explain-analyze` の拒否行を新設ファイルへ移した）、`sql3775`（結合形 VERBOSE に `tracked: #3694`）。
- **テスト**: `sql_t40_up/sql3777_txn_explain_joined_dml.rs`（DDL 4 形 × UPDATE FROM・DELETE USING × 素・ANALYZE・JSON・RETURNING の両世界一致、同じ Tx の表・列、`42P01`、書かない・台帳を消費しない、ANALYZE の事後状態と ROLLBACK、残る拒否の固定文言と他テナント行の有無での不変、未コミットの不可視、世代の再利用、SAVEPOINT 巻き戻しと積み直し、期限切れ `57014`）と `wire_proto/sql3777_txn_explain_joined_dml.rs`（psql 形・暗黙 Tx）。
- **未実施**: 拡張クエリ（Describe・Bind・Execute）の専用テスト、文の途中のキャンセル、トリガ発火の EXPLAIN 側の固定、PG17 実機照合ハーネスへの行の追加。これらは本記録の時点で未検証。 → トリガ発火の EXPLAIN ANALYZE 側の固定は #4050 で実施（「#4050 の実装記録」）。
- **対象外**: `EXPLAIN MERGE` は #3778（受理済み。下の「#3778 の実装記録」）、結合形の VERBOSE は #4043、2 表以上・`ON` つき（多表）は #4360 で受理済み（`update-from-delete-using.md`）、ビュー・matview は #3769、`removed` は #3693・#3782、`schema_changed` は #3700、guarded は #3713。

## #3778 の実装記録（DDL 済みの Tx の `EXPLAIN [ANALYZE] MERGE`。SQL-80・SQL-79・SQL-75 のポインタ。親 #3694）

- **ゲート**: `core/txn_ddl.rs` の `explain_allowed_after_ddl_inner` の `dml_ok` で、`ExplainDml::Merge` を元が `MergeSource::Table` の形に限り受理する。元が部分クエリの形は閉じたまま（#3691）。ビュー対象・ビュー元は構文の段で区別できないため、`bind_merge_stmt_in_writer` が固定文言の `0A000` で拒否する。`dml_verbose_ok` は変えず、`EXPLAIN (VERBOSE) MERGE` は拒否のまま（#3694。#4043 で受理）。`removed`・`schema_changed`・guarded は手前の分岐で閉じたまま。
- **実行本体**: `merge_explain_outcome`（`core/merge_exec.rs`）に `schema_txn` を渡す。`Some` のときは `execute_merge_in_txn` と同じ `bind_merge_stmt_in_writer` で共有 write txn から束縛し、木の組み立ては `ReadSource` 総称の `merge_explain_tree_from` を両分岐が共有する（第 2 の変換を持たない）。元が部分クエリの形は writer 経路で固定文言の拒否（多重防御）。write txn の `snapshot()` は `None` なので世代キャッシュに載らない。`run_explain_dml` の `Merge` の早期拒否は撤去した。
- **ANALYZE**: 配線の追加なし。計画段は上の経路、実行段は `execute_merge_in_txn` が本体と同じトリガ発火・台帳・`mark_written` を通す。
- **拡張クエリ**: Describe は `QUERY PLAN` の単一列で変更なし。Execute は許可リストに従って DDL の後の Parse・Bind が受理され、DDL の前に Bind した portal は既存の版ゲートの固定文言（#3822）のまま。
- **付け替えた注記・テスト**: `sql3736_txn_merge` の `explain`・`explain-analyze` の拒否行を新設ファイルの受理へ移し `tracked: #3694` の項を外した。`sql3777_txn_explain_joined_dml` の `merge` 行と `tracked: #3778` を外した。
- **テスト**: `sql_t40_up/sql3778_txn_explain_merge.rs`（DDL 4 形 × MERGE 7 形 × 素・ANALYZE・JSON の両世界一致、木の行・`actual_rows` の絶対値、同じ Tx の表・列、`42P01`、書かない・台帳を消費しない、ANALYZE の事後状態・COMMIT・ROLLBACK、SAVEPOINT への `ROLLBACK TO` と積み直し、残る拒否の固定文言、3 テナントの不変と未コミットの不可視）。
- **未実施**: PG17 実機照合（#3698）。文の途中のキャンセル・期限切れ（`57014`）と世代キャッシュの再利用は #4048、拡張クエリ・暗黙 Tx・psql 形の wire 層の専用テストは #4051、トリガ発火の EXPLAIN ANALYZE と本体の一致の固定・autocommit の受理範囲の表は #4050 で固定済み（各「実装記録」）。
- **対象外**: 部分クエリの元・ビュー対象の MERGE は #3691、拡張クエリの Describe の読み取り元は #3697、PG17 照合は #3698、`EXPLAIN (VERBOSE) MERGE` は #3694、`removed` は #3693・#3782、`schema_changed` は #3700、guarded は #3713。

## #3748 の実装記録（CREATE SCHEMA だけを積んだ Tx の SELECT・DML・EXPLAIN・COPY の受理。SQL-80・TABLE-27 のポインタ。親 #3700）

### 目的と根拠

- #3726 で印を `schema_added`（空の SCHEMA を足しただけ）と `schema_reshaped`（削除・改名・要素つき作成）に分けた。本 Issue は `schema_added` だけの Tx で、SELECT・INSERT・UPDATE・DELETE・TRUNCATE・`INSERT ... SELECT`・EXPLAIN（ANALYZE を含む）・COPY を、SCHEMA の DDL を積んでいない Tx と同じ判定で受理する。
- 受理してよい根拠は 2 つ。(1) 新しい SCHEMA は空なので、既存の関係の `search_path` 解決は確定済みカタログのままで変わらない。(2) この Tx が writer を持つ間は他のセッションが commit できない（単一 writer。他セッションの DDL は `55P03`）ため、確定済みカタログは「write txn から自 Tx の変更を除いたもの」と等しい。
- 食い違いが残る 3 点を個別に手当てした。修飾名 `s.t`（確定済みで引くと `3F000`、autocommit で空の `s` を作った世界では `42P01`）、`current_schema()`・`current_schemas()`（確定済みの古い答えを返しうる）、`INSERT ... SELECT` の Describe・Bind の読み取り元（R4）。

### 許可ゲート（`schema_added_allows`）

- `schema_added` のみで `guarded`・`removed` を伴わない Tx に限り、`check_post_ddl_statement` の早期拒否を、列挙した形だけを通すゲートに替えた。通した文は後続の判定（`schema_relations_dropped`・`dropped`・形ごとの判定）へ進む。
- 開いた形: SCHEMA の DDL・Tx 制御・セッション変数の `SET`/`SHOW`・`INSERT`・`INSERT ... SELECT`・`UPDATE`・`DELETE`・`TRUNCATE`・最上位の読み取り・EXPLAIN 系（対象が `UPDATE`/`DELETE`/INSERT・読み取りのとき。`EXPLAIN (VERBOSE)`・`EXPLAIN (FORMAT JSON)` は中身へ再帰）。
- 開けなかった形（従来どおり固定文言の `0A000`。受け皿は #3700）: `UPDATE ... FROM`・`DELETE ... USING`・`MERGE`・データ変更 CTE・`setval`/`lastval`・CTAS と、それらの EXPLAIN。結合 DML（`UPDATE ... FROM`・`DELETE ... USING`・`MERGE`）とその EXPLAIN は #4035 で受理した（「#4035 の実装記録」）。SCHEMA 以外のすべての DDL は #3749、権限系 DDL は #3713。
- `schema_reshaped`、または `schema_added` と `guarded`／`removed` が両方立つ Tx は、従来の早期拒否（SCHEMA の文言）のまま。文言の固定テスト（`sql3737`・`sql3743` ほか）は変わらない。
- `current_schema()`・`current_schemas()` を含む FROM なし SELECT は、ゲートで固定文言の `0A000` にする（確定済みの古い答えを返さない。write txn から値を返す配線は #3700）。

### カタログの読み取り箇所

| 関数 | 読み取り元 | 根拠 |
| ---- | ---------- | ---- |
| `check_post_ddl_statement` | Tx の印 | — |
| `check_post_ddl_copy` | Tx の印（`schema_reshaped` のみ拒否） | 空の SCHEMA は COPY の名前解決を変えない |
| `check_extended_execute_after_ddl` | Tx の印（和） | 版が食い違う portal・刻印の無い文は拒否を維持する |
| `insert_select_writer`（R4） | write txn | 実行本体と揃える（`schema_reshaped` のみ除外） |
| 修飾名の SCHEMA 解決（簡易・COPY の `schema_resolver_for_src`、拡張 Parse の `qualified_schema_writer`） | write txn（自テナントのキーだけ） | 新しい SCHEMA を知る必要がある。他テナントの同名 SCHEMA へは解決されず、不在と同じ |
| `with_search_path_lookup_src`（R5・R6） | 確定済み＋重ね見の点照会 | 新 SCHEMA は空で単一 writer のため結果が同じ（作成先の解決は #3749） |
| `schema_visible_for` | 確定済み | `current_schema` 系はゲートで閉じる |
| 実行本体（`dml_table_schema`・`run_explain_dml`・`validate_copy_tokens` の Writer 腕） | write txn | — |

- 拡張クエリの修飾名は、DDL 済みの Tx の重ね見の窓口（`NonTableProbe`）に `qualified_schema_writer` を足して渡す。`SessionTransaction` が窓口を実装し、`schema_added` のみの Tx だけが write txn を返す（それ以外は既定の `None` で確定済みカタログ）。Parse・再 Parse・Bind の再解決が同じ入口を通る。

### 拡張クエリの決定

- DDL の後に Parse・Bind した portal の Describe・Execute は受理する（`check_post_ddl_statement` を簡易クエリと共有）。
- CREATE SCHEMA の前に Bind した portal・`ROLLBACK TO` を挟んだ portal は、版の食い違いとして `0A000`（Bind し直す）のまま。
- ACL の照会が要る束縛ロールの拡張クエリは従来どおり `0A000`（受け皿は #3713）。

### `ROLLBACK TO`

- 印は戻さない（安全側）。取り消した後も閉じた形は閉じたままで、許可は広がらない。印が残っても、取り消した SCHEMA は write txn から消えているため、修飾名は `3F000`（`s` の無い世界と同じ）になる。

### 既知の差（文言のみ）

- 新 SCHEMA 配下の名前の `42P01` は、autocommit の世界が `undefined table: s.t` と出すのに対し、本 Tx は `undefined table: t` と出る。エラー文言の表示用の逆引き（`scrub_error_for_tenant`）が確定済みカタログの SCHEMA 名を引くため。名前を増やさず減らす側で、SQLSTATE は一致する。逆引きを write txn から引く配線は #3700 で追跡する。

### 固定したテスト

- `sql_t40_up`: `sql3748_matrix.rs`（簡易・拡張 × path 3 形 × 文の形のオラクル一致と絶対値）・`sql3748_rejections.rs`（閉じたままの形・順序・組み合わせ・文言）・`sql3748_rewind.rs`（COMMIT・ROLLBACK・`ROLLBACK TO`・積み直し・失敗）・`sql3748_boundaries.rs`（3 テナント・可視性・世代キャッシュ・COPY 簡易／拡張・束縛ロール・版の食い違う portal）・`sql3748_common.rs`。
- `wire_proto`: `sql3748_txn_schema_added.rs`（psql 形のタグと ReadyForQuery の状態・3 テナント）。
- 既存 pin の更新: `sql3726`（印は閉じた DDL で観測）・`sql3550`・`sql3723`・`sql3737`・`sql3743`・`sql3774`（受理に変わった形を、要素つき作成または `DROP SCHEMA` の形へ移した）・`sql80_txn_schema_table`（`3F000` から `0A000` へ）。

## #3749 の実装記録（同じ Tx の CREATE SCHEMA 直後の CREATE TABLE・CREATE TYPE の受理。SQL-80・TABLE-27 のポインタ。親 #3700）

### 目的と決定

- `schema_added` のみの Tx で、同じ Tx で足した SCHEMA の配下に `CREATE TABLE`・`CREATE TYPE`（ENUM）を作れるようにする。対象は修飾名・`search_path` 経由の未修飾名・FK・ENUM 列・既存 SCHEMA への `IF NOT EXISTS`。
- **未修飾の作成先は「`s` に作る」**（PostgreSQL・オラクルと一致）。`0A000` にしても解析段の書き換えを write txn にそろえる必要があるため、どちらでも配線は要る。解析段は `schema_added_creation_src` が `CREATE TABLE`・`CREATE TYPE` の文だけ writer を読み取り源にする（簡易クエリ・拡張クエリの 2 か所が共有）。確定済みカタログのままだと、`s` を飛ばして `public` や `s（新）, s0（確定済み）` の `s0` へ作る fail-open になる。実行腕は `require_creation_target_with` が裸の名前の分岐を write txn で引く多重防御（`Schema` なら固定文言の `0A000`）。
- **作成後の後続文は固定文言の `0A000`**。SCHEMA が空でなくなると #3748 の根拠（既存の名前解決が変わらない）が崩れ、確定済みカタログの `search_path` 点照会が `s` を飛ばして `public` の同名の表へ落ちる。新しい印 `schema_added_then_populated`（`schema_relations_created` とは別。CREATE SCHEMA より前に確定済み SCHEMA へ作った表を巻き込まない）を立て、SCHEMA の DDL・Tx 制御・セッション変数の `SET`/`SHOW`・`CREATE TABLE`・`CREATE TYPE` 以外（COPY を含む）を閉じる。`search_path` の値では分けず無条件に閉じる。受け皿は #3700。
- 印は単調で `ROLLBACK TO` でも戻さない。許可は広がらず、拒否が増えるだけ。
- 拡張クエリは #3607 の印（SCHEMA 配下の関係を作った Tx の Execute は閉じる）のまま。最初の 1 文の作成だけ受理し、2 つ目以降は `0A000`。

### カタログの読み取り箇所（#3749 時点）

| 関数 | 読み取り元 | 根拠 |
| ---- | ---------- | ---- |
| `check_post_ddl_statement`（`schema_added_allows` と新しい印の絞り込み） | Tx の印 | 作成後は後続文を閉じる |
| `check_post_ddl_copy` | Tx の印 | 作成後は閉じる |
| `check_extended_execute_after_ddl`・`check_prepared_portal_after_ddl_inner` | Tx の印（#3607 の印を含む） | 変更なし |
| 修飾名の解決（`schema_resolver_for_src`・`qualified_schema_writer`） | write txn（自テナントのキーだけ） | #3748 のまま。他テナントの同名 SCHEMA は不在と同じ |
| 解析段の作成先・型名・FK（`path_src`・`writer_path_src`。`CREATE TABLE`・`CREATE TYPE` に限る） | write txn | 同じ Tx の SCHEMA・型を知る必要がある |
| `with_search_path_lookup_src`（それ以外の文） | 確定済み＋重ね見の点照会 | SCHEMA が空の間だけ正しい。作成後は閉じる |
| `require_creation_target` の裸の名前の分岐（Tx の作成腕） | write txn | 多重防御。`Schema` なら `0A000` |
| `require_creation_target` の `#` 分岐 | 確定済み | `ServerDdl` を通る主体は所有者相当で ACL を引かず観測されない。権威ある判定は writer 取得後の `recheck_schema_creation_in_write_txn` |
| `schema_visible_for` | 確定済み | `current_schema` 系はゲートで閉じる（#3748 のまま） |
| `scrub_error`（文言の逆引き） | 確定済み | 新 SCHEMA の名前は引けず `t` と出る（既知の差。内部キー `#<id>` は出さない） |

### 既知の差

- 新 SCHEMA 配下の `42P07` 等の文言は `relation already exists: t`（autocommit の世界は `s.t`）。SQLSTATE は一致し、名前は減る側の差。逆引きの配線は #3700。
- 失敗した作成は Tx を `Failed` にし、COMMIT は `25P02`、`CREATE SCHEMA` ごと巻き戻る（オラクルの世界は `s` が確定済みで食い違うため、巻き戻りは絶対値で固定）。

### 固定したテスト

- `sql_t40_up/sql3749_create.rs`: 簡易・拡張 × 作成の形（修飾表・ENUM と列・FK・path 2 形・既定 path・`IF NOT EXISTS`）のオラクル一致と絶対値、失敗時の巻き戻り、拡張クエリの Execute が閉じたままであること。
- `sql_t40_up/sql3749_after.rs`: 作成後の後続文の固定文言（表・型 × 簡易・拡張 × 12 形。内部キーを含まない）、閉じた後も `SET`/`SHOW`・追加の作成が通ること、ROLLBACK・`ROLLBACK TO`（作成の前後）、内部 ID の再利用、3 テナントの不変、未コミットの不可視、中断。
- `wire_proto/sql3749_txn_schema_create.rs`: psql 形のタグと ReadyForQuery の状態、3 接続の不可視性、未修飾の作成。
- `transaction.rs` の単体テスト（新しい印の単調性）。
- 既存 pin の更新: `sql3726`・`sql3748_rejections`・`sql3748_rewind`（閉じた形を CREATE SEQUENCE・CREATE VIEW 等へ移し、`tracked:` を #3699 へ）、`sql3861`（`CREATE TABLE` 受理・CTAS は #3700）、`sql80_txn_schema_table`（受理へ）、`sql80_txn_object_ddl`。

### 未実施・対象外

- 束縛ロール 5 種の ACL の行列（「CREATE だけ」「USAGE だけ」の付与は Tx 内の GRANT が `guarded` で閉じるため作れない。受け皿は #3713）。
- 作成中の中断の掃引: 新しい空の表の作成には確認点が無く（総数 0）、期限切れの掃引は「`57014` か成功のどちらでも部分適用が残らない」ことの固定に留めた。
- 表・型以外の DDL は #3699、作成後の後続文の受理・CTAS・文言の逆引きは #3700、要素つき作成は #3701、権限系 DDL は #3713。PG17 の実機照合は受け皿の #3698 が close 済みのため、要対応（#3533 を指すか対応しない旨の判断）。

## #4043 の実装記録（DDL 済みの Tx の結合形 DML・`MERGE` の `EXPLAIN (VERBOSE)`。SQL-80・SQL-76 のポインタ。親 #3694）

- **ゲート**: `core/txn_ddl.rs` の `dml_ok` を `post_ddl_explain_dml_allowed` として切り出し、素の `EXPLAIN`・`EXPLAIN ANALYZE`・`EXPLAIN (VERBOSE)` と `verbose_lines` の多重防御が共有する唯一の述語にした（変種を網羅的に `match`）。`dml_verbose_ok` は撤去した。
- **列導出**: `core/explain_verbose_exec.rs` の `verbose_lines` は、writer があるとき結合形を `plan_update_from_stmt_in_writer`・`plan_delete_using_stmt_in_writer`、`MERGE` を `describe_merge_writer` から導く（実行器と同じ束縛）。writer が無い経路（autocommit・DDL を積んでいない Tx）は従来どおり確定済みカタログ。
- **多重防御**: 入口と同じ述語で受理しない形（部分クエリの元の `MERGE`・ビュー）だけ固定文言の `0A000`。`bind_merge_stmt_in_writer` は部分クエリの元を受理するため必須。
- **V4**: writer 版の束縛は世代キャッシュを経由しない。`ROLLBACK`・`ROLLBACK TO` の後に未コミットの列が観測されないことをテストで固定した。
- **拡張クエリ**: Describe は不変。Execute は許可リストに従い、ゲートと同じ範囲で開く。
- **付け替えた注記・テスト**: `sql3775`（結合形 2 行を拒否の表から除去）、`sql3777`・`sql3778`（`verbose` 行と `#3694` を除去）、`wire_proto/sql3777_txn_explain_joined_dml.rs`（VERBOSE を受理の固定へ）。
- **新設テスト**: `sql_t40_up/sql4043_txn_explain_verbose_joined.rs`（基準の世界との一致・同じ Tx の列・計画が素の `EXPLAIN` と一致・DROP・V4・3 テナント・台帳・残る拒否）。
- **未実施**: wire の行列（#4051）、PG17 の実機照合。拡張クエリは #4049 で固定（『#4049 の実装記録』）、中断・`57014` は #4048 で固定済み。
- **対象外**: 具体化経路・再帰 CTE・CTE 入力 JOIN の VERBOSE は #4044、`USING PLAN` 検索の VERBOSE は #4045、部分クエリの元の `MERGE` は #3691、ビュー・matview は #3769、`removed` は #3782、`schema_changed` は #3700、guarded は #3713。

## #4044 の実装記録（DDL 済みの Tx の具体化経路・再帰 CTE・CTE を入力にする JOIN の `EXPLAIN (VERBOSE)`。SQL-80・SQL-76 のポインタ。親 #3694）

- **ゲート**: `core/txn_ddl.rs` の入口の拒否（`explain_target_is_cte_route`）を撤去し、SELECT 系の VERBOSE の受理条件を `post_ddl_explain_verbose_target_allowed` に切り出した。素の `EXPLAIN` と同じ判定（`explain_target_allowed`。具体化 CTE の可否は `post_ddl_materialized_cte_allowed` を共有）に絞り、`USING PLAN` 検索だけ閉じる。入口と `verbose_lines` の多重防御が共有する唯一の述語で、受理範囲は素の `EXPLAIN` より広がらない。
- **列導出**: Describe の writer 経路は #3776 で結線済みのため変更なし。`output:` は共有 write txn から導き、世代キャッシュを経由しない（V4）。autocommit と DDL を積んでいない Tx の読み取り元は不変。
- **多重防御**: `verbose_lines` は、writer があり述語を満たさない形を固定文言の `0A000` にする（確定済みカタログの古い列を出さない）。
- **付け替えた固定**: `sql3776_txn_explain_cte.rs` の VERBOSE の拒否固定を基準の世界との一致へ、`wire_proto/sql3776_txn_explain_cte.rs` の VERBOSE を受理の固定へ変え、`tracked: #3694` を外した。
- **新設テスト**: `sql_t40_up/sql4044_txn_explain_verbose_cte.rs`（基準の世界との一致・同じ Tx の列・計画が素の `EXPLAIN` と一致・DROP・V4・3 テナント・書き込みなし・残る拒否）。
- **残る拒否**: ビュー・matview を含む形（#3769）、`removed`（#3693）、`schema_changed`（#3700）、guarded（#3713）は固定文言の `0A000`。`USING PLAN` 検索の VERBOSE は #4045。
- **未実施・対象外**: wire の網羅は #4051、PG17 の実機照合は #3533。拡張クエリ・束縛ロールの行列は #4049 で固定（『#4049 の実装記録』）、中断・世代キャッシュは #4048 で固定済み。

## #4045 の実装記録（DDL 済みの Tx の `USING PLAN` 検索の `EXPLAIN (VERBOSE)`。SQL-80・SQL-76 のポインタ。親 #3694）

- **事前確認**: autocommit の `EXPLAIN (VERBOSE) ... USING PLAN` は受理される（`output:` と `distance_metric: cosine` を出す）。そのため DDL 済みの Tx でも同じ形を受理した。
- **ゲート**: `post_ddl_explain_verbose_target_allowed` を `explain_target_allowed(t, false)` と同値にし、`USING PLAN` の除外を外した。受理範囲は素の `EXPLAIN` より広がらない。
- **列導出**: Describe の `USING PLAN` 分岐を `describe_using_plan_columns`（スキーマだけから列を導く純粋な束縛。LLM・embedder の I/O なし）へ切り出し、`verbose_lines` が writer のあるときに共有 write txn のスキーマで呼ぶ。`describe_parsed_in_session_src` の writer ゲートは広げない。他の writer 呼び出し元（`INSERT ... SELECT` の内側・`MERGE` の部分クエリの元・データ変更 CTE・CTAS・BufferedView 本文）の `USING PLAN` は従来どおり固定文言の `0A000`。
- **計画の段**: #3743 の `run_explain_plan`（write txn 上）のまま変更なし。拒否の順序と SQLSTATE は素の `EXPLAIN` と同じ。
- **V4**: 列は共有 write txn から導き、世代キャッシュを経由しない。ROLLBACK・`ROLLBACK TO` の後に未確定の列は出ない。
- **新設テスト**: `sql_t40_up/sql4045_txn_explain_verbose_using_plan.rs`（基準の世界との一致・同じ Tx の列・素の `EXPLAIN` との一致と I/O 不変・計画失敗・V4・3 テナント・書き込みなし・残る拒否・他の writer 呼び出し元の回帰固定）。
- **残る拒否**: `removed`（#3693）・`schema_changed`（#3700）・guarded（#3713）は固定文言の `0A000`。`(ANALYZE, VERBOSE)`・`(VERBOSE, FORMAT JSON)` の `USING PLAN` は構文の段で `0A000`（意図的。`explain-search-engine-exposure.md`）。`INSERT ... SELECT` の内側の `USING PLAN` は意図的な拒否（#3695）。
- **未実施・対象外**: wire の網羅は #4051、PG17 の実機照合は #3533、ビュー・matview は #3769。束縛ロールの行列は #4049 で固定（『#4049 の実装記録』）、中断・世代キャッシュは #4048 で固定済み。
- **観測した差**: write txn 上の索引等値の選択（`scalar_plan: index_equality`）は基準の世界の計画と表示が異なりうるため、WHERE 付きの全行一致は固定していない（#3743 と同じ正規化の扱い）。

## #4046 の実装記録（DDL 済みの Tx で `dropped` の後の拡張クエリの `COPY`。SQL-80・WIRE-17・WIRE-20・WIRE-21 のポインタ。親 #3694）

- **変更の要点**: 入口 `EngineCore::arm_copy_target`（`core/temp_route.rs`）から `check_extended_copy_after_drop` の呼び出しを外し、関数（`core/txn_ddl.rs`）を削除した。`dropped`（表・索引・ビューの DROP）の Tx の拡張クエリの `COPY FROM`・`COPY TO` は、簡易クエリ（#3773・#3774）と同じ範囲で受理する。残る拒否の判定 `check_post_ddl_copy`（guarded・`schema_reshaped`・`removed`・`schema_relations_dropped`・`schema_added_then_populated`）は変えていない。
- **読み取り源の結線は不要だった**: 先に実測で、ゲートを外した状態の拡張クエリの宛先がオラクル（同じ DDL を autocommit で先に確定させた世界）と一致することを確かめた。Bind は `refresh_prepared_in_txn`・`bind_prepared_in_txn_unscrubbed` が重ね見（`enter_for_prepared`）を張って再解決・再検証し、Execute は Bind 時の宛先の記録（pin）を捨てて重ね見の下で再解決する。`search_path = public, s` で `public.t` を DROP した後の `COPY t` は、DDL の前に Parse した文も後に Parse した文も `s.t` へ解決し、消えた `public.t` へは落ちない。
- **消した表・ビュー**: 消した関係を名指しする `COPY` は、オラクルと同じ `42P01` で `CopyPlan` を返さず（`CopyInResponse` を送らない）、Tx は `Failed`、行・台帳は残らない。
- **トリガ・巻き戻し**: トリガは commit 時の `enter_for_copy_commit` の下で簡易クエリと同じく発火する（BEFORE・AFTER × ROW・STATEMENT・NEW の書き換え）。COMMIT・ROLLBACK・SAVEPOINT（DDL の前後）への `ROLLBACK TO` の後の行と台帳（`USING OPERATION_ID` の再送）は簡易クエリと一致する。失敗した `COPY` の後に部分適用は残らない。
- **残る拒否**: `removed`（#3787・#3784）・SCHEMA の DDL（#3700）・guarded（#3713）と重なった Tx は、拡張クエリの `COPY` も固定文言の `0A000` のまま。版の食い違う portal（Bind の後の DDL・`ROLLBACK TO`）は #3822 の意図的な差のまま。
- **テナント境界**: alice・bob・carol の 3 テナントで、他テナントの行・同名の SCHEMA が結果・件数・エラー文言に現れないことを固定した。エラー文言は固定文言または既存の `42P01`・`3F000` で、他テナントの存在を示さない。
- **前の記録への追記（#4046 で受理）**: 「#3723 の実装記録」の残る拒否の `dropped`、「#3773」「#3774」の拡張クエリの `COPY` の拒否・残した拒否・対象外の記述は、本 Issue で受理に変わった。既存の段落は書き換えず、本節を正とする。
- **付け替えた注記・テスト**: `sql3723_txn_extended_copy.rs`（`extended_copy_after_drop_matches_the_simple_query`）、`wire_proto/sql3773_txn_dropped_copy_from.rs`・`sql3774_txn_dropped_copy_to.rs`（拡張クエリを受理の固定へ）、`wire_sql/wire_sql3723_txn_extended_copy.rs`（`dropped` の行を除き `tracked: #3700, #3713`）。`tracked: #3694` を外した。
- **新設テスト**: `sql_t40_up/sql4046_txn_dropped_extended_copy.rs`（3 種の DROP × 方向と形 × Parse の時点 × 終端の一致、`42P01`、`search_path`、トリガ、巻き戻し、失敗、残る拒否、3 テナント）、`wire_sql3723_txn_extended_copy.rs` 末尾（wire 越しの一致・`42P01`・`CopyFail`・3 テナント）。
- **変えていないもの**: 依存・`unsafe`・公開 API・CI 構成。
- **対象外**: `dropped` の COPY の中断（`57014`）・世代キャッシュ・束縛ロール・一時表の固定は #4047、EXPLAIN 系の残形は #4052・#4048〜#4051、`removed` は #3787・#3784、SCHEMA の DDL・権限の DDL は #3700・#3713。

## #4047 の実装記録（`dropped` の Tx の簡易クエリ `COPY` の中断・世代キャッシュ・束縛ロール・一時表の固定。テストのみ。SQL-80 のポインタ。親 #3694）

- **変えていないもの**: 実装（src）・依存・`unsafe`・公開 API・CI 構成。#3773・#3774 の受理を、残っていた 4 方向のテストで固定した。実測は基準の世界（同じ DDL を autocommit で先に確定させた世界）と一致し、食い違いは見つからなかった。
- **中断**: 確認点の N 回目・`InterruptScope` の N 回目の poll・既に過ぎた期限のそれぞれで `COPY FROM` を中断し、`57014` で Tx が `Failed` になり、`ROLLBACK TO` で復帰し、行・主キー・二次索引・トリガの監査行・台帳に部分適用が無く、同じ `USING OPERATION_ID` の再送が通常どおり適用されることを固定した（`sql4047_cancel.rs`）。確認点の総数は、確定処理が入れ子の期限の区間を張って回数を巻き戻すため、位置ごとに発火させて通る最小の位置から求める（commit の内側の行ごとの確認点を含む）。較正の絶対値は、小データで DDL 済みの Tx が確認点 17・poll 1、基準の世界が確認点 15・poll 1（大データは 2,100 行を超える数の位置があり、DDL 済みの Tx が 2 点多い）。
- **取り込み中の期限切れ**: 取り込みの `feed`・`push_record`・`finish` の確認点は、開始時に写し取った期限を実時間と比べるだけで、回数のプローブでは発火しない。実時間（sleep）に依存するため、束ねずに単独バイナリ `tests/sql4047_txn_dropped_copy_from_deadline.rs` に置いた。開始後・取り込みの途中・終了の前・確定の前の 4 段で期限を越えさせ、どの段で当たっても `57014`・`Failed`・部分適用なし・台帳の残骸なしだけを判定する（小データ・大データ 2,100 行、DDL 済みの Tx と基準の世界の一致）。
- **世代キャッシュ**: ROLLBACK・`ROLLBACK TO`（DROP の前後の SAVEPOINT）の後に、別セッション・別テナントが取り込んだ行も消した表の不在もキャッシュ経由で読まないこと、未確定の取り込みが別セッションの検索・件数に現れないことを固定した（`sql4047_cache_reuse.rs`。KNN の順位を絶対値で固定）。
- **束縛ロール**: 運用者・運用者権限つきの束縛ロール・初期ロールの全権限（DDL 権限なし・あり）の `COPY FROM`・`COPY TO` が、DROP を積んだ Tx・DROP を確定させた世界の Tx・同じ世界の autocommit で、結果・SQLSTATE・判定順（名前解決がデータの検査より先）まで一致する（`sql4047_roles.rs`）。ACL の個別付与の行列は対象外。
- **一時表**: Tx の前に同じセッションで作った一時表への `COPY FROM`・`COPY TO`・集計形・csv を、3 種の DROP × COMMIT・ROLLBACK で基準の世界と一致させ、巻き戻し（`ROLLBACK TO`・失敗後の復帰・積み直し）も固定した（`sql4047_temp.rs`）。終端後の読みは同じセッションの autocommit で行う。
- **テナント境界**: alice・bob・carol で、同名の SCHEMA・表・一時表と同じ主キーの行が、alice の結果・件数・エラーに現れず、他セッションの中身も変わらないことを固定した。別セッションから alice の一時表は見えない。
- **新設テスト**: `sql_t40_up/sql4047_{common,cancel,cache_reuse,roles,temp}.rs`、単独バイナリ `sql4047_txn_dropped_copy_from_deadline.rs`。
- **対象外**: ACL（個別 GRANT）の束縛ロールの行列、一時表への `USING OPERATION_ID`・一時表と永続の混在の拒否の固定、Tx の中で作った一時表への `COPY` は親 #3694。PostgreSQL 17 の実機照合は #3533。

## #4048 の実装記録（DDL 済みの Tx の `EXPLAIN` の残形の中断・世代キャッシュの固定。テストのみ。SQL-80・SQL-76 のポインタ。親 #3694）

- **変えていないもの**: src・依存・`unsafe`・公開 API・CI 構成。既存の `sql3775`〜`sql3778` のテストも編集していない。
- **対象の形**: #3775 の `EXPLAIN (VERBOSE)`（SELECT・UPDATE の列導出）、#3776 の具体化 CTE・再帰 CTE・CTE を入力にする JOIN、#3777 の `UPDATE ... FROM`・`DELETE ... USING`、#3778 の `MERGE`。ANALYZE の形は実際に行を書く。簡易クエリ（`execute_sql_in_txn`）だけを扱う。
- **中断の掃引**（`sql4048_cancel.rs`）: 確認点の全位置・`InterruptScope` の全 poll・既に過ぎた期限で中断し、`57014`・Tx が `Failed`・probe（行・件数・列の有無）が部分適用なし・`ROLLBACK TO` の後の同じ文の再送が中断なしの結果と一致する・境界（総数ぶんで完了）を、DDL を積む世界と基準の世界、他テナントあり・なしの 4 通りで固定した。DDL を積む世界と基準の世界は較正・応答とも完全一致した（#4047 の COPY と異なり重ね見による確認点の差は無い）。
  - 較正 `(確認点, poll)`（他テナントなし／あり。「あり」は bob・carol の行の走査ぶん増える）: 具体化 CTE (7, 1)／(11, 1)、再帰 CTE (23, 1)／(27, 1)、CTE 入力 JOIN (24, 1)／(32, 1)、`UPDATE ... FROM` (10, 1)／(14, 1)、`DELETE ... USING` (11, 1)／(15, 1)、`MERGE` (24, 1)／(28, 1)。応答は確認点・期限切れが `statement timeout`、poll が `user request`。
  - **確認点を通らない形**: `EXPLAIN (VERBOSE)` の列導出（SELECT・UPDATE）は ANALYZE なしの plan の導出で、確認点も poll も 0 回（#3722 の素の `EXPLAIN` と同じ）。位置 0 の発火・既に過ぎた期限を張っても中断されず、書き込みも無いことを `verbose_passes_no_check_site_and_is_never_interrupted` で固定した。
  - **台帳**: ANALYZE の形は `USING OPERATION_ID` を付けず、再送が中断なしの結果と一致し probe が baseline に戻ることで部分適用の無さを確かめた（台帳の消費は #3777 の `plain_explain_writes_nothing_and_leaves_the_ledger_unused` が固定済み）。
  - **実時間に依存する確認点**: 全段が回数のプローブで発火し、境界も成り立つため、単独バイナリは置いていない。
- **世代キャッシュ**（`sql4048_cache_reuse.rs`）: 列・索引を足し、ANALYZE（`vt` の `UPDATE ... FROM` を含む全形）で行を書いた Tx を ROLLBACK・`ROLLBACK TO`（DDL の前・後の SAVEPOINT）→ COMMIT した後、同じ世代を再利用する別の書き込みを COMMIT しても、alice の別セッション・bob・carol の KNN の順位・件数・`EXPLAIN` の `output:`・`extra` 列が確定済みの値のままで、取り消した列・索引名は確定済みの世界で作り直せることを固定した。順位は絶対値（alice 3;1;2、bob 3;2;1、carol 空、再利用後の alice 1;2;3）。スカラー索引の計画上の可視化と HNSW のキャッシュは opt-in の core が要るため対象外（#3977 と同じ判断）。
  - **変異確認**（コミットしない）: `SqlArenaCache::lookup` の世代の一致判定を常に一致にすると、ケース A・B の 2 テストが落ちることを確かめた。確認後に src は原本へ戻した。
- **テナント境界**: alice・bob・carol で、中断・巻き戻し・世代の再利用の後の応答・probe に他テナントの値が現れず、終端後の bob・carol の行・件数が確定済みの値のままであることを固定した。
- **新設テスト**: `sql_t40_up/sql4048_{common,cancel,cache_reuse}.rs`。
- **対象外**: 拡張クエリ・束縛ロールは #4049、トリガ発火の一致・越境の全面行列・残る拒否の個別固定は #4050、wire の psql 形・暗黙 Tx は #4051、残る拒否の記録は #4052、PG17 の実機照合は #3533・#3698。

## #4023 の実装記録（SCHEMA 配下の `DROP TYPE`（ENUM）。SQL-80・TABLE-27 のポインタ。親 #3699）

- **受理した形**: SCHEMA 配下（修飾名、または `search_path` で内部キーへ解決された未修飾名）の `DROP TYPE [IF EXISTS]`。確定済みの型も同じ Tx で作った型も対象。依存列は autocommit と同じ `2BP01`。`CASCADE` は構文の段で autocommit も拒否するため対応しない。
- **読み取り元**: SCHEMA の生存・USAGE を writer 取得後に write txn 上で `recheck_schema_target_in_write_txn`（#3725）で判定し直す。不在は番兵で本体へ渡し（`42704`・`IF EXISTS` は skip）、型が write txn に残っていれば内部エラー。所有者ゲートは autocommit の `DROP TYPE` にも無い（`DdlStatementKind::DropType` と USAGE のみ）ため足さない。再判定は何も書かず、失敗は印より前に返るので `ROLLBACK TO` で戻せる。
- **印**: public と同じく印なし。ENUM 型は関係と名前空間が別で、後続の型名の解決は write txn を読む。`IF EXISTS` の skip は `restore_ddl_started` で印を戻す。
- **取り違えの実測**: `s.mood` と `public.mood` が両方ある世界で `s.mood` を Tx 内で削除した後、`CREATE TABLE`・未修飾 `DROP TYPE`・`'a'::mood`・`CAST` を `search_path = s, public` と `public, s` の両方で流し、すべて比較対象の世界と一致した（`public.mood` へ落ちる形も autocommit と同じ。確定済みカタログの古い定義で受理する形は無い）。そのため新しい印は足さない。
- **残した拒否**: 同じ Tx の `CREATE SCHEMA` の後は #3700、SCHEMA 配下の `DROP TABLE` の後は #3693（いずれも固定文言の `0A000`）。ENUM 型を `ALTER COLUMN TYPE` に使う形は #3714（#3714 で受理済み）。
- **古い権限**: write txn 上の REVOKE・GRANT の反映は `schema_recheck_tests.rs` の共通関数の単体テストが担う。別セッションが確定した `DROP SCHEMA` の後の応答は autocommit と一致する。
- **テスト**: `sql4023_schema_drop_type.rs`（engine）、`sql4023_txn_schema_drop_type.rs`（wire-server）、`schema_recheck_tests.rs` の `drop_type_recheck_error_mapping`。

## #4025 の実装記録（SCHEMA 配下の表の `RENAME TO`・`DROP CONSTRAINT`。SQL-80・TABLE-27 のポインタ。親 #3699）

注: SCHEMA 配下の `DROP`・改名・`SET SCHEMA` と空の SCHEMA の `DROP SCHEMA` の後の閉じ方は、「#4338 の実装記録」で受理に改めた。

- **受理した形**: SCHEMA 配下の表への単独の `RENAME TO`（同じ SCHEMA の中）と `DROP CONSTRAINT`。`schema_alter_shape_allowed` に 2 腕を足しただけで、実行本体・SCHEMA の再判定（#3747）は public と共通。複数アクションの中へは広げない。
- **所有者ゲート**: autocommit と同じく持たない。USAGE は write txn 上で判定し直し、CREATE は要求しない。
- **印と後続文**:

| 操作 | 印 | 後続文 |
| ---- | -- | ------ |
| `RENAME TO` | `removed` と `schema_relations_dropped`（`ROLLBACK TO` で戻る） | Tx 制御と `SET`/`SHOW`・DDL 以外は `0A000`（受け皿 #3782・#3693） |
| `DROP CONSTRAINT` | なし | 開いたまま。後続文は新しいスキーマを見る（#3740 と同じ） |

- **厳格側に倒す理由**: 旧名が消えた後の未修飾名が `search_path` 上の `public` の同名へ取り違えられるのを防ぐ（#3746・#4022 と同じ）。閉じる文言は DROP 後と共通（文言のみの既知の差）。
- **`IF EXISTS`・`CASCADE`・`RESTRICT`**: autocommit も構文の段で `42601` のため広げない。
- **確認点**: `trigger_sweep_4`・`ddl_final` を `catalog/rename_interrupt_tests.rs` が SQL 層から固定する。
- **テスト**: `tests/sql_t40_up/sql4025_schema_rename_drop_constraint.rs`、`sql3747_matrix.rs`（拒否リストから外した 2 形）、`catalog/rename_interrupt_tests.rs`。wire-server は `wire_proto/sql4025_txn_schema_rename_drop_constraint.rs`（#4117）。
- **対象外**: `SET SCHEMA` は #4026、SERIAL/IDENTITY 列の追加は #4027、ENUM 型の列は #3714（#3714 で受理済み）、改名後の参照は #3782・#3693。許可リスト真偽表の単体テストは未追加。

## #4026 の実装記録（Tx 内の `ALTER TABLE ... SET SCHEMA`。SQL-80・TABLE-27 のポインタ。親 #3699）

注: SCHEMA 配下の `DROP`・改名・`SET SCHEMA` と空の SCHEMA の `DROP SCHEMA` の後の閉じ方は、「#4338 の実装記録」で受理に改めた。

- **受理した形**: 単独の `SET SCHEMA`（修飾名、または `search_path` で解決された未修飾名）。判定順は autocommit と同じ共有関数 `execute_alter_table_set_schema_in`（表の存在 → 移動先の解決 → `public` との境界 `42501` → 同一 SCHEMA の no-op → 移動先の CREATE → 本体）で、読み取りはすべて write txn から行う。本体は `alter_table_set_schema_in_txn` を共有する。`public` ↔ SCHEMA の `42501` は autocommit の意図的な拒否のまま。
- **入口**: `core/txn_ddl.rs` の `AlterTable` の腕が `execute_set_schema_in_txn` へ回す（`alter_table_in_txn_target` は `None` のまま）。writer 取得後に、移動元の生存・USAGE（`recheck_alter_table_schemas_in_write_txn`）と、移動先の生存と CREATE のみ（`recheck_set_schema_target_in_write_txn`。USAGE は要求しない。autocommit の `check_create` と同じ契約）を write txn 上で判定し直す。移動先の不在は `3F000`、中断は `57014`。
- **印と後続文**:

| 結果 | 印 | 後続文 |
| ---- | -- | ------ |
| 移動 | `removed`・`schema_relations_dropped`・`schema_relations_created`（この Tx で作った SCHEMA なら `schema_added_then_populated` も） | Tx 制御と `SET`/`SHOW`・DDL 以外は `0A000`（受け皿 #3782・#3693） |
| no-op（同一 SCHEMA・`public` → `public`） | なし（`restore_ddl_started`） | 開いたまま |

- **厳格側に倒す理由**: 旧キーが消えた後の未修飾名が `public` の同名へ取り違えられるのを防ぐ（#4025 の `RENAME TO` と同じ）。
- **一時表**: autocommit と同じ固定文言の `0A000`（`temp_table_matches_autocommit` が固定）。
- **既知の差**: 同じ Tx で `CREATE SCHEMA`・`DROP SCHEMA` した後の SCHEMA 配下の DDL は既存のゲートで `0A000`（本 Issue では広げない。受け皿 #3533）。
- **確認点**: `schema_alive_scan_1`・`set_schema_scan_1`・`ddl_final` などを `catalog/rename_interrupt_tests.rs` が SQL 層から固定する。
- **テスト**: `tests/sql_t40_up/sql4026_schema_set_schema.rs`、`sql3747_matrix.rs`・`sql3552_txn_alter_constraints.rs`（拒否から受理へ更新）、`catalog/rename_interrupt_tests.rs`。
- **対象外**: 移動後の参照の受理は #3782・#3693、matview・ビューが参照する表の移動は autocommit と同じ範囲、`DROP EXPRESSION` は #3715 で受理済み。wire の結合テストは未追加。

## #4027 の実装記録（SCHEMA 配下の表への `ADD COLUMN` の SERIAL・IDENTITY。SQL-80・TABLE-27・TABLE-24 のポインタ。親 #3699）

- **受理した形**: `schema_alter_shape_allowed` から SERIAL・IDENTITY の除外を外し、範囲を public の Tx 内（#3605）と同じにした（単独・複数アクション。ENUM 型の列は #3714 のまま `0A000`。#3714 で受理済み）。実行本体（`add_implicit_sequence_column_in_txn`）は autocommit と共有し、第 2 の実行器は作らない。暗黙 SEQUENCE は表と同じ SCHEMA に作られる。
- **読み取り元**: 表の SCHEMA の生存・USAGE・CREATE を writer 取得後に write txn 上で判定し直す（`recheck_alter_table_schemas_in_write_txn`。採番列を足す文だけ表自身の SCHEMA に CREATE を要求し、依存先は USAGE のみ）。不在は権限判定より前に写し、autocommit と同じ SQLSTATE を本体が返す。`IF NOT EXISTS` で skip する形も CREATE を要求する（fail-closed）。
- **既知の差**: CREATE の要求は Tx 側だけ（autocommit の `AlterTable` は `SET SCHEMA` 以外で要求しない）。DDL 権限の主体は所有者相当で ACL を引かないため観測差は無い。単体の固定は `schema_recheck_tests.rs`。
- **印と後続文**: 暗黙 SEQUENCE を実際に作ったとき（skip は除く）`schema_relations_created` を立てる。作成後の拡張 Execute は `0A000`（未修飾 `nextval` が確定済みカタログで `public` の同名へ解決され、非トランザクションの採番を進めるのを防ぐ。受け皿 #3700）。この Tx で作った SCHEMA の表の場合は `schema_added_then_populated` も立てる。自動名の取り直しは `auto_names_reuse_dropped` が厳格側へ倒す（受け皿 #3785）。
- **採番状態・中断**: 巻き戻し・確認点は #3605 の仕組みを流用する。ROLLBACK・`ROLLBACK TO`・中断（`57014`）の後に列・SEQUENCE・採番状態は残らない。
- **テスト**: `tests/sql_t40_up/sql4027_schema_add_column_serial.rs`、`sql3747_matrix.rs`・`sql80_txn_add_column_serial.rs`（拒否から受理へ更新）、`core/txn_ddl/schema_recheck_tests.rs`。
- **対象外**: 既定 ACL の暗黙 SEQUENCE への効きは #3711 で確認（「後続の記録（#3711）」）、既存行のある表への SERIAL 追加の差は #3800、既存列の IDENTITY 変更と採番方式以外の表への追加は意図的な拒否（「#3712 の決定記録」）、自動名を取り直した後の参照は #3785、作成後の拡張 Execute は #3700。

## #4024 の実装記録（SCHEMA 配下の表の `RENAME COLUMN`・`ALTER COLUMN TYPE`。SQL-80・TABLE-27 のポインタ。親 #3699）

- **受理した形**: SCHEMA 配下の表への単独の `RENAME COLUMN` と、非 ENUM の `ALTER COLUMN TYPE`。`schema_alter_shape_allowed` に 2 腕を足しただけで、実行本体・SCHEMA の再判定（#3747）・印の判定は public の Tx 内と共通。複数アクションの中へは広げない。ENUM 型（配列を含む）への変更は固定文言の `0A000`（#3714。#3714 で受理済み）。
- **所有者ゲート**: autocommit の `AlterTable` の腕と同じく持たない（DDL 権限だけ）。SCHEMA の生存・USAGE は write txn 上で判定し直す（共通関数の `REVOKE` 後 `42501` は #3725 の `schema_recheck_tests.rs` が固定。2 形専用のテストは無い）。
- **印と後続文**:

| 操作 | 印 | 後続文 |
| ---- | -- | ------ |
| `RENAME COLUMN` | `removed`（`schema_relations_dropped` は立てない。表の名前は消えない） | Tx 制御と `SET`/`SHOW`・DDL 以外は `0A000`（`ROLLBACK TO` で戻る。受け皿 #3783） |
| `ALTER COLUMN TYPE` | なし | 開いたまま。後続文は新しい型を見る（#3740 と同じ） |

- **トリガのガード**: `UPDATE OF` や `WHEN` の `NEW`／`OLD` が列を参照するトリガがあれば autocommit と同じ `0A000`。走査（`triggers_referencing_column_in_txn`）は全テナントの行を読むが、比べるのは表のキーが一致する行だけで、他テナントの定義は判定にも文言にも現れない。
- **確認点**: 2 形は `trigger_sweep_5` を通る。`catalog/rename_interrupt_tests.rs` が SQL 層（Tx 内の `ALTER`）から固定する。中断は `57014` で、列定義・トリガの部分適用は残らない。
- **テスト**: `tests/sql_t40_up/sql4024_schema_column_alter.rs`、`sql3747_matrix.rs`（受理へ移した 2 形）、`catalog/rename_interrupt_tests.rs`。
- **対象外**: `RENAME TO`・`DROP CONSTRAINT` は #4025、`SET SCHEMA` は #4026、SERIAL/IDENTITY 列の追加は #4027 で受理、ENUM 型の列は #3714、改名後の参照は #3783。

## #4022 の実装記録（SCHEMA 配下の `ALTER SEQUENCE`。SQL-80・TABLE-27 のポインタ。親 #3699）

注: SCHEMA 配下の `DROP`・改名・`SET SCHEMA` と空の SCHEMA の `DROP SCHEMA` の後の閉じ方は、「#4338 の実装記録」で受理に改めた。

- **受理した形**: SCHEMA 配下（修飾名、または `search_path` で解決された未修飾名）の `RESTART [WITH n]`・`INCREMENT`・`MINVALUE`・`MAXVALUE`・`CYCLE`・`START`・`RENAME TO`（同じ SCHEMA 内）。範囲は public の Tx 内と同じ。`SET SCHEMA`・`IF EXISTS`・`OWNED BY`・`OWNER TO`・`CACHE`・修飾された改名先は構文の段で autocommit も `0A000`（`sequence-namespace-and-ledger.md` D8）で、広げない。
- **読み取り元**: SCHEMA の生存・USAGE を writer 取得後に write txn 上で `recheck_schema_target_in_write_txn`（#3725）で判定し直す。不在は番兵で本体へ渡し（`42P01`）、SEQUENCE が write txn に残っていれば内部エラー。所有者ゲートと CREATE 要件は autocommit にも無いため足さない。
- **印と拒否の対応**:

| 操作 | 印 | 後続文 |
| ---- | -- | ------ |
| SCHEMA 配下の `ALTER SEQUENCE`（`RENAME TO` 以外） | なし | 開いたまま（採番・`setval` は定義を write txn から読む） |
| SCHEMA 配下の `ALTER SEQUENCE ... RENAME TO` | `removed` と `schema_relations_dropped`（`ROLLBACK TO` で戻す） | Tx 制御と `SET`/`SHOW` 以外は全入口で `0A000`（受け皿 #3782・#3693） |

- **取り違えの防止**: 改名の後に未修飾名が確定済みカタログで `public` の同名へ解決されると、非トランザクションの採番が ROLLBACK で戻らず進む。厳格側に倒して全入口を閉じる。
- **採番状態**: RESTART は Tx カーソル（#3702）で採番し、COMMIT でだけ書き戻す。ROLLBACK・`ROLLBACK TO`・失敗・中断では定義と採番位置が元のまま。
- **中断**: 失敗は DDL の印より前か本体の中で返り、`ROLLBACK TO` で部分適用が残らない。確認点を持たない形は期限切れでも通り、ROLLBACK で何も残らない。
- **テスト**: `tests/sql_t40_up/sql4022_schema_alter_sequence.rs`、wire-server `wire_proto/sql4022_txn_schema_alter_sequence.rs`。
- **対象外**: 改名後の参照の受理は #3782（全体は #3693）、SCHEMA DDL の後の `ALTER SEQUENCE` は #3700、`SET SCHEMA` は autocommit も `0A000` のため対応しない。

## #4021 の実装記録（SCHEMA 配下の `CREATE SEQUENCE`・`DROP SEQUENCE`。SQL-80・TABLE-27 のポインタ。親 #3699）

注: SCHEMA 配下の `DROP`・改名・`SET SCHEMA` と空の SCHEMA の `DROP SCHEMA` の後の閉じ方は、「#4338 の実装記録」で受理に改めた。

- **受理した形**: SCHEMA 配下（修飾名、または `search_path` で解決された未修飾名）の `CREATE SEQUENCE`（オプション付き）と `DROP SEQUENCE [RESTRICT]`。所有列を持つ SEQUENCE の DROP は autocommit と同じ `2BP01`。
- **`IF [NOT] EXISTS`・`CASCADE`・複数名**: 構文の段で autocommit も `0A000`（`sequence-namespace-and-ledger.md` D8）。Tx 内でも同じ拒否のままで、広げない（public の Tx 内も受理していない）。
- **読み取り元**: SCHEMA の生存・USAGE（作成は CREATE も）を writer 取得後に write txn 上で `recheck_schema_target_in_write_txn`（#3725）で判定し直す。DROP は不在の SCHEMA を番兵で本体へ渡し（`42P01`）、SEQUENCE が write txn に残っていれば内部エラー。所有者ゲートは autocommit と同じく足さない。
- **印と拒否の対応**:

| 操作 | 印 | 後続文 |
| ---- | -- | ------ |
| SCHEMA 配下の `CREATE SEQUENCE` | `schema_relations_created`（`ROLLBACK TO` でも戻さない） | 簡易クエリは public の同じ DDL と同じ可否。拡張 Execute は `0A000`（受け皿 #3700） |
| SCHEMA 配下の `DROP SEQUENCE` | `removed` と `schema_relations_dropped`（`ROLLBACK TO` で戻す） | Tx 制御と `SET`/`SHOW` 以外は全入口で `0A000`（受け皿 #3693） |

- **取り違えの防止**: 採番は非トランザクションのため、拡張 Bind が未修飾名を確定済みカタログで `public` の同名へ解決すると ROLLBACK で戻らない値の進みになる。作成後の拡張 Execute を閉じ、DROP は厳格側に倒す。
- **採番状態の巻き戻し**: 内部 ID の再利用対策（採番器の `evict`）は既存の仕組みを流用する。DROP は COMMIT 後に `evict` され、同名の再作成は START から始まる。
- **中断**: `CREATE SEQUENCE` の本体と、依存・状態行の走査が空の `DROP SEQUENCE` は確認点を通らない。失敗は DDL の印より前か本体の中で返り、`ROLLBACK TO` で部分適用が残らない。
- **テスト**: `tests/sql_t40_up/sql4021_schema_sequence.rs`、`core/txn_ddl/schema_recheck_tests.rs`（写像）、wire-server `wire_proto/sql4021_txn_schema_sequence.rs`。
- **対象外**: SCHEMA 配下の `ALTER SEQUENCE` は #4022 で受理。SERIAL／IDENTITY 列の追加は #3699 の別の子、既定 ACL の暗黙 SEQUENCE への効きは #3711 で確認（「PG17 との差」節の「後続の記録（#3711）」）。

## #4020 の実装記録（SCHEMA 配下の `CREATE VIEW`・`DROP VIEW`。SQL-80・TABLE-27 のポインタ。親 #3699）

注: SCHEMA 配下の `DROP`・改名・`SET SCHEMA` と空の SCHEMA の `DROP SCHEMA` の後の閉じ方は、「#4338 の実装記録」で受理に改めた。

- **受理した形**: SCHEMA 配下（修飾名、または `search_path` で解決された未修飾名）の `CREATE VIEW`（列別名・`WITH [LOCAL|CASCADED] CHECK OPTION` を含む。範囲は public の Tx 内と同じ）と `DROP VIEW [IF EXISTS]`（`RESTRICT`・`CASCADE`）。これまで `CreateView`・`DropView` の腕が writer を取る前に固定文言の `0A000` を返していた。
- **読み取り元**: SCHEMA の生存・USAGE（作成は加えて CREATE）を、writer を取った後に write txn 上で `recheck_schema_target_in_write_txn`（#3725 の共通関数。第 2 の判定器は作らない）で判定し直す。作成は作成先と、本文が読む別の SCHEMA（生存・USAGE のみ）、DROP は対象の SCHEMA。不在の SCHEMA は番兵で本体へ渡し、本体の解決が autocommit と同じ `42P01`／`IF EXISTS` の skip を返す。不在の SCHEMA の関係が write txn に残っていれば内部エラー。所有者は autocommit と同じく DDL 権限（`42501`）と USAGE・CREATE の再判定で満たし、所有者ゲートを足さない。
- **印と拒否の対応**:

| 操作 | 印 | 後続文 |
| ---- | -- | ------ |
| SCHEMA 配下の `CREATE VIEW` | `schema_relations_created`（`ROLLBACK TO` でも戻さない） | 簡易クエリは public の同じ DDL と同じ可否。拡張 Execute は `0A000`（受け皿 #3533） |
| SCHEMA 配下の `DROP VIEW`（skip 以外） | `removed` と `schema_relations_dropped`（`ROLLBACK TO` で戻す） | Tx 制御と `SET`/`SHOW` 以外は全入口で `0A000`（受け皿 #3693） |
| `IF EXISTS` の skip | 立てない | 変わらない |

- **DROP を厳格側に倒す理由**: SCHEMA 配下のビューだけが ACL・所有者・INSTEAD OF トリガ・行ポリシー対象の基表を持ち、本体が同じ write txn でそれらを消す。確定済みカタログを読む後続を残さない。また `search_path = s, public` で `s.v` を消した後、未修飾の `v` が `public.v` へ解決されうるため閉じる（#3746 の `DROP TABLE` と同じ）。
- **既知の差（文言のみ）**: `schema_relations_dropped` の閉じ文言は `DROP TABLE` と共通のため、`DROP VIEW` の後でも "table" と表示する。
- **残した拒否**: SCHEMA 配下の `CREATE OR REPLACE VIEW`（#3701）、matview を道連れにする SCHEMA 配下の `DROP VIEW ... CASCADE`（印の前に固定文言の `0A000`。受け皿 #3703）、同じ Tx の `CREATE SCHEMA` 直後の `CREATE VIEW`（#3700）、DDL 後の列別名・CHECK OPTION の既存の拒否。いずれも writer を取る前か印の前に返り、`ROLLBACK TO` で戻せる。
- **テスト**: `tests/sql_t40_up/sql4020_schema_view.rs`（autocommit との一致・COMMIT／ROLLBACK／SAVEPOINT・`public` への取り違え・別セッションの `DROP SCHEMA`・3 テナント）、`core/txn_ddl/schema_recheck_tests.rs`（写像）、wire-server `wire_proto/sql4020_txn_schema_view.rs`（明示・暗黙 Tx）。`sql3720` の SCHEMA 配下の `DROP VIEW` の固定を受理の挙動へ更新した。
- **対象外**: SCHEMA 配下の `CREATE MATERIALIZED VIEW` と matview を道連れにする `DROP VIEW ... CASCADE` は #3703、`CREATE OR REPLACE VIEW` は #3701、ビュー経由の読み取りは #3769。

## #4019 の実装記録（UPDATE の NOT NULL 検査の延期判定の読み取り元。SQL-80 のポインタ。親 #3699・関連 #3713）

- **方式**: `defer_not_null_scope_for_update` を `core/not_null_deferral.rs` へ移し、トリガ定義の読み取り元を引数（`DeferTriggerSource`: 確定済み・共有 write txn・トリガ本体の窓口）で受ける。判定は純関数 `update_triggers_defer_not_null` に分け、規則は変えない。
- **呼び出し元**: NoSQL 表層の単一行・述語形の UPDATE（束縛が確定済みを読む）と分割実行は確定済み。SQL 表層の 3 形（単一行・述語形・分割前の束縛）は `WriteTarget` から導く（`InTxn` は write txn、autocommit は確定済み）。`EXPLAIN UPDATE` は `schema_txn` に合わせる。トリガ本体の UPDATE は窓口経由で外側の write txn を読む。
- **対象外の形**: `UPDATE ... FROM`・`ON CONFLICT DO UPDATE`・`MERGE` は本関数を呼ばない。延期は実行時に write txn から引く発火計画に従っており、確定済みを読む第 2 の判定は無い。
- **不変の根拠**: autocommit と DDL を積んでいない Tx では single-writer の write txn のトリガ集合が確定済みと等しい。トリガ本体は外側の文が writer を保持しており、同じ文がトリガ DDL を含まないので変わらない。
- **fail-closed と V4**: 読み取りの失敗は延期しない側。別の読み取り元へのフォールバックは無い。どの読み口も世代キャッシュを経ない。
- **テスト**: `core/not_null_deferral_source_tests.rs`（追加・削除・キーの付け替え・他テナント・読み取り失敗・窓口・中断後）、`sql_t40_up/sql4019_txn_not_null_deferral_source.rs`（SCHEMA 配下の表への Tx 内 DDL の後の UPDATE を確定済みの世界と比較。トリガ 6 形 × 文 8 形 × 簡易・拡張、3 テナント）。
- **対象外**: Tx 内のトリガ DDL の後の UPDATE の受理は #3713、SCHEMA 配下の改名・`SET SCHEMA` の Tx 内の受理は #3699 の別の子。

## #4051 の実装記録（DDL 済みの Tx の `EXPLAIN (VERBOSE)`・`EXPLAIN [ANALYZE] MERGE` の wire 層の固定。テストのみ。SQL-80・SQL-76・SQL-79 のポインタ。親 #3694）

- **変えていないもの**: src・依存・`unsafe`・公開 API・CI 構成。生バイトの wire クライアントで固定するだけで、#3775・#3778 の engine 側のテストも編集していない。
- **対象の形**: `EXPLAIN (VERBOSE)`（SELECT・集計・前置形・述語形の UPDATE／DELETE の RETURNING・結合形 `UPDATE ... FROM`・同じ Tx で作った表）、素の `EXPLAIN MERGE`・`EXPLAIN (VERBOSE) MERGE`・`EXPLAIN (FORMAT JSON) MERGE`・`EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) MERGE`。
- **psql 形**: 簡易クエリで `BEGIN` → `ALTER TABLE ... ADD COLUMN` の後、QUERY PLAN の単一列・完了タグ `EXPLAIN`・ReadyForQuery `T`。`output:` に同じ Tx で足した列が出る。素の EXPLAIN と VERBOSE は書き込まず、ANALYZE の書き込み（`actual_rows: 2`）は同じ Tx で読め、ROLLBACK で残らず、COMMIT で確定する。
- **暗黙 Tx**: DDL と EXPLAIN を 1 メッセージにした形は `C`（ALTER TABLE）→ `T` → `D`* → `C`（EXPLAIN）→ `Z`（`I`）で、終了後に COMMIT 済み。拒否される形は `C`（ALTER TABLE）→ `E`（`0A000`）→ `Z`（`I`）で、終了後に足した列が無い（暗黙 Tx 全体が巻き戻る）。
- **拡張クエリ**: Parse（無名の文）→ Describe(S) → Bind → Describe(P) → Execute → Sync の応答（RowDescription の列・行・タグ・状態）が簡易クエリと一致する。書き込む ANALYZE の形は SAVEPOINT と `ROLLBACK TO` で開始状態を揃えて比べた。Parse は DDL の後に行う（DDL の前に Bind した portal は #3822 の版ゲート）。
- **残る拒否と段**: いずれも固定文言の `0A000` で、Tx は `E`（続く文は `25P02`）、ROLLBACK で `I` に戻り表は変わらない。拡張クエリでは `ParseComplete`・ParameterDescription・RowDescription・BindComplete・RowDescription までは通り、Execute の段で拒否される。他テナントの行の有無で文言・段は変わらない。受け皿: `removed`（DROP の後の同名再作成の VERBOSE）は #3693、部分クエリを元にする `MERGE` は #3691、SEQUENCE の RENAME の後の `MERGE` は #3782。
- **テナント境界**: alice・bob・carol の 3 接続で、他テナントの同じ主キーの行・secret が QUERY PLAN・`actual_rows`・エラー文言に現れず、他テナントの行が無い世界の出力と完全に一致する。alice の未確定の列は bob・carol から見えず（`42703`）、alice の ROLLBACK・COMMIT の後も bob・carol の行数は変わらない。
- **観測した差**: 想定どおりで差は無かった。
- **Issue 本文との差**: #4043・#4044 で `EXPLAIN (VERBOSE)` の結合形・MERGE・CTE が受理済みのため、受理として固定した（拒否の固定は上の残る形だけ）。
- **新設テスト**: `crates/wire-server/tests/wire_proto/sql3775_txn_explain_verbose.rs`・`sql3778_txn_explain_merge.rs`、共有の補助 `explain_ddl_wire.rs`。
- **対象外**: PG17 の実機照合は #3533。`(ANALYZE, VERBOSE)`・`(VERBOSE, FORMAT JSON)` は DDL の有無によらない構文の段の `0A000` で、wire では固定していない（engine の `sql76_explain_verbose.rs` が固定）。

## #4050 の実装記録（DDL 済みの Tx の `EXPLAIN ANALYZE` のトリガ発火の一致・受理範囲の表・越境の全面行列・残る拒否の個別固定。テストのみ。SQL-80・SQL-76・SQL-79 のポインタ。親 #3694）

- **変えていないもの**: src・依存・`unsafe`・公開 API・CI 構成。既存のテストも編集していない。簡易クエリ（`execute_sql_in_txn`）だけを扱う。
- **トリガ発火の一致**（`sql4050_triggers.rs`）: `EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF)` を付けた `UPDATE ... FROM`・`DELETE ... USING`・`MERGE` は、本体と同じ書き込み経路で実行するため、行トリガ・文トリガ（本体が受理する形）の発火と効果（監査表・対象表・参照アクションの子表）が、同じ文を `EXPLAIN` なしで流したときと一致する。各ケースで次を固定した。
  - DDL を積んだ Tx の中の効果が、本体と一致し、絶対値とも一致する（BEFORE・AFTER、`WHEN`、`UPDATE OF`、NEW の書き換え、`RETURN NULL`、0 行、多重一致、子の連鎖、DO NOTHING、複数 WHEN 句、BEFORE は INSERT→UPDATE→DELETE・AFTER は逆の文トリガの順序）。
  - DDL を先に確定させた世界の ANALYZE と、計画・`actual_rows`・Tx 内の観測・終端後の観測の全部が一致する。`RETURNING` が無い形の `actual_rows` は 0（トリガの発火は件数に出ない）。
  - `ROLLBACK` の後は何も残らず、`COMMIT` の後は本体の `COMMIT` と同じ状態が確定する。静的な `EXPLAIN`（ANALYZE なし）は発火せず何も書かない。
  - 本体でも拒否される形（`UPDATE ... FROM` の文トリガ・各 `RETURNING` 付き・子表の文トリガ）は、ANALYZE でも同じ SQLSTATE・文言で拒否され、Tx は `Failed`、部分適用は残らない。
  - `RETURNING` を持つ形（トリガなし）の ANALYZE の `actual_rows` は、本体が返す行数と一致する。
- **世界の制約（観測した差）**: (1) トリガは public の共有表に作れない（`triggers on shared public tables are not supported`）ため、トリガの対象は SCHEMA `s` の表にした。(2) `EXPLAIN` は `DELETE ... USING`・`MERGE` の `USING` 句の SCHEMA 修飾を、DDL の有無によらず構文の段で `42601` にする（本体の `DELETE ... USING s.x` は受理する）。このため `USING` の元は public の表にした。
- **受理範囲の表**（`sql4050_acceptance.rs` と 1 対 1。各セルを独立の世界で実測。DDL 済みの Tx は `ALTER TABLE t ADD COLUMN extra TEXT` を積んだ Tx。受理のセルは DDL を確定させた世界の Tx とも一致）。列は `EXPLAIN`・`(ANALYZE, TIMING OFF, SUMMARY OFF)`・`(FORMAT JSON)`・`(VERBOSE)`・`(ANALYZE, VERBOSE)`・`(VERBOSE, FORMAT JSON)` の順。

  | 形（テストの名前） | autocommit | DDL 済みの Tx | 受け皿 |
  | ------------------ | ---------- | ------------- | ------ |
  | `UPDATE ... FROM`（update-from）・同 `RETURNING`（update-from-returning） | 前 4 列 OK・後 2 列 `0A000` | 同じ | 後 2 列は #4052 |
  | `DELETE ... USING`（delete-using）・同 `RETURNING`（delete-using-returning） | 前 4 列 OK・後 2 列 `0A000` | 同じ | 後 2 列は #4052 |
  | `MERGE`・元が実表（merge-table-source） | 前 4 列 OK・後 2 列 `0A000` | 同じ | 後 2 列は #4052 |
  | `MERGE`・元が部分クエリ（merge-subquery-source） | 前 4 列 OK・後 2 列 `0A000` | 全列 `0A000` | #3691 |
  | `MERGE`・対象がビュー（merge-view-target）・元がビュー（merge-view-source） | 前 4 列 OK・後 2 列 `0A000` | 全列 `0A000` | #3691・#3769 |
  | 具体化 CTE（cte-materialized）・再帰 CTE（cte-recursive）・CTE 入力 JOIN（cte-join） | 前 4 列 OK・後 2 列 `0A000` | 同じ | 後 2 列は #4052 |
  | ビュー入力の SELECT（view-select） | 前 4 列 OK・後 2 列 `0A000` | 全列 `0A000` | #3769 |
  | matview 入力の SELECT（matview-select） | 全列 `42601` | 全列 `42601` | autocommit でも同じ拒否（DDL 済みの Tx 固有ではない）。#3769 |
  | 述語形 `UPDATE`・`DELETE`（predicate-update・predicate-delete） | 前 4 列 OK・後 2 列 `0A000` | 同じ | 後 2 列は #4052 |
  | `INSERT ... SELECT`（insert-select） | 前 3 列 OK・後 3 列 `0A000`（VERBOSE を含む列） | 同じ | #4052 |
  | 素の SELECT（select） | 前 4 列 OK・後 2 列 `0A000` | 同じ | 後 2 列は #4052 |

  拒否の理由の節立ては #4052 に任せる。guarded・`removed`・`schema_changed` の Tx は表の列に入れず、既存のテストと `sql4050_rejections.rs` が担う。
- **越境の全面行列**（`sql4050_tenants.rs`）: alice・bob・carol が public の表 `t`・`u` に同じ主キーの行を持ち（値にテナント名の印）、各自の SCHEMA `s` に同名の表を持つ（bob の `s.t` だけ `bob_secret` 列）。bob だけが SCHEMA `sb` を持つ。操作するテナント 3 者 × 形（`UPDATE ... FROM`・`DELETE ... USING`・`MERGE`・具体化 CTE・再帰 CTE・CTE 入力 JOIN × `EXPLAIN`・ANALYZE・`FORMAT JSON`・VERBOSE、SCHEMA 修飾・誤り系 6 形）で、応答（計画・`actual_rows`・JSON・`output:`・エラー）が他テナントのデータの有無で完全に一致し、他テナントの印を含まず、ANALYZE の書き込みが ROLLBACK の後に他テナントの行へ残らないことを固定した。他テナントだけが持つ SCHEMA の名指しは誰も持たない世界と同じ応答になる。未確定の DDL・書き込みは他テナント・他セッションから見えない（`42P01`）。Tx 内の DDL は、公開表の定義が共有のためテナントごとに別名の `CREATE TABLE side_<tenant>` にした。
- **残る拒否の個別固定**（`sql4050_rejections.rs`。文言は絶対値）:
  - ビューを入力にする形（具体化 CTE・再帰 CTE・CTE 入力 JOIN・素の SELECT・`UPDATE ... FROM`・`DELETE ... USING`、受け皿 #3769）と `MERGE` のビュー・部分クエリ（#3691・#3769）は、形ごとに固定文言の `0A000` で、名前を含まず、alice の基底表の行・bob・carol の行の有無で文言が一致し、ANALYZE の形でも書き込みが残らない。matview の `EXPLAIN` は `42601`（autocommit と同じ）、matview を元にする `UPDATE ... FROM`・`MERGE` は固定文言の `0A000`。
  - guarded の Tx（`CREATE ROLE`・`GRANT`・`CREATE POLICY`・`CREATE TRIGGER` のあと。`CREATE FUNCTION` は guarded にならない。受け皿 #3713）は、受理側の全形を 1 つの固定文言の `0A000` で拒否する。存在しない表は名前解決の段で `42P01`（他テナントの有無で一致）、他テナントだけが持つ SCHEMA の名指しは誰も持たない世界と同じ応答。
- **観測した差（不具合の疑い。src は修正しない）**: `EXPLAIN (FORMAT JSON)` を付けた複数の `WHEN` 句を持つ `MERGE` は `XX000: internal error: EXPLAIN plan has a conflicting attribute key` になる（autocommit・DDL 済みの Tx のどちらでも。`WHEN` 句が 1 つの形は成功する）。DDL 済みの Tx 固有ではなく、他テナントの情報も含まない。誤りを正しいとして固定せず、越境行列の `MERGE` は `WHEN` 句 1 つの形にした。受け皿の起票は承認が要るため、PR 本文の対象外に記す。
- **新設テスト**: `sql_t40_up/sql4050_{common,triggers,acceptance,tenants,rejections}.rs`。
- **対象外**: 拡張クエリ・束縛ロールは #4049、wire の psql 形・暗黙 Tx は #4051、残る拒否の理由の記録と `tracked: #3694` の解消は #4052、ビュー経由 `EXPLAIN` の受理は #3769、部分クエリの `MERGE` の元は #3691、guarded の受理は #3713、PG17 の実機照合は #3533・#3698。

## #4049 の実装記録（DDL 済みの Tx の `EXPLAIN` の残形の拡張クエリ・束縛ロール・巻き戻し・テナント境界の固定。テストのみ。SQL-80・SQL-76 のポインタ。親 #3694）

- **変えていないもの**: src・依存・`unsafe`・公開 API・CI 構成・wire-server。既存の `sql3775`〜`sql3778`・`sql4043`〜`sql4048` のテストも編集していない。
- **対象の形**: #3775 の VERBOSE、#3776 の具体化 CTE・再帰 CTE・CTE を入力にする JOIN、#3777 の `UPDATE ... FROM`・`DELETE ... USING`、#3778 の `MERGE`、素の `EXPLAIN`・`EXPLAIN ANALYZE`・`EXPLAIN (FORMAT JSON)`。`$n` を含む形（Describe(S) の `Parameterized` 経路）と含まない形（`Parsed` 経路）の両方。
- **段の観測**（`sql4049_common.rs` の `stages`）: wire-server の拡張クエリ経路が呼ぶ engine の API を同じ順で呼び、Parse・Describe(S)・refresh・Bind・Describe(P)・Execute の各段の結果（公告列・SQLSTATE・文言・Tx の状態）を個別に記録する。前段が失敗した後段は未到達。Parse の時点は DDL の前・後の 2 通り。
- **拡張クエリの一致**（`sql4049_extended.rs`）: DDL の後に Parse した文は、簡易クエリ・基準（DDL を確定させた世界の Tx）と、Execute の結果・Tx の状態・公告列まで一致する。EXPLAIN 系の公告は `QUERY PLAN` の 1 列（`FORMAT JSON` は型 `json`）。DDL の前に Parse した文は、新しい列を Parse で名指しする形だけ Parse が `42703`、他は後 Parse と同じ。
- **Describe の読み取り元**: 同じ Tx で作った表を名指しする文は Describe で受理され（確定済みカタログなら `42P01`）、同じ Tx で DROP した表を名指しする文は Parse の前後どちらでも `42P01`（確定済みカタログなら通る）。VERBOSE の `output:` に同じ Tx の列が出る。
- **観測した差（受理側。いずれも DDL の有無によらない既存の挙動）**:
  - `EXPLAIN (FORMAT JSON) UPDATE ... RETURNING <新しい列>` の Describe は、RETURNING の列を検証せず `json` の 1 列を返す。列が無ければ失敗するのは Execute の段（`42703`）。
  - `$n` を伴うオプションつき `EXPLAIN` と、`MERGE` の SET 句の `$n` は Parse で `42601`。DDL の有無によらず同じ。
  - CTE の本体の WHERE（`id = 1` 形）と、結合形 DML の USING 句の SCHEMA 修飾の表は、簡易クエリでも構文の段で `42601`（SCHEMA 修飾の存在検査は `SELECT` の形で行った）。
- **版ゲート**: Bind の後に DDL・`ROLLBACK TO` が入った portal の Execute は固定文言の `0A000` で `Failed`（意図的。『#3822 の実装記録』）。DDL の前の SAVEPOINT へ戻せば古い portal も再び通る。Bind し直せば通る。`ROLLBACK TO` は DDL の後の SAVEPOINT でも版を進めるため、その前に Bind した portal は拒否される。
- **残る拒否と段**: `removed`・`schema_changed`・guarded・部分クエリの元の `MERGE` は Execute の段で固定文言の `0A000`（Describe・refresh・Bind は通る）。ビューを含む形は、DDL の後に Parse すれば Parse、前に Parse すれば Describe(S)・refresh で固定文言の `0A000`。どの段でも他テナントの行の有無で文言は変わらず、名前・値を含まない。書き込みも台帳（`USING OPERATION_ID`）も残らず、ROLLBACK の後に同じ ID の再送が適用される。
- **束縛ロール**（`sql4049_roles.rs`）: 運用者・運用者権限つきの束縛ロール・初期ロールの全権限（＋運用者権限）は、簡易・拡張とも 3 世界（DDL を積んだ Tx・確定世界の Tx・確定世界の autocommit）で結果まで一致する。ACL の主体（SELECT のみ・書き込み権限つき）は、簡易クエリが 3 世界で一致し、拡張クエリは DDL 済みの Tx で Parse の段の固定文言の `0A000`（#3744 の安全弁。受け皿 #3713）。権限の拒否になる形は基準と同じ `42501`。付与なし・REVOKE 済みの主体は、どの形・世界・入口でも同じ `42501`（存在しない列を含む文も権限が先）。
  - **観測した差（安全側）**: 付与なしの主体が、同じ Tx で所有者が作った表を名指しすると `42P01`（基準では `42501`）。存在を見せない側の差で、他テナントの情報は出ない（受け皿 #3713）。基準は存在する表に `42501`・存在しない表に `42P01` を返す（PG と同じ）。
  - 他テナントだけが持つ SCHEMA 修飾の表は、誰も持たない SCHEMA と同じ文言（`3F000`。SCHEMA 名を除く）。
- **巻き戻し**（`sql4049_rewind.rs`）: COMMIT の後に Bind し直した準備済み文は基準と一致する。ROLLBACK・DDL の前の SAVEPOINT への `ROLLBACK TO` の後は、巻き戻した列が見えない（`42703`。名指ししない形は影響なし）。DDL の積み直しで基準と一致する。DDL の後の SAVEPOINT への `ROLLBACK TO` は DDL を残し、SAVEPOINT の後の ANALYZE の書き込みだけを取り消す。Execute の失敗で `Failed` になった Tx は `ROLLBACK TO` で復帰し、同じ文の再送が基準と一致する。
- **テナント境界**（`sql4049_tenants.rs`）: alice・bob・carol で、他テナントの行・同名の SCHEMA・表が alice の全段の観測に現れず、未コミットの書き込み・足した列が別セッション・他テナントから見えない。COMMIT の後も bob・carol の行・件数は確定値のまま。
- **新設テスト**: `sql_t40_up/sql4049_{common,extended,roles,rewind,tenants}.rs`。
- **未実施・対象外**: トリガ発火の一致・越境の全面行列・残る拒否の個別固定は #4050、wire の psql 形・暗黙 Tx・wire の拡張クエリは #4051、残る拒否の記録は #4052、PG17 の実機照合は #3533。ACL の主体の拡張クエリの受理は #3713。

## #4052 の実装記録（DDL 済みの Tx の `EXPLAIN`・`COPY` の残る拒否の記録と `tracked: #3694` の解消。SQL-80・SQL-76 のポインタ。親 #3694）

- **変えたもの**: 注記とコメントだけ。src の挙動・依存・`unsafe`・公開 API・CI 構成・wire-server は変えていない。拒否固定テストの本体・期待値は変えていない。前の記録（#4050 の表の「#4052」のセル等）は書き換えず、残る拒否の記録は本節を正とする（#4046 の記録と同じ作法）。
- **DDL によらない拒否（意図的）**: 次の 3 形は autocommit でも DDL 済みの Tx でも同じ `0A000` で、DDL 済みの Tx 固有ではない。黙って VERBOSE なしへ縮退しない fail-closed を保つ。DDL 済みの Tx は、DDL を確定させた世界の Tx・autocommit と同じ SQLSTATE・文言になる（`sql4050_acceptance.rs` が固定）。

  | 形 | 入口 | SQLSTATE | 固定文言 |
  | -- | ---- | -------- | -------- |
  | `EXPLAIN (ANALYZE, VERBOSE)`・`EXPLAIN ANALYZE VERBOSE` | `sql::explain_options` | `0A000` | `EXPLAIN ANALYZE with VERBOSE is not implemented yet` |
  | `EXPLAIN (VERBOSE, FORMAT JSON)` | `core.rs` の FORMAT JSON の振り分け | `0A000` | `EXPLAIN FORMAT JSON is not supported with ANALYZE or VERBOSE` |
  | `EXPLAIN (VERBOSE) INSERT ... SELECT` | `core.rs` の VERBOSE の振り分け | `0A000` | `EXPLAIN VERBOSE is not supported for this statement yet` |

  autocommit を含めてこれらを受理するかは別の設計判断で、本 Issue の範囲外（根拠は `explain-search-engine-exposure.md` の #2060 追記。前例は「#3695 の実装記録」の「DDL に依らない拒否」）。
- **付け替えた注記**: `sql3718`・`sql3735` は `#3694` を除去（表に該当の行は無かった）。`sql4050_acceptance.rs` は `#4052` を `intentional:` へ。`git grep -E 'tracked:.*#3694\b' -- crates` は 0 件。表の他の行は子 #4043・#4044・#4046 が外し済み。
- **コメント**: `core/txn_ddl.rs` の `EXPLAIN` 分岐のコメントを現状（#3743 で `USING PLAN` の `SELECT` 本体は結線済み）へ更新、`sql3773` のモジュールコメントの列挙を明確化。`explain_verbose_exec.rs`・`temp_route.rs`・wire 側のモジュールコメントは確認し変更不要。
- **`tracked: #3533` の確認**: 該当なし。`sql3717` に `EXPLAIN`・`COPY` の行は無く、他の `#3533` 注記はビュー（#3769）・同名再作成（#3784）・他テナントの SCHEMA 名指しで、付け替え対象ではない。
- **越境の対応**: 結合形 DML・`MERGE`・CTE は `sql4050_tenants.rs`、拡張クエリの `COPY`・`USING PLAN` の VERBOSE は `sql4045`・`sql4046`・`sql4049_tenants.rs` が担う。`dropped` の素の `EXPLAIN`・簡易 `COPY` と `EXPLAIN INSERT ... SELECT` の 3 テナント行列の新設は本 PR では行っていない（対象外）。
- **親 close 前の突合**: `scripts/check_issue_closeout.sh 3694` は `untracked=42 closed-only=68 cycles=4 ok=46`（終了コード 1）。CYCLE は #3548↔#3550・#3695↔#3743・#3773↔#3774・#4043↔#4048。#4047 が親 #3694 に委ねた項目と #4050 の観測差（受け皿なし）は、起票・追記にユーザー承認が要るため未実施。親 close 前に人が判断する。

## #4029 の実装記録（Tx 内の SCHEMA 配下の索引・`DROP TABLE`・`ALTER TABLE` の入口別・主体別・`REVOKE` 後の観測の固定。テストのみ。SQL-80・TABLE-27 のポインタ。親 #3699）

- 本番コードの変更なし。結合テスト `sql4029_entries`・`sql4029_roles`・`sql4029_tenants`（束ね先 `sql_t40_up`）、wire の `sql4029_txn_schema_ddl_entries`（束ね先 `wire_proto`）、単体テスト（`schema_recheck_tests`）を足した。
- **比較の基準**: 同じ DDL を autocommit で確定させた世界（DDL を積まない Tx と autocommit）。結果の文言・タグ・Tx の状態・確定後の状態（行・列・索引名の有無）で比べる。

### 入口別の結果（実測）

DDL は `CREATE INDEX`・`CREATE UNIQUE INDEX`・`DROP INDEX`・`DROP TABLE`・`ALTER TABLE`（`ADD COLUMN`・`DROP COLUMN`・`SET NOT NULL`・`ADD CONSTRAINT UNIQUE`）。後続文は `SELECT`・`INSERT`・`UPDATE`・`DELETE`。

| 入口 | 結果 |
| ---- | ---- |
| DDL 自体（簡易・拡張・暗黙 Tx） | autocommit と一致（タグ・確定後の状態） |
| 後続文（簡易） | `DROP INDEX` の後だけ固定文言の `0A000`（`removed`）。他は一致 |
| 後続文（DDL の後に Parse・DDL の前に Parse の拡張） | 索引の作成の後は固定文言の `0A000`（`schema_relations_created`。受け皿 #3700）。`DROP INDEX` の後も `0A000`。`DROP TABLE` の後は `42P01`（oracle と一致）。`ALTER TABLE` の後は一致 |
| 暗黙 Tx（`DDL; 後続文`・`後続文; DDL`） | 受理される組は一体で確定。拒否される組はメッセージ全体が戻る |
| `COPY FROM`・`COPY TO` の DDL の後 | `DROP INDEX`・`DROP TABLE` の後は固定文言の `0A000`（後者の受け皿 #3693）。他は一致 |

- 「COPY の後」は、同じ Tx で `COPY s.t FROM STDIN` を流した直後に DDL を流す形（字義どおり）で固定した。比較対象は COPY を確定させてから DDL を autocommit で流した世界。重複本文を COPY した後の `CREATE UNIQUE INDEX`・`ADD CONSTRAINT UNIQUE` は両方で `23505` で、Tx では COPY ごと戻る。補助として DDL の後の COPY も上表のとおり固定した。
- 失敗した Tx の `COMMIT` は `25P02` を返して全体を戻す（autocommit の世界と状態を比べるのは成功した組だけ）。

### 束縛ロールの主体別

| 主体 | 構成 |
| ---- | ---- |
| 運用者権限つき（RoleDdl） | ロール ID 1・`allow_ddl` |
| 初期ロールの全権限（Bootstrap） | ロール ID 1・`grant_bootstrap_all_privileges`（DDL 権限なし） |
| DDL 権限のみ（DdlOnly） | ロール ID 2・`allow_ddl`・ACL の付与なし |
| 権限なし（NoPriv）・USAGE のみ（NoDdlWithUsage） | ロール ID 2 |

- 5 主体 × 各形（対象の有無・SCHEMA の有無・`IF EXISTS`）× {簡易・拡張} の応答は autocommit と一致する。
- DDL 権限の無い主体は、SCHEMA が有る形のすべて（対象の表・索引の有無によらず）で同じ `42501`。権限の検査は未対応形の拒否より先に効く（#3715 以降の検査形は ENUM 型の列の追加）。
- SCHEMA 自体が無い形は、権限の無い主体にも名前解決の応答（`3F000`）で、autocommit も同じ。自テナントの SCHEMA 名の有無の差であり、他テナントの情報ではない。扱いの判断は報告事項に残した。
- DDL 権限のある主体の `DROP EXPRESSION` は #3715 で受理し、autocommit と同じ応答。

### 同じ Tx の `REVOKE` の後の `42501`（実測）

SQL 経由では観測できない。構成と結果は次のとおり。REVOKE の後の DDL は、DDL 権限が所有者相当のため引き続き SQL 経由では観測できない。名前解決（SELECT・DML・EXPLAIN・COPY）の側は #4041 で、所有者以外の REVOKE により固定した。

- 所有者が同じ `SessionTransaction` に `REVOKE USAGE ON SCHEMA s FROM rb` を積み、DDL 権限のみの `rb` が 3 種の DDL を流す: すべて通る（DDL 権限は所有者相当で ACL を引かない）。比較対象の autocommit と一致。
- 初期ロールの全権限の主体・非 DDL ロール（SCHEMA・表の所有者にして USAGE・CREATE を付与しても）: DDL の入口で `42501`（Tx も autocommit も）。
- `SET ROLE rb`: 運用者権限つきの束縛ロールにも通らない（`42501`）。
- 代替: `schema_recheck_tests` に `DROP TABLE` の包みと `ALTER TABLE` の包み（素の列追加）の `REVOKE`・`GRANT` の単体テストを足し、再判定の `42501` を固定した。索引形・採番列の `ALTER TABLE` は既存の単体テストが固定済み。外部キーの参照先の SCHEMA の形は、内部キーを字句層が受けず構築できないため対象外。

### 3 テナント

alice の各入口（簡易・拡張・暗黙 Tx・COPY の後・autocommit）の応答の列は、bob・carol が同名の SCHEMA・表・索引を持つかどうかで変わらない。bob だけの SCHEMA を alice が指した応答も、無い世界と一致し、文言に他テナントの名前を含まない。COMMIT の後も bob・carol の行・列・索引・`public.t` は変わらない。

### 未実施

変異確認（mutation）は本 Issue では行っていない。

## #4030 の実装記録（Tx 内の SCHEMA 配下の索引・`DROP TABLE`・`ALTER TABLE` の中断と世代キャッシュの固定。テストのみ。SQL-80・TABLE-27 のポインタ。親 #3699）

「#3725」「#3746」「#3747」で受け付けた形について、中断（`57014`）と世代キャッシュ（V4）の固定を補う。本番コード・依存・`unsafe`・公開 API・CI 構成は変えていない（`crates/*/src` の差分なし）。

### 中断の掃引（`sql4030_cancel`）

- 方式: 確認点の発火位置 n・`InterruptScope` の n 回目の poll・既に過ぎた期限で DDL 自身を中断する。較正は `checks_seen()` に頼らず（入れ子の期限が回数を戻す）、n を 0 から上げて中断以外の応答が初めて返る n を確認点の総数とする（上限 5000）。
- どの位置でも次を固定: `57014`・Tx は `Failed`・`ROLLBACK TO` で `InTransaction` に復帰・復帰後の probe（行・件数・UNIQUE/NOT NULL/CHECK/外部キーの効き・operation id の再送）が baseline と一致・同じ DDL の再送が中断なしの応答と一致。終端は COMMIT して、同じ DDL を autocommit で流したオラクルの世界（alice・bob・carol の確定後の状態）と一致。
- 変種: 先行 DDL の有無 × 他テナントの有無の 4 通り。応答の種類は `statement timeout`（確認点・期限切れ）と `user request`（poll）の 2 つだけ。
- 較正 `(確認点, poll)` の絶対値（変種 順に 先行 DDL なし/あり × 他テナントなし → あり。先行 DDL ありは `s.t9` を先に作る変種）:

| 形 | 値 |
| -- | -- |
| `CREATE INDEX`・`CREATE INDEX IF NOT EXISTS`・`DROP INDEX`・`DROP INDEX IF EXISTS`・`ADD COLUMN IF NOT EXISTS` | 全変種 (0, 0) |
| `CREATE UNIQUE INDEX`（id・body） | 全変種 (4, 1) |
| `DROP TABLE s.t` | (120, 2)・(122, 2)・(152, 2)・(154, 2) |
| `DROP TABLE s.t, public.t2` | (206, 2)・(208, 2)・(254, 2)・(256, 2) |
| `DROP TABLE s.q CASCADE`（子 `s.k` が外部キーで参照） | (114, 2)・(114, 2)・(132, 2)・(132, 2) |
| `DROP TABLE s.q RESTRICT`（依存先ありで `2BP01` の拒否） | (15, 1)・(17, 1)・(29, 1)・(31, 1) |
| `DROP TABLE IF EXISTS`（対象なし） | 全変種 (1, 1) |
| `ADD COLUMN`（既定値あり・NOT NULL 既定値あり）・`SET DEFAULT`・複数アクション | 全変種 (1, 1) |
| `DROP COLUMN` | (3, 2)・(3, 2)・(5, 2)・(5, 2) |
| `SET NOT NULL` | 全変種 (5, 2) |
| `ADD CONSTRAINT UNIQUE` | (6, 2)・(6, 2)・(8, 2)・(8, 2) |
| `ADD CONSTRAINT CHECK` | 全変種 (5, 2) |
| `ADD CONSTRAINT FOREIGN KEY` | (38, 17)・(42, 19)・(68, 31)・(72, 33) |

- CASCADE・RESTRICT の形は、外部キー付きの親子 `s.q`・`s.k` を対象にする。観測は `s.k` への不整合挿入（外部キーの効き）・`s.q` の行削除・両表の行で、巻き戻し後と確定後（RESTRICT は拒否のため ROLLBACK で閉じ、オラクルと一致）に比較する。
- 他テナントの行の走査の分だけ確認点の総数が増える（`DROP TABLE`・`DROP COLUMN`・`ADD CONSTRAINT UNIQUE`・外部キー）。応答の種類は変わらない。
- 確認点を通らない形（A2）: 上表の全変種 (0, 0) の形は、位置 0 の発火・既に過ぎた期限でも中断されず、中断なしと同じ応答になり、何も書かない。SQL 層に再判定（SCHEMA の生存・USAGE）の確認点は見つからず、再判定の段は確認点を通らない側。なお `CREATE INDEX`・`DROP INDEX` は Tx の中で確認点を 1 つも持たない。
- 拡張クエリ: 代表 3 形（`CREATE UNIQUE INDEX`・`DROP TABLE s.t`・`ADD COLUMN`）を Parse・Bind・Execute の全体で掃引。どの位置でも `57014`・`Failed`・部分適用なし・`ROLLBACK TO` で復帰し、完了した応答は簡易クエリと同じ。確認点の総数は簡易クエリ以上。
- `DROP TABLE` の後は、同じ Tx の中で SCHEMA 配下の表への後続の読みが受け付けられない（既存の拒否）。このため観測は DROP の前に取る。
- 実時間に依存する確認点は見つからなかった（すべて回数で発火できる）。単独バイナリは作っていない。

### 世代キャッシュ（`sql4030_cache_reuse`）

alice・bob・carol が SCHEMA `s` の `s.vt`（ベクトル表）と `s.vt2` を持つ。確定済みの KNN の順位（alice `3;1;2`・bob `3;2;1`・carol 空）で各セッションのキャッシュを温めてから、Tx に `ADD COLUMN extra`・`CREATE INDEX vt_tag`・行の書き込み・`DROP TABLE s.vt2` を積む。

- A（ROLLBACK）・B（`ROLLBACK TO` → COMMIT）・D（DDL を中断 → `ROLLBACK TO` → ROLLBACK）: Tx の間も後も、別セッションと他テナントの順位・件数・`extra` 列の不在・`vt2` の存在・索引の不在は確定済みのまま。世代を再利用する別の書き込みを COMMIT した後の順位は `1;2;3`。
- C（COMMIT）: COMMIT の後にだけ、列・索引・書いた順位（`3;2;1`）・`vt2` の不在が見え、他テナントは変わらない。
- E: 取り消した列と同名の列を別の型で足しても、取り消した値は出ない。他テナントの印は応答に現れない。
- 対象外: HNSW・スカラー索引のキャッシュ（opt-in の core が要る。#3977・#4048 と同じ判断）。wire 層の中断（時間依存になるため対応しない。#3739 と同じ判断）。

### 確認した変異

`SqlArenaCache::lookup` の世代の一致判定を常に真にすると、`sql4030_cache_reuse` の A・B・C・D が落ちる（確認後に元へ戻し、`crates/*/src` の差分なし）。確認点を外す変異は取っていない。

### 対象外

本節の対象外: #4024〜#4027 で受け付けた形の中断・キャッシュと新しい形の受理は #3699、残る拒否の注記の整理は #4031、PostgreSQL 17 の実機との照合は #3533。

## #4032 の実装記録（同じ Tx で作った SCHEMA の配下に表・型を作った後の簡易クエリの受理。SQL-80・TABLE-27 のポインタ。親 #3700）

### 目的と決定

- 目的: #3749 が固定文言の `0A000` で閉じていた「SCHEMA を足した Tx で配下へ表・型を作った後」の SELECT・DML・EXPLAIN・COPY を簡易クエリで受理する。拡張クエリは閉じたまま。
- 閉じていた理由: 未修飾名の解決が確定済みカタログを読み、同じ Tx の SCHEMA を飛ばして `public` の同名の表・型へ落ちる。
- D1: `schema_added` のみの Tx（`ddl_schema_added_only`）の簡易クエリは、CTAS・一時表の作成を除く全文で `search_path` の解決の読み取り源を共有 write txn にする（`schema_added_path_src`）。鍵は印（`schema_added_then_populated`）ではなく `ddl_schema_added_only` にし、印の立て忘れが fail-open にならない。空の SCHEMA の間の結果は #3748 と変わらない。
- D2: 簡易 `COPY` の未修飾名の解決も同じ読み取り源にする（`copy_path_src`、`copy_path_rewrites_src`）。
- D3: 許可ゲートの populated の絞り込み（`check_post_ddl_statement`）と `check_post_ddl_copy` の populated の項を撤去した。受理の範囲は `schema_added_allows` と同じ。
- D4: 拡張クエリは同じ変更で閉じたままにする。`check_prepared_portal_after_ddl_inner` の閉鎖条件へ populated を足し（Execute・拡張 COPY が共有）、Describe（`check_post_ddl_describe`）は DDL・Tx 制御・`SET`/`SHOW`・`CREATE TABLE`・`CREATE TYPE` 以外を閉じる。拡張の Parse は確定済みカタログで解決するため、Describe を閉じないと `public.t` の列を公告しうる。副作用として、拡張の `SELECT` の拒否は Describe の段になり Tx は `Failed` にならない。
- D5: 印は単調のまま（`WriteMarks` に入れない）。解決の正しさは印に依らず writer の内容に追随するので、`ROLLBACK TO` の後の簡易クエリはオラクルと一致する。印が残す効果は拡張の閉鎖だけ（受理は広がらない）。

### 入口別

| 入口 | populated の Tx |
| ---- | ---- |
| 簡易クエリ（SELECT・DML・EXPLAIN） | writer で解決して受理 |
| 簡易 COPY（FROM STDIN・TO STDOUT） | writer で解決して受理 |
| 拡張の Parse・Describe | 受理（#4033） |
| 拡張の Execute | 受理（#4033。SEQUENCE の関数を呼ぶ文は閉じたまま） |
| 拡張 COPY（`arm_copy_target`） | #4034 で受理（簡易クエリと同じ範囲） |
| 列挙外の形（結合 DML・MERGE（表・型を作った後。#4035 は空の SCHEMA だけの Tx を受理済み）・`current_schema()`・SCHEMA 以外の DDL。データ変更 CTE・CTAS は #4036 で受理済み） | 閉じる（`0A000`）。#3700・#4037・#3699 |

### 読み取り箇所の再監査

- 検証・ビュー展開・ACL の読み取り源は従来どおり確定済みカタログに重ね見を重ねたもので、変えない（`parse_tokens_gated` は `as_read()`）。
- `search_path_may_hold_tenant_schema()` は構文だけで判定する。
- 束縛ロールの権限ゲートは確定済みカタログを読むため、緩めていない。

### 既知の差

- 新 SCHEMA 配下の名前のエラー表示（`42P01`・`42P07`）は `s.t` が `t` と出る。SQLSTATE は一致。#4037 で解消。

### 固定したテスト

- engine: `sql4032_matrix`（オラクルとの一致と絶対値。path 3 形・作成の形 5 種）・`sql4032_rewind`（COMMIT・ROLLBACK・`ROLLBACK TO` 3 位置）・`sql4032_boundaries`（3 テナント・不可視性・世代キャッシュ・拡張の閉鎖・COPY）。`sql3749_after`・`sql3749_create` の pin は受理へ更新した。
- wire: `sql4032_txn_schema_populated`（psql 形のタグと ReadyForQuery・拡張 Execute の `0A000`）。

### 未実施・対象外

- 束縛ロール（ACL の照会が要る主体）の行列の個別の固定は未実施。拡張クエリ #4033（拡張 COPY は #4034 で受理済み）、表・型を作った後の結合 DML #3700、`current_schema()` と表示名 #4037（データ変更 CTE・CTAS は #4036 で受理済み）。

## #4038 の実装記録（Tx 内の `DROP SCHEMA`・`ALTER SCHEMA ... RENAME TO` の後の SELECT・DML・EXPLAIN・COPY の扱い。SQL-80・TABLE-27 のポインタ。親 #3700）

注: SCHEMA 配下の `DROP`・改名・`SET SCHEMA` と空の SCHEMA の `DROP SCHEMA` の後の閉じ方は、「#4338 の実装記録」で受理に改めた。

本節は挙動を変えない。同じ Tx で SCHEMA を削除・改名すると `schema_reshaped` の印が立ち、後続の文は `0A000` の固定文言で閉じる。形ごとに「意図的な拒否」か「受理候補」かを仕分け、拒否を固定するテストの注記を付け替えた。要素つき `CREATE SCHEMA` の後は本節の対象外（#3701・#3825。注記の整理は #4042）。

### 実測（本実装。`sql4038_reshaped`）

文: SELECT・`SELECT 1`・`current_schema()`・INSERT・UPDATE・DELETE・TRUNCATE・`INSERT ... SELECT`・`EXPLAIN`・`EXPLAIN ANALYZE`・`EXPLAIN INSERT`・`COPY FROM`・`COPY TO`。入口は簡易クエリ・拡張クエリ（DDL の後に Parse）・拡張クエリ（DDL の前に Parse）。

| 形 | 文 | SQLSTATE | 固定文言 | Tx の状態 |
| -- | -- | -------- | -------- | --------- |
| `DROP SCHEMA`（空）・`DROP SCHEMA ... CASCADE`・`ALTER SCHEMA ... RENAME TO` | 公開の無関係な表を指す SELECT・DML・EXPLAIN | `0A000` | `not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet` | 全入口で `Failed` |
| 同上 | `COPY FROM`・`COPY TO` | `0A000` | `not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet`（SCHEMA の語を含まない） | 全入口で `Failed` |
| `RENAME` | 旧名の修飾名 `s0.t` | `0A000` | SCHEMA の文言 | 全入口で `Failed` |
| `RENAME` | 新名の修飾名 `s9.t` | `3F000` | `schema does not exist: s9` | 簡易 `Failed`・拡張 `InTransaction`（Parse 前は Parse の失敗） |
| `CASCADE` | 消えた SCHEMA の表 `s0.t` | `42P01` | `undefined table: s0.t` | 簡易 `Failed`・拡張 `InTransaction` |

- 文言は名前・存在・件数を含まない。他テナント（bob・carol）の同名 SCHEMA の有無・対象の有無で変わらない（`sql4038_tenants`）。alice の未コミットの DROP・RENAME は他テナントから見えず、ROLLBACK で行・SCHEMA は元に戻る。
- 受理するには、名前解決の読み取り元を確定済みカタログから write txn へ替える結線が要る: `with_search_path_lookup_src`・`writer_path_src`（未修飾名）、`schema_resolver_for_src`・`qualified_schema_writer`（修飾名）、`insert_select_writer`、`arm_copy_target`・`validate_copy_tokens`（COPY）、Bind の再解決、`schema_visible_for`・`scrub_error_for_tenant`（`current_schema` 系と表示名。#4037）、CASCADE ではビュー展開・FK・DEFAULT `nextval` の依存。

### 判断（本 Issue）

| 形 | 判断 | 注記 | 理由 |
| -- | ---- | ---- | ---- |
| `DROP SCHEMA ... CASCADE`（配下に表等がある） | 意図的な拒否 | `intentional:` | 確定済みカタログには消えた関係がまだ見え、修飾名・`search_path`・ビュー展開・FK・DEFAULT `nextval` が消えた関係へ解決する fail-open になりうる |
| `ALTER SCHEMA ... RENAME TO` | 意図的な拒否 | `intentional:` | 確定済みカタログは旧名で解決し新名を知らない。旧名で Tx から見えない関係を読み書きでき、`search_path` の解決順も変わる |
| `DROP SCHEMA`（空・RESTRICT） | 受理候補。オーナー確認待ち | `tracked: #3700` | #3748（空の SCHEMA の作成）と対称で、消えても既存の関係の `search_path` 解決は変わらない。受理には上の結線が要り、`current_schema` 系（#4037）と版の食い違う portal は閉じたままにする。受け皿の起票はユーザー承認を経る |
| Bind の後に DDL が入った portal の Execute | 既存の記録（#3822）に従う | 重ねて決めない | |

拒否は過剰拒否側で誤った結果を返さず、テナント境界・権限は緩めていない。PostgreSQL 17 は受理するため既知の差である。見直す場合は別 Issue（起票はユーザー承認）。

### `ROLLBACK TO`・3 テナント

`sql3726`（`reshaped_mark_survives_rollback_to`）が、印は `ROLLBACK TO` で戻らず受理が広がらないことを固定している（残存を確認）。3 テナントは `sql4038_tenants`。

### PostgreSQL 17 との照合

本節では `scripts/pg17_compare.sh` を流していない（未照合）。`CASCADE` で消えた表の `42P01` が PostgreSQL 17 と同じ SQLSTATE であることは #3698 の実測に拠る。`COPY` と 3 テナントは同スクリプトの照合範囲外（サブプロトコル非対応・単一テナント）。

### 付け替え表

| テスト | 注記 | 理由 |
| ------ | ---- | ---- |
| `sql3554_txn_extended_after_object_ddl` の `DROP SCHEMA ... CASCADE` の 3 件 | `tracked: #3533` → `intentional:` | CASCADE の拒否。アサーションは不変（古いコメントのみ修正） |
| `sql3748_rejections::reshaped_in_either_order_stays_closed`・`sql3726_txn_schema_marks::reshaped_mark_survives_rollback_to` | `tracked: #3700` に `intentional:` を追加 | 空の DROP（受理候補）と RENAME（意図的）が同居 |
| `sql3723::extended_copy_after_schema_ddl_is_still_rejected`・`sql4044`・`sql4046` の該当テスト | 変えない（`tracked: #3700`） | 空の DROP のため受理候補 |
| `sql3743_rejections`・`sql3550_txn_explain_copy` | 変えない | 要素つき作成の形で、DROP・RENAME を含まない（#3701・#3825・#4042） |

### 未固定

`SELECT ... USING PLAN` と `EXPLAIN ... USING PLAN` は、ベクトル表が要るため本節の行列に含めていない（#3743 の固定が要素つき作成の形で担う）。DROP・RENAME の後の同形は未固定で、受け皿は #3700。

### 対象外

受理の実装（受理候補のオーナー確認後。起票はユーザー承認。それまで #3700）、matview を含む `DROP SCHEMA CASCADE` は #3703、要素つき `CREATE SCHEMA` は #3701・#3825、SCHEMA 配下の表の `DROP TABLE` の後は #3693、`current_schema()` と `42P01` の表示名は #4037、リポ全体の `tracked: #3700` の解消は #4042。

## #4035 の実装記録（CREATE SCHEMA だけを積んだ Tx の結合 DML とその EXPLAIN の受理。SQL-80・TABLE-27 のポインタ。親 #3700）

- 目的と根拠: `schema_added` のみの Tx は既存の関係の名前解決が確定済みカタログと変わらない（#3748 の根拠）。このため DDL 済みの Tx（#3718・#3735・#3736・#3777・#3778・#4043）と同じ実行本体・同じ形の述語で結合 DML を開く。
- 変更は `core/txn_ddl.rs` の 2 層:
  - 許可ゲート `schema_added_allows`: 結合 DML 3 形と、EXPLAIN 系の DML 判定を DDL 済みの Tx と同じ唯一の述語 `post_ddl_explain_dml_allowed` に替えた。`EXPLAIN (VERBOSE)`・`EXPLAIN (FORMAT JSON)` はゲートが中身へ再帰するため、結合形も開く（#4043 と揃う）。
  - 本体の腕: `UPDATE ... FROM`・`DELETE ... USING`・`MERGE` の `!schema_changed` を `(!schema_changed || added_only)` に替えた。形の判定は `joined_dml_shape_allowed` に寄せ、ゲートと腕で共有する（ゲートが腕より広がらない）。
- 一時表: 一時表だけの `UPDATE ... FROM`・`DELETE ... USING` は DDL 済みの Tx と同じく開く。一時表へ振り分けた `MERGE` は腕の `!temp_routed` で閉じたまま。
- populated（追加した SCHEMA の配下へ表・型を作った後）では、結合 DML とその EXPLAIN を `is_joined_dml_or_explain` で明示的に閉じる。未修飾名の点照会が確定済みカタログで `public` の同名の表へ落ちうるため（fail-open の防止）。受け皿は #3700。
- 残る拒否と受け皿: ビュー元・ビュー対象は #3691 系、権限系は #3713、`removed` は #3782、`schema_reshaped`・populated は #3700。
- 固定したテスト: engine の `sql4035_joined`（オラクル一致・簡易/拡張・`search_path` 3 形・EXPLAIN 各種・新 SCHEMA 配下の `42P01`・閉じたままの形・巻き戻し・3 テナント）、wire の `sql4035_txn_schema_added_joined`。
- 更新した既存の拒否固定: `sql3718`・`sql3735`・`sql3736`・`sql3777`・`sql3778`・`sql3970`・`sql4043`・`sql4049`・`sql3748_rejections`・`sql3717` の `CREATE SCHEMA s1` 行を、拒否が残る `schema_reshaped` の形（要素つき作成）へ移した。受理側は `sql4035_joined` が固定する。

## #3820 の実装記録（要素つき CREATE SCHEMA の名前解決の準備を write txn の読み取り元でも行えるようにする。SQL-80 のポインタ。親 #3701）

挙動を変えない土台の追加。DDL 済みの Tx で要素つき `CREATE SCHEMA` を受理する後続（#3701 の子）が `Some(w)` を渡して使う。

### 読み取り元の渡し方

- 準備の入口に `writer: Option<&redb::WriteTransaction>` を足した（#3728 と同じ規約。`None` は確定済みカタログ、`Some(w)` は共有 write txn）。
- 統合入口 `prepare_create_schema_elements_src` が、権限ゲート、所有者の解決（`owner_ddl::resolve_schema_owner_src`）、`require_owner_is_current_role`、要素の名前解決（`prepare_schema_elements_src`）をこの順で行う。要素の名前解決の読み取り元は SCHEMA の解決器（`schema_resolver_for_src`）と `search_path` の照会（`with_search_path_lookup_src`）。`Some(w)` のとき、重ね見が張られた区間でも fail-closed にならないよう、`w` 自身を点照会の窓口にも渡す。
- 既存の入口 `prepare_schema_elements`・`resolve_schema_owner`・`resolve_schema_owner_in_txn` は挙動を変えずに残した。

### 本番の呼び出し元

- autocommit の実行本体は統合入口に `None` を渡す。判定順・SQLSTATE・文言は従来どおり。
- DDL 前の Tx の腕は構造を変えない。所有者は従来どおり write txn で解決し（同じ Tx の `CREATE ROLE` を反映）、要素の名前解決は `None`。統合入口に `None` を渡すと所有者が確定済みの読みへ変わり回帰するため使わない。`has_ddl() || has_function_ddl()` の門と固定文言も不変。

### 申し送り（write txn の経路が見ないもの）

- 同じ Tx で作った関数（`has_function_ddl`）は write txn にも確定済みカタログにも無い（セッションのレジストリ）。要素の `DEFAULT f()` やビュー本文の関数が対象。
- 同じ Tx で作った表の見え方は読み取り元ではなく文の区間の重ね見が決める。重ね見の外では `Some(w)` でも `None` と同じ結果になる（単体テストで固定）。
- 作成本体の `create_table_element_in_txn` は ENUM 型を確定済みカタログから引く。準備を `Some(w)` にしても、同じ Tx で作った型は作成時に見落とす。
- 準備は既存表の列定義を読まない。足した列は結果を変えない（固定済み）。
- 重ね見が張られた文の区間から `Some(w)` で呼ぶ経路は、単体テストが重ね見を明示的に張る 1 件だけ。結合テストで確かめる必要がある。
- 受け皿はいずれも #3701（DDL 済みの Tx の要素つき `CREATE SCHEMA` を受理する子）。`tracked:` 注記の付け替えは無い。

### 固定したテスト

`core/schema_elements/source_tests.rs`: 同じ Tx の SCHEMA（`3F000` と解決の差）、重ね見の内外での表、ロール（`42704` と所有者不一致の `0A000`）、足した列の同値、DDL 無しの Tx での両読み取り元の同値（成功・不在 SCHEMA・`public` を隠した path・一時表・構文語衝突を含む複数の形）、3 テナント（他テナントの SCHEMA・表・ロールの有無で結果・文言が変わらない）、DDL 後の固定文言の拒否。

### 対象外

DDL 済みの Tx での受理と、上の申し送りの修正は #3701 の子。

## #3819 の実装記録（DDL を積んだ Tx の `CREATE OR REPLACE VIEW`。SQL-80・TABLE-41 のポインタ。親 #3701）

> **現状（#4335 で改めた）**: 置換済みのビューの 2 回目の置換と、置換・再作成の後の後続文は受理する（「#4335 の実装記録」）。

- 目的: #3750 と同じ門で、DDL を積んだ Tx の `CREATE OR REPLACE VIEW` を write txn 上の事前検査で受理する。判定の結果と SQLSTATE は DDL を積んでいない Tx と一致させる（`42P16`・`42P17` を含む）。
- 門（writer を取る前）: 関数の DDL・`guarded`・`removed`・SCHEMA の DDL の後は固定文言の `0A000`。述語は `view_precheck_blocked` に寄せ、`CreateView` の腕と共有する。
- DDL を積んでいない Tx は従来どおり確定済みカタログで検査する（#3728 の D2）。
- 積んだ後の判定順（すべて `mark_ddl_started` の前。`replace_view_after_ddl`）:
  - writer 取得 → 作成先の再判定 → 旧定義の取得と本文（新旧）が matview を指すかの拒否 → 列別名 → 循環（`42P17`）→ 宣言検査 → 計画（`plan_replace_view_src(Some(w))`。`42P16`）。
  - 計画と置換が同じ write txn を読むため、CAS・指紋の食い違いは起きない。起きたら `XX000`。
- 本文（新旧）がビューを指す形は #3826 で受理した。matview を指す形は固定文言の `0A000`（受け皿は #3533）。
- 印: 置換、または同じ Tx で消した名前の再作成は `removed` に倒す（`reuses_dropped_name`）。後続の読み取りの受理は #3693。
- 残す拒否: 関数の DDL の後（#3713）、`removed` の後（#3693）、SCHEMA 配下の名前（#3701）。
- テスト: `sql_t40_up/sql3819_txn_replace_view_after_ddl.rs`（オラクル比較の表駆動・COMMIT 後・ROLLBACK・`ROLLBACK TO`・DROP 後の再作成・残る拒否・3 テナント）。`sql3554_txn_object_ddl_forms`・`sql80_txn_object_ddl`・`view_precheck_source_tests` の拒否固定を受理へ更新した。

## #3825 の実装記録（DDL を積んだ Tx の要素つき CREATE SCHEMA。SQL-80・TABLE-27 のポインタ。親 #3701）

- 目的: #3820 の統合入口（`prepare_create_schema_elements_src`）に `Some(w)` を渡し、DDL を積んだ Tx の要素つき `CREATE SCHEMA` を受理する。結果と SQLSTATE は DDL を積んでいない Tx と一致させる。
- 門（writer を取る前）: `view_precheck_blocked` を共有する。関数の DDL・`guarded`・`removed`・SCHEMA の DDL の後は固定文言の `0A000`。受け皿は #3713（関数・guarded）、#3693（removed）、#3700（SCHEMA の DDL）。
- 判定順: `42501` → 作成先の事前検査 → 門 → writer → `prepare_create_schema_elements_src(Some(w))`（権限ゲート・所有者・名前解決）→ `mark_ddl_started` → 作成。事前検査の失敗は印の前に返り、`ROLLBACK TO` で戻せる。
- 作成本体の ENUM の解決元: DDL 後は `WriteTxn`（同じ Tx で作った・消した型を反映）。autocommit と DDL 前の Tx は `Committed` のまま。呼び出しごとに `TableExistenceCache` を新設し、要素間で共有しない。
- 印: 従来どおり `schema_reshaped`。作成後の文は閉じたまま（受け皿 #3700。注記の整理は #4042）。
- 既知の差:
  - 同じ Tx の `CREATE ROLE` は `guarded` を立てるため、`AUTHORIZATION` に同じ Tx のロールを使う形は門で `0A000`（受け皿 #3713）。所有者解決が write txn を読むことは単体テストで固定済み。
  - 拡張 Execute は `schema_relations_created` の後は既存の門で閉じる。
  - 要素の列型は修飾名を受け付けないため、ENUM は `search_path` で解決する形で固定した。
- 名前の再利用が起きない理由: 要素名は新しい SCHEMA の内部キー `#<新 id>.<名前>` になる。同じ Tx の SCHEMA の削除・作成は `schema_changed`、配下の DROP は `removed` で門が閉じるため、削除済み名の再利用の衝突は起きない。
- #3820 の申し送りの消化: 関数は #3713、ENUM は本 Issue で修正、重ね見の経路は結合テストで固定。
- テスト: `sql_t40_up/sql3825_txn_schema_elements_after_ddl.rs`（オラクル比較の表駆動・ENUM・`search_path` の fail-open 検出・COMMIT/ROLLBACK・`ROLLBACK TO`・作成後の閉鎖・残す拒否の固定文言・権限・3 テナント）。単体 `source_tests.rs` の拒否固定を受理へ更新した。
- 注記の付け替え: `sql3554_txn_object_ddl_forms`・`sql80_txn_object_ddl` の SCHEMA の DDL の後の拒否は #3700、関数の DDL の後は #3713。
- 対象外: 関数・guarded の後は #3713、removed の後は #3693、SCHEMA の DDL の後・作成後の文・拡張 Execute の門は #3700。

## #3821 の実装記録（DDL 済みの Tx の列別名つき・CHECK OPTION つき `CREATE VIEW` の入口別・主体別・SAVEPOINT・3 テナントの固定。テストのみ。SQL-80 のポインタ。親 #3701）

production コードは変えない。#3750 の事前検査（「#3750 の実装記録」）の未固定だった組み合わせを、測った値で固定した。

### 比較の基準

- 対象: `BEGIN` → 先行 DDL（SCHEMA の DDL を含まない）→ `CREATE VIEW` を入口別に流し、`COMMIT`。
- オラクル: 先行 DDL を autocommit で確定させた世界の、DDL を積まない Tx で同じ入口。結果・`COMMIT` の応答・確定後の状態（ビューの列と行・同名の再作成の応答）の完全一致と、絶対値（SQLSTATE）を固定する。
- 暗黙 Tx は、先行 DDL と `CREATE VIEW` の複数文メッセージを、先行 DDL を確定させた世界の `CREATE VIEW` 単独と比べる。

### 入口別の結果（実測）

| 入口 | 受理の形 | 別名の過多・重複 | 存在しない列・DROP 済みの表 |
| ---- | -------- | ---------------- | --------------------------- |
| 簡易クエリ | 受理（オラクルと一致） | `42601`・`42701`（Tx は失敗） | `42703`・`42P01` |
| 拡張クエリ（DDL の後に Parse） | 簡易と同じ結果・状態 | Parse 段で同じ文言。Tx の状態はハーネス上は失敗にならない（wire 層は `E`） | 簡易と同じ |
| 拡張クエリ（DDL の前に Parse） | 受理。DDL の後の Parse と同じ | Parse 段で閉じ、状態は基準のまま | Execute 段で簡易と同じ文言 |
| 暗黙 Tx | メッセージ一体で確定 | メッセージ全体が戻る（先行 DDL も残らない） | 同左 |

- 関数 DDL の後・本文がビューを指す形は、どの入口でも固定文言の `0A000`（名前を含まない）。`tracked: #3713, #3693`。

### 束縛ロールの主体別の結果（簡易・拡張で同じ。DDL を積まない Tx は autocommit と文言まで一致）

| 主体 | 別名の受理 | CHECK OPTION の受理 | 別名の過多 | 別名の重複 | 存在しない列 | 先行 DDL を積む |
| ---- | ---------- | ------------------- | ---------- | ---------- | ------------ | --------------- |
| 運用者（未束縛ロール・`allow_ddl`） | 受理 | 受理 | `42601` | `42701` | `42703` | 積める |
| 運用者権限つき（ID 1） | 受理 | 受理 | `42601` | `42701` | `42703` | 積める |
| 初期ロールの全権限（ID 1） | `42501` | `42501` | `42601` | `42701` | `42501` | `42501` |
| ACL の対象（ID 2・`t` に SELECT・INSERT・UPDATE） | `42501` | `42501` | `42601` | `42701` | `42501` | `42501` |

- 権限の無い主体の `42501` は、基表・列・表の有無によらず同じ文言（存在の判別手段にならない）。SCHEMA 自体が無い形は autocommit と同じ `3F000`。
- 過多・重複は構文だけで決まるため、権限の無い主体にも `42601`・`42701` が先に返る（autocommit と同じ。#3750 以前から）。

### ACL の対象が DDL 済みの Tx の事前検査へ届く場合

- 届く経路は #3818 の到達種別のうち、所有する表への実際に変わる `GRANT`（guarded）と所有する SCHEMA の `DROP SCHEMA`（`schema_changed`）。
- guarded の後: ACL の対象は `require_ddl` で `42501`（運用者権限つきの対照は固定文言の `0A000`）。受理へは広がらない。
- `schema_changed` の後: ACL の対象も対照も「after SCHEMA DDL」の固定文言の `0A000`。門が権限検査より先に効くため、権限の有無・対象の有無で文言は変わらず、名前も含まない。
- 拡張クエリは Parse 段・Execute 段のどちらでも同じ結果。`tracked: #3713, #3700`（「#3818 の実装記録」。#4328 で分類を未対応へ改めた）。

### SAVEPOINT の組み合わせ

`SAVEPOINT` の前後の DDL・`CREATE VIEW` の成否・`ROLLBACK TO`・`RELEASE`・失敗後の積み直し・巻き戻し後の列を指す `CREATE VIEW`（`42703`）・失敗した Tx の `COMMIT` で、確定後の状態（ビュー・列・CHECK OPTION の `44000`・同名の再作成 `42P07`）が期待どおりになり、簡易・拡張で一致する。

### 3 テナント

- 既定の SCHEMA の表・ビューは名前が全テナントで共有され、行がテナントで分かれる。alice が作ったビューは bob・carol が自分の行だけを読む。alice のビュー経由の書きは alice の行だけを変える。
- 未コミットの定義は他のセッション・テナントから見えない（`42P01`）。
- bob だけが持つ SCHEMA を指す文は、誰も持たない世界と結果・文言・確定後の状態が完全一致する（簡易・拡張・暗黙 Tx）。

### wire

`wire_proto/sql3750_txn_create_view_precheck.rs`: 簡易と psql `\bind` 形の応答の一致（受理は `T` のまま・拒否は `E`）、名前付き文の DDL 前 Parse、`SAVEPOINT`、複数文メッセージ、3 接続の独立。

### 未実施

変異確認（mutation）は行っていない。`CREATE OR REPLACE VIEW` は #3701・#3819。

### #3727 の実装記録（Tx の guarded の印を DDL の種別ごとに分ける。SQL-80 のポインタ。親 #3713）

- **目的**: 後続の子が種別ごとに後続文を受理できるよう、印を種別に分ける。受理・拒否の範囲は変えない（どの種別でも従来と同じ文が同じ文言で拒否される）。
- **表現**: bool を並べず、種別の列挙 `GuardedKind` と集合型 `GuardedMarks`（ビット集合）にした。`TxnDdlState`・`DdlMarkSnapshot`・`WriteMarks` は集合ごと写すため、種別を足しても写し漏れで印が消える fail-open が構造的に起きない。
  `mark_ddl_guarded` は種別を必須の引数にする。
- **分類**:

  | 種別 | 印を立てる文 | 理由 |
  | ---- | ------------ | ---- |
  | Privilege | `GRANT`/`REVOKE`（対象オブジェクト）・`ALTER DEFAULT PRIVILEGES` | ACL を変える。既定権限は後から作るオブジェクトの ACL を決める |
  | Role | `CREATE`/`ALTER`/`DROP ROLE`・ロールのメンバーシップの `GRANT`/`REVOKE` | `SET ROLE`・権限の継承に効く |
  | Owner | `ALTER ... OWNER TO` | ACL と行セキュリティの両方に効く |
  | Policy | `CREATE`/`ALTER`/`DROP POLICY`・`ALTER TABLE ... ROW LEVEL SECURITY` | どちらも行の可視性の判定が読むカタログ |
  | Trigger | `CREATE`/`DROP TRIGGER` | 発火の判定が読むカタログ |
  | Function | `DROP FUNCTION` | 関数の解決が読むカタログ（`CREATE [OR REPLACE] FUNCTION` は従来どおり印を立てない） |

- **読み手**: すべて和（`has_guarded_ddl`。集合が空でない）のまま。`added_only`・`check_post_ddl_statement`・`check_post_ddl_copy`・`insert_select_writer`・CTAS の腕・`view_precheck_blocked`・`ddl_schema_added_only`。
  - Issue #4149: `check_post_ddl_statement`・`check_post_ddl_copy` は部分集合の述語へ移した（「#4149 の実装記録」）。
- **巻き戻し**: `ROLLBACK TO` と no-op の巻き戻し（`restore_ddl_started`）は集合ごと戻す（schema の印と違い単調ではない）。実際の `CREATE POLICY` の後の no-op の `GRANT role` は、policy を残し role を立てない。
- **後続の子**: 「立っている印の集合が結線済みの種別の部分集合」のときだけ開く形にする。本 Issue では判定関数を足さない。
- **固定したテスト**: `sql::transaction::tests`（種別・`ROLLBACK TO`・no-op・寿命）、`core::txn_security_ddl_tests`（実 SQL の分類。メンバーシップは Role）、`sql_t40_up/sql3727_txn_guarded_kinds.rs`（種別ごとの後続文の固定文言・`ROLLBACK TO`・版一致の拡張クエリの Execute）。`COPY` の入口は `sql3551` 系・`check_post_ddl_copy` 側の既存の固定による。

## #3712 の決定記録（既存列の IDENTITY 変更・採番方式以外の表への ADD COLUMN SERIAL・IDENTITY）

- ポインタ: SQL-80・TABLE-24・TASK-349。親は #3533。#3605 が `0A000` のまま残した 2 つの形について、オーナー決定（2026-12-02。Issue #3712 に記録）を設計記録とテスト注記へ反映する。実装は変えない。
- 実装 Issue に分けた項目は無いので、`tracked:` 注記を新しい Issue へ付け替える作業も無い。

| 項目 | 拒否する形 | SQLSTATE・範囲 | 意図的である理由 | 受け皿 |
| ---- | ---------- | -------------- | ---------------- | ------ |
| (a) 既存列の IDENTITY 変更 | `ALTER COLUMN ... ADD GENERATED {ALWAYS｜BY DEFAULT} AS IDENTITY`・`SET GENERATED`・`DROP IDENTITY`・`RESTART [[WITH] n]`・`SET <SEQUENCE オプション>`・IDENTITY 列の `ALTER COLUMN TYPE` | 構文段の形（`ADD GENERATED`・`SET GENERATED`・`DROP IDENTITY`・`RESTART`・`SET <SEQUENCE オプション>`）は固定文言の `0A000`。Tx 内・autocommit・SCHEMA 配下の表とも。ただし SCHEMA の解決は構文段より先に走るため、不在の SCHEMA（他テナントだけが持つ SCHEMA を含む）を修飾した表は `3F000`。IDENTITY 列の `ALTER COLUMN TYPE` は構文段では拒否せず、列定義を引いて IDENTITY 列と分かった時点で `0A000`（表・列の有無の応答は IDENTITY 以外の `ALTER COLUMN TYPE` と同じ契約） | オーナー決定による意図的な拒否で、需要が出たら再起票する。構文段の形はカタログを見ずに拒否するので、他テナントの表の有無が応答に出ず、writer も取らない。SCHEMA の有無は `3F000` の一種類で、他テナントの SCHEMA と誰も持たない SCHEMA を区別できない | 置かない |
| (b) 採番方式以外の行識別方式の表への追加 | `ADD COLUMN ... {SMALLSERIAL｜SERIAL｜BIGSERIAL}`・`GENERATED ... AS IDENTITY`（NoSQL 表層が作る従来方式の表） | 固定文言の `0A000`。Tx 内・autocommit・複数アクションとも。何も作らない | NoSQL 表層の挿入が暗黙 SEQUENCE の既定値を採番するかを確認していない。受理すると値の入らない採番列ができる恐れがあるため fail-closed を保つ。オーナー決定で現状維持 | 受理は挿入採番の確認後に別 Issue で扱う（未起票） |

- 固定しているテスト
  - (a) autocommit: `crates/engine/src/sql/identity_column_tests.rs` の `alter_table_identity_forms_are_rejected`
  - (a) Tx 内: `crates/engine/tests/sql_t40_up/sql80_txn_add_column_serial.rs` の `existing_column_identity_changes_are_rejected_in_tx_with_nothing_changed`（拒否後は `25P02`・`ROLLBACK` の後に列・暗黙 SEQUENCE・採番が変わらない）・`..._for_a_table_in_a_schema`・`identity_change_rejection_does_not_reveal_whether_a_table_exists`
  - (b): 同ファイルの `legacy_id_table_rejects_serial_column_with_nothing_left`
- いずれも `intentional: docs/design/sequence-namespace-and-ledger.md, docs/design/explicit-transaction.md` の注記を付けた。採番の規則と拒否の一覧は `sequence-namespace-and-ledger.md` の「拒否を残す形」節に置く。
- 照合表の「`ADD COLUMN ... GENERATED ALWAYS AS IDENTITY` の既存行への埋め戻し」は、今回も実機照合していない（この環境では PG17 を流していない）。受け皿は PG17 実機照合の #3533 に付け替えた。

## #3751 の実装記録（ポリシー・行セキュリティの適用点の読み取り元の棚卸し。テストのみ。SQL-80・RLS-13 のポインタ。親 #3713）

- 本番コードの変更なし。後続文の受理は広げない（`check_post_ddl_statement` の固定文言の `0A000` は不変）。
- 読み取り元の決まり方: DDL を積んだ Tx は `read_source` が常に `Writer` になり、ポリシー DDL は `ensure_writer` と `mark_ddl_guarded(Policy)` を通る。`ReadSource::snapshot()` は writer で `None` のため、世代キーのキャッシュ（arena・hnsw・sparse・visible・scalar_index・relation_snapshot）は構造上使われない。

### 適用点の棚卸し（DDL 済みの Tx で渡る読み取り元）

| 適用点（関数） | 読み取り元 |
| -------------- | ---------- |
| `row_policy::resolve_row_policy`（`sql/scan`・`aggregate`・`group_by`・`window`・`relation_snapshot`・`exec` の検索の行フック） | `read_only_in_active_txn` の `Writer(w)` |
| 検索の EXPLAIN の形状補正（`policies_apply`） | `execute_explain_in_writer` の `Writer` |
| `reject_skip_locked_row_security_off` | `Writer(w)` の腕 |
| `tenant::resolve_dml_row_policy`・`policy_eval::compile_in_txn`・`reject_row_security_off_in_txn` | `WriteTarget::InTxn` の共有 write txn |
| `USING PLAN` の辞書（`dictionary_from_write_txn` の `reject_if_policies_apply`） | `execute_validated_with_dict_catalog(.., Some(w), true)` |
| `cursor_recheck::visibility_in_txn` | 宣言時の `src` |

### 確定済みを読む残り（DDL 済みの Tx から到達しない根拠）

| 関数 | 呼び出し元 | 根拠 |
| ---- | ---------- | ---- |
| `reject_if_row_policies_apply`（`core`） | Rust API の `search`・`dictionary_snapshot_with_index` | Rust API のみ。`expand_query` の `dict_txn` は DDL 済みの Tx で常に `Some(w)` |
| `reject_policies_for_enumeration`（`tenant`） | `visible_rows_impl`（辞書構築と公開 Rust API） | 同上 |
| `PrefilterSnapshot::build`（`rls`） | Rust API の `search` | SQL 入口から呼ばれない |
| `get_row` | Rust API | 同上 |

### 見立てとの食い違い

- 所有者: 判定点はすべて所有者を常に非所有者として扱う（fail-closed）。所有者を読むのは `cursor_recheck` の指紋だけで、判定には使わない。
- `FORCE`: 所有者が常に非所有者のため、行の結果を変えない。
- `TO role`: 当時は `PolicyRole` が `Public` だけで名前付きロールを DDL の段で拒否していた（#4371 で受理。`row-security-policy-composition.md`）。BYPASSRLS は常に false。`row_security` はセッション値でカタログを読まない。
- `TRUNCATE` はポリシー・`row_security` の検査を通らない。

### 固定したテスト

- `core/policy_write_txn_tests.rs`: ゲートの内側の実行入口を直接呼び、同じ DDL を autocommit で確定した別 DB の結果（オラクル）と、読み 7 形・書き 7 形・3 主体・`row_security = off` が一致することを固定する。定義が変わる場合は確定済みの結果と別物になることも確かめる。
- `core/policy_write_txn_rewind_tests.rs`: COMMIT・ROLLBACK・`ROLLBACK TO`（DDL の前後）・積み直し、失敗後の部分適用なし、未コミットの不可視、ROLLBACK 後の世代再利用でキャッシュへ漏れないこと、3 テナントの不干渉。
- `tests/sql_t40_up/sql3751_policy_ddl_entry.rs`: 6 種の DDL × 3 主体 × 後続文 13 形が固定文言の `0A000` のまま。
- 変異確認: `read_only_in_active_txn` の `Writer` の腕を確定済みの読みへ一時的に変えると読みのテストが赤くなることを確かめ、元に戻した。

### 対象外

- 後続文の受理・ACL の読み取り元・所有者・ロール変更の後は #3713、拡張クエリは #3696。
- トリガ本体・`INSERT ... SELECT` 等が autocommit 入口の `execute_validated_in_session` を呼ぶ経路は、ポリシー DDL の後は許可リストが先に閉じるため到達しない。受理を開く際は #3713 で読み取り元を確かめる。

## #4028 の実装記録（SCHEMA 配下の関係を対象にするトリガ・権限・ポリシーの DDL）

- ポインタ: SQL-80・SQL-40。親は #3699。#3727（guarded の種別分割）の後続。
- 方式
  - 読み取り源（D-A）: `GRANT`・`REVOKE`・`CREATE`／`ALTER`／`DROP POLICY`・`CREATE`／`DROP TRIGGER` の未修飾名の SCHEMA ID・USAGE を、共有 write txn から引く（`uses_writer_security_resolution`。簡易クエリと `writer_path_src`）。`ALTER TABLE` は従来から write txn。関係の存在判定は重ね見のまま。
  - 再判定（D-B）: writer 取得後・印の前に、対象の SCHEMA の生存と USAGE を write txn 上で判定し直す（`recheck_security_target_schemas_in_txn`）。不在の SCHEMA は本体へ渡し、autocommit と同じ `42P01`／`IF EXISTS` の skip にする。所有者・付与者の判定は本体が write txn 上で行い、トリガ・ポリシー・行セキュリティは autocommit と同じく DDL 権限だけを要求する。
  - 外す拒否と残す拒否（D-C）: 関係のキー（トリガ・`GRANT`／`REVOKE` の表と SEQUENCE・ポリシー・行セキュリティ）は受理に変えた。関数のキー（`DROP FUNCTION`・関数への `GRANT`・トリガ関数）と `OWNER TO` は拒否のまま（#3699）。関数の未修飾名の解決が重ね見に結線されていないため。
  - Bind が DDL より前の portal（D-D）: 版が食い違い、かつ関係を持つ Tx で `#` キーの権限系 DDL なら、固定文言の `0A000`（再 Bind を促す）で拒否する。DDL 前の解決結果の `#` キーのまま別の表へ当たるのを防ぐ。DDL の後に Parse した文は重ね見と D-A で解決し直すため受理する。
  - 拡張クエリ（D-F）: Bind が最新で SCHEMA の DDL・関係の DROP を伴わない Tx なら、SCHEMA 配下の関係を作った後に Parse した portal の同種の DDL も簡易クエリと同じく受理する（実行ゲートの一律拒否から外す。ACL の照会が要る主体は従来どおり拒否）。
  - 後続の非 DDL 文（D-E）は従来どおり guarded の固定文言の `0A000`。
- 比較の基準: 同じ表の DDL を autocommit で先に確定させた世界。`search_path = s, public`／`public, s` の両方で、COMMIT 後の権限・ポリシー・トリガの有無が一致する。共有 public 表へのトリガは autocommit でも `0A000`（両者一致を確認）。
- テスト: `sql_t40_up/sql4028_security_ddl.rs`（オラクル一致・`UPDATE OF`・後続文・SAVEPOINT・USAGE の取り消し・Bind 済み portal の拒否）。既存の固定 3 件（`sql3737_fk_ddl_misc`・`sql3982_roles`・`sql80_txn_schema_table`）を受理の挙動へ更新し、`tracked: #3699` を外した。
- 対象外: `OWNER TO` と関数のキー（#3699）、後続文の受理（#3713）、同じ Tx の `GRANT USAGE` 直後の修飾名の解決（#3700）。

## #4031 の整理記録（Tx 内の SCHEMA 配下の DDL の残る拒否と tracked 注記の解消。SQL-80・TABLE-27 のポインタ。親 #3699）

### 付け替え表

| テスト | 旧注記 | 新注記 | 理由 |
| ------ | ------ | ------ | ---- |
| `sql3726` `added_only_mark_survives_rollback_to` | `#3699` | `#3700` | `CREATE SCHEMA` 直後の許可リスト外の DDL |
| `sql3748_rejections`（3 件） | `#3699, ...` | `#3700, ...` | 同上（`#3713` は維持。`#4036` の分は受理へ変えた） |
| `sql3748_rewind` `rollback_to_does_not_widen_what_is_accepted` | `#3699` | `#3700` | 同上 |
| `sql80_txn_object_ddl`（2 件） | `#3699` | `#3700`（guarded を含む方は `#3713` も） | 同上 |
| `sql80_txn_schema_enum`（2 件） | `#3714, #3533` | `#3714` | ENUM 型の列は #3714 の受入基準が担う |
| `sql3739_txn_insert_trigger_entries`・`wire_sql3739` | `#3533` | なし | 陽性対照の `ALTER TABLE` は受理済み（#3747）。残る `3F000` はテナント境界の意図的な挙動 |

過去の記録（本文中の `#3699` の言及）は書き換えない。本節の時点で `tracked: #3699` の注記行は 0 件。

### 結線しない形

- 拒否する形: 表・索引・関数の DDL を積んだ Tx での、SCHEMA 配下の関数（`DROP FUNCTION`・関数への `GRANT`・トリガ関数）と `OWNER TO` の対象。
- 入口・SQLSTATE: 簡易・拡張とも `0A000`。簡易は固定文言（`DDL on relations inside a schema is not supported after table or function DDL inside a transaction block yet`）、拡張は Parse 側の許可ゲートの文言。名前・存在を含まない。
- 理由: 関数の未修飾名の解決は write txn の重ね見に結線されておらず、確定済みカタログが別の SCHEMA の同名の関数へ誤解決しうる。fail-open を避ける安全弁として意図的に拒否する。
- 比較対象との差: autocommit と DDL を積まない Tx は受理する。PostgreSQL 17 も受理する（既知の差）。
- 固定: `sql_t40_up/sql4031_rejections.rs`（拒否）・`sql_t40_up/sql4031_tenants.rs`（3 テナントの越境）。関連する既存の `intentional:` は `sql3725`・`sql4024`・`sql4028` の各テストに残る。

### 3 テナント・突合・対象外

- 3 テナントの越境の表駆動テスト: `sql_t40_up/sql4031_tenants.rs`。alice・bob・carol が同名の SCHEMA（`s`・`s2`）・表・索引・ビュー・SEQUENCE・ENUM 型を持つ世界で、#3699 で受理した形（索引の作成・削除、`DROP TABLE`、`ALTER TABLE` の `ADD`・`DROP COLUMN`・`RENAME COLUMN`・`ALTER COLUMN TYPE`・`SET NOT NULL`・`ADD CONSTRAINT UNIQUE`・`DROP CONSTRAINT`・`RENAME TO`・`SET SCHEMA`・SERIAL・IDENTITY の `ADD COLUMN`、`CREATE VIEW`・`DROP VIEW`、SEQUENCE の作成・削除・`ALTER SEQUENCE`、`DROP TYPE`、表 DDL の後の行セキュリティ・`CREATE POLICY`・`DROP POLICY`）と、他テナントだけが持つ名前を指す形を alice の明示 Tx（簡易・拡張、COMMIT・ROLLBACK）で流す。bob・carol の定義・行・採番値・索引名の占有がリテラルの断面と一致すること、alice の応答（タグ・文言・SQLSTATE・Tx の状態）が入口ごとの絶対値であり alice だけの世界と一致すること、alice の確定後の断面が alice だけの世界と一致することを固定する。表の DDL の後の関数・トリガ・`GRANT` の形（`sql4028_*` の受理）は役割・関数の前提が要るため本テストの表に含めず、3 テナントの越境は未固定（受け皿の Issue は未起票。#4120 で固定。「#4120 の記録」参照）。SCHEMA 配下の `CREATE OR REPLACE VIEW` は #3701 の拒否のため対象外。
- `check_issue_closeout.sh 3699` は自動運転ではネットワーク・承認の都合で未実行（未検証）。親 #3699 の close 前に人が実行する。
- 対象外: `CREATE SCHEMA` 直後の後続文は #3700（#4042 が最終仕分け）、ENUM 型は #3714、`DROP EXPRESSION` は #3715、後続文の受理は #3713、SCHEMA 配下のマテビューは #3533。

## #3752 の実装記録（SELECT の ACL ゲートの読み取り元を write txn にできる形にする）

- ポインタ: SQL-80・SQL-40。親は #3713（#3727 の後続）。本番の挙動（受理範囲・SQLSTATE・文言・判定順）は変えない refactor。
- 方式
  - 読み取り元の型 `AclSource`（`sql/privilege_gate/read.rs`）は `Latest`（最新の確定済み）・`Snapshot`（`BEGIN` 時点）・`Writer`（共有 write txn）の 3 状態。`ParsedScope`・`require_relations_bits`・COPY のゲートはこの型を受ける。
  - 判定の実装は 1 つ（`evaluate_in_txn`）で、3 腕とも同じ関数へ渡す。`Writer` の腕は照会の失敗・不在で `Latest` へ落ちない（同じ Tx の REVOKE・DROP を古い ACL で通さない）。
  - `Writer` で判定する呼び出し元は、SCHEMA の解決器も同じ write txn を読むもの（`schema_resolver_for_src(Some(w))`）にそろえる。順序は「SCHEMA の解決 → `USAGE` → 権限」のまま。
  - 静的な EXPLAIN・`USING PLAN` は `Snapshot` を `Latest` へ落とし、`Writer` は保つ（`acl_source_for`）。writer は最新の確定済み状態に自分の変更を足したもので、`Latest` へ落とすと自分の変更を無視して読み取り元が混ざる。
  - 関数 EXECUTE の拒否集合は `denied_function_keys_in_txn<R: ReadSource>` に切り出し、`function_acl_scope_src` が `AclSource` で選ぶ。`check_schema_usage_for_in_txn` は `ReadSource` 汎用にした。
- 本番の呼び出し元は確定済みの読み取り元のまま（`Writer` を渡すのは単体テストだけ）。理由: 簡易クエリの Tx 経路では ACL ゲート（`parse_tokens_gated`）が `check_post_ddl_statement` の固定文言の `0A000` より前に走るため、write txn を渡すと同じ Tx の REVOKE の後の文が `0A000` ではなく `42501` に変わりうる。配線は #3713 で、後続文の受理と同時に行う。
- 表 A: 読み取り系の判定の入口ごとの今の読み取り元（本 Issue では配線を変えず、分類だけ記録する）

| 入口 | 今の読み取り元 | write txn への差し替え |
| ---- | -------------- | ---------------------- |
| 簡易クエリ（`parse_tokens_gated`） | `Snapshot`（`BEGIN` 時点）。writer 経路・autocommit は `Latest` | 可（`AclSource::Writer`）。ただし後続文の `0A000` との順序を #3713 で決める |
| 拡張クエリの Parse・Bind・Describe | 同上（`acl_snap`） | 可。同上 |
| 一時表の振り分け（`temp_route`） | `Latest`（Parse は `acl_snap`） | 可。同上 |
| COPY（`begin_copy*`） | 非 Tx は `Latest`、Tx は `acl_snap` | 可。同上 |
| HTTP の bound 読み取り（`require_table_select`） | `Latest` | Tx を持たないので差し替え不要 |
| PL/pgSQL 本体・トリガ本体・INSTEAD OF | 呼び出し元の経路の読み取り元 | 未配線（#3713） |
| 持ち越したカーソルの再検査 | 呼び出し側の `src`（`ReadSource` 汎用） | 既に汎用 |
| Bind の SCHEMA の再検査・`search_path` の probe | `Latest` または `Snapshot`（`check_schema_usage_for*`） | `check_schema_usage_for_in_txn` が汎用なので可 |
| 関数 EXECUTE（`function_acl_scope`） | `Latest`（本番の 8 か所） | `function_acl_scope_src` で可 |
| SEQUENCE（`setval`・`lastval`・nextval／currval） | Tx 内は既に write txn、autocommit は確定済み | コードの変更なし |

- 表 B: このリファクタが通るカタログの読み取り箇所（security-auditor の監査用）

| 関数 | 読み取り元 | 根拠 |
| ---- | ---------- | ---- |
| `require_relations_bits` → `evaluate_in_txn` | `AclSource` の 3 腕 | 1 つの判定実装。`Writer` は落ちない |
| `relation_grants_in_txn`・`relation_shape_in_txn` | `evaluate_in_txn` の `src` | 判定と同じ読み取り元 |
| `schema_resolver_for_src` | `Some(w)` なら write txn | `Writer` 判定では必ずそろえる契約 |
| `check_schema_usage_for_in_txn` | 呼び出し側の `src` | `schema_privileges_in_txn` は自テナントのキーだけを引く |
| `denied_function_keys_in_txn` | 呼び出し側の `src` | `function_ids_in_txn`・`function_privileges_in_txn` は自テナントの範囲だけ |
| `sequence_privileges_in_txn` | 呼び出し側の `src` | 既存。Tx 内は write txn |

- 固定したテスト
  - 単体（許可リストを通さずゲートを直接呼ぶ）: `core/acl_write_txn_tests.rs`（表・列・SCHEMA の `USAGE`・SEQUENCE・関数・PUBLIC・ロール経由の GRANT／REVOKE、同じ Tx の DROP・作成、静的 EXPLAIN）と `core/acl_write_txn_rewind_tests.rs`（巻き戻し・失敗した文・他テナント・別セッション）。
  - SQL の入口: `sql_t40_up/sql3752_acl_ddl_entry.rs`（権限の DDL の後の SELECT・DML・EXPLAIN・COPY が簡易クエリ・拡張クエリ・COPY のすべてで固定文言の `0A000`、巻き戻し、他テナントの有無で応答が一致）。
  - 変異確認: `Writer` の腕を `Latest` にすると単体テスト 9 件が失敗する（変更は戻した）。
- 申し送り（#3713）: `Writer` を渡すときは解決器と ACL の読み取り元をそろえる。静的な EXPLAIN は `Writer` を保つ。ゲートと `check_post_ddl_statement` の順序を保ったまま配線する。
- 対象外: 書き込み系の ACL の読み取り元の差し替え・後続文の受理・所有者とロールの変更の後は #3713。表 A の未配線の入口の配線も #3713。

## #3782 の実装記録（DDL 済みの Tx の `RENAME TO`〔表・SEQUENCE〕の後の参照。SQL-80 のポインタ。親 #3693）

> **現状（#4335 で改めた）**: 旧名を取り直す作成は受理する。改名の入れ替え・元の名前への戻し・消した名前への改名は意図的な拒否（「#4335 の実装記録」）。

- **印**: 新しい印 `renamed` を `dropped` と同時に立てる（`mark_ddl_renamed`）。`dropped` を併記するのは、旧名の再作成・自動名の取り直しの検出（`reuses_dropped_name`・`auto_names_reuse_dropped`・`CREATE INDEX` の `reused_view_name`）と重ね見の走査（`may_lose_views`）が `dropped` を前提にするため。`WriteMarks::ddl_renamed` で `ROLLBACK TO` の保存・復元を行う。
- **`removed` に残す形**: 次は従来どおり固定文言の `0A000`。いずれも不変条件「受理した改名の後、write txn のどの名前も確定済みカタログの同じ名前と別のオブジェクトを指さない」を守るため。
  - 改名先が確定済みカタログの関係・SEQUENCE に在る形（入れ替え・元の名前への戻し・消した名前への改名。受け皿 #3784）
  - SCHEMA 配下の `RENAME TO`・`SET SCHEMA`（#3699）、`RENAME COLUMN`（#3783）
  - 判定は `rename_target_is_fresh`（関係・SEQUENCE の点照会 2 回。カタログだけで行い、失敗は `XX000`）
- **`ddl_removed()` の読み手**

| 読み手 | `renamed` の Tx での扱い |
| ------ | ------------------------ |
| `check_post_ddl_statement`（SELECT・DML・結合 DML・MERGE・データ変更 CTE・EXPLAIN・SEQUENCE 関数） | 開く（`dropped` と同じ集合） |
| 同 `CreateTableAs` の腕・`txn_ctas` の多重防御 | `ddl_renamed()` で閉じたまま（受け皿 #3693） |
| `check_post_ddl_copy` | 開く（ACL は write txn） |
| `view_precheck_blocked` | 閉じたまま（ビュー系。#3769） |
| `ddl_schema_added_only` | `!renamed` を足し、修飾名の解決へ writer を公開する条件を広げない |
| `insert_select_writer` | 開く |
| `may_lose_views` | `dropped` で有効 |

- **ACL の読み取り元（P0）**: ACL は名前がキーで、確定済みカタログを引くと新名の ACL が無い。`renamed_acl_writer` が、`renamed` かつ `removed`・guarded・関数 DDL・SCHEMA の DDL を伴わない Tx の共有 write txn を返し、簡易クエリ（`parse_tokens_gated` の `acl_writer`）と `COPY` が `AclSource::Writer` で判定する（SCHEMA の解決器も同じ write txn）。#3752 の `allow(dead_code)` を外した。guarded と同居する Tx は Latest のまま（ゲートが `0A000` より前に走るため、REVOKE の後は `42P01` で閉じる。成功しない）。
- **監査表（このゲート経路が通る読み取り箇所）**

| 関数 | 読み取り元 | 根拠 |
| ---- | ---------- | ---- |
| `parse_tokens_gated` → `require_read_privileges`・`require_write_privileges` | `renamed_acl_writer` の write txn | 改名が ACL・所有者を同じ write txn で付け替える |
| `begin_copy_in_txn` の `require_copy_privileges`（読み書き） | 同上 | 同上 |
| commit 時の `check_in_txn` | write txn | 既存 |
| PL/pgSQL 本体・トリガ本体の `parse_tokens_gated` | Latest（`None`） | 新名は Latest に無く拒否側。旧名は重ね見が `42P01`（#3713） |
| 一時表の振り分け・拡張クエリの ACL 主体 | Latest | 拡張クエリの ACL 主体は `0A000`（#3818 の拒否。#4343 で受理へ変えた（「#4343 の実装記録」）） |
| RLS ポリシー・トリガ・制約・FK・台帳 | write txn（`rename_table_key_in_txn` が付け替え） | autocommit と本体を共有 |

- **テスト**: `sql_t40_up/sql3782_matrix.rs`（表・SEQUENCE・連鎖・COMMIT・入れ替え等の閉じた形）、`sql3782_acl.rs`（束縛ロールの付与・列単位・入れ替え・REVOKE との同居）、`sql3782_dependents.rs`（索引・制約・FK・RLS・`search_path`）、`sql3782_rewind.rs`（ROLLBACK・SAVEPOINT・失敗・拡張クエリ・COPY・3 テナント・閉じる形）、`wire_proto/sql3782_txn_after_rename.rs`（psql 形）。各行は基準の世界（改名を先に確定）との一致と絶対値を持つ。
- **変異確認**: `renamed_acl_writer` を常に `None` にすると ACL の行列が失敗（新名が `42P01`）。`rename_target_is_fresh` を常に真にすると入れ替え・消した名前への改名の固定が失敗。いずれも戻した。
- **付け替え**: 表・SEQUENCE の `RENAME TO` を「`removed` の Tx を作る手段」にしていた既存テストは `RENAME COLUMN`（`tracked: #3783`）へ、SCHEMA 配下は `tracked: #3699` へ、`RENAME TO` の後の挙動を固定していたテスト（sql3552・sql3702・sql3740・sql3779・sql3772）は受理へ更新した。`sql3741` の `constraint × rename` は改名先が関係ではないため非厳格になった。
- **既知の差・未検証**: DDL の前に Parse・Bind した portal は拒否のまま（#3822 の意図的な差）。中断（`57014`）の確認点の掃引・世代キャッシュの再利用の固定・PG17 実機照合（#3698）は本 PR で追加していない。

## #3783 の実装記録（`RENAME COLUMN` の後の参照。SQL-80 のポインタ。親 #3693）

- **印**: `column_renamed`（`TxnDdlState`・`WriteMarks`・`ROLLBACK TO` で復元）。`renamed` は再利用しない（`dropped` も立ち、同名の再作成の検出・INSERT トリガの厳格側・`may_lose_views` に効くため）。`dropped`・`removed` は立てない。判定は構文の形（public の単独 `RenameColumn` で変更あり）だけで、カタログ・行を読まない。
- **安全性の根拠（P0）**: `RENAME TO` と違い、表と旧列の ACL は確定済みカタログに残る。そのため列名を引く権限ゲートを write txn に切り替える（`renamed_acl_writer` を `column_renamed` にも広げる）。切り替えない読み手が残る形は `removed` のまま固定文言の `0A000` で閉じる。
- **残す形**: SCHEMA 配下の表の `RENAME COLUMN`（`removed`。受け皿 #3699）。複数アクションの混在は構文検証が拒否する。

### `removed`／`renamed`／`column_renamed` の読み手の監査表

| 読み手 | 読み取り元 | 根拠 |
| ------ | ---------- | ---- |
| `check_post_ddl_statement`（SELECT・DML・TRUNCATE・EXPLAIN・結合 DML・MERGE・データ変更 CTE） | `removed` が偽のため開く | 束縛・実行は write txn（#3546 以降） |
| `parse_tokens_gated` の ACL（簡易クエリ） | `renamed_acl_writer` = write txn | 列の形・付与を同じ write txn から読む |
| `require_copy_privileges`（COPY） | 同上 | 同上 |
| PL/pgSQL 本体・トリガ本体の `parse_tokens_gated` | 改名済みの Tx は write txn（トリガは発火元の write txn） | 確定済みカタログの旧列の ACL を新列へ効かせない（受け皿 #3713） |
| CTAS（`check_post_ddl_statement`・`txn_ctas.rs`） | 閉じたまま（`0A000`） | 受け皿 #3693 |
| `view_precheck_blocked`（ビュー系 DDL） | 閉じたまま | 受け皿 #3769 |
| `ddl_schema_added_only` | `column_renamed` で偽 | 修飾名の解決へ writer を公開しない |
| `check_prepared_portal_after_ddl`・`check_extended_enforced_after_ddl` | 変更なし | DDL 前に Bind した portal・ACL 主体の拡張クエリは一律 `0A000` |
| 一時表の振り分け（`parse_tokens_gated(.., None)`） | 別 `Storage`（一時 DB） | 永続カタログの改名の影響を受けない |

### テスト・確認

- `sql_t40_up/sql3783_matrix.rs`（基準の世界との一致と絶対値・連鎖・入れ替え・取り直し・SAVEPOINT の巻き戻し・CTAS の拒否）、`sql3783_acl.rs`（列単位の付与の追随・他列の付与・旧付与が取り直し・入れ替えの列に効かない・REVOKE と同居）。
- 既存の拒否固定のうち `RENAME COLUMN` を `removed` の作成手段にしていたものは、`RENAME TO` の往復（改名先が確定済みで `removed`）へ付け替え（`tracked: #3784`）。`sql3552` の 2 テストは受理の挙動へ更新した。
- 変異確認: `renamed_acl_writer` から `column_renamed` を外すと `sql3783_acl` の 2 テストが失敗する。
- 既知の差・未検証: 依存オブジェクト（CHECK・生成列・索引・外部キー・ポリシー・トリガ）の網羅表、3 テナントの越境、可視性、中断・世代キャッシュ、拡張クエリ・wire の固定、PG17 実機照合は本記録の範囲では未固定（後続で追加）。

## #4119 の実装記録（Tx 内の SCHEMA 配下の `RENAME TO`・`DROP CONSTRAINT` の中断の固定。SQL-80・TABLE-27 のポインタ）

- テスト: `crates/engine/tests/sql_t40_up/sql4119_schema_rename_drop_constraint_cancel.rs`。`RENAME TO`・CHECK・UNIQUE・FK の `DROP CONSTRAINT` を、確認点の N 回目（statement timeout 相当）・poll の N 回目（user request）・既に過ぎた期限で中断する。
- 各位置で固定すること: `57014`、Tx が `Failed`、`ROLLBACK TO` で復帰、旧名・制約・二次索引・FK の観測が中断前と一致（部分適用なし）、同じ Tx での再送が中断なしの結果と一致、次の Tx での再実行の確定後が autocommit の基準の世界と一致、2 系統の文言が潰れない、エラー文言にテナント ID が現れない。
- 実測（alice・bob・carol の 3 テナントがある世界）: 確認点・poll の総数は `RENAME TO` が (283, 20)、CHECK が (21, 10)、UNIQUE が (38, 18)、FK が (39, 18)。到達する確認点の集合は同ファイルの `pin` で固定。総数は他テナントの行の走査で増えるため、他テナントの有無の比較は到達する確認点の集合・文言・確定後で行う。
- 束ねる理由: 位置は回数で決まり、時間・sleep に依存しない（前例: `sql4047_cancel.rs` ほか）。実時間が要る単独バイナリは置かない。
- public の表・SEQUENCE（#3782 の分）: `sql4119_public_rename_cancel.rs`。`ALTER TABLE t RENAME TO u`（較正 (160, 15)）・`ALTER SEQUENCE sq RENAME TO sq2`（較正 (8, 2)）を同じ 3 系統で中断し、復帰後の旧名・新名・制約・索引の観測が中断前と一致、同じ Tx の再送後の観測が中断なしの結果と一致、同じ Tx の COMMIT と次の Tx の再実行の確定後が基準の世界と一致することを固定する。public の表名はテナント間で共有されるため、他テナントは別名の表を持つ。`nextval` の値は中断しても巻き戻らないため、SEQUENCE の観測は行の有無だけで比べる。変更ログの強制有効時は総数を下限で比べる。
- 対象外: 中断の仕組みの変更。世代キャッシュ再利用（#3782 の分）・改名後の参照文の中断は #4139 で固定した。lib 単体テストのカタログ直接比較・SCHEMA 側 fixture のトリガ以外のカタログ（GRANT・RLS・SERIAL）の観測は未実施で、受け皿の Issue は未起票。

## #4139 の実装記録（Tx 内の public の表・SEQUENCE の `RENAME TO` の後の世代キャッシュ再利用と参照文の中断の固定。SQL-80 のポインタ）

テストのみの追加。production コード・依存・CI 構成の変更なし。

- 参照文の中断: `crates/engine/tests/sql_t40_up/sql4139_public_rename_ref_cancel.rs`。改名の後（改名は中断の外で通す）の SELECT・索引経由の SELECT・KNN・EXPLAIN・INSERT・INSERT ... SELECT・UPDATE・DELETE と、SEQUENCE 改名の後の `nextval` を使う INSERT を、確認点の N 回目・poll の N 回目・既に過ぎた期限で中断する。
- 各位置で固定すること: `57014`、Tx が `Failed`、`ROLLBACK TO` で復帰、旧名・新名・索引・KNN・CHECK・UNIQUE の観測が文の前と一致（改名は残り部分適用なし）、他テナント（bob・carol は同じ共有表に自分の行を持つ）から未確定の改名が見えない、同じ文の再送が中断なしの結果と一致、繰り返した ROLLBACK の後が改名前の世界、同じ Tx の COMMIT と次の Tx の再実行の確定後が autocommit の基準の世界と一致、2 系統の文言が潰れない、エラー文言にテナント ID が現れない、他テナントの有無で alice の結果が変わらない。
- 較正（確認点, poll）: SELECT (8, 1)・索引 SELECT (5, 1)・KNN (5, 1)・EXPLAIN (0, 0)・INSERT (2, 1)・INSERT ... SELECT (7, 1)・UPDATE (6, 1)・DELETE (7, 1)・SEQUENCE の INSERT (3, 1)。EXPLAIN は確認点も poll も持たず期限切れでも中断されないため、完走させて COMMIT する。変更ログの強制有効時は確認点を下限で比べる。
- 世代キャッシュ・準備済み文: `sql4139_public_rename_cache_reuse.rs`（手本は `sql4030_cache_reuse.rs`）。KNN の順位を絶対値で固定し、ROLLBACK・COMMIT・`ROLLBACK TO`・参照文の中断の後の再利用で、旧名・取り消した世代の結果が出ないこと、Tx の中の読みがキャッシュのエントリ数を増やさないこと、COMMIT 後の 2 回目の読みが新しい世代でヒットすること、旧名を作り直しても新しい行だけが返ること、3 テナントの断面（bob の順位・carol は空）が動かないことを固定する。
- 「計画のキャッシュ」: engine に計画のキャッシュは無く、対応するのは準備済み文（`PreparedSql`）の版と再解決（`refresh_prepared_in_txn`）。改名の前に Parse した文は改名の後の再照合で成功しない、`ROLLBACK TO` で旧名へ戻れば再び通る、改名の後に Parse した文は同じ `Arc` が再利用される、COMMIT・ROLLBACK を越えて持ち越しても旧名の結果を返さない。拡張クエリの再解決は解決テナントを束縛したセッションで行う（未束縛は固定文言の `0A000`。表の (3) 参照）。改名の前に Bind した portal の拒否は `sql3782_rewind.rs` が固定済み。
- 変異確認: 中断の後の観測の比較を `r.base` から `r.after` へ替えると、更新・削除などの 5 テストが失敗する。
- 対象外: 中断の仕組みの変更。SCHEMA 配下の改名の同等の固定は #3699。改名先が確定済みカタログに在る形は #3784。

## #4120 の記録（Tx 内の関数・トリガ・GRANT・ポリシーの DDL の 3 テナント越境。SQL-80・SQL-40 のポインタ。参考: 親 #3699）

本番コードは変えない。#4028 で受理した形と、同じ Tx に積んだ関数の作成・削除を、alice の明示 Tx で流しても他テナントに越境しないことを固定した。

- テスト: `sql_t40_up/sql4120_tenants.rs`（表駆動 20 ケース × 簡易・拡張 × COMMIT・ROLLBACK）。
- 世界: alice・bob・carol が同名の SCHEMA `s`・表・関数・トリガ・ポリシー・ロール `ra`（所有者）・`rb`（ACL の対象）を持つ。bob だけが同名のトリガ `g`・ポリシー `p`・`rb` への `s.t` の SELECT と `s.q` の USAGE を、carol だけが同名の関数 `s.fnew` を持つ。bob・carol は専用の SCHEMA・関数も持ち、bob は専用ロールも持つ。
- 主体: ロール ID の採番カウンタは全テナントで共有されるため、`resolve_users_file_role` で名前から引いて束縛する（所有者は DDL 権限つき）。
- 監査表: トリガ関数の本体は SCHEMA 修飾名の表を書けないため、公開の監査表（行はテナントごとに分かれる）に、関数ごとのテナント印を書く。発火時の関数が自テナントのものであることを断面で見る。
- ケースの分類: 受理の形（`GRANT`・`REVOKE`・SEQUENCE の権限・トリガの作成と削除・ポリシーの作成から削除まで・未修飾名の 2 つの `search_path`）、関数の作成・削除（受理される形と、積んだ DDL の後で `0A000` のまま閉じる形）、他テナント専用の名前を指す形。
- 固定する性質: bob・carol の断面（`rb` の読み取り・採番の権限・トリガの発火と印・DROP の成否）が alice が何もしない世界のリテラルと一致する。alice の応答が入口ごとの絶対値で、alice だけの世界と一致する。alice の確定後の断面が alice だけの世界と一致する。応答が入力の反響以外で他テナントの名前を含まない。
- 越境は検出されなかった。期待値は実行して得た値で固定し、アサーションは弱めていない。
- 対象外: 新しい形の受理、wire 経由（`wire_proto`）の同等の固定、中断・世代キャッシュの固定。いずれも本 Issue の受入基準外のため対応しない。

## #4037 の実装記録（DDL 済みの Tx の `current_schema()`・`current_schemas()` と表示名の逆引き。SQL-80・TABLE-27 のポインタ。親 #3700）

### 目的

`schema_added` のみの Tx（空の SCHEMA を足しただけ。表・型を作った後を含む）で、`current_schema()`・`current_schemas()` を含む文の拒否（#3748 の固定文言の `0A000`）を外し、同じ DDL を autocommit で先に確定させた世界（オラクル）と同じ値・文言にする。

### 決定

| ID | 決定 |
| -- | ---- |
| D1 | 可視性 probe を `schema_visible_for_src(ctx, session, schema, writer)` に一本化する（`writer` があれば共有 write txn から SCHEMA と USAGE を引く。USAGE の無い SCHEMA は値で飛ばす規則は共通）。ConstSelect の実行本体は `execute_const_select_src` に切り出し、スコープを張る処理は `enter_schema_fn_scope` に共有する |
| D2 | `schema_added_allows` から `current_schema` 系の拒否を外す（FROM なし SELECT・`INSERT ... SELECT`・`EXPLAIN [ANALYZE] INSERT`・`MERGE` の部分クエリの元）。ゲートの解除と結線は同じ変更に入れる |
| D3 | エラー文言の内部キー `#<id>.<name>` の逆引きは、Tx が `Active` の間に共有 write txn から取った名前表で行う（`txn_display_names`）。取得は `schema_added` のみの Tx に限り、文ごとに取って捨てる。取得失敗は従来どおり `#<id>.` を落とす |
| D4 | 読む SCHEMA・ACL・名前表は自テナントのキー範囲だけ。世代キャッシュ（辞書・relation スナップショット等）へ write txn の内容を載せない（V4） |

### ConstSelect の呼び出し元

| 呼び出し元 | 扱い |
| ---------- | ---- |
| Tx の読み取り（`read_only_in_active_txn`） | `schema_added_writer(txn)` を渡す |
| ルーチン呼び出し（`execute_const_select_routines`） | 同上（本体の段が先に `0A000` で閉じるため到達時の整合のみ） |
| `INSERT ... SELECT`・`EXPLAIN ANALYZE INSERT`（`insert_select_exec`） | Tx の共有 write txn（autocommit は確定済みカタログ） |
| `MERGE` の部分クエリ（`merge_exec`） | 書き込み txn（DDL の無い Tx・autocommit では確定済みカタログと同じ内容） |
| トリガ本体（`plpgsql_trigger_host`） | 発火元の write txn |
| CTAS（`ctas_exec`） | 変更しない（Tx 内の CTAS は閉じたまま。#4036） |

### 名前表を取る入口

| 入口 | 時点 |
| ---- | ---- |
| `execute_sql_in_txn`・`execute_parsed_in_txn`・`execute_prepared_in_txn`・COPY の開始と確定 | 文の実行前（失敗した文が Tx を `Failed` にして writer を手放す前） |
| 拡張の Parse | エラー時に `qualified_schema_writer` から |
| Bind・Describe・refresh | エラー時に `scrub_error_in_txn`（これらは Tx を `Failed` にしない） |

### 残す拒否

- `DROP SCHEMA`・`RENAME`・要素つき作成の後（`schema_reshaped`）の `current_schema()` は閉じたまま（#3700）。
- 表・型を作った後の拡張クエリは #4033、データ変更 CTE・CTAS は #4036。
- ルーチン本体（DDL 済みの Tx）は #3713。

### 「W1 で受理した後続文」の解釈

Issue・親に定義が無いため、#4032 が受理した populated の Tx（表・型を作った後）の簡易クエリと読んだ。ゲートは populated の Tx と共有されるため、同時に開く。

### テスト

`sql_t40_up/sql4037_{common,schema_fn,display,tenants}.rs`、wire の `sql4037_txn_schema_fn.rs`。期待値はオラクルとの一致と絶対値の両方で持つ。#3748・#4032・#4035 の拒否固定は受理（オラクル一致）へ更新し、表示名の既知の差の補正（`s.t` を `t` とみなす置換）を撤去した。

### 対象外

システムカタログの Tx 内の見え方は #3562。

## #4039 の実装記録（同じ Tx の SCHEMA の USAGE の `GRANT`／`REVOKE` の後の後続文。SQL-80・SQL-40 のポインタ。親 #3700・関連 #3713）

### 目的

SCHEMA の USAGE だけの `GRANT`／`REVOKE` を積んだ Tx の後続文（簡易クエリ・`COPY`）を、USAGE・表の権限・名前の解決とも write txn 上で判定して受理する。結果は、同じ DDL を autocommit で先に確定させた世界（オラクル）と一致させる。判定は既存の `check_schema_usage`・`evaluate_in_txn` を使い、読み取り元だけを差し替える。

### 印と唯一の述語

- `GuardedKind::SchemaUsage` を足した（「#3727 の実装記録」の種別表の 7 行目）。`GRANT`／`REVOKE` が `SchemaUsage` になるのは次をすべて満たすときだけで、それ以外の権限形は `Privilege` のまま（`grant_guarded_kind`）。
  - `ON SCHEMA`、権限は USAGE のみ、列指定なし、`GRANT OPTION` なし、`CASCADE` なし
- `SessionTransaction::ddl_schema_usage_only()` が唯一の述語。印が `{SchemaUsage}` だけで、表・SCHEMA・関数・改名・削除・型の DDL の印が 1 つも無いときだけ真。新しい DDL の印を足すときはここへ否定を足す（既定は偽側）。

### 読み取り元の選択

解決器・`path_src`・ACL を同じ write txn にそろえる（一部だけだと GRANT の後に偽の `42501`、REVOKE の後に古い状態で通る）。

| 入口 | 解決器 | `path_src` | ACL |
| ---- | ------ | ---------- | --- |
| 簡易クエリ（`execute_sql_in_txn_unscrubbed`） | `schema_resolve_writer` | `schema_added_path_src`（usage-only も writer） | `acl_writer_for` |
| 定数 SELECT（`current_schema` 系） | `schema_resolve_writer` | - | - |
| `COPY`（`begin_copy_in_txn`） | `schema_resolve_writer` | `copy_path_src` | `acl_writer_for` |
| トリガ本体（`run_tokens_trigger`） | 発火元の write txn | `PathSnap::Writer` | 発火元の write txn（従来どおり） |

- トリガ本体は、解決器と `search_path` を ACL と同じ発火元の write txn から引くよう揃えた。自動コミットでは write txn は確定済みと同じ内容を読む。関数本体では修飾名を書けないため、結合テストはオラクル比較にせず、読み取り元の一致は上の表で担保する。
- 到達しない読み取り（カーソル・ルーチン呼び出し・`DO`・一時表の経路）は許可リストで閉じている。関数の EXECUTE の拒否集合は USAGE の DDL で変わらない。

### 許可リストと拡張クエリ

- `schema_usage_only_allows`: `INSERT`・`INSERT ... SELECT`・`UPDATE`・`DELETE`・`TRUNCATE`・最上位の読み取り・`EXPLAIN` 系（結合 DML を除く）。`COPY` は `check_post_ddl_copy` が受理する。列挙外は従来の guarded の許可リストで判定する（`tracked: #3713`）。
- 拡張クエリは #4039 では閉じ、#4040 で受理した（「#4040 の実装記録」）。

### 残す拒否

- 他の guarded の種別・表の DDL・SCHEMA の DDL との混在、`CREATE`／`ALL ON SCHEMA`、`WITH GRANT OPTION`、`CASCADE`、`SET ROLE`、結合 DML・データ変更 CTE・CTAS・`setval`・一時表の経路: 固定文言（`tracked: #3713`。SCHEMA の DDL との混在は #3700）。
- 所有者以外が REVOKE できる構成の越境: 「#4041 の実装記録」。
- 主体の切り替えに `SET ROLE` を使わず、同じ Tx へ別の `SessionState` を流す方式でテストする（`SET ROLE` は DDL 後の許可リストの外）。

### テスト・確認

- `sql_t40_up/sql4039_*`: オラクル比較（直接・PUBLIC・ロール経由・積み重ね）、COMMIT・ROLLBACK・SAVEPOINT、3 テナント・別セッションの不可視、閉じたままの形。単体テストは `transaction.rs`（述語）・`txn_security_ddl_tests.rs`（分類）。
- 変異確認: 解決の write txn を返さないと、受理と REVOKE の拒否のテストが落ちることを確認した。ACL の読み取り元だけを戻してもテストは落ちない（USAGE は解決器が引き、表の ACL は USAGE の DDL で変わらないため）。

## #4040 の実装記録（同じ Tx の SCHEMA の USAGE の `GRANT`／`REVOKE` の後の拡張クエリ。SQL-80・SQL-40 のポインタ。親 #3700・関連 #3713）

### 方針

- `EngineCore::schema_usage_writer(txn)`（USAGE の DDL だけの Tx で writer 取得済みのとき `Some`）を、拡張クエリの USAGE・表の ACL の唯一の選択点にした。`Some` の入口は共有 write txn の判定だけで通し、確定済みスナップショットとの AND にしない（GRANT の後に偽の `42501` になるため）。
- 解決器・`search_path`・USAGE・表の ACL・COPY の宛先の記録を同じ write txn にそろえた。一部だけ切り替えると、REVOKE の後に古い ACL で通す fail-open や、Bind と Describe(S) の食い違いになる。

### 入口ごとの読み取り元

| 入口 | 未修飾名の解決（path_src） | USAGE・生存 | 表の ACL |
| --- | --- | --- | --- |
| Parse（`parse_sql_prepared_with_declared_in_txn`） | writer（CTAS・一時表の作成を除く） | Parse は見ない | writer |
| refresh（Bind・Describe(S) の再解決） | `writer_path_src` が writer | - | - |
| Describe(S) | 同上 | `recheck_prepared_schema_usage_writer` | writer |
| Bind | refresh が解決済み | 同上 | writer |
| Execute 前の再検査（`recheck_prepared_read_privileges_in_txn`） | - | 同上 | writer |
| 非 refresh 分岐の USAGE 再検査（Bind: `recheck_prepared_schema_usage_in_txn`） | - | 同上 | - |
| 非 refresh 分岐の再検査（Describe(S): 表の権限も判定する `recheck_prepared_privileges_for_describe_in_txn`） | - | 同上 | writer |
| `COPY` の宛先の記録（Bind）・照合（`require_copy_target_current`） | writer | - | - |

- Describe(P) は wire-server が Bind 時に保持した列を返し、engine を呼ばない。Bind が REVOKE の後の列を公告しないため、公告の漏れは起きない。Bind より前の portal は Execute の版の照合で閉じる。

### ゲート

- `check_extended_enforced_after_ddl` は、USAGE の DDL だけの Tx で `usage_only_extended_allows`（簡易クエリの許可リスト `schema_usage_only_allows` と `COPY`。一時表の経路は包みを外す前に除く）を満たす文を `Ok` にする。許可リストの述語は簡易クエリと共有し、ゲートが本体より広がらない。
- `simple_query_only_after_ddl_form` は #4039 の USAGE 用の分岐を外し、常に偽に戻した。
- 列挙外の形（結合 DML・データ変更 CTE・CTAS・カーソル・ルーチン・一時表の経路）は閉じたまま（`tracked: #3713`）。ACL で判定される主体は `check_extended_execute_after_ddl` の文言、所有者相当の主体は実行本体の guarded の文言になる。
- Bind が DDL より前の portal は、従来の「bind it again」の `0A000`。DDL より前に Parse した文は、Bind・Describe(S) の版の食い違いで再 Parse され、受理される（#4532 から、Parse の時点で USAGE の無い主体の Parse は `42501` になるため、USAGE を持つ間に Parse した文だけが対象）。

### 残す拒否・既存の差

- 他の guarded の種別・SCHEMA の DDL との混在: 固定文言（`tracked: #3713`・#3700）。所有者以外が REVOKE できる構成の越境: 「#4041 の実装記録」。
- 存在しない関係（`s.nosuch`）の拡張クエリは、#4532 から Parse も USAGE を先に判定し、USAGE の無い主体には簡易クエリと同じ `42501` を返す。

### テスト・確認

- `sql_t40_up/sql4040_*`: オラクル比較（Parse の時点が DDL の前後・各ケース）、簡易クエリとの一致、GRANT・REVOKE の絶対値、COMMIT・ROLLBACK・`ROLLBACK TO`、Bind 前の portal、3 テナント、閉じた形。段は wire-server と同じ順（Describe(S)・refresh・同一性・Bind・Describe(P)・再検査・Execute／`COPY`）。
- wire-server: `wire_proto/sql4040_txn_schema_usage_extended`（運用者権限の接続の受理と閉じた形）。
- 変異確認: Bind（公開入口・wire の入口）・Parse・Execute 前の権限の再検査・USAGE の再検査・COPY の宛先の writer を、それぞれ確定済みへ戻すと `sql4040_*` のいずれかが落ちることを確認した。Describe(S) の読み取り元と `writer_path_src` の分岐は単独の変異確認をしていない（オラクル比較の公告列・未修飾名の解決が間接的に担保）。

## #4041 の実装記録（所有者以外が REVOKE する構成の同じ Tx の剥奪後の拒否と越境。SQL-80・SQL-40 のポインタ。親 #3700）

本番コードの変更はなく、#4039・#4040 の write txn 判定を、所有者相当でない主体が REVOKE を積んだ形で固定した。

### 構成

- 主体: 前準備は所有者相当の `ra`（`allow_ddl`）と運用者、Tx の REVOKE は `rc`（束縛のみ・`allow_ddl` なし）、観測は `rb`（と `rc` 自身）。
- `WITH GRANT OPTION` は guarded の形ではなく Tx を閉じる（#4039 の閉じた形）ため、付与は autocommit の前準備で確定させ、Tx には素の `REVOKE USAGE ON SCHEMA` だけを積む。
- 実測で、非所有者の GRANT・REVOKE は束縛ロールのゲートを通り、権限が変わるときだけ DDL 済みの Tx（`InTransaction`）になる。

| 経路 | 前準備 | Tx | 剥奪後の `rb` の `s.t` |
| ---- | ------ | -- | ---------------------- |
| go-direct | `ra` が `rc` へ GRANT OPTION 付与、`rc` が `rb` へ付与 | `rc` が REVOKE | `42501` |
| go-via-group | `rc` を `gq` のメンバーにし `gq` へ GRANT OPTION 付与、`rc` が `rb` へ付与 | 同上 | `42501` |
| owner-member | `s` の所有者を `gq` へ変更（`rc` はメンバー）、`rc` が `rb` へ付与 | 同上 | `42501` |
| public | go-direct の GRANT OPTION、`rc` が PUBLIC へ付与 | `rc` が PUBLIC から REVOKE | `42501` |
| two-grantors | go-direct に加え `ra` も `rb` へ付与 | `rc` が REVOKE | 通る（`ra` の行が残る） |
| not-granted-by-revoker | `ra` だけが `rb` へ付与 | `rc` が REVOKE | 通る（自分名義の行が無く no-op） |
| grant-then-revoke | `rc` へ GRANT OPTION のみ | `rc` が GRANT と REVOKE | `42501` |
| no-grant-option | `ra` が `rb` へ付与 | GRANT OPTION の無い `rb` が `rc` から REVOKE | 通る（`rb` は変わらない） |

作れなかった経路はない（固定文言の拒否の注記は不要）。

### 実接続で到達する形とテスト上の形

- 実接続では 1 つの Tx を 2 主体で共有できない。付与者は GRANT OPTION を持つ間は自分も USAGE を持つので、剥奪された本人を同じ Tx の中で観測する形は実接続に無く、テストは同じ `SessionTransaction` へ別の `SessionState` を流す（#3818・#4039 と同じ方式）。
- 実接続で到達する形は、付与者自身の BEGIN・REVOKE・COMMIT と、COMMIT の後の別接続の autocommit。DDL の後の `SET ROLE` は #3533。

### テナント内の区別

- 存在しない SCHEMA は `3F000`、USAGE の無い SCHEMA は `42501`。autocommit と同じ既存の区別で、自テナントの情報に限られる。他テナントの SCHEMA・ロールの有無では応答が変わらない（バイト単位）ことを固定した。

### テスト・確認

- `sql_t40_up/sql4041_oracle`: 全経路で、`rb` の全シナリオと `rc` 自身の後続文が autocommit のオラクルと一致。剥奪前後の絶対値・未修飾名が `public.t` に解決されること。
- `sql4041_rewind`: COMMIT・ROLLBACK・`ROLLBACK TO`・別セッションからの未コミット不可視・付与者自身の BEGIN・COMMIT。
- `sql4041_tenants`: 3 テナントの相互不干渉（双方向）、剥奪された `rb` の応答と `rc` の REVOKE の応答が他テナントの定義の有無で一致、文言に他テナントの名前を含まない。
- 対象外: 表・列の権限の REVOKE の後の後続文は #3713。REVOKE の後の DDL の `42501` は単体テスト（`schema_recheck_tests.rs`）が固定済みで、SQL 経由では観測できない。

## #4033 の実装記録（SCHEMA 配下の表を作った Tx の拡張クエリの受理。SQL-80・TABLE-27 のポインタ。親 #3700）

### 目的と決定

- 目的: 拡張クエリ（Parse・Describe・Bind・Execute）の名前解決を簡易クエリと同じ読み取り源（共有 write txn と重ね見）にそろえ、印による一律の閉鎖を外す。
- D1: `schema_added_path_src`（`schema_added` のみの Tx。CTAS・一時表の作成を除く全文）を、簡易クエリに加え拡張の Parse（`parse_sql_prepared_with_declared_in_txn_unscrubbed`）と Bind・Describe(S) の再解決（`writer_path_src`）の読み取り源にした。鍵は印ではなく `ddl_schema_added_only`。
- D2: `check_prepared_portal_after_ddl_inner` の閉鎖条件から `schema_relations_created`・`schema_added_then_populated` を外し、受理の範囲は Execute 本体の `check_post_ddl_statement`（簡易クエリと共有）で判定する。
- D3: 拡張 `COPY` は当時閉じたまま（#4034 で受理）。
- D4: populated の Tx の Describe は `check_post_ddl_statement` を通す（Execute と同じ判定）。
- D5: 照合の根拠が無い経路（stale の portal・生の `ParsedSql`・ACL 主体）は従来どおり閉じる。
- D6: 未修飾の SEQUENCE 名（`nextval`・`currval`・`setval`・`lastval`）の実行時の解決は write txn を読まない。実測で `public` の同名の SEQUENCE が進んだため、SCHEMA 配下の関係を作った Tx の拡張 Execute のうち、これらの関数を呼ぶ文は固定文言の `0A000` のまま（受け皿は #3700）。

### 検証

- 確定済みの SCHEMA の配下に作った Tx（`sql4033_confirmed`）と、同じ Tx で作った SCHEMA（`sql4033_matrix`・`sql4033_rewind`）の両方で、作成を先に確定させた世界との一致を固定した。DDL の前に Parse した文も含む。
- wire: `sql4032_txn_schema_populated` で拡張 Execute の受理を固定した。

### 未実施・対象外

- 拡張 `COPY` は #4034（受理済み）、データ変更 CTE・CTAS は #4036、`current_schema()`・表示名は #4037。束縛ロール（ACL 主体）の行列と ENUM 列の Describe の型 OID の個別の固定は未実施。

## #4036 の実装記録（空の SCHEMA だけを積んだ Tx のデータ変更 CTE・`setval`/`lastval`・CTAS。SQL-63・SQL-52・SQL-80・TABLE-27 のポインタ。親 #3700）

- 受理: 空の SCHEMA を足しただけの Tx（`schema_added` のみ。表・型を作った後を含む）で、データ変更 CTE・`setval`/`lastval`・CTAS を、DDL 済みの Tx と同じ範囲で受理する。許可ゲート（`schema_added_allows`）と本体の腕が述語 `schema_added_write_form_allowed` を共有する。
- 解決源: 簡易クエリの解析は `schema_added_path_src` で CTAS も共有 write txn から解決する（作成先・内側の未修飾名とも）。入口（`txn_ctas.rs`）は `require_creation_target_with` に writer を渡し、裸の名前で届いた作成先が新 SCHEMA になる形は固定文言の `0A000`（`public` へ黙って作らない）。作成先の生存・USAGE・CREATE は write txn 上で判定し直す。CTAS が同じ Tx の SCHEMA の配下に作ったら `schema_added_then_populated` を立てる。
- 残す拒否: SCHEMA の DDL を積んだ Tx の、`current_schema()`・`current_schemas()` を内側に持つ CTAS（FROM の有無によらない。ほかの Tx の CTAS とデータ変更 CTE の表を読む主クエリは #4530 で受理）、一時表の CTAS・データ変更 CTE、`schema_reshaped`・`guarded`・`removed` との組み合わせ（#3700・#3713・#3782）。
- 拡張クエリ: 空の SCHEMA の間のデータ変更 CTE・`setval`・CTAS は簡易クエリと同じ結果（CTAS は #4033 で拡張クエリの解析も共有 write txn から名前を引くため、`search_path` の先頭が新 SCHEMA でも `public` へ作らず新 SCHEMA の配下へ作る。オラクルと一致を固定）。表・型を作った後の拡張クエリは #4033 の範囲。
- テスト: `sql_t40_up/sql4036_{matrix,rewind,boundaries}.rs`（共通部品 `sql4036_common.rs`）。比較対象の世界（同じ DDL を autocommit で先に確定）との一致を、`search_path` の両順・3 種の作成の前後で固定し、COMMIT・ROLLBACK・`ROLLBACK TO` の後の状態と 3 テナントの越境なしを確かめる。
- 対象外: 結合 DML は #4035、CTAS の拡張クエリ・ACL 主体の行列は #3934、`current_schema()` と表示名は #4037、表・型を作った後の拡張クエリは #4033。

## #4034 の実装記録（SCHEMA 配下の表を作った Tx の拡張クエリの `COPY` の受理。SQL-80・TABLE-27 のポインタ。親 #3700）

目的: #3607 の印（確定済み SCHEMA の配下へ作成）・#3749 の印（同じ Tx で作った SCHEMA の配下へ作成）の Tx で、拡張クエリの
`COPY FROM STDIN`・`COPY TO STDOUT` を簡易クエリと同じ範囲で受理する。

| 決定 | 内容 |
| ---- | ---- |
| D1 | 閉鎖していた `check_extended_copy_after_schema_creation` を削除。受理の範囲は簡易クエリと共有の `check_post_ddl_copy` が決める |
| D2 | 宛先の解決は `begin_copy_in_txn_armed` が write txn の重ね見で再解決する（DDL 済みの Tx は Bind の記録を捨てる）。Bind の記録と Execute 前の照合は同じ源どうしで一致し、確定済みカタログへ落ちない。`search_path = s, public` の未修飾 `t` は `s.t` に当たり `public.t` は不変 |
| D3 | `check_post_ddl_describe` の `schema_added_then_populated`・`schema_relations_dropped` の分岐は、`COPY` だけを許可リストでなく `check_post_ddl_copy` へ回す（DDL の前に Parse した文の Bind の再解決が `0A000` になるため） |
| D4 | 版の食い違い・ACL の照会が要る主体・SEQUENCE の関数を呼ぶ portal の閉鎖は `check_prepared_portal_after_ddl` に残す |

検証: engine の `sql4034_matrix`（世界 2 × `search_path` 2 × 文 5 × 入口 3 を作成確定済みのオラクルと比較）・`sql4034_rewind`
（`ROLLBACK TO`・stale の portal・失敗・SEQUENCE の関数）、wire の `wire_sql4034_txn_schema_extended_copy`（P0・失敗時の応答と台帳・3 テナント）。

残す拒否: SEQUENCE の関数を含む拡張 `COPY`・SCHEMA の削除・改名の後・`dropped` と重なる SCHEMA 削除（#3700）、権限系 DDL の後（#3713）。
未実施: 束縛ロール（ACL 主体）の拡張 `COPY` の個別の行列（既存の固定を保つ。#3700）。

## #4042 の整理記録（Tx 内の SCHEMA の DDL の後の残る拒否と tracked 注記の解消。SQL-80・TABLE-27 のポインタ。親 #3700）

親 #3700 を指していた `tracked:` 注記（63 行）を 1 件ずつ仕分け、`tracked: #3700` を 0 件にした。

| 仕分け | 内容 |
| ------ | ---- |
| 受理済み | #4033 で受理した拡張 `TRUNCATE`（`sql3738_same_txn_forms`）は `tracked:` を外した。残る `RESTRICT` の `0A000` は PostgreSQL 17 と同じ挙動 |
| 別の受け皿 | `schema_relations_dropped`・`removed` の後は #3693、権限・ポリシー・ロール・トリガ・関数の DDL の後は #3713。混在行は #3700 だけを外した |
| 意図的な拒否 | 下の形。注記は `intentional: docs/design/explicit-transaction.md` |

`tracked: #3533` のうち SCHEMA の DDL の後の形（`sql3554_txn_object_ddl_forms`・`sql80_txn_schema_table`）は意図的な拒否へ付け替えた。
非 SCHEMA の形の `#3533` は触らない。

### 結線しない形（意図的な拒否）

いずれも SQLSTATE は `0A000`。簡易クエリ・拡張クエリ（Parse／Bind／Execute）・`COPY` の入口で同じ固定文言を返し、名前・存在・件数を含まない。
Tx は失敗状態になり、部分適用しない。
例外: 修飾名は名前解決が先に失敗し、`0A000` にならない形がある（`qualified_names_after_cascade_and_rename_are_pinned` が固定）。`DROP SCHEMA s0 CASCADE` の後の `s0.t` は `42P01`、`ALTER SCHEMA s0 RENAME TO s9` の後の改名先 `s9.t` は `3F000`。改名前の名前 `s0.t` は `0A000` のまま。
また、データ変更 CTE で `current_schema()` を FROM なしで使う形は構文解析が先に失敗し `42601` になる（`sql4036_boundaries` の `data_modifying_cte_with_fromless_main_is_rejected_without_side_effects` が固定）。主クエリが表を読む形は #4530 で受理した。
また拡張クエリの Parse／Bind 段階では Tx は `InTransaction` のままで、失敗状態になるのは拒否が Execute に達した場合に限る。

| 形 | 固定文言 | 理由 |
| -- | -------- | ---- |
| `DROP SCHEMA ... CASCADE`・`ALTER SCHEMA ... RENAME TO` の後の後続文（CTAS・`ALTER TABLE` の列追加と型変更・SCHEMA 配下の `OR REPLACE VIEW` を除く。「#4339 の実装記録」で受理） | `...after SCHEMA DDL inside a transaction block yet`（`COPY` は `...after DDL inside a transaction block yet`） | 旧名・新名の解決が確定済みカタログと食い違い、他の SCHEMA・`public` の同名へ落ちる fail-open を防ぐ |
| 空の SCHEMA の `DROP SCHEMA`（RESTRICT）の後の後続文 | 空の SCHEMA を足した後と同じ範囲を受理（#4338）。ほかは `0A000` のまま | 「#4338 の実装記録」の残る拒否 |
| 要素つき `CREATE SCHEMA` の後の後続文（CTAS・`ALTER TABLE` の列追加と型変更・SCHEMA 配下の `OR REPLACE VIEW` を除く。#4339 で受理）、および SCHEMA の DDL の後の要素つき `CREATE SCHEMA` | `...after creating a relation inside a schema in a transaction block yet` ほか | 前提の照合（`view_precheck_blocked`）が結線されていない |
| `CREATE SCHEMA` 直後の表・型以外の DDL（`CREATE VIEW`・`CREATE SEQUENCE`・`ALTER SEQUENCE`・`DROP TYPE`・索引・GRANT 等。`ALTER TABLE` の `ADD COLUMN`・`ALTER COLUMN TYPE` と SCHEMA 配下の `CREATE OR REPLACE VIEW` は #4339 で受理） | SCHEMA の DDL の文言 | 作成先・採番の解決が write txn を読まない |
| SCHEMA 配下に表・型を作った後の結合 DML とその EXPLAIN | 同上 | 未修飾名の点照会が確定済みカタログで `public` の同名へ落ちる |
| 同上の後の SEQUENCE の関数を呼ぶ拡張 Execute・拡張 `COPY`、`COPY (SELECT current_schema()) TO`（FROM の無い形。表を読む形は #4530 で受理）、`current_schema()` を内側に持つ CTAS（FROM の有無によらない） | 同上 | 未修飾の SEQUENCE 名・現在の SCHEMA の実行時の解決が write txn を読まない |
| SCHEMA 配下の関係を作った後の生の `ParsedSql`、DDL の前に Bind した portal | `the portal was bound before DDL in this transaction; bind it again` ほか | 照合の根拠が無い |
| SCHEMA の USAGE の `GRANT`／`REVOKE` と SCHEMA の DDL の混在 | SCHEMA の DDL の文言 | 古い ACL を使う fail-open を防ぐ（権限側は #3713） |

比較対象との差: autocommit と、DDL を積まない Tx は受理する。PostgreSQL 17 はこれらの形をすべて受理するので既知の差であり、過剰拒否側（fail-closed）に倒している。

注意書き: 空の `DROP SCHEMA` の後の後続文は #4038 で受理候補（オーナー確認待ち）とした。#3700 の最終整理では結線せず意図的な拒否として記録した。
その後 #4331 の決定を受け、#4338 で受理した（「#4338 の実装記録」）。

### 3 テナント

`sql4042_tenants`: bob・carol が同名の SCHEMA・表・型と `bobonly` を持つ世界と alice だけの世界で、`CREATE SCHEMA`・配下への作成・削除・改名の後の後続文
（`current_schemas()` を含む）の応答が 1 バイトも変わらないこと、他テナントの名前・行を含まないこと、bob・carol の断面が変わらないことを固定する。

### 対象外

新しい形の受理（#3700 の他の子）、SCHEMA 配下のオブジェクトの DDL（#3699）。

## #4149 の実装記録（Tx の guarded の後続文を結線済みの種別の部分集合で判定する。SQL-80・SQL-40 のポインタ。親 #3713）

### 目的と述語

- 後続文ゲートの判定を `has_guarded_ddl()`（集合が空でない）から、「立っている印の集合 ⊆ 結線済みの種別の集合」の述語 `guarded_marks_all_wired`（`core/txn_ddl.rs`）へ替えた。`check_post_ddl_statement`・`check_post_ddl_copy` が同じ述語を使う。
- 結線済みの集合 `WIRED_GUARDED_KINDS` は空。空の間は述語の否定が `has_guarded_ddl()` と一致し、挙動は変わらない（全 128 集合の lib テストで固定）。
- 新しい `GuardedKind` を足しても既定で未結線になり、拒否側に倒れる。子は種別を集合へ足すことで、その種別の受理を開ける。

### SchemaUsage を集合へ入れない理由

- 受理は `ddl_schema_usage_only()`（印が `{SchemaUsage}` だけで表・SCHEMA 等の印が無い）と、`schema_usage_only_allows` が列挙した形だけが決める。
- 集合へ入れると、表の DDL が混ざった Tx や列挙外の形が汎用の許可リストへ落ち、受理が広がる（fail-open の方向）。特例は guarded の分岐の内側に残す。

### 評価順（実測）

| 入口 | 順序 |
| ---- | ---- |
| 簡易クエリ | 構文 → 名前解決 → ACL（`42501`）→ 読み取り専用（`25006`）→ 後続文ゲート（`0A000`） |
| 拡張クエリ | Parse の段の ACL（`42501`。Tx は `InTransaction` のまま）→ Parse の段の `0A000`（「after DDL」の文言）／Execute の後続文ゲート |
| COPY（簡易） | 後続文ゲートが ACL より先（付与の有無によらず固定文言の `0A000`） |

- guarded の Tx の ACL は `BEGIN` 時点の確定済みスナップショットを読む。ACL の照会が要る主体（自分が所有する表へ `GRANT` した束縛ロール）で、付与の無い表は `42501`、付与のある表は `0A000` になる。
- 差は自テナント内の自分の権限にだけ依り、他テナントの有無で変わらない（3 テナントのテストで固定）。

### 和を見る読み手の監査表

| 読み手 | 判定 | 子の義務 |
| ------ | ---- | -------- |
| `renamed_acl_writer` | 和 | 種別を結線済みへ足すとき、その種別の後に ACL の読み取り元を write txn にするかを決める（後続文の受理と同時に配線） |
| `insert_select_writer` | 和 | 同上（束縛の読み取り元） |
| `ddl_schema_added_only` | 和 | 同上（読み取り元の公開判定） |
| CTAS の腕（`txn_ctas.rs`） | 和（多重防御の拒否） | 同上 |
| `view_precheck_blocked` | 和（多重防御の拒否） | 同上 |

- 子が集合へ種別を足しても、これらは確定済みの読み取り元か `0A000` のままで、受理は広がらない。
- #4150 の決定: `renamed_acl_writer`・`insert_select_writer` は「印が結線済みの部分集合」の述語へ替えた（ポリシーの DDL は ACL・所有者・ロールのカタログを書かないため）。`ddl_schema_added_only`・CTAS の腕・`view_precheck_blocked` は和のまま。
- #4151 の決定: 権限の印も結線済みの部分集合に入るため `renamed_acl_writer`・`insert_select_writer` は権限の Tx でも write txn を返す。後続文は許可リストが閉じる（「#4151 の実装記録」）。
- #4153 の決定: トリガの印も結線済みの部分集合に入るため、`renamed_acl_writer`・`insert_select_writer` はトリガの Tx でも write txn を返す（トリガの DDL は ACL・所有者・ロールのカタログを書かない）。後続文は `trigger_marks_allow_in` の許可リストが閉じる（「#4153 の実装記録」）。`ddl_schema_added_only`・CTAS の腕・`view_precheck_blocked` は和のまま。
- #4154 の決定: `Role`・`Owner` も結線済みの部分集合に入る。`renamed_acl_writer`・`insert_select_writer` は、印が `{Policy, Privilege, Role, Owner, Trigger}` の部分集合なら write txn を返す。ロール・所有者の Tx に改名を積んだ形は write txn を返すが、後続文は許可リスト（`acl_catalog_marks_allow_in`・COPY の `ddl_acl_catalog_only`）で閉じる。`ddl_schema_added_only`・CTAS の腕・`view_precheck_blocked` は `has_guarded_ddl`（和）のままで、`Role`・`Owner` の印でも確定済みの読み取り元か `0A000` のまま。

### ROLLBACK TO

- 印は集合ごと巻き戻る（#3727 から変更なし）。前の savepoint の印は残り、後の印だけが消える。

### テスト

- lib: `sql::transaction::tests`（部分集合の総当たり）・`core::txn_ddl::wired_predicate_tests`（空の固定・全 128 集合の同値）。
- 結合: `sql_t40_up` の `sql4149_guarded_wired_predicate`（全種別・混在・SchemaUsage・評価順・ROLLBACK TO・3 テナント）。
- 対象外: 個々の種別の受理と、和を見る読み手の write txn への配線は #3713 の後続の子。

## #4150 の実装記録

ポリシー・行セキュリティの DDL（`Policy` の印）を積んだ Tx の後続文を受理する（SQL-80・RLS-13・SQL-40 のポインタ。親 #3713）。

### 結線と許可リスト

- `WIRED_GUARDED_KINDS` を `{Policy}` にした。`check_post_ddl_statement` は、`Policy` の印がある Tx で `policy_marks_allow`（既定は偽の許可リスト）が偽なら、従来と同じ guarded の固定文言の `0A000` を返す。
- 許可する形: DDL・Tx 制御・`SET`／`SHOW`・`INSERT`・`UPDATE`・`DELETE`・`TRUNCATE`・`INSERT ... SELECT`・EXPLAIN 系（結合 DML を除く）・最上位の読み取り（`USING PLAN` を含む）。
- 閉じたままの形（受け皿 #4155）: CTAS・`UPDATE ... FROM`・`DELETE ... USING`・`MERGE`・データ変更 CTE・カーソル・一時表の経路。`Policy` と他の未結線の印が混ざった Tx も従来の固定文言。
- COPY は `check_post_ddl_copy` が結線済みの印だけなら受理する（COPY TO は write txn を読む走査、COPY FROM は共有 write txn への書き込み）。
- ACL の読み取り元: `Policy` だけの Tx は `acl_writer_for` へ足さない。ポリシーの DDL は ACL を変えないため。`RENAME TO` との混在は `renamed_acl_writer` が write txn を返す。

### 主体・入口の結果

- 判定点は所有者を常に非所有者として扱い、`FORCE` は行の結果を変えず、`TO` の名前付きロールは #4371 で受理し、autocommit と同じ解決をする。
- 簡易・拡張（Parse・Bind・Execute）・COPY（TO・FROM。簡易・拡張）の全入口で、運用者・所有者・付与のある非所有者の結果が、同じ DDL を確定済みにした別 DB の結果と一致する。結果が旧定義と変わる組み合わせがある（古いポリシーで通らない）。
- ACL の照会が要る主体の拡張クエリは「after DDL」の `0A000` のまま（#4343 で受理へ変えた（「#4343 の実装記録」）。経緯は #3818）。
- ポリシー DDL の前に Parse した文は、Execute の再照合・再 Bind で新しいポリシーに従う。
- `USING PLAN`・トリガ本体（`BEGIN` 前に作った行トリガが RLS 対象の表を読む）・`INSERT ... SELECT`・`EXPLAIN INSERT ... SELECT`・`SET row_security = off` の後も、オラクルと一致する。

### テスト

- lib: `core::txn_ddl::wired_predicate_tests`（集合が `{Policy}`・全 128 集合）・`policy_write_txn_tests`（`FORCE` は write txn の中だけで立ち、確定済みは COMMIT まで立たない）。
- 結合: `sql3751_policy_ddl_entry`（6 DDL × 3 主体 × 13 文のオラクル一致）・`sql4150_policy_followers`・`sql4150_policy_rejections`（閉じたままの形・混在・3 テナント）。
- 変異確認: `policy_marks_allow` を常に真にすると `forms_outside_the_allowlist_stay_rejected` が赤になる。確認後に戻した。

### 対象外

- 権限・トリガ・関数・ロール・所有者の印の受理: #4151〜#4154。残る拒否の掃除: #4155。

## #4151 の実装記録

権限の DDL（`Privilege` の印: 表・列・SEQUENCE・関数の `GRANT`／`REVOKE`、USAGE 以外の SCHEMA 権限、`ALTER DEFAULT PRIVILEGES`）だけを積んだ Tx の読み取り系の後続文を受理する（SQL-80・SQL-40 のポインタ。親 #3713）。

### 結線と許可リスト

- `WIRED_GUARDED_KINDS` を `{Policy, Privilege}` にした。`privilege_marks_allow_in` は DDL・Tx 制御・`SET`／`SHOW` に加え、`ddl_privilege_only`（印がちょうど `{Privilege}`）のときだけ最上位の読み取り（`USING PLAN` を含む）と SELECT 系の `EXPLAIN`（`ANALYZE`・`VERBOSE`・`FORMAT JSON` を含む）を受理する。
- COPY は `COPY TO` だけ受理する。方向は `check_post_ddl_copy(txn, is_copy_to)` が判定し、簡易は字句列（修飾名を 1 つの関係名として読む。カタログを読む前）、拡張は検証済みの文から取る。一時表を参照する形は偽に倒す。
- 閉じたまま: 書き込み系は #4152 で受理した（「#4152 の実装記録」）。列挙外の形（結合 DML・`MERGE`・データ変更 CTE・CTAS・SEQUENCE 関数・カーソル・一時表の経路）と、他の印・表・SCHEMA・型の DDL・改名との混在（受け皿 #4155）。
- `ALTER DEFAULT PRIVILEGES` は既存の表の ACL を変えず、その効果は同じ Tx の中では観測できない（表の DDL と混ぜると閉じるため）。

### 読み取り元の選択点（P0）

- 解決器・`search_path`・USAGE・表の ACL・COPY の宛先・Parse／Bind／Describe(S) の再検査は、`ddl_acl_writer_wired`（USAGE の DDL だけ、または権限の DDL だけ）の 1 つの述語で同じ write txn へそろえる（`schema_usage_writer`・`schema_added_path_src`・`copy_path_src`・`acl_writer_for`）。`GRANT ALL ON SCHEMA` は `Privilege` だが USAGE を変えるため、一部だけ切り替えると REVOKE の後に古い USAGE で通る。
- 関数 EXECUTE の拒否集合は、`acl_writer_for` が `Some` の Tx の入口で write txn から引く。UDF を呼ぶ読み取りは Tx の有無によらず「calling a LANGUAGE sql or plpgsql function is not supported in this context」の `0A000` のため、受理される形では観測できない。
- 拡張クエリは `usage_only_extended_allows` を権限の DDL だけの Tx へ広げ、読み取りと `COPY TO` だけ通す。DDL の前に Parse した文は Parse の ACL が `BEGIN` 時点の判定のため、GRANT の後に偽の `42501` になりうる（閉じる側）。REVOKE の後に通ることはない。

### 評価順の変化と監査表

- `renamed_acl_writer`・`insert_select_writer` は部分集合の述語のまま。権限の Tx では write txn を返すが、後続文は許可リストが閉じる。`ddl_schema_added_only`・CTAS の腕・`view_precheck_blocked` は和のまま。
- 許可リスト外の書き込みの結果が評価順で変わる: REVOKE の後は `42501`、GRANT の後は `0A000`（どちらも閉じる側）。

### テスト

- lib: `sql::transaction::tests::privilege_only_requires_exactly_that_mark`・`core::txn_ddl::wired_predicate_tests`（集合が `{Policy, Privilege}`・全 128 集合）。
- 結合: `sql_t40_up` の `sql4151_privilege_readers`（17 ケース × 簡易・拡張・COPY のオラクル一致と絶対値）・`sql4151_privilege_rejections`（書き込み・列挙外・混在・巻き戻し・未コミットの不可視・他テナントの有無・関数 EXECUTE・一時表の COPY）。既存の固定は、権限だけの Tx の読み取りを受理へ更新した（書き込みは #4152 で受理）。
- 変異確認（確認後に戻した）: `acl_writer_for` を USAGE だけに戻す、`schema_usage_writer` を USAGE だけに戻す、`privilege_marks_allow_in` を常に真にする、COPY の方向判定を外す、のいずれも `sql4151_*` が赤になる。拡張クエリの Bind 再検査の読み取り元を戻す変異と、関数 EXECUTE を `Latest` へ戻す変異は未実施。

### 対象外

- 書き込み系の後続文: #4152（受理済み）。混在・列挙外の形の残る拒否: #4155。

## #4152 の実装記録

権限の DDL（`Privilege` の印）だけを積んだ Tx の書き込み系の後続文（`INSERT`・`UPDATE`・`DELETE`・`TRUNCATE`・`INSERT ... SELECT`・`EXPLAIN` の DML・`COPY FROM`）を、write txn の ACL で判定して受理する（SQL-80・SQL-40 のポインタ。親 #3713）。

### 結線と許可リスト

- `privilege_marks_allow_in` は、`ddl_privilege_only` のとき USAGE の DDL だけの Tx と同じ列挙（`schema_usage_only_allows`）を使う。`privilege_read_allows` は削除した。#4151 で受理した読み取りの結果は `sql4151_*` で変わらないことを確認した。
- COPY: `check_post_ddl_copy` の第 2 引数を「一時表を参照しない永続の COPY か」（`is_persistent`）へ替え、`COPY FROM`・`COPY TO` の両方を通す。簡易は字句列（読めなければ偽）、拡張は `copy_is_persistent` で判定する。`usage_only_extended_allows` は USAGE の腕と権限の腕を 1 本にした。
- 読み取り元は #4151 の `ddl_acl_writer_wired` のまま。新しく切り替える箇所は無い。

### 読み取り元（書き込み）

| 入口 | ACL の読み取り元 |
| ---- | ---------------- |
| 簡易クエリの書き込みゲート | `acl_writer_for(txn)`（write txn） |
| 拡張クエリの Parse・Bind・Describe の再検査 | `schema_usage_writer`・`usage_writer`（write txn） |
| COPY の開始・commit 時の再判定 | write txn |
| TRUNCATE CASCADE の閉包 | write txn |
| `INSERT ... SELECT` の束縛・DEFAULT の採番 | write txn |

### 本体の入口の決定

| 入口 | 決定 |
| ---- | ---- |
| トリガ本体 | 結線済み。解決器・`path_src`・ACL が発火元の write txn にそろう。テストはオラクル一致 |
| ビュー経由の書き込み・INSTEAD OF | 意図的な拒否。独自の read txn を開くため、権限の Tx だけ開くと展開と ACL の読み取り元が混ざる。`0A000`・Tx は `Failed` |
| PL/pgSQL 本体（DO・ルーチン） | 意図的な拒否。ACL を `renamed_acl_writer`・解決器を確定済みで読み、write txn にそろっていない。ACL だけ替えると解決器と ACL をそろえる契約を破る |

- 一般の DDL 済みの Tx の受け皿は #3533。

### 評価順の変化

- REVOKE の後の書き込みは `0A000` から `42501` へ、GRANT の後は成功へ変わった。

### テスト

- 結合: `sql4152_privilege_writers`（21 ケース × 22 シナリオの簡易・拡張オラクル一致、絶対値、SCHEMA 権限）・`sql4152_privilege_bodies`（トリガ本体・ビュー・DO・混在・COPY FROM・TRUNCATE CASCADE・巻き戻し・3 テナント）。既存の固定（`sql3752_*`・`sql3727_*`・`sql3737_*`・`sql4151_privilege_rejections`・`sql80_txn_security_ddl`）は権限の Tx の書き込みを受理側へ移した。
- 変異確認（確認後に戻した）: COPY の永続判定を外すと `temp_table_copy_stays_closed` が赤になる。ほかの変異（`acl_writer_for` を USAGE だけに戻す・Bind 再検査の読み取り元を戻す・commit 時の再判定を確定済みに替える）は未実施。

### 対象外

- 混在・列挙外の形（結合 DML・`MERGE`・データ変更 CTE・CTAS・SEQUENCE 関数・カーソル・一時表の経路・UDF 呼び出し）の残る拒否: #4155。

## #4153 の実装記録

親 #3713。SQL-80・TABLE-45 のポインタ。`Trigger` の印（`CREATE`／`DROP TRIGGER`・`CREATE OR REPLACE TRIGGER`）だけの Tx の後続文を受理する。

### 結線と許可リスト

- `WIRED_GUARDED_KINDS` を `{Policy, Privilege, Trigger}` にした。受理は `trigger_marks_allow_in`（`ddl_trigger_only` かつ `schema_usage_only_allows` の列挙）だけが決める。
- `ddl_trigger_only` は印がちょうど `{Trigger}` で、関係・SCHEMA・型・関数・改名・DROP の DDL を積んでいない形。印の組み合わせ（`{Trigger}` と他の印・DDL）は固定文言の `0A000`（受け皿 #4155）。
- COPY は `check_post_ddl_copy` に `Trigger` の明示ゲートを足した（`ddl_trigger_only` かつ永続の宛先だけ受理。足さないと結線済みの判定だけで黙って開く）。
- 拡張クエリの `usage_only_extended_allows` には足さない（ACL の照会が要る主体の拡張クエリは #3818 の拒否のまま。#4343 で受理へ変えた（「#4343 の実装記録」））。`acl_writer_for`・`ddl_acl_writer_wired` にも足さない（トリガの DDL は ACL・USAGE・解決器を変えない）。

### 読み取り元

- 発火計画（`plan_row_triggers`・`plan_truncate`・`any_triggers_exist`）は引数の write txn を読む。
- NOT NULL の延期判定の Tx から到達する呼び出し元（`execute_update_form`・`execute_predicate_update_form_pre`・`run_predicate_update_resolved`・EXPLAIN の DML・トリガ本体）は `from_target`・write txn を渡す。
- `Committed` を渡す `execute_bound_update_in_session`（NoSQL 表層の autocommit）と `run_partitioned_update`（Tx 内は `25001`）は明示 Tx から到達しない。

### 和を見る読み手

- 監査表（「和を見る読み手の監査表」）に #4153 の決定を追記した。`renamed_acl_writer`・`insert_select_writer` は結線済みの部分集合の述語のためトリガの印でも write txn を返し、`ddl_schema_added_only`・CTAS の腕・`view_precheck_blocked` は和のまま（`has_guarded_ddl` が真のため公開しない）。

### 本体の入口の決定

- ビュー経由の書き込み（INSTEAD OF）・DO は許可リストに無く、意図的な拒否のまま（#4152 と同じ理由）。
- `ALTER TRIGGER` の構文は無い。変更は `CREATE OR REPLACE TRIGGER` と同じ Tx での DROP → CREATE で扱う。

### テスト

- 結合: `sql4153_trigger_followers`（9 DDL × 13 文の列 × 3 主体 × 簡易・拡張のオラクル一致・発火の追従・`ROLLBACK TO`）・`sql4153_trigger_deferral`（延期判定のオラクル一致と絶対値、他テナントの有無で alice の応答が変わらない）・`sql4153_trigger_rejections`（列挙外・混在）。既存の固定（`sql3727_*`・`sql3737_boundary_texts`・`sql3738_same_txn_forms`・`sql4050_rejections`・`sql4149_*`）はトリガだけの Tx を受理側へ移した。
- 変異確認（確認後に戻した）: `ddl_trigger_only` を印の包含へ緩めると `mixture_with_another_kind_stays_rejected` が赤になる。延期判定の読み取り元を `Committed` へ替える変異は未実施。
- 冪等な `GRANT`（付与済み）は印を立てないため、トリガの DDL との混在でも閉じない。

### 対象外

- 関数の DDL の印: #4154。混在・列挙外の形の残る拒否: #4155。最終監査: #4156。

## #4154 の実装記録

SQL-80・SQL-40・RLS-12・RLS-13 のポインタ。親 #3713。ロール・所有者の DDL の後の後続文を受理し、関数（`DROP FUNCTION`）は閉じたまま理由を固定する。

### 結線

- `WIRED_GUARDED_KINDS` を `{Policy, Privilege, Role, Owner, Trigger}`（`Trigger` は #4153）にした。`Policy` と `Trigger` に `ACL_CATALOG_KINDS` を和（`GuardedMarks::union`）で足す形で導く。`Role`・`Owner` は `Privilege` と同じ許可リスト（`acl_catalog_marks_allow_in`）で受理する。
- 述語 `ddl_acl_catalog_only`: 印が `{Privilege, Role, Owner}` の非空の部分集合で、関係・SCHEMA・型・関数・改名・DROP の DDL を積んでいない。旧 `ddl_privilege_only` を置き換えた。
- 読み取り元の選択点は `ddl_acl_writer_wired`（= USAGE だけ または `ddl_acl_catalog_only`）の 1 か所のまま。`acl_writer_for`・`schema_usage_writer`・COPY の宛先・Bind 再検査が一斉に write txn へそろう。
- 3 種別の混在は同じ write txn の ACL・ロールの閉包・所有者で判定されるため受理する。Policy・Trigger・Function・SchemaUsage・表や SCHEMA の DDL との混在は固定文言の `0A000`（受け皿は #4155）。
- `Trigger` との混在: `acl_catalog_marks_allow_in` は `ddl_acl_catalog_only`、`trigger_marks_allow_in` は `ddl_trigger_only`（印がちょうど `{Trigger}`）を要する。`{Role, Trigger}` などは両方が偽で、DDL・Tx 制御・`SET`/`SHOW` 以外は固定文言の `0A000`。COPY の明示ゲートも両方が独立に効く（`sql3737_boundary_texts`・`sql4050_rejections` で固定）。

### 読み手の棚卸し

| 読み手 | 読み取り元 | 結論 |
| ------ | ---------- | ---- |
| 表の ACL の所有者の暗黙権限 | `owner_of_in_txn(src)`（ACL と同じ `src`） | write txn にそろう |
| SCHEMA の USAGE・CREATE の所有者の暗黙権限 | 同上 | write txn にそろう |
| ロールの閉包（INHERIT の辺） | `effective_roles_in_txn(src)` | write txn にそろう |
| 行セキュリティ | 所有者・ロールを見ない（`PolicyActor` は常に非所有者・`BYPASSRLS` なし） | 所有者・ロールの変更で結果は変わらない |
| ロールの属性（login・password 等） | 接続時の認証だけ | 後続文の判定に入らない |

和を見る読み手（監査表）の判定は次のとおり（コードで確認した結果）。

| 読み手 | `Role`・`Owner` を足した後 |
| ------ | -------------------------- |
| `renamed_acl_writer`・`insert_select_writer` | 結線済みの部分集合の述語（`guarded_marks_all_wired`）。write txn を返す。混在は許可リストで閉じる |
| `ddl_schema_added_only`・CTAS の腕・`view_precheck_blocked` | `has_guarded_ddl`（和）のまま。受理は広がらない |
| `WIRED_GUARDED_KINDS` の定義 | `Policy`・`Trigger` と `ACL_CATALOG_KINDS` の和から導く（二重定義にしない） |
| `Trigger` と `Role`・`Owner` の混在 | 両方の許可リストが偽（`ddl_trigger_only`・`ddl_acl_catalog_only`）で、受理は広がらない |

### 評価順の変化

- REVOKE・メンバーシップの剥奪・所有者の移譲の後に権限を失った主体: `0A000` から `42501` へ。付与・所有の取得の後は成功へ。

### 結線しない形

| 形 | 扱い | 理由 |
| -- | ---- | ---- |
| `SET ROLE`・`RESET ROLE` | 未対応（#3533 の残件。#4155 で意図的な拒否から改めた） | 解決・認可が確定済みカタログを自前で読む。未 commit のメンバーシップから切り替える意味論を定義せず、剥奪の後に古いメンバーシップで切り替える fail-open を避ける（改訂: #4352 で両案と PG17 の実測を記録した。決定は #4353、実装は #4354。「#4352 の設計案」参照）（改訂: #4354 で受理した。「#4354 の実装記録」） |
| ビュー経由の書き込み・INSTEAD OF・DO・ルーチン本体 | 意図的な拒否 | #4152 と同じ理由（独自の read txn・確定済みの解決器を読む） |
| 結合 DML・`MERGE`・データ変更 CTE・CTAS・SEQUENCE 関数・カーソル・一時表の経路と、範囲外の混在 | `tracked: #4155` | 兄弟 #4150〜#4152 と同じ受け皿 |
| `DROP FUNCTION` の後の全後続文（Function） | 閉じたまま（`tracked: #3713`） | 下記 |

### Function を結線しない理由

- 関数の解決はセッションの UDF レジストリを読み、wire-server が文ごとに世代を見て確定済みカタログから再ロードする。他セッションの関数 DDL の commit が Tx の writer 取得より前、世代の更新が後になると、次の再ロードで削除した関数がレジストリへ復活しうる（P0・fail-open）。受理には、write txn から読み直す Tx 対応の refresh（engine と wire-server の両方）が前提になる。
- `DROP FUNCTION ... CASCADE` は依存トリガを消すが `Trigger` の印が立たない。受理するなら Trigger の印も立てる必要がある。
- 以上を fail-closed 優先で本 Issue では入れず、Function の印は未結線のまま固定文言の `0A000` を保つ。

### テスト

- 結合: `sql4154_acl_catalog_followers`（12 ケースの簡易・拡張オラクル一致、絶対値、`SET ROLE`、混在・列挙外、巻き戻し、3 テナント）。既存の固定（`sql3727`・`sql3550`・`sql3723`・`sql3737_boundary_texts`・`sql3743_rejections`・`sql4044`・`sql4045`・`sql4050`・`sql4149`・`sql4151`・`sql4152`）はロール・所有者の Tx を受理側へ移し、閉じた形はポリシー等との混在で固定した。
- lib: `acl_catalog_only_requires_subset_of_acl_kinds`（全種別の部分集合）・`wired_predicate_tests`（結線済み集合と全 128 集合）。
- 変異確認（確認後に戻した）: `ddl_acl_writer_wired` を権限だけの形へ戻すと `sql4154` の 4 本が赤になる。

### 対象外

- 混在・列挙外の形の残る拒否と `tracked: #3713` の全体の仕分け: #4155。最終の監査・突合: #4156。
- Function（`DROP FUNCTION`）の受理: Tx 対応の UDF refresh の修正が前提。受け皿の Issue は未起票（要承認）。（改訂: #4348 で設計を記録した。実装は #4350・#4351。「#4348 の設計記録」参照）

### #3715 の実装記録（Tx 内の ALTER COLUMN ... DROP EXPRESSION。SQL-80・TABLE-50 (3) のポインタ）

- 受理範囲: 単独形・`IF EXISTS`・複数アクションの子・SCHEMA 配下の表。形式フィルタ（`alter_table_in_txn_target`・`multi_action_child_in_txn`）と SCHEMA の許可リスト（`schema_alter_shape_allowed`）へ足しただけで、適用の本体は autocommit と共有する（新しい catalog コードなし）。
- 世代の bump と DDL 印は合流点が担い、冪等な no-op では立たない。SCHEMA 配下の USAGE・生存は既存の再判定が担う。
- SQLSTATE は autocommit と一致する（`55000`・`42703`・`42P01`・`42809`）。ROLLBACK・`ROLLBACK TO`・失敗後の復帰で生成列に戻る。
- 後続文（INSERT・UPDATE・拡張クエリ・参照列の DROP/RENAME/TYPE）は autocommit のオラクルと一致することを実測した。
- テスト: `sql3715_txn_drop_expression.rs`（3 テナント含む）。拒否固定は ENUM 型の列の追加（`tracked: #3714`）へ付け替えた。
- 対象外: `DROP EXPRESSION` 以外の生成列の ALTER。

## #3731 の実装記録（`ALTER TABLE ... ADD COLUMN ... DEFAULT nextval('<既存 SEQUENCE>')` の受理。SQL-80・TABLE-24 のポインタ。親 #3533）

- **受理する形**: autocommit・複数アクション・明示 Tx。整数 3 型の列（nullable・`NOT NULL`）。SCHEMA 配下の表は同じ SCHEMA の SEQUENCE で受理し、public の SEQUENCE は `42501`。
  構文段の拒否を外し、3 経路は `sql::ddl::add_sequence_default_column_in_txn` を共有する。
- **採番源**: 埋め戻しは `catalog::sequence::BackfillNumberSource` を実装した採番源から行ごとに値を得る。既存 SEQUENCE は `ExistingSequenceNumbering` が行ごとに
  `SequenceAllocator::next_value_in_txn` を呼ぶ（メモリ上の現在値・状態行・同じ Tx の RESTART 後のカーソルを `nextval` と同じ規則で読む）。暗黙 SEQUENCE（#3605）は従来の `BackfillNumbering`。
  session の `currval`・`lastval` には記録しない（他テナントの採番位置を session に見せないため）。
- **意味論**: 払い出しは非トランザクション。RESTART なしなら ROLLBACK・失敗・中断の後も値は消費済みで、後続の INSERT は続きから。同じ Tx で RESTART した SEQUENCE は ROLLBACK で RESTART 前の位置の続きに戻る。
  列と行の書き換えは失敗・ROLLBACK・`ROLLBACK TO` で残らない。上限（`2200H`）・列型の範囲外（`22003`）・カーソル数超過（`54000`）は文全体の失敗。
- **判定順**: スキーマ取得 → `IF NOT EXISTS` の skip（採番しない）→ 型整合（整数以外は `42601`・`currval` は `0A000`）→ 行識別方式（採番方式以外は `0A000`）→ 列名の重複（`42701`）→ catalog 本体
  （SEQUENCE の存在は同じ write txn。無ければ SEQUENCE 名で `42P01`。表・ビューの名前も `42P01`）。確認点は `add_column_sequence`・`add_column_backfill`・`add_column_final`。
- **権限**: DDL は運用者権限（`CREATE TABLE ... DEFAULT nextval` と同じ。SEQUENCE の ACL は DDL の時点では見ない）。PostgreSQL は実行者の USAGE・UPDATE を求める点が異なる意図的な差。
  以後の INSERT の採番は従来どおり書き込みロールの ACL を検査する。上限到達の成否は他テナントの行数に依存し、観測できるのは DDL 権限を持つ運用者だけ（#3605 と同じ）。
- **依存**: 列の `default_expr` が載るだけで `DROP SEQUENCE` は `2BP01`（追加の記録なし）。
- **既知の差**: 1 文で同じ SEQUENCE を参照する ADD COLUMN を複数書くと、列ごとに全行を走査するので値は列 a の全行 → 列 b の全行の順（PostgreSQL は行ごとに a, b）。
- **残す拒否**: 従来方式の表（`intentional:`。`sequence-namespace-and-ledger.md`）。一時表は既存の振り分けで `0A000`（意図的な拒否。#3604 の決定。`temp-table.md`）。`currval` の DEFAULT・時刻関数の DEFAULT は `0A000`（#3533）。
- **テスト**: `sql3731_add_column_nextval_default.rs`（3 テナント・型・複数アクション・ROLLBACK・`ROLLBACK TO`・上限・範囲外・中断・`IF NOT EXISTS`・依存・存在と種別・SCHEMA・従来方式・再オープン）、
  `sql3554_txn_object_ddl_forms.rs`（RESTART の後）、`table24_sequence_nextval.rs`。

## #3769 の実装記録（DDL 済みの Tx でのビュー経由の読み取りと、同じ Tx で作った matview・ビューの名前解決。SQL-80 のポインタ。親 #3533）

- **方式**: 重ね見（`sql/txn_overlay.rs`）に「Tx が作成・置き換えたビュー・matview の定義」を載せる。キーは relation の版表
  （`catalog/relation_revision.rs` の `changed_relation_revisions_in_write_txn`）の確定済みとの差分で、差分のキーだけを write txn から点引きする。
  版カウンタが両側で等しければ走査しない。差分が `MAX_IDENTITY_RELATIONS` を超えるときは読み取りを開かない（fail-closed）。
  定義はスレッドローカルの重ね見にだけ置き、世代キャッシュには載せない（V4）。
- **開く範囲**: `TableLookup for Storage` の `view_definition`・`materialized_view_columns` は、`with_view_reads`（簡易クエリの解析・拡張クエリの
  Parse／再 Parse／Bind）または `ViewReadsOpen`（Describe）の区間だけ重ね見を読む。開かない区間（実行・トリガ本体・ルーチン・COPY・CTAS 等）は従来どおり固定文言の `0A000`。
  触っていないビューは確定済みの定義（write txn と同一内容）、消えたビューは既存の `overlay_view_absent`。ビューが消えうる Tx で消えたかを判定できない形は閉じる。
- **形の判定**: 区間で定義を返した文だけ、解析の後に `txn_ddl::check_view_read_shape` が `ParsedSql` を網羅的に判定する（既定は閉じる）。
  受理: 最上位の `SELECT`・集計・走査・評価後射影形ビュー・matview の葉・CTE（具体化経路を含まない `WITH`）、`INSERT ... SELECT` の内側（挿入先が実表）、
  その `EXPLAIN [ANALYZE]`・`EXPLAIN (FORMAT JSON)`。閉じる: 副問い合わせ・集合演算・`FOR UPDATE` のビュー、ビューへの更新・結合 DML・データ変更 CTE（#3691）、
  VERBOSE・トリガ本体・ルーチン・`COPY`・CTAS・`DECLARE`・ビュー上のビュー定義（#3533）。`EXPLAIN` の評価後射影形ビューは autocommit と同じ `42601`。
- **Describe**: 評価後射影形ビューの本文の列導出と照合順序の検査は共有 write txn から行う。
- **権限**: ACL の読み取り元は変えない。同じ Tx で作ったビューの権限は write txn にしか無いため、束縛ロールではオラクルより狭い拒否になりうる（fail-closed）。`bound_role_never_reads_more_than_the_oracle` で広がらないことを固定。
- **既知の閉じたまま**: `CREATE OR REPLACE VIEW` の後の読み取りは `removed` 側（#3693）で閉じる。
- **テスト**: `sql3769_matrix`（DDL 4 種 × 入口 3 種 × 15 形をオラクルと比較し絶対値を固定・閉じた形・束縛ロール）、`sql3769_same_tx_names`（作成・削除・ROLLBACK・
  `ROLLBACK TO`・積み直し・COMMIT・他テナント）、`sql3769_cancel`（確認点の掃引）。拒否固定は受理に更新し、残る拒否の注記を #3691・#3533 へ付け替えた。
- **対象外**: ビュー経由の更新（簡易クエリは #3974、拡張クエリは #3975 で受理。残りは #3691）、PG17 の実機照合（#3698。close 済みのため今回は未実施）。依存・`unsafe`・公開 API・CI 構成の変更なし。

## #3971 の実装記録（DDL 済みの Tx の `UPDATE ... FROM`・`DELETE ... USING` のビュー元。SQL-53・SQL-80 のポインタ。親 #3691）

- 方式: 構文の段が #3769 の区間で共有 write txn のビュー定義・表スキーマから `DmlFromSource::View` を解決する。`check_view_read_shape` と `joined_dml_shape_allowed` が同じ `dml_sources_wired`（実表・1 表だけの単純形ビュー。`DmlFromSource` を網羅的に match）を共有し、ゲートが本体より広がらない。世代キャッシュには載せない（V4）。
- 受理: 同じ Tx で作ったビュー・基表の列追加後のビュー・連鎖ビュー・WHERE つきビュー。DROP したビューは autocommit と同じ `42P01`。簡易クエリ・拡張クエリ（DDL の前後の Parse）とも、DDL を先に確定した世界と結果・件数・タグ・SQLSTATE が一致する。
- 残る拒否（固定文言の `0A000`）: 評価後射影形・列別名つきビュー・matview、`EXPLAIN` 系のビュー元（#3691）、`removed`・`schema_changed`・guarded の Tx（#3533・#3784）。
- トリガの扱いは変更なし（実行本体が発火する）。
- テスト: `sql3971_txn_joined_dml_view_source`（オラクル・絶対値・ROLLBACK TO・拒否固定・3 テナント）。`sql3718`・`sql3735` の `view-source` の拒否行は受理側へ移した。

## #3974 の実装記録（DDL 済みの Tx の単純形ビューへの `INSERT`・`UPDATE`・`DELETE`〔簡易クエリ〕。SQL-80・TABLE-43 のポインタ。親 #3691）

- **読み取り源**: 解析の段は #3769 の区間（`with_view_reads`）で、ビューの分類と `check_view_*` を重ね見対応の `TableLookup for Storage` に通す（Tx が触ったキーは write txn、触っていないキーは writer 保持中の確定済み＝同一内容）。
  検査を通した文には `post_ddl_checked` の印を付ける。実行の段（`run_view_write`）は共有 write txn を読み取り源にし、書き換え・基表スキーマ・指紋（`view_write_fingerprint_in_txn`）を同じ txn から取る。確定済みカタログを黙って読む経路は作らない。
- **指紋の照合**: DDL 済みの Tx は 1 回だけ試行し、確定済みの指紋とは比べない（writer 保持中は並行 DDL が入らない）。照合の不一致は不変条件違反として固定文言の内部エラーで閉じ、`55P03` にしない。autocommit・DDL なしの Tx は従来の再試行（上限 8 回・`55P03`）のまま。
- **許可リスト**: `check_post_ddl_statement` の 3 腕は `!removed && !schema_changed && !temp_routed && post_ddl_checked()`。印の無い文（PL/pgSQL 本体・区間外の解析）は固定文言の `0A000` のまま。`guarded` の Tx は先行の分岐で閉じる。`check_view_read_shape` も同じ印で判定する。
- **V4**: write txn の定義・スキーマは世代キャッシュへ載せない（スナップショット構造体と重ね見だけを使う）。
- **残した拒否**:

  | 形 | 応答 | 理由・受け皿 |
  | -- | ---- | ------------ |
  | INSTEAD OF トリガを持つビュー | 固定文言の `0A000`（書き込み前。名前・トリガの有無を含めない） | トリガ発火の検証は #3691 |
  | 拡張クエリ（Describe・Bind・Execute） | 固定文言の `0A000`（`simple_query_only_after_ddl_form`。Describe は列を公告しない）。#3975 で受理へ改めた | 解消済み（#3975） |
  | `removed`・`schema_changed`・guarded の Tx | 固定文言の `0A000` | #3693・#3713・#3691 |
  | 自動更新不可のビュー（`55000`）・matview（`42809`）・`WHERE` 内サブクエリ・`id` 別名の写像 | autocommit と同じ拒否（DDL を先に確定させた世界と一致） | autocommit と同じ挙動のため意図的 |
  | トリガ本体・ルーチンからのビュー書き込み | 固定文言の `0A000`（DDL の有無によらない） | #3691 |

- **補足**: matview は Tx 内で作れないため、同じ Tx で作った matview への書き込みは対象外。同じ Tx で作った先順位のビューへの未修飾 `UPDATE`・`DELETE` は、そのビューの基表へ書く（後順位の表へ落ちない）。
- **テスト**: `sql3974_matrix`（DDL 5 種 × 文 × 入口をオラクルと比較・既定値・`WITH CHECK OPTION`・同じ Tx のビュー・絶対値）、`sql3974_extended`（DDL の前後の Parse）、`sql3974_rejections`、`sql3974_rewind`（COMMIT・ROLLBACK・SAVEPOINT・再試行なし）、`sql3974_tenants`（3 テナント・束縛ロール）、`sql3974_triggers`（基表トリガ）。`sql3769_matrix`・`sql80_txn_table_ddl` の拒否固定は受理側へ更新した。
- **対象外**: 拡張クエリの受理・INSTEAD OF の発火・結合 DML と `MERGE` のビュー対象（#3691）、PG17 の実機照合（未実施）。依存・`unsafe`・公開 API・CI 構成の変更なし。

## #3975 の実装記録（DDL 済みの Tx の単純形ビューへの `INSERT`・`UPDATE`・`DELETE`〔拡張クエリ〕。SQL-80・TABLE-43 のポインタ。親 #3691）

- **読み取り源**: 3 形の Describe は、INSTEAD OF トリガ（`list_triggers_in_txn`）・ビュー定義・基表スキーマ（`ViewWriteSrc::Writer`）を、Execute と同じ順序で共有 write txn から読む。確定済みカタログは読まない。導出は `describe_view_write` に 1 か所へまとめ、確定済みの経路（autocommit・DDL なしの Tx）は同じ関数の `writer = None` で通す。
- **結線 4 か所**: Describe(P)・Describe(S)・`refresh_prepared_src_view` の公告列（基準なしの例外を含む）・Parse の基準列の上書き。`simple_query_only_after_ddl_form` を `false` に戻すのと同じコミットで結線した（片方だけだと確定済みカタログの列を公告する fail-open になる）。上書きしないと、同じ Tx で作ったビューが 2 つ目の DDL の後の Bind で誤った「cached plan」の `0A000` になる。
- **writer が無い Tx**: `removed`・`schema_changed`・guarded は、確定済みカタログへ落とさず固定文言の `0A000`。`check_post_ddl_statement` が受理する状態は `insert_select_writer` が writer を返す状態に含まれる。一時側へ振り分けた文は従来経路。
- **INSTEAD OF**: DDL 済みの Tx で該当トリガがあれば、`RETURNING` の有無を問わず Execute と同じ固定文言の `0A000`（名前・トリガの有無を含めない）。テナント未束縛も `0A000`。
- **V4・V7**: Describe は write txn を読むだけで、書き込み・台帳・世代キャッシュに触れない。Bind の後に DDL・`ROLLBACK TO` を挟んだ portal は、既存の版の照合で「bind it again」の `0A000`（書き込みは残らない）。
- **残した拒否**: INSTEAD OF のビュー（#3691）、`removed`・`schema_changed`・guarded（#3693・#3713・#3691）、autocommit と同じ拒否（意図的）は従来どおり。
- **テスト**: engine の `sql3975_txn_view_write_extended`（DDL × 文 × 拡張クエリの入口をオラクルと比較・`$n`・DDL の前の Parse・Parse 後の 2 つ目の DDL・V4・V7・巻き戻し・3 テナント・残る拒否）、`sql3974_matrix`・`sql3769_matrix` の拡張クエリの入口、wire-server の `sql3975_txn_view_write_extended`。
- **対象外**: INSTEAD OF の発火・結合 DML と `MERGE` のビュー対象・本体からの書き込み（#3691）、`removed` 後（#3693）、guarded 後（#3713）、副問い合わせ等の内側のビュー（#3533）、PG17 の実機照合（未実施）。依存・`unsafe`・公開 API・CI 構成の変更なし。

## #3976 の実装記録（DDL 済みの Tx でビューを対象にする `MERGE`。SQL-79・TABLE-43・SQL-80 のポインタ。親 #3691）

- **ゲート**: `view_read_shape_allowed` に `ParsedSql::Merge` の腕を足した。対象がビューで、元が非ビューの実表の形だけ開く（`expanded` は文全体で 1 つの印のため、どこがビューを読んだかを区別できない）。ビュー元（#3973）・ビューや matview を読む部分クエリの元・EXPLAIN 系・DO ブロック・matview 対象は従来の固定文言の `0A000` のまま。受け皿は #3691（ビュー元は #3973）。
- **束縛の共有**: 対象ビューの束縛を `bind_merge_target_view` に切り出し、autocommit の `bind_merge_stmt_with_schemas` と `bind_merge_stmt_in_writer` が同じ順序で呼ぶ（INSTEAD OF の判定、自動更新可能性、指紋、基底表スキーマ）。writer 側は読み取り源・指紋・トリガのカタログとも共有 write txn で、確定済みカタログを読む経路は無い。`describe_merge_writer` も同じ入口を通る。
- **文言**: INSTEAD OF トリガが該当するビューは autocommit と同じ固定文言（`INSTEAD_OF_TARGET_UNSUPPORTED`）の `0A000`。評価後射影形・自動更新不可は autocommit と同じ `55000`、`WITH CHECK OPTION` 違反は `44000`。
- **実行段**: `execute_merge_in_txn` は変えない。指紋の照合・INSTEAD OF の再照合・`ViewWriteScope` は共有 write txn を読むため束縛と一致し、再試行は起きない。
- **基表トリガ**: 扱いは変えない。事前拒否はせず実行本体が発火する（#3981）。`RETURNING` とトリガの組だけは従来の固定文言の `0A000`。
- **テスト**: `sql3976_txn_merge_view_target`（オラクル比較の行列を簡易クエリ・拡張クエリ〔DDL の前後に Parse〕で、絶対値、COMMIT・ROLLBACK・SAVEPOINT の巻き戻し、未確定の不可視、3 テナント、残る拒否）。`sql3736_txn_merge` の拒否固定から `view-target` 行を外した。
- **対象外**: ビュー元（#3973）、ビュー対象と部分クエリの元の組・EXPLAIN 系・PL/pgSQL 本体（#3691）。依存・`unsafe`・公開 API・CI 構成の変更なし。

## #3826 の実装記録（DDL を積んだ Tx の、本文がビューを指す `CREATE VIEW`・`CREATE OR REPLACE VIEW`。SQL-80・TABLE-41 のポインタ。親 #3701）

- 目的: #3750・#3819 が固定文言で拒否していた「本文（新旧）がビューを指す形」を受理する。ビュー定義を write txn から読む経路（#3769）ができたため。
- 門の撤去: `CreateView` の腕と `replace_view_after_ddl` のビュー一律の拒否を外し、write txn 上の列別名の突合・循環・宣言検査・計画（`42P16`・`42P17`）へそのまま流す。新しい検査器は作らない。
- 読み取り元: write txn（`view_definition_in`・`ViewWriteSnapshot`）。確定済みカタログの古い定義では通さない。
- 残る拒否: 本文が matview を指す形は固定文言の `0A000`（`relations_read_a_matview_in_txn`。対象名を含まない。受け皿は #3533）。関数・guarded・`removed`・SCHEMA の DDL の後は #3713・#3693、SCHEMA 配下の `CREATE OR REPLACE VIEW` は #3701。
- `intentional`: 評価後射影形（`LIMIT` 付き）のビューを基底にした `WITH CHECK OPTION` は、更新できない基底のため `0A000`。DDL を積まない世界でも同じ（`view_precheck_source_tests` の `check_option_declaration_reads_the_write_txn`）。
- テスト: `sql_t40_up/sql3826_*`（簡易・拡張・暗黙 Tx をオラクルと比較、`42P16`・`42P17`・`42601`・`42701`・`42P07`、matview の拒否、COMMIT・ROLLBACK・`ROLLBACK TO`、3 テナント）。`sql3750`・`sql3819`・`sql3821_entries` の拒否固定から本文がビューを指す形を外した。
- 対象外: matview 本文・Describe 未結線の本文（#3533）、`removed` 後・置換後の同 Tx の読み取り（#3693）、関数 DDL の後（#3713）。

## #4155 の整理記録（Tx 内のセキュリティ系 DDL の後の残る拒否と tracked 注記の解消。SQL-80・SQL-40 のポインタ。親 #3713）

親 #3713 を指していた `tracked:` 注記（67 行）と、#4150〜#4154 が受け皿に置いた #4155 の注記（9 行）を 1 件ずつ仕分け、どちらも 0 件にした。
新しい形は受理しない。挙動・アサーションは変えない（注記とコメントだけ）。

| 仕分け | 内容 |
| ------ | ---- |
| 受理済み・拒否の固定なし | 該当なし。注記を外しただけの行は残っていない（拒否を固定している行は `tracked: #3533` へ、`writes_are_accepted` は `intentional: docs/design/rejection-pin-annotation.md` へ付け替えた） |
| 別の受け皿 | 関数の DDL（`DROP FUNCTION`・`CREATE FUNCTION`）の後は #3533 の F3 へ付け替えた。併記の #3691・#3693・#3784・#3787・#3826 は残し、#3713 だけを外した |
| 未対応（受け皿 #3533） | 下の「未対応の形」。注記は `tracked: #3533`（併記の相手番号は残した） |
| 意図的な拒否 | 下の「意図的な拒否」。注記は `intentional: docs/design/explicit-transaction.md` |

併記の close 済み番号は #3696・#3826 で、注記は変えずに残した（受け皿の実体は #3533 の側にある）。

いずれの形も SQLSTATE は `0A000`（同じ Tx で所有者が作った表に対する ACL の対象の `42P01` だけが例外）。簡易クエリ・拡張クエリ（Parse／Bind／Execute）・`COPY` の入口で同じ固定文言を返し、名前・存在・件数を含まない。
Tx は `Failed`。拡張クエリの Parse の段で拒否される形は `InTransaction` のまま。

### 未対応の形（受け皿 #3533）

未実装を理由にした拒否で、意図した差ではない（`rejection-pin-annotation.md` の D9 は根拠にならない）。結線すれば受理に変わる。

| 形 | 理由 |
| -- | ---- |
| 結線済みの種別だけの Tx での列挙外の形（結合 DML・`MERGE`・データ変更 CTE・CTAS・SEQUENCE 関数・カーソル・一時表の経路・UDF 呼び出し） | 読み取り元（解決器・ACL・ポリシー・トリガ定義）を write txn にそろえる結線が無い。確定済みカタログで判定する fail-open を避けるため閉じている。後続: 結合 DML・`MERGE`・データ変更 CTE は #4346、CTAS・SEQUENCE 関数・UDF 呼び出しは #4347 で受理済み（残るのはカーソル。一時表の経路は #4341 で受理済み。残る形は「#4341 の実装記録」） |
| 種別の混在（ロール・ポリシー・権限・トリガの組）と、それらと表・SCHEMA・`dropped`・`removed`・改名の DDL の混在 | 許可リスト（`policy_marks_allow`・`acl_catalog_marks_allow_in`・`trigger_marks_allow_in`）と読み取り元の述語（`ddl_acl_writer_wired`・`ddl_trigger_only`・`ddl_acl_catalog_only`）が単一種別の前提で、和では成り立たない |
| DDL の後の `SET ROLE`・`RESET ROLE` | 未 commit のメンバーシップから切り替える意味論が未定義。#3533 の残件（「#4154 の実装記録」「#3818 の実装記録」も同じ扱い）（改訂: #4352 で両案と PG17 の実測を記録した。決定は #4353、実装は #4354。「#4352 の設計案」参照）（改訂: #4354 で受理した。「#4354 の実装記録」） |
| ACL の対象の主体の拡張クエリ | ACL 判定の write txn 対応が前提。#3533 の残件（「#3818 の実装記録」） |

### 意図的な拒否

| 形 | 理由 |
| -- | ---- |
| ビュー経由の書き込み・INSTEAD OF、DO・ルーチン本体 | 「#4152 の実装記録」に意図した差として記録済み（注記は #4152 の既存の `intentional:` を残した） |
| ACL の対象から、同じ Tx で所有者が作った表が `42P01` になる形 | 存在を見せない安全側の差 |

比較対象との差: PostgreSQL 17 はこれらの形をすべて受理するので既知の差であり、過剰拒否側（fail-closed）に倒している。

### 関数の DDL の後

`Function` の印（`DROP FUNCTION`）と `has_function_ddl`（`CREATE FUNCTION`）の後は受理しない。Tx 対応の UDF refresh が前提で、理由は「#4154 の実装記録」の Function を結線しない理由を参照する。受け皿は #3533 の F3。

本節の対象外: 新しい形の受理（#3713 の他の子）、Function の受理に要る Tx 対応の UDF refresh の Issue（未起票。起票は承認制）（改訂: #4348 で設計を記録した。実装は #4350・#4351。「#4348 の設計記録」参照）、最終の監査と突合は #4156。

## #3713 のまとめ（Tx 内のセキュリティ系 DDL の後続文。SQL-80・SQL-40・RLS-13・TABLE-45 のポインタ。#4156）

親 #3713 の子（#3727・#3751・#3752・#4149〜#4155）の記録を、最新のコードとテストから 1 つにまとめた。子ごとの節は経緯を残し、挙動の現状はこの節を正とする（子の節の一部は後の子で改められている。例: `SET ROLE` は #4154 で意図的な拒否と書いたが、#4155 で未対応へ改めた）。
新しい形は受理しない。コード・テスト・注記は変えない。

### 印と結線の全体像

> **現状（#4342 で改めた）**: 許可リストは `guarded_followers_allow` の 1 本、読み取り元の述語は `SessionTransaction::guarded_wired_unit`（和が 1 つの結線単位に収まるときだけその単位を返す）から導く。下の表の関数名は経緯。

| `GuardedKind` | 立つ DDL | 結線 | 許可リスト | 読み取り元の述語 |
| ------------- | -------- | ---- | ---------- | ---------------- |
| `Policy` | ポリシー・行セキュリティの DDL | 済（#4150） | `policy_marks_allow` | 述語なし（ACL の読み取り元は切り替えない。ポリシーの DDL は ACL を変えない） |
| `Privilege` | 表・列・SEQUENCE・関数の `GRANT`／`REVOKE`、USAGE 以外の SCHEMA 権限、`ALTER DEFAULT PRIVILEGES` | 済（#4151・#4152） | `acl_catalog_marks_allow_in` | `ddl_acl_catalog_only`・`ddl_acl_writer_wired` |
| `Role` | ロール・メンバーシップの DDL | 済（#4154） | 同上 | 同上 |
| `Owner` | 所有者の変更 | 済（#4154） | 同上 | 同上 |
| `Trigger` | `CREATE`／`DROP TRIGGER`・`CREATE OR REPLACE TRIGGER` | 済（#4153） | `trigger_marks_allow_in` | `ddl_trigger_only` |
| `Function` | `DROP FUNCTION`（`CREATE FUNCTION` は `has_function_ddl`） | 未結線 | なし（固定文言の `0A000`） | なし |
| `SchemaUsage`（特例） | SCHEMA の USAGE の `GRANT`／`REVOKE` | 集合には入れない | `schema_usage_only_allows`（`ddl_schema_usage_only` の特例） | `ddl_schema_usage_only`・`ddl_acl_writer_wired` |

- `WIRED_GUARDED_KINDS` は `Policy`・`Trigger` と `ACL_CATALOG_KINDS`（`Privilege`・`Role`・`Owner`）の和から導く（二重定義にしない）。後続文ゲートは「立っている印の集合 ⊆ 結線済みの集合」の述語 `guarded_marks_all_wired` で判定し、`check_post_ddl_statement`・`check_post_ddl_copy` が共有する。
- 新しい `GuardedKind` は既定で未結線になり、拒否側に倒れる（fail-closed）。`SchemaUsage` を集合へ入れないのは、表の DDL が混ざった Tx や列挙外の形が汎用の許可リストへ落ちて受理が広がるため。
- 許可リストは種別ごとに独立で、印が複数種別にまたがる Tx は、どれかの許可リストが偽なら固定文言の `0A000`。許可リストが真を返す形の本体は `schema_usage_only_allows` の列挙を共有する。

### 受理した形

結線済みの種別ごとに、次の形を受理する。入口は簡易クエリ・拡張クエリ（Parse／Bind／Execute）・COPY（簡易・拡張）のすべて。

| 種別 | 受理する後続文 |
| ---- | -------------- |
| `Policy` | DDL・Tx 制御・`SET`／`SHOW`・`INSERT`・`UPDATE`・`DELETE`・`TRUNCATE`・`INSERT ... SELECT`・EXPLAIN 系（結合 DML を除く）・最上位の読み取り（`USING PLAN` を含む）・COPY TO／FROM。判定点は所有者を常に非所有者として扱い、`TO` は `PUBLIC` だけ |
| `Privilege`・`Role`・`Owner`（部分集合の混在を含む） | 上と同じ列挙（`ddl_acl_catalog_only` のとき）。ACL・USAGE・ロールの閉包・所有者・関数 EXECUTE の拒否集合・COPY の宛先・Parse／Bind／Describe の再検査は、`ddl_acl_writer_wired` の 1 つの述語で同じ write txn にそろう。COPY は永続の宛先だけ（開始時と commit 時に再判定） |
| `Trigger` | 同じ列挙（`ddl_trigger_only` のとき）。発火計画（`plan_row_triggers`・`plan_truncate`・`any_triggers_exist`）と NOT NULL の延期判定は write txn のトリガ定義を読む。COPY は永続の宛先だけ。拡張クエリの `usage_only_extended_allows` には足さない |
| `SchemaUsage` | 同じ列挙。USAGE・解決器・`search_path`・ACL は write txn から引く（#4039・#4040） |

- 本体の入口の決定: トリガ本体は結線済み（解決器・`path_src`・ACL が発火元の write txn にそろい、オラクル一致で固定）。ビュー経由の書き込み・INSTEAD OF・DO・ルーチン本体は意図的な拒否（独自の read txn か確定済みの解決器を読み、write txn にそろわないため）。
- ロールの属性（login・password 等）は接続時の認証だけで、後続文の判定に入らない。行セキュリティはロール・所有者を見ない（`PolicyActor` は常に非所有者・`BYPASSRLS` なし）ので、所有者・ロールの変更で結果は変わらない。

### 結線しない形

分類は 2 つ。「未対応」は結線すれば受理に変わる（受け皿 #3533。注記は `tracked: #3533`）。「意図的な拒否」は安全側の差で、注記は `intentional:`。

| 形 | 分類 | 理由 |
| -- | ---- | ---- |
| 関数の DDL の後（`DROP FUNCTION`・`CREATE FUNCTION`）の全後続文 | 未対応（#3533 の F3） | 下の「関数の DDL の後」 |
| 結線済みの種別だけの Tx での列挙外の形（結合 DML・`MERGE`・データ変更 CTE・CTAS・SEQUENCE 関数・カーソル・一時表の経路・UDF 呼び出し。一時表の経路は #4341 で受理済み） | 未対応 | 読み取り元を write txn にそろえる結線が無い |
| 種別の混在（ロール・ポリシー・権限・トリガの組。ACL 系 3 種別の部分集合を除く）と、表・SCHEMA・`dropped`・`removed`・改名の DDL との混在 | 未対応 | 許可リストと読み取り元の述語が単一種別（ACL 系は 3 種別の部分集合）の前提 |
| DDL の後の `SET ROLE`・`RESET ROLE` | 対応済み（#4354） | 占有中の Tx では名前とメンバーシップを共有 write txn から引く |
| ACL の対象の主体の拡張クエリ | 未対応 | ACL 判定の write txn 対応が前提 |
| `CREATE POLICY ... TO <名前付きロール>` | 対応済み（#4371） | autocommit と同じ解決・適用。ロールの印と混ざった Tx の後続文は従来どおり固定文言の `0A000` |
| ビュー経由の書き込み・INSTEAD OF・DO・ルーチン本体 | 意図的な拒否 | 「#4152 の実装記録」 |
| 一時表と `USING OPERATION_ID` の組 | 意図的な拒否 | 独自構文で PostgreSQL 17 に対応形が無い。「#4341 の実装記録」 |
| ACL の対象から、同じ Tx で所有者が作った表が `42P01` になる形 | 意図的な拒否 | 存在を見せない安全側の差 |

- SQLSTATE は `0A000`（同じ Tx で所有者が作った表に対する ACL の対象の `42P01` だけが例外）。文言は固定で、名前・存在・件数を含まない。Tx は `Failed`。拡張クエリの Parse の段で拒否される形は `InTransaction` のまま。
- PostgreSQL 17 はこれらの形をすべて受理するので既知の差であり、過剰拒否側（fail-closed）に倒している。

### 関数の DDL の後

- 関数の解決はセッションの UDF レジストリを読み、wire-server が文ごとに世代を見て確定済みカタログから再ロードする。他セッションの関数 DDL の commit が Tx の writer 取得より前で世代の更新が後になると、次の再ロードで削除した関数がレジストリへ復活しうる（fail-open）。受理には、write txn から読み直す Tx 対応の refresh（engine と wire-server の両方）が前提になる。
- `DROP FUNCTION ... CASCADE` は依存トリガを消すが `Trigger` の印が立たない。受理するなら Trigger の印も立てる必要がある。
- よって `Function` の印は未結線のままで、受け皿は #3533 の F3。Tx 対応の UDF refresh の専用 Issue は未起票（起票は承認制）。（改訂: #4348 で設計を記録した。実装は #4350・#4351。「#4348 の設計記録」参照）

### 判定順

| 入口 | 順序 |
| ---- | ---- |
| 簡易クエリ | 構文 → 名前解決 → ACL（`42501`）→ 読み取り専用（`25006`）→ 後続文ゲート（`0A000`） |
| 拡張クエリ | Parse の段の ACL（`42501`。Tx は `InTransaction` のまま）→ Parse の段の `0A000`／Execute の後続文ゲート。Bind・Execute は write txn で再検査する |
| COPY（簡易） | 後続文ゲート（固定文言の `0A000`）→ 以降は write txn の ACL |

- 結線済みの種別の Tx の ACL は write txn を読む（#4149 の時点では `BEGIN` 時点の確定済みスナップショット。#4151・#4152・#4154 で切り替えた）。REVOKE・メンバーシップの剥奪・所有者の移譲の後に権限を失った主体の書き込みは `42501`（以前は `0A000`）、付与・所有の取得の後は成功する。許可リスト外の形は `0A000`。
- 差は自テナント内の自分の権限にだけ依り、他テナントの有無で変わらない。固定したテスト: `sql4149_guarded_wired_predicate`・`sql4150_policy_rejections`・`sql4151_privilege_rejections`・`sql4152_privilege_bodies`・`sql4153_trigger_deferral`・`sql4154_acl_catalog_followers`（いずれも 3 テナント）。

### 和を見る読み手の最終状態

| 読み手 | 判定 |
| ------ | ---- |
| `renamed_acl_writer`・`insert_select_writer` | 結線済みの部分集合の述語（`guarded_marks_all_wired`）。write txn を返し、後続文は許可リストが閉じる |
| `ddl_schema_added_only`・CTAS の腕・`view_precheck_blocked` | `has_guarded_ddl`（和）のまま。結線済みの種別の印でも確定済みの読み取り元か `0A000` で、受理は広がらない |

`ROLLBACK TO` は印を集合ごと水位で巻き戻す。前の savepoint の印は残り、後の印だけが消える（読み取り元の述語も同じ印から決まるため、一緒に戻る）。

### #3713 の受入基準と根拠の対応

| 観点 | 子 | 主なテスト | 記録 |
| ---- | -- | ---------- | ---- |
| 適用点の読み取り元の棚卸し | #3751 | `sql3751_policy_ddl_entry` | 「#3751 の実装記録」 |
| SELECT の ACL ゲートを write txn にできる形 | #3752 | `sql3752_*` | 「#3752 の実装記録」 |
| 印の集合化と結線済みの述語 | #3727・#4149 | `sql3727_*`・`sql4149_guarded_wired_predicate` | 「#4149 の実装記録」 |
| ポリシー・行セキュリティ | #4150 | `sql4150_policy_followers`・`sql4150_policy_rejections` | 「#4150 の実装記録」 |
| 権限（読み取り・書き込み） | #4151・#4152 | `sql4151_*`・`sql4152_*` | 「#4151 の実装記録」「#4152 の実装記録」 |
| トリガ | #4153 | `sql4153_*` | 「#4153 の実装記録」 |
| ロール・所有者 | #4154 | `sql4154_acl_catalog_followers` | 「#4154 の実装記録」 |
| 残る拒否の仕分けと注記の解消 | #4155 | `rejection-pin-check` | 「#4155 の整理記録」 |
| 関数の DDL の後 | 受け皿 #3533 の F3 | なし（閉じたまま） | 上の「関数の DDL の後」 |

- 「上の DDL の後に続く文を受理する」の基準のうち、関数の DDL は満たしていない。Tx 対応の UDF refresh が前提のため、#3533 の F3 へ移した。#3713 の子としては残らない。
- 親 #3713 の close の判断（関数を #3533 へ移した整理の可否を含む）は、突合の結果を人が確認してから行う。

### 監査（#4156）

- 読んだ head: `ffdcc91e`（origin/main）。読み取り専用で、結線済み 5 種別（Policy・Privilege・Role・Owner・Trigger）の許可リスト・COPY の判定・読み取り元の選択点（`acl_writer_for`・`schema_usage_writer`・`renamed_acl_writer`）を確認した。
- P0: 0 件、P1: 0 件、P2: 1 件。
  - 古い ACL・ロールの閉包・所有者で通る経路は見つからなかった。読み取り元の選択点は `ddl_acl_writer_wired` の 1 つの述語に集まり、関数 EXECUTE の拒否集合も同じ `acl_writer_for` から引く。
  - 混在・未知の印・新しい `GuardedKind` は、許可リストが単一種別（ACL 系は部分集合）を要するため既定で拒否側に倒れる。`Function` は未結線のまま。
  - エラーの文言・SQLSTATE の差は自テナント内の自分の権限にだけ依る。
- P2: 次の変異確認は #4151〜#4153 の記録のとおり未実施のまま。コードの読みでは読み取り元は write txn にそろっているが、回帰の検出はテストで確かめていない。受け皿は #3533。
  - 拡張クエリの Bind 再検査の読み取り元を戻す変異
  - 関数 EXECUTE の拒否集合を `Latest` へ戻す変異
  - commit 時の COPY の再判定を確定済みに替える変異
  - NOT NULL の延期判定の読み取り元を `Committed` に替える変異

### 突合（#4156）

`scripts/check_issue_closeout.sh 3713` の結果（終了コード 1 = 検出あり。取得は成功）。

| 分類 | 件数 | 扱いの提案 |
| ---- | ---- | ---------- |
| `UNTRACKED` | 20 | 子の PR 本文の対象外に番号の無い項目。人が内容を確認し、#3533 へ寄せるか、理由つきで対応しない判断を親のコメントに残す |
| `CLOSED-ONLY` | 29 | 受け皿が close 済みの #4155 や、除外される親 #3713 など。残作業は本節の「結線しない形」で #3533 に寄せた。人が確認する |
| `CYCLE` | 1 | #4153 と #4154 が互いを指す。両方 close 済みで、残作業は #3533 |
| `EXCLUDED` | 9 | Claude Code の生成表示行 |

- 親 #3713 へのコメントの投稿は承認制で、本 PR では行わない。文案は PR 本文に置く。
- 本 Issue の対象外: 新しい形の受理と関数の DDL の後の受理（#3533）。

## #3973 の実装記録（DDL 済みの Tx の `MERGE` のビューの元。SQL-79・SQL-80 のポインタ。親 #3691）

- **原則**: 元が単純形ビュー（列別名なし）の `MERGE INTO <実表> USING <ビュー>` は、同じ DDL を先に確定させた世界の Tx と結果・件数・タグ・SQLSTATE が一致する。
- **拒否点の移動**: #3769 の後は、最初の拒否が解析の段（`check_view_read_shape`）に移っていた。`view_read_shape_allowed` に `MERGE` の腕を足し、元が `MergeSource::Table` の形で、対象と元のちょうど一方がビューの形だけ通す（両方ビューの組は閉じる）。
- **束縛**: `resolve_merge_table_source` を autocommit と writer 束縛（`bind_merge_stmt_in_writer`）が共有する。writer 側は `ViewWriteSnapshot::over(write_txn)` でビュー定義・基表スキーマを読むため、同じ Tx で作ったビュー・足した列が見える。列別名つき・評価後射影形・matview は固定文言の `0A000`（autocommit と同じ）。
- **実行**: 変更なし。ビュー述語は基表走査の候補の絞り込みで、書き込むセッションの `PolicyContext`（RLS 暗黙適用）で評価する。トリガの扱いも変えない。
- **EXPLAIN**: 閉じたまま。解析の段と、`merge_explain_outcome`・VERBOSE 経路の束縛後の `source_view` 検査の 2 段で固定文言の `0A000`（受け皿は #3691）。
- **閉じたまま**: ビュー対象とビュー元の組・ビューを読む部分クエリの元（#3691）。ビューを対象にする `MERGE` は #3976 で受理済み（束縛で組を多重防御として閉じる）。
- **テスト**: `sql3973_txn_merge_view_source`（DDL 3 種 × 入口 3 種 × 5 形のオラクル比較と絶対値、同じ Tx で作ったビュー 4 形、閉じた形、`SAVEPOINT`・COMMIT、3 テナントの越境）。`sql3736_txn_merge` の `view-source` の拒否固定は受理側へ移した。
- **テナントと定義**: ビュー・表の定義はテナント間で共有のカタログに属し、テナントごとの別定義は持てない（行だけがテナントで分かれる）。他テナントが同名のビューを作ろうとしても重複（`42P07`）で拒否される。越境のテストは行の有無の比較（`other_tenants_rows_do_not_change_responses`）と、この拒否の固定（`other_tenants_cannot_redefine_a_same_named_view`）で持つ。
- **追加の固定**: 同じ Tx で `DROP VIEW` した後は `42P01`（`merge_from_a_view_dropped_in_the_same_tx_is_undefined_table`）、基表の RLS ポリシーは実行者の束縛ロールで評価される（`view_source_merge_sees_only_rows_allowed_by_the_executors_policy`）、`ROLLBACK`・`ROLLBACK TO` の後は autocommit でビューも行も残らない（`rollback_and_rollback_to_leave_no_view_and_no_rows_in_autocommit`）。
- **対象外**: `CREATE OR REPLACE VIEW`・`removed` 側は #3693、束縛ロールの ACL の狭い拒否は #3533。PG17 実機照合は未実施。依存・`unsafe`・公開 API・CI 構成の変更なし。

## #3714 の実装記録（Tx 内の ENUM 型を `ALTER COLUMN TYPE` の型に使い、DML の値解決を write txn で固定する。SQL-80・TABLE-19・TABLE-27 のポインタ）

### 型名の解決元

- `uses_writer_type_resolution` を `ALTER TABLE` 全体で真にした（`ALTER COLUMN TYPE` の ENUM 型名の除外を撤去）。簡易クエリと刻印つきの準備済み文は、`ADD COLUMN`・`ALTER COLUMN TYPE` の型名を共有 write txn の `search_path` で解決する。
- 判別できる組（`search_path` が `s, public` で確定済みの `public.mood` があり、Tx で `s.mood` を作る形、およびその逆順）で、Tx の型へ解決されることをテストで固定した。同じ Tx で `DROP TYPE` した型は `42704`、依存列があれば `2BP01`。
- ENUM を目標型にする `ALTER COLUMN TYPE` は autocommit でも変換規則の外で `42804`（`USING` つきは `0A000`）。Tx 内の「受理」は、型名を autocommit と同じ型へ解決し、同じ SQLSTATE を返すことを指す。TEXT から ENUM への変換などは追加しない（Tx 固有ではない既存の制約）。

### 残す拒否（意図的）

- 簡易クエリ・刻印つきの準備済み文の型名は write txn で解決するが、照合の根拠が無い経路（公開入口の生の `ParsedSql`・版が食い違う portal）は、確定済みカタログで書き換えた型名を持ちうる。同じ Tx で SCHEMA 配下の ENUM 型を作った後のこの経路の ENUM 型つき `ALTER TABLE` は、`check_extended_execute_after_ddl` が固定文言の `0A000`（名前・存在を含めない）で閉じる。印は従来の `schema_types_created`。
- #3609 の記録（D4）の「ENUM 型の列型を持つ `ALTER TABLE` を writer の取得前に `0A000`」は、実際には public 表への `ADD COLUMN` で D7（`check_alter_table`）が先に `42501` を返していた（#3621 以降）。現状は、public 表は D7 の `42501`、SCHEMA 配下の表は受理または autocommit と同じ SQLSTATE、`0A000` は上の経路に限る。

### SCHEMA 配下の表

- `schema_alter_shape_allowed` から ENUM の除外を外した（`ADD COLUMN`・`Multiple` の子・`ALTER COLUMN TYPE`。配列を含む）。
- 型の SCHEMA の生存・USAGE は、`alter_dependency_schema_keys` が ENUM 型名（内部キー）も返すため、既存の `recheck_alter_table_schemas_in_write_txn` が write txn 上で判定し直す（第 2 の判定器は作らない）。型の SCHEMA が消えていれば本体の型解決が `42704`。
- 単体テスト（`schema_recheck_tests`）は、束縛ロールの非所有者と同じ Tx の REVOKE・GRANT で型の SCHEMA の USAGE の `42501` を固定する。

### DML の値解決

- ENUM のラベル検査は列型に埋め込まれた定義で行い、DDL 済みの Tx の表スキーマは `dml_table_schema` が write txn から読む。実装の変更は不要で、テストで固定した（確定済みの型を Tx で作り直したとき、INSERT・UPDATE・`ON CONFLICT` の代入・配列・拡張クエリの `$1` が Tx の語彙で検査される）。

### テスト

- engine `sql3714_txn_enum_alter_type`（解決元・SCHEMA 配下の表・依存・DML・拡張クエリ・生の `ParsedSql` の安全弁・3 テナント）、wire-server `sql80_txn_object_ddl`。
- 受け皿が #3714 だった拒否固定は、受理または autocommit と一致の固定へ更新し、注記を外した（`sql3747_matrix`・`sql4024_schema_column_alter`・`sql4029_roles`・`schema_recheck_tests`・`sql80_txn_schema_enum`）。生の `ParsedSql` の安全弁の固定は `intentional: docs/design/explicit-transaction.md`。

### 対象外

- ENUM への変換そのもの（TEXT から ENUM など）は autocommit と同じ制約で、Tx 固有ではないため対応しない。
- 引数スロットが ENUM 型になる再計画（#3823 の `0A000`）は #3533。
- PG17 の実機照合は未実施。

## #3754 の実装記録（DROP VIEW の前に Parse した TRUNCATE の SQLSTATE）

ポインタ: SQL-80。親 #3533。前段 #3720。

- 原因: `TRUNCATE <ビュー>` の `42809` は Execute ではなく Parse で確定していたため、DROP の後の Bind・Execute に届く準備済み文が無かった。
- 繰り延べ: 明示 Tx（`InTransaction`）の拡張クエリの Parse だけ、対象名が表または永続ビュー（重ね見で消えていない）なら Parse を成功させる（`ViewAsRelationLookup`）。索引・matview・不在名は従来どおり Parse で `42809`・`42P01`。
- 再解決: DROP を挟むと Tx の版が変わり、Bind の再 Parse が `42P01`（または後順位の同名の表への解決）を返す。
- 安全網: Execute の前（`reject_truncate_view_targets`）で全対象名を検査し、ビューが残っていれば書き込む前に `42809`。`ROLLBACK`・`ROLLBACK TO` で DROP が戻った場合もここで止まる。
- 繰り延べの判定（`ViewAsRelationLookup`）は `TableLookup::view_definition` を経由せず `try_is_view_overlaid` で行い、カタログの読み取りに失敗したときはエラーをそのまま返す（Parse を通さず、`PRIV_TRUNCATE` の検査も省かない）。経由するとビューの展開の印が立ち、別の DDL を積んだ Tx の Parse が `0A000` になる（#3754 の前は `42809`）。
- 権限: ビュー対象の `TRUNCATE` は Parse の権限検査（`PRIV_TRUNCATE`）を課さず、Execute 前の `42809` に任せる。ACL の有無で `42501` と `42809` に分かれない。表へ解決された名前は Bind の再 Parse で `PRIV_TRUNCATE` が課される。
- 変えないもの: 自動コミット・`Failed` の Parse（従来どおり `42809`）。ビューの有無だけで判定し、行・ACL・他テナントの定義に依存しない。
- テスト: `crates/engine/tests/sql_t40_up/sql3720_txn_after_drop_view.rs`。

## #3784 の実装記録（消した名前の同じ種類の作り直しの後の参照。SQL-80 のポインタ。親 #3693）

> **現状（#4335 で改めた）**: 種類違いの取り直し・改名済みの名前の取り直しも受理する（「#4335 の実装記録」）。

- **印**: `recreated`（`TxnDdlState`・`WriteMarks`・`ROLLBACK TO` で復元。`dropped` と同時に立つ）。表・ビュー・SEQUENCE の同名の作り直しと、消したビューの名前での `CREATE INDEX` だけ立てる。判定は `recreate_is_wired`（確定済みカタログの点照会で同じ種類か確かめる。失敗は固定文言の内部エラー）。
- **安全性の根拠（P0）**: 作り直した名前は確定済みカタログに旧 ACL・所有者が残る。`renamed_acl_writer` を `recreated` にも広げ、ACL・SCHEMA 解決・COPY・関数 EXECUTE・本体の解析ゲートを write txn で判定する（旧 ACL を引き継がない）。
- **閉じたままの箇所**: CTAS（`check_post_ddl_statement`・`txn_ctas.rs`）、ビュー系の DDL の事前検査（`view_precheck_blocked`）、`ddl_guarded_clean`・`ddl_schema_added_only` は `recreated` を否定に含める。
- **残す拒否**（`removed`・固定文言の `0A000`）: 種類の違う取り直し、`RENAME TO` 済みの Tx での取り直し、SCHEMA 配下、`CREATE OR REPLACE VIEW`、SERIAL・IDENTITY の自動名の取り直し（#3785）。受け皿は #3693。
- **読み取り箇所の監査**: ACL 系（簡易クエリ・COPY・関数 EXECUTE・PL/pgSQL 本体）は `renamed_acl_writer` 経由で write txn。表スキーマ・ビュー定義・SEQUENCE は既存の重ね見（`dropped` で受理済み）。世代キャッシュは Writer の `snapshot()` が `None` で使わない（V4）。
- **テスト**: `sql3784_matrix`・`sql3784_acl`・`sql3784_rewind`・`sql3784_tenants`・`sql3784_inherit`。拒否固定の注記は `tracked: #3693` へ付け替え、同じ種類の取り直しで `removed` を作っていたテストは種類の違う取り直しへ差し替えた。
- **関数 DDL との同居（P0）**: `renamed_acl_writer` は関数 DDL と同居すると `None`（確定済みカタログの ACL）を返す。ACL を write txn で引く印（作り直し・`RENAME TO`・`RENAME COLUMN`）と関数 DDL が同じ Tx に入ると旧 ACL（列 ACL を含む）が新しいオブジェクト・同名の新しい列へ効いたため、`acl_writer_marks_with_function_ddl`（`renamed_acl_writer` と同じ印の式を共有）で後続文（`COPY` を含む）と Describe を固定文言の `0A000` に閉じた（Tx 制御・セッション変数の `SET`/`SHOW` は許す。`SET ROLE`・`RESET ROLE` は閉じる）。`has_function_ddl` は `ROLLBACK TO` で戻らないため、関数 DDL を取り消した後も閉じたままになる（安全側の制限。DDL の前の savepoint へ戻せば作り直しの印は戻り、旧定義のとおり読める）。`sql3784_fnmix` で固定。
- **既知の別件**: 同じ Tx の `ALTER TABLE ... DROP COLUMN a` → `ADD COLUMN a` の後、旧列 `a` の列 ACL が新しい列へ効く（autocommit の世界では `42501`）。関数 DDL が無くても起き、`origin/main` にも同じ挙動がある（この PR の変更とは独立）。受け皿は PR の対象外節に記す。
- **型**: `CREATE TYPE`・`DROP TYPE` は従来どおり `removed` を立てず（#3781 の経路で受理）、`recreated` も立てない。エンジンに型の ACL・所有者は無く（`GRANT ... ON TYPE` は `0A000`）、引き継ぐ旧 USAGE が存在しない。同じ Tx の `DROP TYPE` → `CREATE TYPE` の後は write txn の型定義だけが効く（`sql3784_inherit` で固定）。
- **既知の差・対象外**: 暗黙 Tx・psql 形・COPY・EXPLAIN の入口の網羅と `search_path` の固定は #4196 で固定済み、中断（`57014`）と世代キャッシュは #4197、DDL の前に Bind した portal は #3697、残る拒否（種類の違う取り直し等）は #3693。PG17 の実機照合は未実施。

- **カタログの読み取り箇所（`recreated` の Tx）**:

| 関数・箇所 | 読み取り元 | そう読んでよい根拠 |
| ---------- | ---------- | ------------------ |
| `renamed_acl_writer`（core.rs の ACL の読み取り元の選択） | 共有 write txn | `recreated` を結線済みの印として追加。旧 ACL・所有者は write txn に無い新オブジェクトで判定される |
| `plpgsql_host` の本体の解析ゲート | 同上 | 同じ選択点を共有する |
| `recreate_is_wired` | 確定済みカタログの点照会（表スキーマ・ビュー定義・SEQUENCE 名） | 同じ種類かの判定だけに使い、結果を返さない。失敗は固定文言の内部エラー |
| ビューの読み取り（`view_definition`）・SEQUENCE（`sequence_name_exists`・Tx カーソル） | 共有 write txn の重ね見 | `dropped` で受理済みの経路。作り直した定義は write txn にあり、旧 ACL は `renamed_acl_writer` が write txn で引くため効かない |
| 型の USAGE | なし | 型に ACL・所有者が無い（`GRANT ... ON TYPE` は `0A000`）。型名の解決は共有 write txn（#3781） |
| `check_post_ddl_statement`・`txn_ctas`・`view_precheck_blocked` | Tx の印 | `recreated` で閉じる（CTAS・ビュー系 DDL は従来どおり拒否） |

## #3785 の実装記録（SERIAL・IDENTITY の暗黙 SEQUENCE の自動名が消した名前を取り直す形の後の参照。SQL-80 のポインタ。親 #3693）

> **現状（#4335 で改めた）**: 自動名の取り直しで `removed` になるのは SCHEMA 配下だけ（「#4335 の実装記録」）。

- **印**: `recreated`（#3784 と同じ）。`auto_names_reuse_dropped` が `None`・`Wired`・`Strict` に分類し、`Wired` で `recreated`、`Strict` で従来どおり `removed` を立てる。`CREATE TABLE`（同名の表の作り直しとの同時発生を含む）と `ADD COLUMN` の腕が使う。所有 SEQUENCE の名前の走査（確認点 `owned_sequence_names_scan`・`MAX_SEQUENCES` 超過のエラー・`57014` の写像）は変えない。
- **`Wired` の条件**: `dropped` の Tx、SCHEMA 配下でない、`renamed` でない、取り直された名前の確定済みカタログの種類が SEQUENCE・表・ビュー・索引のどれか（`retaken_kind_is_wired` の点照会。失敗は固定文言の内部エラー）。それ以外（matview・SCHEMA 配下・`renamed`）は `Strict`。
- **安全性の根拠（P0）**: 暗黙 SEQUENCE の ACL は再利用されない内部 ID をキーにするため、消した SEQUENCE の ACL も関係の名前キーの ACL も新しい SEQUENCE に付かない。所有者・SCHEMA 解決は `recreated` により write txn で引く（`renamed_acl_writer`）。採番の状態も内部 ID がキーで、START から始まる。
- **重ね見の修正**: `TxnCatalogOverlay` の `non_table_relations`（`overlay_view_absent` 専用）に SEQUENCE のキーが入っていたため、消したビューの名前を SEQUENCE が取ると旧ビューが「在る」と判定され、確定済みの旧ビュー定義が読めた（基準の世界は `42P01`）。ビュー・matview のキーだけにした。
- **種類の違う取り直しの実測**: ビュー・表・索引・SEQUENCE を消す各組で、`SELECT`・`INSERT`・`UPDATE`・`DELETE`・`TRUNCATE`・`EXPLAIN`・`nextval`・`setval`・`SELECT * FROM <取り直した名前>` が基準の世界と一致することを `sql3785_matrix` で確かめた。ビューの組は上の重ね見の修正の後に一致した。
- **6 × 10 の表**（`drop_side_by_retake_side_table`）: 自動名の列（0〜4）を `A` にした。6・7・9 列（種類の違う明示名の取り直し・`DROP SEQUENCE` の後の `CREATE INDEX`・`RENAME`）は他の子の形のため `S` のまま（受け皿は #3693）。
- **据え置き（受理のまま基準と一致）**: `Storage::relation_name_exists` は SEQUENCE を見ない、`DROP COLUMN n, ADD COLUMN n SERIAL`、`DROP INDEX i` → `CREATE INDEX i`、`ADD UNIQUE`・`ADD PRIMARY KEY` の自動名。
- **残る拒否**: SCHEMA 配下の自動名、`renamed` の Tx、matview、DDL の前に Parse・Bind した portal（#3697 で意図的な差として記録済み）。固定文言で名前・存在・件数を含まない。
- **カタログの読み取り箇所の監査**:

| 関数・箇所 | 読み取り元 | そう読んでよい根拠 |
| ---------- | ---------- | ------------------ |
| `auto_names_reuse_dropped` | write txn の所有 SEQUENCE の走査 | 本体成功後の write txn。上限・中断の確認点は変えない |
| `retaken_kind_is_wired` | 確定済みカタログの点照会 | 種類の判定だけに使い結果を返さない。失敗は固定文言の内部エラー |
| `choose_implicit_sequence_name_in_txn` | write txn の `relation_name_taken_in_txn` | 自動名の選択は write txn を正とする |
| `renamed_acl_writer`・`acl_writer_for` | write txn | `recreated` で ACL・所有者・SCHEMA 解決を write txn にそろえる |
| `sequence_privileges_in_txn`・Tx カーソルの採番 | 内部 ID のキー | 名前の取り直しで旧 ACL・採番値が付かない |
| ビュー・表スキーマの重ね見 | write txn | `overlay_view_absent` は SEQUENCE のキーを含めない |
| 世代キャッシュ | 使わない（V4） | Writer の `snapshot()` が `None` |

- **テスト**: `sql3785_matrix`（基準の世界との 1 文ずつの一致・採番・旧 GRANT の不継承・SAVEPOINT の巻き戻し・他テナントの SCHEMA）。#3741・#3720・#3780 の既存テストと wire の `sql80_txn_object_ddl` を受理側へ更新。
- **対象外**: ビューを道連れにする CASCADE の matview は #3786、種類の違う明示名・`RENAME`・`DROP SEQUENCE` の後の `CREATE INDEX` は #3693、入口の網羅は #4196、中断・世代キャッシュの網羅は #4197。PG17 の実機照合は未実施。

## #3800 の実装記録

- 原因: 既存行・Tx・SERIAL ではなく、`ADD COLUMN` の列名 `id` を構文段が無条件に `42601` にしていた。空の表・autocommit でも同じで、`n serial` の形は #3605 以降で受理済み。
- 変更: 構文段の予約から `id` を外し、実行段（`reject_pseudo_id_column`）で疑似列 `id` を持つ表（従来方式・移行済み）だけ同じ固定文言の `42601` にする。カタログの `add_column_to_catalog_in_txn` にも最下層ガードを置く（fail-closed）。
- 判定順: DDL 権限（`42501`）→ 表の存在（`42P01`／`42809`）→ `id` の判定。権限の無い主体への `ADD COLUMN id` は `42601` でなく `42501` になる。`IF NOT EXISTS` でも緩めない。
- 採番規則は #3605 のまま（テナントごとに START から、行キー順）。NoSQL の `alter_table.add_column` も同じ入口。
- テスト: `sql3800_add_column_id_serial`（autocommit・Tx の COMMIT／ROLLBACK／SAVEPOINT・複数アクション・3 テナント）。
- 対象外: `ADD COLUMN ... IDENTITY` の PG17 との差（#3711・#3712）、採番方式の表の `id` 列の DROP／RENAME／TYPE の予約解除。PG17 の実機照合は未実施。

## #4196 の実装記録

作り直した名前への参照の入口の網羅と `search_path`（SQL-80 のポインタ。親 #3693）。

- **結果**: 暗黙 Tx・psql 形・簡易クエリの `COPY FROM`／`COPY TO`・`EXPLAIN`（`ANALYZE` を含む）・`search_path = public, s` のどの入口でも、作り直した名前（表・ビュー・SEQUENCE・消したビュー名の索引）への参照は比較対象の世界と一致した。fail-open は見つからず、src は変更していない。
- **比較対象の世界**: 同じ DDL を autocommit で先に確定させ、DDL を積まない Tx で同じ文を流す。明示 Tx に積む世界・暗黙 Tx（複数文メッセージ）に積む世界と、簡約表示と確定後の状態を比べ、先頭の応答（SQLSTATE・件数・行）は絶対値でも固定する。`EXPLAIN ANALYZE` の経過時間だけは数値を伏せて比べる。
- **入口と種類**:

| 入口 | 受理 | 拒否（SQLSTATE） |
| ---- | ---- | ---------------- |
| 暗黙 Tx・明示 Tx の文 | 新しい列・新しい定義の読み書き、`nextval` は新しい START から | 旧列 `42703`、新しい CHECK `23514`、索引に取られたビュー名 `42P01` |
| `COPY FROM`・`COPY TO` | 新しい列への取り込み・走査 | 旧列 `42703`、ビューへの `COPY FROM` `42P01` |
| `EXPLAIN`（`ANALYZE` を含む） | 新しい定義で解決 | 旧列 `42703`、索引に取られたビュー名 `42P01`。確定済みの旧定義では解決しない |

- **暗黙 Tx の失敗**: メッセージ全体が戻り、旧定義・旧行・旧ビュー・旧 SEQUENCE が確定済みカタログに残る。続く autocommit は旧定義のとおり読める。明示 Tx は失敗した段の文言が一致する。
- **`search_path = public, s`**: 未修飾の作成先は public で、作り直しの印を立てて受理される。未修飾の `t` は作り直した `public.t` に解決し、後順位の `s.t` は読みも書きもされない（Tx の中でも COMMIT の後でも 1 行のまま）。
- **portal**: DDL の前に Parse・Bind して後に Execute する形は #3822 の固定文言の `0A000`（Tx は `Failed`、行を残さない。意図的な差）。Parse だけ DDL の前の形は、観測した結果（表・ビューの旧列は `42703`、索引に取られた名前は `42P01`、SEQUENCE は新しい START）を固定し、旧定義を返さない。
- **3 テナント**: bob・carol が同じキーの行・同名の SCHEMA `s` と `s.t` を持っても、alice の応答は変わらず、bob・carol の確定済みの状態は前後で変わらない。wire では 3 接続で psql 形・複数文メッセージ・COPY・EXPLAIN・portal・`search_path` を固定した。
- **テスト**: engine の `sql4196_entries`・`sql4196_portal`・`sql4196_scope`（部品は `sql4196_common`）、wire の `sql4196_txn_recreate_entries`。
- **対象外**: 中断（`57014`）と世代キャッシュは #4197。PG17 の実機照合は未実施。

## #3798 の実装記録（`SELECT nextval('<名>')` の単独形の受理。SQL-80・TABLE-24・TASK-349 のポインタ。親 #3533）

- **再現**: 着手前の `SELECT nextval('s')` は autocommit・Tx のどちらも式の束縛が固定文言（`nextval and currval are not supported in this context`・`0A000`）で拒否していた。Tx 固有ではなく、単独形が許可リストに無かっただけ。
- **構文**: `SELECT nextval('<名>') [AS <別名>] [;]` を `setval`・`lastval` と同じ専用検証器で受理する。テナントの SCHEMA の修飾名（`'s.q'`）は解決器（`rewrite_sequence_name_literals`）が `#<schema_id>.<name>` に直して受理し、SCHEMA が無ければ `3F000`・SEQUENCE が無ければ `42P01`（PG17 と同じ。SCHEMA はテナントごとで、他テナントの SCHEMA は存在しない扱い）。`$n`・`public.`・組み込み SCHEMA・`pg_temp` の修飾・引用付きは `0A000`、識別子規則違反・引数の過不足・数値引数は `42601`、`FROM`・追加項目・演算子は `0A000`。`currval` の単独形・式位置は従来どおり。
- **実行**: 判定順は解決（不在 `42P01`・他種別 `42809`）→ 権限（USAGE か UPDATE。`42501`）→ セッション件数の事前検査（`54000`）→ 採番（上限到達 `2200H`）→ `currval`・`lastval` の記録。拒否は値を消費する前に返る。autocommit は自前の write txn で採番して commit し、Tx 内は共有 write txn で採番する（RESTART 済み ID は #3702 の Tx カーソル）。
- **非トランザクション性**: ROLLBACK・`ROLLBACK TO` でメモリ上の現在値は戻らない（PostgreSQL と同じ）。書き込み文として扱うため READ ONLY の Tx は `25006`、wire の autocommit は commit 境界を通る。
- **PL/pgSQL 本体**: 本体の単独形の `nextval` は受理済み（#3763）。式位置は #4211 で受理した（VOLATILE 関数の本体）。
- **テナント境界**: 定義はカタログ共有で、現在値・`currval`・`lastval` はテナントごと。不在の応答は名前以外が一致する。
- **PG17 の再照合**: `scripts/pg17_compare.sh` で `serial_identity.scn`・`isolated_forms.scn` を流し、`nextval` の値（`5`・`100`・`501`、`ROLLBACK` 後の `42P01`・`ALTER SEQUENCE RESTART` の取り消し）の記録が PG17 と一致した。両シナリオの他の差は別 Issue の既知の差（`ADD COLUMN serial` など）で本 Issue の範囲外。engine のテストは同じ絶対値で固定した。
- テスト: engine の `sql3798_select_nextval`・allowlist の単体テスト、wire-server の `wire_sequence_setval::select_nextval_simple_and_extended`。
- **対象外**: `SELECT` の中の `nextval`・`currval` の式位置・`$n`・`currval` の単独形・修飾名は #4211 で受理した（記録は `sequence-namespace-and-ledger.md`「Issue #4211」）。`FROM` つきで行に依存しない形は #4280 で受理した（行に依存する式などは #4587 で受理し、残る形の受け皿は #3534 の F31）。PL/pgSQL 本体の `nextval` は #3763 で受理し、VOLATILE 関数の式位置は #4211 で受理した。

## #4208 の実装記録（`DROP COLUMN` の後に同名の列を `ADD COLUMN` したときの旧列の列 ACL。SQL-80・SQL-40 のポインタ。親 #3533）

### 再現（修正前）

- 世界: 所有者（運用者権限つきの束縛ロール）が DDL を積み、旧列 `a` に列単位の `SELECT`・`UPDATE`・`INSERT` を付与された束縛ロール `rb` が同じ Tx で後続文を流す。比較対象は同じ DDL を autocommit で確定させた世界。
- 漏れた入口: 簡易クエリの `SELECT a FROM t` が新しい列の既定値を返した（基準は `42501`）。簡易クエリの `COPY t (a) TO STDOUT` も同じ。`DROP COLUMN a, ADD COLUMN a`（複数アクション）も同じ。SCHEMA 配下の表（`s.t`）も同じ。
- すでに閉じていた入口: 拡張クエリ（DDL の前・後に Parse）と Describe は、ACL の対象の主体に対し DDL の後は固定文言の `0A000`（#4155 の整理記録の「ACL の対象の拡張クエリ」）。
- `DROP COLUMN a` だけの Tx は、基準が `42501` のところ `rb` が `42703` を得た（確定済みカタログの旧付与で通り、列の形は write txn から読むため）。権限の無い主体へ列の有無を返す差で、同じ修正で基準と一致する。
- `RENAME COLUMN a TO b` の後に `ADD COLUMN a` する形と `DROP`→`ADD`→`RENAME` の形は、#3783 の `column_renamed` ですでに基準と一致していた（テストで固定）。
- 暗黙 Tx は、DDL を流せる主体が運用者権限つきで ACL を引かないため、運用者権限つきの束縛ロールのまま DDL を積む形は ACL を引かない（基準と一致する）。DDL を流せる主体は `SET ROLE rb`（`BEGIN` の前）の後も ACL を引かない（所有者相当）ため、ACL を引く主体と DDL を積む主体は常に別セッションになる。この前提と、`SET ROLE` した単一セッションの明示 Tx・拡張クエリ・暗黙 Tx が積む世界と基準で一致することをテストで固定した（前提が変わるとテストが失敗する）。
- 同居する DDL で、旧付与が新しい列へ効いた形が 2 つあった（いずれも関数 DDL を伴わない形ではなく、ACL の読み取り元を write txn へ切り替えられない組）。(1) `DROP COLUMN`・`ADD COLUMN` の後に空の SCHEMA を足した Tx（`ddl_schema_added_only` が `column_dropped` を除いていなかった）。(2) 関数 DDL の後に `DROP COLUMN`・`ADD COLUMN` した Tx（`renamed_acl_writer` は関数 DDL と同居すると `None`）。

### 案の選択（案 A）

- **案 A（採用）**: `DROP COLUMN`（複数アクションの子を含む）を、ACL の読み取り元を write txn へ切り替える印にする。write txn の列 ACL は DROP が消し（`remove_column_acl_interruptible_in_txn`）、`ADD COLUMN` は付与を作らない。そのため write txn を読めば旧付与は新しい列に効かない。テストで、DROP の後・ADD の後は基準と一致することを確かめた。同じ Tx の `GRANT`・`REVOKE` との同居は、`ddl_guarded_clean` が `ddl_column_dropped()` を除外するため ACL の切り替え先が無く、基準と一致するか固定文言の `0A000` で閉じる（拡張クエリ・Describe は既存の経路で `42501` になりうるが、成功は返さない）。案 B（`0A000` で閉じる）は、DROP の後の読み取りを一律に失うため採らない。
- **印は新設（`column_dropped`）**: `column_renamed` を流用しなかった。`column_renamed` は CTAS・ビュー系の DDL・`ddl_guarded_clean` を閉じる読み手が付いており（名前の入れ替えを確定済みカタログで引く経路の安全弁）、DROP COLUMN の後に付けると DROP COLUMN の後の `CREATE VIEW`・CTAS が新たに `0A000` になる回帰を生む。`column_dropped` は ACL の読み取り元（`renamed_acl_writer`）だけを切り替える。
- **閉じる述語は 1 か所**: 印を立てる条件は `alter_drops_column`（`txn_ddl.rs`）だけが持つ。判定は構文の形で、カタログ・行を読まない。変更のない `DROP COLUMN`（全アクションが冪等な no-op）は印を立てない。
- **切り替えられない組は固定文言の `0A000`**: `renamed_acl_writer` が `None` を返す組（関数 DDL・SCHEMA の DDL・`removed`・結線していない権限系 DDL）は、同じ式から導いた述語で閉じる。(1) `ddl_schema_added_only` から `column_dropped` を除き、SCHEMA の DDL と同居した Tx を「SCHEMA の DDL の後」の `0A000` へ倒す。(2) #4203 が導入した `acl_writer_marks`（`renamed_acl_writer` の受理条件と、関数 DDL と同居したときに閉じる `acl_writer_marks_with_function_ddl` が共有する式）へ `column_dropped` を足した。式の本体は `SessionTransaction::ddl_acl_writer_marks` の 1 か所で、`ddl_removed()` も同じ式と関数 DDL の同居で真になる（後続の非 DDL 文・`COPY`・Describe に加え、CTAS・ビュー系 DDL の入口も既存の `removed` の閉じ方で `0A000`。関数 DDL は `ROLLBACK TO` で戻らないため、取り消した後も閉じたまま）。同居した Tx の DDL は #4203 の閉じ方で `0A000` になる。
- **`ROLLBACK TO`**: `TxnDdlState::column_dropped` を `WriteMarks::ddl_column_dropped` に保存し、`capture_write_marks`・復元で戻す。write txn の ACL は savepoint と同じく戻るため、DROP の前へ戻れば旧付与が読める（確定済みと同じ）。

### 読み手の監査表

| 読み手 | 読み取り元 | 根拠 |
| ------ | ---------- | ---- |
| `parse_tokens_gated` の ACL（簡易クエリ） | `renamed_acl_writer` = write txn | DROP が消した列 ACL を読む |
| `require_copy_privileges`（COPY） | 同上 | 同上 |
| PL/pgSQL 本体・トリガ本体の `parse_tokens_gated` | 同上（`plpgsql_host.rs`） | 同じ選択点を共有 |
| 拡張クエリ・Describe（ACL の対象の主体） | 変更なし（DDL の後は固定文言の `0A000`） | 受け皿 #3533 |
| CTAS・ビュー系の DDL | 変更なし（`column_dropped` は閉じない） | 名前の解決は変わらない。前提: DDL を流す主体は ACL を引かない（`CREATE VIEW` の本体が `rb` の ACL で縛られない。単一セッションのテストで固定） |
| 権限・ポリシー等の DDL と同居した Tx | `ddl_guarded_clean` が `column_dropped` を除外するため基準と一致するか固定文言の `0A000` | #3316 の閉じ方 |
| 関数 DDL と同居した Tx | `ddl_removed()` が真になり `0A000` | 切り替えられない組を閉じる |
| 空の SCHEMA を足した Tx | `ddl_schema_added_only` が偽になり `0A000` | 同上 |

### テスト・確認

- `sql_t40_up/sql4208_column_acl_after_drop.rs`:
  - `every_route_matches_the_committed_world_or_is_closed`（簡易・拡張〔DDL の前・後に Parse〕・Describe・`COPY` × 9 つの DDL 列（空の SCHEMA・関数 DDL との同居を含む）× 9 つの probe を、基準と一致するか固定文言の `0A000` で固定）。
  - `old_column_grant_never_reaches_a_re_added_column`（`42501` と `0A000` の絶対値）。
  - `grants_in_the_same_txn_follow_the_new_column`（同じ Tx の `GRANT`・`REVOKE`。基準と一致するか閉じた応答〔固定文言の `0A000`〕。拡張クエリ・Describe の `42501` は許容）。
  - `rollback_to_restores_the_acl_source_at_each_position`（`ROLLBACK TO` を DROP の前・DROP と ADD の間・ADD の後）。
  - `other_tenants_neither_change_the_response_nor_are_changed`（alice・bob・carol。bob・carol は列 `a` を DROP せず、自分の表の旧付与で自分の行を読める。他テナントの行・ロール・表・付与の有無が alice の応答を変えず、bob・carol の観測も Tx の確定・巻き戻しで変わらない）。
  - `schema_scoped_table_matches_the_committed_world_or_is_closed`（SCHEMA 配下の表）。
  - `single_session_after_set_role_matches_the_committed_world_or_is_closed`（`SET ROLE rb` した単一セッションの明示 Tx・拡張クエリ・暗黙 Tx。この主体は ACL を引かない前提の固定を含む）。
  - `function_ddl_with_drop_column_closes_the_re_add_and_the_reads`（関数 DDL と同居した `DROP COLUMN` の後は、同名の列の `ADD COLUMN` も `rb` の読み取りも固定文言の `0A000`）。
- 変異確認: `renamed_acl_writer` から `ddl_column_dropped()` を外すと、`every_route_…`・`old_column_grant_…`・`schema_scoped_…`・`rollback_to_…`・`grants_in_…` の 5 テストが失敗する（簡易クエリと `COPY` が `ok` を返す）。3 テナントのテストは alice だけの世界との一致を見るため、この変異では失敗しない（確定後の `42501` と他テナントの不変を固定する）。
- 拒否固定のテストには `tracked: #3533`（ACL の対象の拡張クエリの `0A000`）を付けた。

### 対象外

- 拡張クエリ・Describe の ACL の対象の主体の受理は #3533。
- 関数 DDL と同居したとき、および空の SCHEMA と同居したときの拒否（固定文言の `0A000`）の受理は #3533。

## #4197 の実装記録

作り直し（同じ Tx で消した名前を同じ種類で作る形。#3784・#3785）の後の中断（`57014`）と、テーブル世代を鍵にするキャッシュの非漏えいの固定（SQL-80 のポインタ。親 #3693）。本番コードの変更なし（テストだけ）。

### 対象と固定したこと

- 形: 表・ビュー・SEQUENCE・消したビュー名での `CREATE INDEX`・SERIAL の自動名による消したビュー名の取り直し（#3785 の委譲分の 1 ケース）。
- `sql4197_recreate_cancel`（DROP・CREATE 自体の掃引）と `sql4197_recreate_ref_cancel`（作り直しの後の参照文の掃引）。部品は `sql4197_common`。
  - 確認点の N 回目・poll の N 回目・既に過ぎた期限で中断し、`57014`・`Failed`・`ROLLBACK TO` での復帰を確かめる。
  - 部分適用なし（中断後の観測が文の前と一致）、他テナントの観測が変わらないこと。
  - 再送と再送後の観測が中断なしの結果と一致。`ROLLBACK TO` で作り直し前へ戻ると旧定義が読めること。
  - 同じ Tx の COMMIT と次の Tx のやり直しが、autocommit の基準の世界と一致すること。
  - 文言は確認点・期限が `statement timeout`、poll が `user request`。テナント名を含まず、他テナントの有無で集合が変わらない。
- 較正 `(確認点, poll)`。CREATE の表・ビュー・SEQUENCE・索引と、ビュー・索引の DROP、SERIAL の DROP は確認点も poll も無く、期限切れでも中断されないことを固定した。

| 対象 | 較正 |
| ---- | ---- |
| DROP TABLE | (82, 2) |
| DROP SEQUENCE | (4, 2) |
| CREATE TABLE（SERIAL の取り直し） | (5, 1) |
| 作り直しの後: SELECT / 索引 SELECT / KNN | (4, 1) / (2, 1) / (2, 1) |
| EXPLAIN | (0, 0) |
| INSERT / INSERT SELECT / UPDATE / DELETE / TRUNCATE | (2, 1) / (3, 1) / (6, 1) / (6, 1) / (8, 2) |
| ビュー SELECT / SEQUENCE INSERT | (6, 1) / (3, 1) |
| 索引に取られたビュー名の SELECT / INSERT | (4, 1) / (2, 1) |

変更ログの強制有効時は確認点を下限で比べる。

### 世代キャッシュ（`sql4197_recreate_cache_reuse`）

- 世代番号の再利用は、Tx が進めた回数（DROP・CREATE・各 INSERT）より多い autocommit の UPDATE で作る（`bump_table_generation_in_txn` の契約）。比較対象は同じ書き込みを Tx 無しで流した世界。
- ケース: A（ROLLBACK と再利用・同じ世代へ揃える変種）、B（COMMIT）、C（`ROLLBACK TO` の各点）、D（中断との組み合わせ）、E（ビュー）、F（SEQUENCE）、H（準備済み文の版）。
- Tx の中の読みの前後でキャッシュの統計（件数・SQL 用の lookup 回数）が変わらないこと（V4）、別セッション・他テナントが旧定義・新定義を見ないことを固定した。
- 除外: opt-in の core が要る HNSW のキャッシュ。消したビュー名の索引のカタログゲートは観測する統計がカウンタ中心で世代の鍵を持たないため、ビュー経由の読みの結果の一致で代えた。

### 束ねた根拠

中断の位置はスレッドローカルの回数で決め、期限は既に過ぎた時刻を置くだけで時計を読まない。束ね先 `sql_t40_up` に置く。

### 変異確認

`NEW_RANK` を旧定義の順位へ替えると 3 テスト（A・B・D）が失敗する。

### 対象外

- matview を道連れにする CASCADE の後の作り直し: #3786。
- 種類の違う取り直し・SCHEMA 配下・`RENAME TO` 済みの Tx での取り直し・PG17 実機照合・HNSW のキャッシュ: #3533。

### #3786 の実装記録（matview を道連れにする DROP TABLE・DROP VIEW の CASCADE の後の参照。SQL-80）

- **印**: public の `DROP TABLE ... CASCADE`・`DROP VIEW ... CASCADE` が matview を道連れにする形も `dropped` にする（`removed` を外す）。消えた matview は版表の差分に載らず、重ね見の `overlay_view_absent` が「無い」（`42P01`）を返すため、`dropped` で足りる。
- **読み替えの修正**: `reclassify_write_to_view_error_for`・`reclassify_matview_write_error` の matview 定義の照会を `matview_definition_overlaid` へ替え、同じ Tx が消した matview への書き込みが `42809` でなく `42P01` になるようにした（重ね見が判定できない区間は従来どおり確定済みカタログ）。
- **残す拒否**（固定文言の `0A000`）: SCHEMA 配下の CASCADE が matview に届く形（#3703）、種類の違う名前の取り直し・他の `removed` の形（#3693）、DDL の前に Parse・Bind した portal（#3697）。
- **監査（確定済みカタログを読む箇所）**: 上記 2 関数は重ね見ガードを追加。`TableLookup::materialized_view_columns` は重ね見つきの実装を通る。matview の実体の読み取りは Tx では write txn が渡る。
- **テスト**: engine の `sql3786_matrix`（オラクル一致と絶対値）。既存の拒否固定（sql3720・sql3721・sql3780）は受理側へ更新。
- **対象外**: `DROP VIEW ... CASCADE` の連鎖への中断の確認点の追加は #3533。matview の実体化の認可は決定済み（autocommit は分離した実行境界、Tx 内の包含しない構成は `42501`。実行境界の設計記録の 3.7）。SCHEMA 配下は #3703・#3693。PG17 の実機照合は未実施。
  > **現状（#4329 で改めた）**: 連鎖への確認点は足した（「#4329 の実装記録」）。

## #3978 の整理記録（DDL 済みの Tx の結合 DML・データ変更 CTE・ビュー経由の更新の残る拒否と tracked 注記の解消。SQL-80 のポインタ。親 #3691）

- 変えたもの: テストの注記（`tracked:`・`intentional:`）・コメント・`sql3736_txn_merge` の受理テスト 1 件の `expect` 文言だけ。挙動・アサーション・依存・`unsafe`・公開 API・CI 構成は変えていない。拒否固定テストの本体は弱めていない。
- 本文中の #3691 を受け皿とする言及（#3717・#3967・#3969・#3972〜#3976 の記録を含む）は本節で解消した。前の記録は書き換えず、本節を正とする。
- `crates` 配下の `tracked:` 注記に #3691 は残っていない。

### 注記の付け替え

| 対象 | 旧 | 新 | 理由 |
| ---- | -- | -- | ---- |
| `EXPLAIN` 系（`MERGE`・VERBOSE・拡張クエリ・`UPDATE ... FROM`・`DELETE ... USING` のビュー元）の残る拒否 | #3691 | #3533 | 結線すれば受理に変わる未対応の形。#3533 の F1 の残件 |
| DROP の後のビュー書き込み、一時表の経路の版の食い違い、部分クエリ元の内側（ビュー・matview・ルーチン）、データ変更 CTE の主クエリがビューを読む形 | #3691 | #3533 | 同上 |
| INSTEAD OF つきビューへの `INSERT`・`UPDATE`・`DELETE`（DDL 済みの Tx） | #3691 | #3533 | autocommit・DDL なしの Tx は受理する。DDL 済みの Tx の過剰拒否（fail-closed）の既知の差 |
| 名前が消える DDL・`CREATE OR REPLACE VIEW` の後 | #3691 を除去 | #3693・#3533 を保持 | 他番号は変えない |
| 前記のうち根拠を書ける形 | #3691 | `intentional:`（下の表） | 下の表 |
| `sql3976` の `forms_that_stay_rejected_with_a_view_target` | #3691, #3973 | #3533 | #3973 は close 済みのため同時に除く |
| `sql3799` の `computed_column_view_unsupported_forms_stay_rejected` | #3160, #3691 | #3160 | 式つき列のビューへの書き込みの `55000` は autocommit と同じで、Tx 固有ではない。未対応の形として #3160 が担う |
| `sql3736` の受理テスト `extended_merge_parsed_before_ddl_passes_in_session_with_temp_table` | #3691 | 注記なし | 受理テスト。`expect` 文言から拒否の語彙を除いた。アサーションは不変 |

### 結線しない形（意図的）

いずれも SQLSTATE `0A000`。文言は固定で、他テナントの名前・存在・件数を含まない。

| 形 | 入口 | 固定文言 | 理由と比較対象との差 |
| -- | ---- | -------- | -------------------- |
| `MERGE` の対象と元がともにビュー | 簡易・拡張 | `not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet`（`sql3736` の `GENERIC`） | `expanded` は文全体で 1 つの印で、どちらがビューを読んだか区別できない。読み取り元を write txn にそろえられないため閉じる（fail-closed） |
| INSTEAD OF つきビューを対象にする `MERGE`、`MERGE` と `RETURNING` のトリガ依存の拒否（`EXPLAIN` 系にも同じ形が適用される。#4332） | 簡易・拡張 | `MERGE into a view with INSTEAD OF triggers is not supported` | `docs/design/sql-merge.md` が「対応しない」と確定済み。autocommit も同じ |

### 未対応の形（受け皿 #3533）

- `EXPLAIN` 系で元・対象がビューまたは部分クエリの `UPDATE ... FROM`・`DELETE ... USING`・`MERGE`。**#4332 で受理済み**（参照先は「#4332 の実装記録」）。部分クエリ元の内側がビューの形は本体が未受理（#4333）のため `EXPLAIN` も拒否のまま。
- 部分クエリ元の内側がビュー・matview・ルーチンの形。
- DROP の後のビュー書き込み、一時表の経路の版の食い違い（`SELECT`・素の `UPDATE`）。
- INSTEAD OF つきビューへの DML、データ変更 CTE の主クエリがビューを読む形、列別名つきビューを元にする結合 DML（autocommit との一致は未確認）。
- matview を元にする結合 DML・`MERGE`（`sql3971`・`sql3973`）。autocommit と DDL なしの Tx は Issue #4372 で受理（`update-from-delete-using.md`）。DDL 済みの Tx は固定文言の `0A000`。PG17 は受理するため意図的な拒否とは書かず #3533 が担う。
- トリガ関数の本体からのビュー書き込み（`sql3974`。autocommit も同じ文言 `feature not supported: this statement is not supported inside a trigger function body` の `0A000`）。本体の許可リストに無い未対応の形だった。Issue #4228 で受理した（`docs/design/plpgsql-subset.md` の「Issue #4228 追記」）。
- 独立 Issue にすべきかの判断は承認待ち（未起票）。

### 突合

- `scripts/check_issue_closeout.sh 3691` は終了コード 1。untracked=43・closed-only=70・cycles=3・ok=18（記録時点）。過去 PR の対象外節の書式の検出で、#3691 を受け皿とする `tracked:` 注記とは別。親 #3691 の close は人が判断する。
- PG17 の実機照合は未実施。

### 対象外

- 上の「未対応の形」の受理は #3533。
- 親 #3691 の close と突合結果のコメントは人が実施する（承認制）。

## #3934 の実装記録（Tx 内 CTAS の積み残しの固定。SQL-52・SQL-80・WIRE-16 のポインタ。親 #3533）

本番コードの変更はない。実測した現状をテストで固定し、残る拒否の受け皿と根拠を記録する。

- **拡張クエリ（wire 順）**: 束縛済みセッションの DDL 済みの Tx で、wire-server と同じ順（Parse → Describe → refresh → Bind → 再 Describe → 同一性・権限の再検査 → Execute）の CTAS は受理される。件数・COMMIT 後の表は、DDL を autocommit で先に確定させた世界（オラクル）と簡易クエリに一致する（CREATE TABLE・ADD COLUMN・ENUM・INDEX・CTAS の連鎖・集計・SCHEMA 配下の作成先・同じ Tx の表を内側が読む形）。消えた表・列・名前の衝突は `42P01`・`42703`・`42P07` で、文言もオラクルと一致する。Describe は NoData で本体を実行しない。
- **意図的に閉じる経路**: Bind の後に DDL が入った portal（固定文言「the portal was bound before DDL in this transaction; bind it again」）と、刻印を持たない生の `ParsedSql`（公開入口 `execute_parsed_in_txn`。wire の経路ではない）は固定文言の `0A000` で Tx を Failed にし、表・台帳を残さない。根拠は V7 の記録（#3551・#3822。照合の根拠が無い文を通さない fail-closed）。注記は `intentional:`。
- **ACL 主体の行列**（`sql3934_acl_matrix`）: 運用者権限のある主体（未束縛の運用者・束縛ロール `ra`）は DDL を積む前と `CREATE TABLE` を積んだ後に受理する。運用者権限の無い主体（付与あり・初期ロールの全権限のみ・既定）は、作成先を問わず入口の権限ゲートで `42501`（固定文言）、無い SCHEMA は名前解決の `3F000`。両入口で一致する。運用者権限の無い主体が DDL 済みの Tx に入れるのは所有者で通る種別（`ALTER SCHEMA so RENAME TO ...`）だけで、その後は SCHEMA の DDL の後の固定文言の `0A000`（受け皿 #3533）が先に効く。例外として、簡易クエリで SCHEMA 配下を作成先にする `rb` は権限検査が先で `42501` になる（拡張クエリは閉鎖が先）。`ra` から `rb` への `SET ROLE` は `42501` で、`rb` として CTAS を流す経路は無い。
- **`extended_after_ddl_needs_acl`（V2）**: 運用者権限を要する入口の権限ゲートより後ろにあり、SQL からは到達しない多重防御。到達する主体が現れたら fail-open の疑いとして扱う。
- **テナント**: 拒否の応答は他テナントの SCHEMA・表・行の有無で変わらない。carol のように SCHEMA を持たないテナントは、存在しない SCHEMA と同じ `3F000`。
- **確認点の掃引**（`sql3934_sweep`。実時間に依存せず束ねる）: 暗黙 Tx（public・SCHEMA 配下の作成先）と DDL 済みの明示 Tx の CTAS を、全確認点で期限切れ（`57014`）にし、表・先行の INSERT・台帳（`operation_id` 両方）が残らないこと、総確認数ちょうどで成功すること、確認数が行数で増えることを固定した。暗黙 Tx は失敗した時点で自ら終わる（Idle）。
- **持続時間の上限**（`tests/sql80_txn_ddl_deadline.rs`。時間計測のため束ねない）: 明示 Tx（DDL の前・後）・暗黙 Tx で上限を過ぎた後の CTAS は `54000`。行ループの途中（確認点の回数で位置を決め、そこで期限まで待つ代表点 3 つ）で `54000`・Failed になり、ROLLBACK の後に表も台帳も残らない（行数は 1 文あたりの行数上限 4096 以内）。
- **SCHEMA 配下の積み残し**（`sql3934_schema_followups`）: 暗黙 Tx の COMMIT（修飾名・`search_path`）と abort（表・行・台帳）、終了後の次の Tx に印が持ち越されないこと、同じ `SessionTransaction` の再オープン（COMMIT・ROLLBACK の後）、`operation_id` 付きの `IF NOT EXISTS` の no-op（印を立てず台帳だけ。COMMIT 後の再送 `23505`・別の文 `22023`・ROLLBACK では残らない・存在しない SCHEMA は台帳より前に `3F000`）を固定した。
- **T10（GRANT の後の CTAS）**: Issue 本文の T10 の定義は確認できず、#3861 の記録と PR の対象外の記述から「同じ Tx で GRANT（表権限・SCHEMA の USAGE・CREATE）を積んだ後の CTAS が閉じる」と解釈した。public・SCHEMA 配下・両入口で固定文言の `0A000`（Failed・痕跡なし・名前を含まない）。無い SCHEMA は `3F000`。対照として GRANT の後の `CREATE TABLE` は受理される。注記は `tracked: #3533`（#4155 の整理と同じ受け皿）。 （後続: #4347 で受理に変えた。応答は `GRANT` を先に確定させた世界と一致する）
- **テスト**: `sql_t40_up/sql3934_extended.rs`・`sql3934_acl_matrix.rs`・`sql3934_sweep.rs`・`sql3934_schema_followups.rs`（共通 `sql3934_common.rs`）、`sql80_txn_ddl_deadline.rs` の追記。
- **対象外**: 権限系 DDL・SCHEMA の DDL の後の CTAS の受理は #3533。一時表の CTAS は autocommit でも未対応（`intentional:`）。Tx 内の `REFRESH`・`DROP MATERIALIZED VIEW` は #3703。wire-server 越しの暗黙 Tx の応答は #3863 で固定済み。

### #3787 の整理記録（DDL 済みの Tx の `removed` 印の残る形と注記の整理。SQL-80 のポインタ）

注: この節の SCHEMA 配下の形（`SET SCHEMA`・`DROP`・改名の行と `schema_relations_dropped` の記述）は当時のもの。「#4338 の実装記録」で受理に改め、印は `schema_relation_names_changed` に改名した。

- **印の意味**: `removed` は「後続の参照をまだ結線していない形」の DDL を積んだ印。確定済みカタログを名前で読む後続文が旧名・旧定義を見るため、許可リストを閉じて固定文言の `0A000` にする（fail-closed）。印・門・許可リストは変更しない。
- **棚卸し**（`mark_ddl_done(true, …)` の生成箇所。受け皿は全て #3533。SCHEMA 配下の CASCADE が matview に届く形は #3703）:

| 形 | 立てる条件 | 同時の印・門 | 固定テスト |
| --- | --- | --- | --- |
| `SET SCHEMA`（`core/txn_ddl.rs`） | 移動に成功したとき | `schema_relations_dropped`（SCHEMA の文言） | `sql4026_schema_set_schema` |
| `CREATE TABLE`・`CREATE VIEW`・`CREATE SEQUENCE`・CTAS の取り直し | 消した名前の再作成で、結線済みの作り直しでない（種類違い・SCHEMA 配下・改名済み・自動名が厳格側） | — | `sql3787_removed_rejections`（`view-to-table`）・`sql3551`・`sql3860` |
| `DROP TABLE`・`DROP VIEW`・`DROP SEQUENCE`・`DROP INDEX` | SCHEMA 配下の対象（`DROP INDEX` は印のみ） | `schema_relations_dropped`（`DROP INDEX` を除く） | `sql4020`〜`sql4023`・`sql3787_removed_rejections`（`schema-drop`） |
| `ALTER TABLE ... RENAME TO`・`RENAME COLUMN`・`ADD COLUMN` の自動名 | 改名先が確定済み・入れ替え・元の名前への戻し、SCHEMA 配下、自動名が厳格側 | SCHEMA 配下の `RENAME TO` は `schema_relations_dropped` も立つ | `sql3743_rejections`・`sql3721`・`sql3740`・`sql3787_removed_rejections` |
| `ALTER SEQUENCE ... RENAME TO` | SCHEMA 配下、または改名先が確定済み | SCHEMA 配下は `schema_relations_dropped` も立つ | `sql4022`・`sql3787_removed_rejections` |
| `CREATE INDEX` | 消したビュー・SEQUENCE の名前の取り直し | — | `sql3782_matrix` |
| `CREATE OR REPLACE VIEW` | 既存のビューを置換、または同じ Tx で消した名前の再作成 | — | `sql3819`・`sql3787_removed_rejections` |

> **現状（#4335 で改めた）**: 表の取り直し・`CREATE INDEX`・`CREATE OR REPLACE VIEW` の行は SCHEMA 配下を除き `removed` を立てない。`sql3787_removed_rejections` に残る形は改名の 3 形と SCHEMA 配下の DROP（「#4335 の実装記録」）。

- **派生の印**: ACL を write txn で引く印（作り直し・`RENAME TO`・`RENAME COLUMN`）と関数 DDL の同居では、`ddl_removed()` が `acl_writer_marks_with_function_ddl` から派生して真になる（`mark_ddl_done` の生成箇所ではないため表に含めない。`sql4208_column_acl_after_drop` で固定）。
- **印を立てない形**: `CREATE MATERIALIZED VIEW`・要素つき `CREATE SCHEMA`（`schema_reshaped`）・SCHEMA/TYPE の DDL・public の各 `DROP`（`dropped`。matview と所有 SEQUENCE の道連れを含む）・結線済みの `RENAME`（`renamed`＋`dropped`）・public の `RENAME COLUMN`（`column_renamed`）・`DROP COLUMN`（`column_dropped`）・結線済みの作り直し（`recreated`）・`ALTER SEQUENCE` の RESTART・オプション変更。
- **門と文言**: `schema_relations_dropped` を伴う形は SCHEMA の固定文言、その他の `removed` は「after DDL」の固定文言。いずれも対象の名前・存在・件数を含まない。
- **注記の仕分け**: close 済みの #3555・#3696・#3973・#3701 を指していた 9 行は #3703・#3533・#3632 へ付け替え（`--check-closed` は 0 件）。`crates/` の 78 行の `tracked: … #3693` から `#3693` と close 済みの番号（#3699・#3782）を外し、open の番号が残らない行は #3533 に付け替えた。`tracked:` の文字列を含む行内コメント 1 行は「受け皿 #3533」の表記へ直した。docs の過去の節の経緯記録（`tracked:` を含む 7 行）は注記ではないため書き換えない。
- **新しいテスト**: `sql3787_removed_rejections`（残る形 × `SELECT`・`EXPLAIN SELECT` × bob・carol が同名オブジェクトを持つ世界と持たない世界で文言・Tx の状態が一致。確定済みの対照は `rename-back` の 1 形だけで、同じ DDL を確定した後は同じ後続文が受理されることを見る。他の形は確定側の対照を持たない）。`SET SCHEMA` は権限の前提が別のため既存の `sql4026_schema_set_schema` が固定する。拡張クエリ・暗黙 Tx・`COPY`（`FROM STDIN`・`TO STDOUT`）の入口も同じ世界の対で固定した（`extended_and_implicit_entries_…`・`copy_entries_…`）。入口ごとの差は、暗黙 Tx は中止後の状態が `Idle`、SCHEMA の門は拡張クエリの Parse の段で拒否されて Tx は `InTransaction` のまま、`COPY` の入口の門は SCHEMA の形でも「after DDL」の固定文言、の 3 点（いずれも名前・存在・件数を含まない）。
- **確認のみ**: `core.rs` の SEQUENCE の存在判定のコメント（#3702。重ね見の区間では write txn を正とする）は実装と一致しており変更しない。`ROLLBACK TO` の水位の復元と `dropped` の挙動は本番コードを変えないため、既存の savepoint のテストで足りる。
- **対象外**: 残る形の受理は #3533（SCHEMA 配下の CASCADE が matview に届く形は #3703）。PG17 の実機照合は未実施。

## #4236 の記録（DDL 済みの Tx の RENAME COLUMN・DROP SEQUENCE・道連れ DROP TABLE・自動名の取り直しの後の参照のテスト。テストのみ。SQL-80 のポインタ。親 #3533）

- 本番コード・依存・`unsafe`・公開 API・CI 構成の変更なし。比較対象は同じ DDL を autocommit で先に確定させた世界で、絶対値（SQLSTATE・値）も併せて固定する。
- `sql4236_rename_column_deps`: CHECK・生成列・DEFAULT（`nextval` を含む）・式索引・部分索引・外部キーが新しい列名で働き、旧い列名が `42703`。ポリシーが参照する列の改名は autocommit と同じ `0A000`（意図的な拒否）で、参照しない列の改名は受理される。
- `sql4236_rename_column_tenants`: 未確定の改名・ROLLBACK の後は bob・carol の応答が変わらず、COMMIT の後は全員が新しい列名を読む。応答に他テナント名が出ない。
- `sql4236_sequence_followups`: 消した名前は `42P01`（存在の判定が権限より先）、残る SEQUENCE は USAGE の無い主体だけ `42501`。`search_path` の `public`・SCHEMA の解決。範囲外の採番（`2200H`・CYCLE・負の INCREMENT・`setval` の `22003`）。
- `sql4236_owned_and_retake`: 道連れ DROP の後の `search_path` 解決（USAGE の無い主体を含む）。消した表のポリシー・RLS が取り直した表に効かない。
- 既存テストで足りる軸: DROP SEQUENCE の中断は `drop_sequence_in_txn_checkpoints_each_fire_and_leave_nothing`、世代の再利用（道連れ DROP TABLE）は `generation_reuse_does_not_leak_after_rollback`、旧 GRANT は `sql3785_matrix`。
- 対象外: 中断の掃引・世代キャッシュの再利用・入口（拡張クエリ・COPY）・wire-server の psql 形・変異確認・トリガ（SCHEMA 配下の形は #3533 のまま閉じている）は本 PR で固定していない。受け皿は #4236（open）。

## #4235 の実装記録

matview を道連れにする `DROP TABLE ... CASCADE`・`DROP VIEW ... CASCADE`（SQL-80 のポインタ。親 #3533。受理は #3786）の後の参照を、5 つの軸で固定した（テストのみ。本番コードの変更なし）。世界は `sql3786_matrix` と同形（`sql4235_common`）で、比較対象は同じ DDL を autocommit で確定させた世界。

| 軸 | テスト | 固定した内容 |
| -- | ------ | ------------ |
| 巻き戻し | `sql4235_rewind` | `ROLLBACK` で道連れの matview・ビュー・表が戻る。`ROLLBACK TO` の 3 点で消えた側・書き込みの有無が期待どおり。積み直し後の COMMIT がオラクルと一致 |
| テナント | `sql4235_tenants` | 他テナントの行の有無で alice の応答が変わらない・名前を含まない。未確定の消去は 3 テナントから見えない。COMMIT 後は全テナント同じ扱い。他テナントの SCHEMA の同名オブジェクトは存在を漏らさない |
| 入口 | `sql4235_entries`・wire の `sql4235_txn_matview_cascade_entries` | 簡易・暗黙 Tx・`COPY`・EXPLAIN・拡張クエリ・psql 形の受理と拒否。DDL の前に Bind した portal は固定文言の `0A000`（`intentional`）。SCHEMA 配下の CASCADE が matview に届く形は `0A000`（`tracked: #3703`） |
| 中断 | `sql4235_cancel` | 確認点・poll・期限切れの掃引（`57014`・`Failed`・`ROLLBACK TO` で復帰・部分適用なし・再送一致・確定後がオラクルと一致） |
| 世代キャッシュ | `sql4235_cache_reuse` | ROLLBACK・COMMIT・中断の後に世代番号が再利用されても、Tx 内の内容が別セッション・他テナントへ返らない |

- **較正（確認点, poll）**: `DROP VIEW v CASCADE`・`DROP VIEW dep CASCADE` は (0, 0)（期限切れでも中断されない。確認点の追加は #3533 の受け皿）、`DROP TABLE t CASCADE` は (94, 2)。後続の生存側の参照は `SELECT ... FROM mvu` (4, 1)・`INSERT` (4, 1)・`UPDATE` (7, 1)・`DELETE` (8, 1)・`EXPLAIN` (2, 1)・`TRUNCATE` (10, 2)。変更ログ強制有効時は確認点を下限で比べる。
  > **現状（#4329 で改めた）**: `DROP VIEW v CASCADE` は (41, 2)・`DROP VIEW dep CASCADE` は (22, 2)・`DROP TABLE t CASCADE` は (122, 2)（「#4329 の実装記録」）。
- **束ねた根拠**: 位置は回数で決め時計を読まないため `sql_t40_up` に置く。
- **除外**: 消えた matview の索引名への書き込みの SQLSTATE は #4237。HNSW のキャッシュは opt-in のため対象外。拡張クエリの `COPY` は既存の `sql4046` が固定する。`INSERT ... SELECT FROM <matview>` と `EXPLAIN` の matview は matview 自体の制約で拒否されるため、オラクルとの一致だけを見る。
- **対象外**: 残る拒否の受理は #3533（SCHEMA 配下は #3703）。PG17 の実機照合は未実施。

## #4237 の実装記録（CASCADE で消えた matview の索引名への書き込みの SQLSTATE。SQL-80 のポインタ。親 #3533）

- 結論: 実測の結果、修正は不要だった。本番コードの変更なし。応答をテストで固定した（`sql4237_index_name_writes`・`sql4237_tenants`。部品は `sql4237_common`。束ね先 `sql_t40_up`）。
- 世界: `sql4235` と同形に、matview へ UNIQUE 索引（`mv_uidx`）と通常索引（`mvv_idx`・`mvd_idx`・生存側の `mvu_idx`）を足した。比較対象は同じ DDL を autocommit で先に確定させた世界。
- 実測（3 形 `DROP VIEW v CASCADE`・`DROP VIEW dep CASCADE`・`DROP TABLE t CASCADE` × `INSERT`・`UPDATE`・`DELETE`・`DELETE ... WHERE`・`COPY ... FROM STDIN`・`EXPLAIN` 付き DML。比較対象・明示 Tx・暗黙 Tx は全件一致）:

| 対象 | DML・`EXPLAIN` DML | `COPY ... FROM` | 終端 |
| ---- | ------------------ | --------------- | ---- |
| 消えた matview の索引名 | `42P01`（`undefined table: <名>`） | `42P01` | `ABORT` |
| 生きている matview の索引名（`mvu_idx`） | `42809` | `42P01` | `ABORT` |

- 拡張クエリ（CASCADE の後の Parse または Bind）: 消えた索引名は `42P01`、`mvu_idx` は `42809`。
- `ROLLBACK TO`: CASCADE より前の savepoint へ戻すと索引が復活し `42809` に戻る。CASCADE の後の savepoint へ戻しても `42P01` のまま。
- テナント: 他テナントの行・SCHEMA の同名 matview・索引の有無で応答は変わらず、テナント名を含まない。未コミットの間は bob・carol・別セッションとも `42809`、COMMIT 後は 3 テナントとも比較対象と同じ `42P01`。
- 変異確認: 簡易クエリ・拡張クエリの種別補正（`reclassify_dropped_index_name`）へ probe を渡さないようにすると、絶対値の 3 テストが落ちる。
- PG17 との照合: 実機照合は未実施。PG の既知の挙動（存在しない関係への DML・COPY は `42P01`、生きている索引への DML は `42809`）と一致する見込みだが、一致を確認したとは書かない。
- 既知の差（本 Issue の対象外）: 生きている索引名への `COPY ... FROM` は autocommit の時点でこちらが `42P01`、PG17 は `42809` の見込み。DDL 済みの Tx に固有ではない。受け皿は未起票（起票にはユーザー承認が要る）。
- 測っていない形: 同じ Tx で作った matview に索引を張ってから CASCADE で消す形。

## #4231 の実装記録（DDL 済みの Tx の結合 DML の中断・束縛ロール・世代キャッシュと実ソケットの残る固定。SQL-53・SQL-80・TABLE-45 のポインタ。親 #3691）

Issue #3977 の `MERGE` の固定を、`UPDATE ... FROM`・`DELETE ... USING` の 2 形へ広げた。実装（src）は変えず、テストだけを足した。実測と基準（同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx）の差は無く、安全性の差も見つからなかった。

- **中断**（`sql4231_cancel`）: 確認点・poll の全位置と期限切れで `57014`、部分適用なし（行・台帳とも）、`ROLLBACK TO` で復帰、同じ文（台帳つき）の再送が通常どおり適用される。較正の総数（確認点, poll）は `UPDATE ... FROM` が (11, 1)、`DELETE ... USING` が (12, 1)。簡易・拡張は同じ。元の行が 1,100 行増える世界は (1111, 2)・(1112, 2) で、先頭・末尾と等間隔の位置を掃く。DDL 済みの Tx と基準は完全一致し、他テナントの有無では応答の種類が一致する。
- **束縛ロール**（`sql4231_roles`）: 主体（運用者・所有者・初期ロール・ACL の対象）× 付与の種類（全部・別の動詞だけ・元の SELECT なし・なし・動詞の取り消し後・全取り消し後）× 簡易・拡張 × 基準・DDL 済みの Tx × 他テナントの有無を絶対値で固定した。権限の足りない主体は簡易が `42501`（Tx は `Failed`）、拡張が Bind の段の `42501`（`InTransaction`）で、他テナントの有無で変わらず、名前・件数を含まない。ACL の対象の拡張クエリは DDL 済みの Tx で固定文言の `0A000`（#3818 の拒否。#4343 で受理へ変えた（「#4343 の実装記録」））。同じ Tx の `REVOKE` は guarded の `0A000` で、古い権限で通る経路は無い。ACL の対象が自分で DDL を積むと `42501` で DDL 済みの Tx に届かない。
- **不可視**（`sql4231_visibility`）: DDL の後・結合 DML の後・`ROLLBACK TO` の後の各段で、alice の別セッション・bob・carol の読みが Tx を流す前と一致し、追加列の読みは `42703` のまま。COMMIT の後は追加列が全テナントの定義に現れる（公開表の定義は共有）が、bob・carol の行は変わらず値は NULL。ROLLBACK の後は Tx を流さなかった世界と一致する。
- **世代キャッシュ**（`sql4231_cache_reuse`）: arena（既定の core）・スカラー索引・HNSW（opt-in の core）の 3 構成 × 2 形 × 簡易・拡張で、(1) Tx の中の読みの前後でキャッシュの統計（arena の件数・lookup、スカラー索引・HNSW の lookup・構築）が変わらない、(2) Tx を持ったままの間の別セッション・別テナントの読みが確定済みの結果、(3) ROLLBACK／`ROLLBACK TO`→COMMIT と世代を再利用する書き込みの後の結果が、Tx を流さなかった世界（オラクル）と一致する、を固定した。スカラー索引は `tag` の等価述語つきの KNN で `index_scans` が増えること、HNSW は 1,024 行を超える世界で `hits`・`builds` が増えることを前提に確かめている（既存記録の「スカラー索引・HNSW は opt-in の core が要るため対象外」は、スカラー索引は既定の core で観測でき、HNSW は結合テストから opt-in の core を作れるため、本節で固定に置き換えた。順位は近似でも決定的だったため絶対値の固定は arena の世界に置き、他は一致で固定する）。同じ Tx で作った表 `n` を結合 DML してから ROLLBACK し、別のスキーマで作り直した読みへ漏れないことも固定した。
- **変異確認**: 書き込み txn 由来の読み取りへキャッシュを渡すよう `sql/exec.rs` の分岐を一時的に常時有効へ変えると、`sql4231_cache_reuse` の 4 件すべてと `sql3977_cache_reuse` の 3 件が落ちた。変異は戻し、`crates/*/src` の差分は無い。
- **副問い合わせ経由のビュー**（`sql4231_view_subquery`）: `WHERE`（`IN`・`EXISTS`・スカラー比較）・`SET`（スカラー・行）・`RETURNING` の副問い合わせを、内側が実表・確定済みのビュー・同じ Tx で作ったビューの 3 通りで流した。どの形も autocommit と同じ構文段の拒否（`42601`。`SET (x, y) = (SELECT ...)` は `0A000`）で、ビューの展開に到達しない。簡易は Tx を `Failed` に、拡張は Parse の段で止まり `InTransaction` のまま。基準と DDL 済みの Tx は完全一致するため、受理される形は無く、世代キャッシュの固定の対象も無い。`0A000` の形は `tracked: #3533` で注記した。
- **実ソケット**（wire-server の `sql3970_txn_temp_joined_dml`）: DDL 済みの Tx の一時表だけの結合 DML を、3 接続・簡易・拡張（DDL の前に Parse した名前つきの文を含む）で固定した。タグ（`UPDATE 2`・`DELETE 2`）・`RETURNING` の DataRow・ReadyForQuery の状態・ROLLBACK／COMMIT の後の一時表の行・bob と carol の一時表と永続表が変わらないこと。永続表との混在と `USING OPERATION_ID` は `0A000` で状態は `E`、ROLLBACK で `I` に戻る（`tracked: #3533`・`intentional:`）。wire 層の中断は時間依存になるため扱わない（#3739 と同じ判断）。
- **注記**: `tracked: #3533` は `0A000` を固定するテスト（`sql4231_roles` の 2 件、`sql4231_view_subquery`、wire の拒否のテスト）に付けた。
- **対象外**: 拒否が残る形の受理は #3533。データ変更 CTE の腕の遅延 FK は #4232。

## #4232 の実装記録（データ変更 CTE の副文のトリガが書いた表の遅延 FK を Tx の終端で検査する。TABLE-17・TABLE-45・SQL-63 のポインタ）

- **原因**: 単独の INSERT・UPDATE・DELETE・MERGE の腕は `TriggerWrittenTablesScope` を張り、トリガが書いた表を `mark_written` して COMMIT 時の遅延 FK 検査へ載せる。データ変更 CTE の腕（`core.rs` の `ParsedSql::DataModifyingCte`）だけが張っておらず、`record` が `false` を返して `settle_trigger_written_tables` が文末に即時検査していた。拒否側に倒れる（fail-closed）が、`DEFERRABLE INITIALLY DEFERRED` の FK を COMMIT まで遅延する挙動と食い違っていた。
- **変更**: データ変更 CTE の腕が `execute_data_modifying_cte` の前後で区間を張り、副文のトリガ（BEFORE・AFTER）が書いた表を、副文の対象表と同じく `mark_written` する。本体（`dm_cte_exec.rs`）・許可リスト・カタログは変えていない。autocommit は暗黙 Tx がこの腕を通るため、同じ変更で「文の終わり＝COMMIT」の検査になる。
- **検査の範囲**: 遅延するのは `INITIALLY DEFERRED` の FK だけ。`NOT DEFERRABLE`・`DEFERRABLE INITIALLY IMMEDIATE` は従来どおり文末に検査し、明示 Tx は `Failed` になる。違反は COMMIT で `23503` になり Tx 全体が巻き戻る（子表・対象表とも何も残らない）。
- **`SET CONSTRAINTS` は非対応のまま**（`42601`。`foreign-key.md` の D14）。受入基準の「`SET CONSTRAINTS ... IMMEDIATE` で即時検査に戻る」は、この構文が無いため実装できない。非対応を固定するテストを置いた。
- **変異確認**: 腕の `TriggerWrittenTablesScope`（区間の張り出しと `take()` の記録）を外すと、`sql4232` の 9 件のうち 6 件（遅延が COMMIT まで効く 2 件・3 テナント・`SAVEPOINT` の 3 件）が落ちる。残る 3 件（即時制約・`SET CONSTRAINTS` の非対応・副文の失敗）は腕の有無に依らない固定である。
- **変異確認（`take()` のループ）**: `trigger_scope.take()` からの `mark_written` のループだけを消しても `sql4232` の 9 件は全て通る（生き残る）。COMMIT の検査対象が `written_by_tenant` と表世代由来の dirty 集合の和で、トリガが書いた表は世代の bump で dirty に入るため。ループは記録の取りこぼしを防ぐ二重化として残し、観測で殺せる形は無い。`SAVEPOINT` の 3 件（簡易・拡張）は `ROLLBACK TO` の後の巻き戻しと見逃しを、副文の失敗の 1 件は Tx が `Failed` になり何も残らないことを固定する。
- **テスト**: `sql4232_dm_cte_deferred_fk.rs`（束ね先 `sql_t40_up`）。トリガの時点（BEFORE・AFTER）× 副文の形（INSERT・UPDATE・DELETE）× 経路（autocommit・明示 Tx・DDL 済みの Tx × 簡易・拡張）で、遅延（COMMIT で `23503`・親行を COMMIT 前に足せば確定）・即時（`NOT DEFERRABLE`・`INITIALLY IMMEDIATE` は文末）・`SET CONSTRAINTS` の `42601` を固定する。3 テナントでは、bob だけが親行を持つ世界でも alice の結果が alice だけの世界と一致し、応答に他テナントの名前が出ない。
- 依存・`unsafe`・公開 API・CI 構成の変更なし。
- **対象外**: `SET CONSTRAINTS` の実装（受け皿は #4242）。

## #3703 の実装記録（Tx 内の REFRESH・DROP MATERIALIZED VIEW・matview に及ぶ CASCADE）

- 関連: SQL-80・TABLE-42 のポインタ。親 #3533。設計記録: [matview-materialization-boundary.md](matview-materialization-boundary.md) の 6・7 節
- **範囲**: 明示・暗黙 Tx 内の `REFRESH MATERIALIZED VIEW [CONCURRENTLY] [WITH [NO] DATA]`、`DROP MATERIALIZED VIEW [IF EXISTS] [CASCADE | RESTRICT]`（複数名を含む）、matview を含む SCHEMA の `DROP SCHEMA ... CASCADE`、SCHEMA 配下の `DROP TABLE ... CASCADE`・`DROP VIEW ... CASCADE` が matview に届く形を受理する。事前の `0A000` は外し、包含しない構成の拒否は `42501`（`MatviewCascade::Reject` と 2 つの到達判定を使う）に置き換えた
- **本体の共有**: `refresh_materialized_view_body`（`core/matview_exec.rs`）を autocommit の包みと Tx で共有する。`Storage::drop_materialized_views_in_txn`（`catalog/materialized.rs`）も同様で、Tx では連鎖削除・実体の削除に間引き付きの確認点を置き、DDL 印は最後の確認の後に 1 回だけ記録する
- **判定順（REFRESH）**: 未束縛・DDL 権限なし（`42501`）→ SCHEMA 配下・DDL 後の `0A000`（writer 取得前。SCHEMA 配下の拒否は、DDL 権限の無い主体には認可の後）→ 包含の認可（`42501`）→ 所有者・`MAINTAIN` の判定（`42501`。Issue #4665）→ writer → 所有者・`MAINTAIN` の再判定（`42501`。DDL の印の前）→ 本体。同期で評価・入れ替えするのは実行者の文脈だけで、他文脈は印を打ち直し、COMMIT の成功後にだけジョブへ積む（ROLLBACK・`ROLLBACK TO`・commit 失敗では積まない）
- **判定順（DROP）**: DDL 権限 → 名前ごとの包含の認可（存在に依存しない `42501`）→ writer → SCHEMA 配下の再判定（生存・USAGE を write txn 上で）→ 本体。掃除要求を 1 件書くだけで、他文脈の実体には触れない
- **包含の認可の範囲**: 直接の REFRESH・DROP は、実行者が注入された全文脈を包含しない構成で固定の `42501`。matview を道連れにする SCHEMA 配下の `DROP TABLE/VIEW ... CASCADE` と `DROP SCHEMA ... CASCADE` も、包含しない構成では何も書かずに `42501`（`DROP SCHEMA` は全文脈、他は同じテナントの文脈で判定）。public の CASCADE は従来どおり既存ゲートだけ
- **残した拒否**（`0A000`。受け皿 #3533）: 同じ Tx で DDL を積んだ後の REFRESH・DROP、SCHEMA 配下の REFRESH
- **テスト**: `table_rls/sql80_txn_matview_ddl.rs`（受理・COMMIT・ROLLBACK・`ROLLBACK TO`・`CONCURRENTLY`・`WITH NO DATA`・包含しない構成の `42501` と writer を取らないこと）、`sql80_txn_matview_generation_reuse.rs` の T8（REFRESH の ROLLBACK 後の世代の再利用）、`sql3554`・`sql3746_matrix`・`sql4235_entries`（CASCADE が matview に届く形の受理）、wire の `sql80_txn_matview_ddl.rs`
- **注記の付け替え**: `tracked: #3703` を `crates/` から全て外した。未対応の例に使っていた拒否固定 4 本は一時表の DDL（`intentional: docs/design/temp-table.md`）へ差し替えた
- **対象外**: DDL 後・SCHEMA 配下の REFRESH と DDL 後の DROP は #3533、DDL を積んだ Tx の CREATE は #4340 で受理（「#4340 の実装記録」）。PG17 の実機照合は未実施

## #4329 の実装記録（Tx 内の `DROP VIEW ... CASCADE` の連鎖に中断の確認点を足す）

- 関連: SQL-80 のポインタ。親 #3533。#3707・#4235 の続き。
- **範囲**: 共有 write txn の `DROP VIEW ... CASCADE` で、依存の列挙（`drop_closure_load`・`drop_closure_walk`）・連鎖削除（`cascade_apply`・matview の掃除）・根と道連れのビューの全テナント分の掃除（版 `drop_view_revision_listing`・ACL・所有者・トリガ）・記録直前の最終確認 `ddl_final` を中断できるようにした。DDL 印は最後の書き込みの後に 1 回だけ記録するため、中断した文はフレームを変えない。
- **構造**: `Storage::drop_view_with_behavior_in_txn` と `drop_view_in_txn` に `interruptible: bool` を足した。Tx 入口（`execute_drop_view_in_txn`）だけが真で、autocommit（`drop_view_with_behavior`）は偽のまま確認点を通らない。`RESTRICT` の腕は変えない。
- **副作用**: `drop_view_in_txn` は `DROP TABLE ... CASCADE`・`DROP SCHEMA ... CASCADE` が道連れにするビューの掃除にも使われるため、これらの Tx 内の経路にも `drop_view_revision_listing` が加わった。一時表の経路は偽のまま。
- **較正（確認点, poll）**: `DROP VIEW v CASCADE` (0, 0) → (41, 2)、`DROP VIEW dep CASCADE` (0, 0) → (22, 2)、`DROP TABLE t CASCADE` (94, 2) → (122, 2)。生存側の参照の較正は不変。変更ログ強制有効時は確認点を下限で比べる（既存の `pin` の仕様）。
- **テスト**: `drop_interrupt_tests.rs` で旧挙動の固定を反転し、確認点の全集合・成功時の印の集合・最後の確認が `ddl_final` であること・道連れの数に比例して確認点が増えることを固定した（autocommit の `DROP VIEW ... CASCADE` は確認点を通らない固定を追加）。`sql4235_cancel.rs` の 2 形は全確認点・全 poll・過ぎた期限で `57014`・`Failed`・`ROLLBACK TO` での復帰・部分適用なし・再送一致・確定後のオラクル一致を固定する。
- **3 テナントの検査**: 中断の掃引専用の Shape（`S_CANCEL_VIEW_DIRECT`・`S_CANCEL_VIEW_VIA_VIEW`）は、他テナントが `t` へ行を入れ、v・dep・vu を読みに加えた。他テナント（bob・carol）の観測は中断と `ROLLBACK TO` の後も文の前と一致する。他の `sql4235_*` の Shape は変えていない。
- **付随**: `table_generation_bump_coverage.rs` の許可リストの行番号を `catalog.rs` の変更に合わせた。`tracked: #4329` は `crates/` から外した。
- 依存・`unsafe`・公開 API・CI 構成の変更なし。
- **対象外**: なし。PG17 の実機照合は未実施。

## #4332 の実装記録（DDL 済みの Tx の `EXPLAIN` でビュー・部分クエリを元・対象にする結合 DML・`MERGE` とビューを入力にする具体化 CTE・再帰 CTE を受理する。SQL-80・SQL-76・SQL-79 のポインタ。親 #3533）

- **原則**: 「`EXPLAIN X` は X が受理される場合に限る」。`EXPLAIN` と本体で別の判定を持たず、述語を共有する。基準（オラクル）は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。
- **D1（入口）**: `post_ddl_explain_dml_allowed` は `session` を取り、`UpdateFrom`・`DeleteUsing` は本体と同じ `dml_sources_wired`、`Merge` は本体と同じ `merge_source_wired`（`Table` は真、`Subquery` は `post_ddl_read_allowed`）で判定する。実表だけの `explain_dml_sources_are_tables` は撤去した。
- **D2（形ゲート）**: `view_read_shape_allowed` に `ExplainDml`・`ExplainAnalyzeDml` の `Dml`・`ExplainVerbose`（`SELECT` 系と `ExplainDml` だけ）の腕を足した。`MERGE` は元が表名で、対象と元のちょうど一方だけがビューの形を通す。`EXPLAIN` の CTE は「対象の判定」と「本体の最上位の読み取りの判定」の積にした。
- **D3（本体の CTE）**: ビューを入力にする再帰 CTE は DDL 済みの Tx の本体の `SELECT` も閉じていた（具体化 CTE は通っていた）。形ゲートの `BufferedView` の腕は、最上位のときだけ `post_ddl_top_level_read_allowed` へ寄せ、本体と `EXPLAIN` が同じ判定を共有する。`INSERT ... SELECT` の内側には開かない。
- **D4（多重防御）**: `merge_explain_outcome` の書き込み側の腕と `verbose_lines` の `Merge` の腕から、部分クエリ元・ビュー元・ビュー対象の多重防御を撤去した。束縛（`bind_merge_stmt_in_writer`）が本体と同じ規則で、両方ともビューの組・INSTEAD OF・部分クエリの内側の形を閉じる。入口と同じ述語による多重防御は残した。
- **D5・D6**: 読み取り元は write txn の経路だけ（確定済みカタログで解決する経路は足していない）。`EXPLAIN ANALYZE` の副作用は内側の DML へ `check_post_ddl_statement` を再適用する既存の経路を通り、トリガ・台帳・`mark_written` は本体と同じ。

### 受理範囲（autocommit・基準の世界と一致）

| 形 | 素・ANALYZE・FORMAT JSON・VERBOSE |
| -- | -------------------------------- |
| `UPDATE ... FROM`・`DELETE ... USING`（ビュー元。`RETURNING` つきを含む） | 受理 |
| `MERGE` のビュー元・ビュー対象・部分クエリ元 | 受理 |
| ビューを入力にする具体化 CTE・再帰 CTE | 受理 |
| `SELECT ... FROM <ビュー>` の VERBOSE | 受理（`sql4050_acceptance` を更新） |

### 注記の付け替え

| 形 | 受け皿 |
| -- | ------ |
| 部分クエリ元の内側がビュー（`MERGE ... USING (SELECT ... FROM vw)`） | #4333 で受理済み（本体・`EXPLAIN` とも） |
| matview を元にする結合 DML・`MERGE` | `tracked: #3534`（autocommit も同じ拒否） |
| 両方ともビューの `MERGE`、INSTEAD OF つきビューを対象にする `MERGE`、CTE を入力にするビューの JOIN（`42601`） | `intentional:` |
| `removed`・SCHEMA・guarded の Tx の `EXPLAIN` | #4335・#4338・#4345（変更なし。現状は `removed` の残形を #4335、SCHEMA 配下を #4338 で受理済み。改名の 3 形は意図的な拒否） |

### テスト

- engine: `sql4332_txn_explain_view_forms`（形・書き方・DDL・入口の全組の基準との一致、拡張クエリの Parse の前後、`output:` に新しい列、ANALYZE の副作用の `ROLLBACK`・`COMMIT`、トリガの発火、`SAVEPOINT` の積み直し、3 テナントと未確定のビュー・列の不可視、残る拒否の固定文言）。付け替えた既存テストは `sql3778`・`sql3971`・`sql3973`・`sql3976`・`sql4043`・`sql4044`・`sql4049`・`sql4050`。
- wire: `sql3778_txn_explain_merge` に、部分クエリ元の暗黙 Tx の確定と、ビュー元・ビュー対象・部分クエリ元の簡易・拡張の一致を足した。
- 未検証: PG17 の実機照合。

## #4333 の実装記録

SQL-80・SQL-63・TABLE-43 のポインタ。基準（オラクル）は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。

### 受理した形

| 形 | 入口 |
| -- | ---- |
| `MERGE ... USING (SELECT ... FROM <ビュー>)`（対象が実表のとき） | 本体・`EXPLAIN` 系（形ゲートと入口の述語を共有） |
| データ変更 CTE の主クエリがビューを読む形 | 簡易・拡張（Describe は write txn から導く） |
| INSTEAD OF つきビューへの `INSERT`・`UPDATE`・`DELETE`（`RETURNING` なし） | 簡易・拡張 |

- INSTEAD OF の行型の合成は共有 write txn のビュー定義とビュー読み取りの区間から導く。確定済みカタログで解決する経路は足していない。Describe と Execute は同時に開いた。
- INSTEAD OF つきビューの `RETURNING`・`USING OPERATION_ID` は autocommit と同じ固定文言の `0A000`（`tracked: #3534`）。

### 意図的な差・受理しない形

- ビュー対象と部分クエリ元の組は、`expanded` の印が文全体で 1 つのため区別できず、閉じたまま（`intentional:`）。
- `UPDATE ... FROM (SELECT ...)`・`DELETE ... USING (SELECT ...)` と列別名つき・matview の元は autocommit も拒否する（Tx 固有でないため #3534）。
- DROP VIEW の後、BEGIN の前に Parse した文の Describe(S) は `42P01`。古い計画で答えると BEGIN 前の確定済みカタログで答えることになるため受理しない。
- `removed` は #4335（受理済み。改名の 3 形は意図的な拒否）、`guarded` は #4346、SCHEMA 配下は #4338（受理済み）。空の SCHEMA の後のビュー書き込みは未着手。

### テスト

- engine: `sql4333_view_dml_forms`（データ変更 CTE の主クエリ、INSTEAD OF の発火とログ表）、`sql4332` の受理行列に `MERGE` の部分クエリ元を追加、`sql3974`・`sql3975` の INSTEAD OF を受理へ変更。
- wire: `sql3975_txn_view_write_extended` に INSTEAD OF の受理と `RETURNING` の拒否を追加。

## #4334 の実装記録（DDL 済みの Tx のビュー定義・本体側の残形の受理。SQL-80・TABLE-41・TABLE-43・TABLE-45 のポインタ。親 #3533）

オラクルは、同じ DDL を autocommit で先に確定させた世界の DDL なしの Tx。受理した形は結果・SQLSTATE・COMMIT 後の状態がオラクルと一致する。

### 受理した形

| 形 | 入口 | 変更 |
| --- | --- | --- |
| 本文・基底が matview の列別名つき・CHECK OPTION つき `CREATE VIEW` と `CREATE OR REPLACE VIEW` | 簡易・拡張・暗黙 Tx | matview の一律の門（`relations_read_a_matview_in_txn`）を外した。応答はオラクルと同じ（`42P01`・`42601`・`42701`・CHECK OPTION は `0A000`）。 |
| 表・ビューの作り直し（`recreated`）の後の列別名つき・CHECK OPTION つき `CREATE VIEW` と `CREATE OR REPLACE VIEW` | 簡易・拡張・暗黙 Tx | 述語を `view_definition_precheck_blocked`（`recreated` を除く）と `view_precheck_blocked`（`recreated` を含む。要素つき `CREATE SCHEMA` 専用）に分けた。 |
| トリガ本体が生きているビュー・同じ Tx で作ったビューを読む形（`SELECT`・集計・走査） | 簡易・拡張（`COPY ... FROM` の確定区間は `enter_for_copy_commit` が定義を読まない重ね見のため、従来どおり閉じたまま。固定文言の `0A000`。受け皿は #3533） | 本体の解析をビュー読み取りの区間（`with_view_reads`）で包み、`expanded` のとき本体専用の形ゲート（`check_body_view_read_shape`）を通す。 |

### 読み取り箇所の監査

- (A) 列別名の突合は `ViewWriteSnapshot::over(w)` で本文を分類し、matview の葉は解析時に束縛した定義の列だけを使う（`view_body_output_names`）。writer ゲート `describe_parsed_in_session_src` の `wired` は広げていない。CHECK OPTION の宣言検査は write txn から matview を引き、オラクルと同じ `not_auto_updatable_check_option()` を返す。
- (B) 列別名・循環・指紋・宣言検査・計画・作成先の再判定は write txn だけを読む。確定済みカタログの旧定義・旧 ACL は読まない。`recreate_is_wired` は既存どおり確定済みカタログの点照会で種類だけを判定する。
- (C) 本体のビュー定義は重ね見（write txn の差分）から引く。実行は既存の `execute_trigger_select` で、RLS・権限・走査上限を共有する。第 2 の実行器は作っていない。

### 本体の形ゲート

- 通す形: `Select`（`USING PLAN` なし）・`Aggregate`・`Scan`（最上位と同じ判定 `check_view_read_shape` を再利用）。ビュー書き込み（`ViewInsert`・`ViewUpdate`・`ViewDelete`）は #4228 の `check_trigger_view_write` に任せる。
- 閉じる形: それ以外（既定で閉じる網羅 `match`）。JOIN は既存の構文段で `42601`、集合演算・部分クエリつき DML はオラクルと同じか、固定文言の `0A000`（名前を含まない）。
- 開く Tx の条件は `body_view_writes` と同じ状態条件（`removed`・SCHEMA の DDL・SCHEMA 配下の DROP・guarded の後は閉じる）。重ね見に `body_view_reads` を足し、重ね見を張るすべての入口で決める（書き込み側は簡易クエリの入口だけ）。

### 受理しない形

- `INSERT ... SELECT` の内側のルーチン集合返却関数: DDL なしの Tx・DDL を確定させた世界・DDL 済みの Tx の 3 世界で同じ `42601`（trailing tokens）のため、Tx 固有の拒否ではない。`tracked: #3534` へ付け替えた（`sql4334_insert_select_routine_srf` が 3 世界の一致を固定）。
- 要素つき `CREATE SCHEMA` の作り直し後: 従来どおり固定文言の `0A000`（`sql4334_recreate_view` が固定）。
- `CREATE FUNCTION` の後の列別名つき `CREATE VIEW`・`CREATE OR REPLACE VIEW`: `tracked: #4350` へ付け替えた。
- DDL 済みの Tx の `DROP MATERIALIZED VIEW`・`REFRESH`（`CREATE SEQUENCE` の後）は既存の `0A000` のまま（本変更の範囲外）。

### 注記の付け替え

| テスト | 行き先 |
| --- | --- |
| `view_precheck_source_tests`・`sql3750` の `remaining_rejections_are_fixed_messages` | `tracked: #4350` |
| `sql3720` の本体・ルーチン・カーソル | `#4334` を外し、カーソルの受け皿 #4337 の注記と `intentional:` を残す（カーソルは #4337 で `intentional:` のみにした） |
| `sql3799` の `unsupported_forms_stay_rejected`・`other_tenants_routines_do_not_change_the_response` | `tracked: #3534` |
| `sql3772`・`sql3784`・`sql3826` の対象行 | 受理へ変更し注記を外す |

### テスト

- engine: `sql4334_matview_body`・`sql4334_recreate_view`・`sql4334_trigger_body_view_read`・`sql4334_insert_select_routine_srf`。既存の `sql3772`・`sql3784`・`sql3826` の対象行を受理へ更新。
- 変異確認: 述語に `ddl_recreated` を戻すと `sql4334_recreate_view` が、本体の形ゲートを常に閉じると `sql4334_trigger_body_view_read` が落ちる。
- PG17 実機照合は未実施（docker 未使用）。

### 追記

- #3769（開かない区間の「トリガ本体」）・#3826（残る拒否の matview 本文）・#3784（閉じたままの `view_precheck_blocked`）・#3772（比較対象と一致しない形）・#3799（ルーチン集合返却関数の受け皿）は #4334 で上のとおり受理または受け皿を付け替えた。

## #4336 の実装記録（DDL 済みの Tx の RENAME の後の CTAS と DROP CONSTRAINT の後のビュー読み取り。SQL-52・SQL-80 のポインタ。親 #3533）

> **現状（#4335 で改めた）**: 旧名への CTAS の後の非 DDL 文は受理する（「#4335 の実装記録」）。

### 受理した形

- 結線済みの `RENAME TO`・`RENAME COLUMN`・`ALTER SEQUENCE ... RENAME TO` の後の `CREATE TABLE ... AS`。作成先・内側・出力列は write txn 上の新しい名前で解決し、旧名・旧列はオラクル（DDL を先に確定させた世界）と同じ `42P01`・`42703`。
- `DROP CONSTRAINT` の後のビュー・matview の読み取りは #3769・#4184 の経路で受理済み（制約に依存した読み方をしない）。

### 変更

- `check_post_ddl_statement` の `CreateTableAs` の腕と、`execute_ctas_in_txn_inner` の多重防御から `ddl_renamed`・`ddl_column_renamed` の項を外した。読み取り箇所はすべて write txn か重ね見で、確定済みカタログの判定は増えない。
- `removed`（改名先が確定済み・元の名前への戻し）・`recreated`・guarded・関数 DDL・SCHEMA・V2 は閉じたまま。

### 閉じたままの形と受け皿

| 形 | 受け皿 |
| --- | --- |
| `removed` の後の CTAS・非 DDL 文 | #4335 で受理（改名の 3 形は意図的な拒否） |
| guarded（権限系）の後の CTAS | 受理済み（#4347） |
| SCHEMA の DDL の後の CTAS | 受理済み（#4339） |

### テスト

- engine: `sql4336_ctas_after_rename`・`sql4336_drop_constraint_view_reads`。`sql3860`・`sql3782`・`sql3783`・`sql3740` の対象行を受理または `tracked: #4335` へ更新。
- 束縛ロール `ra`（実在しない所有者）の CTAS は両世界とも `42601` になるため、CTAS の比較は未束縛の DDL セッションで行う。
- PG17 実機照合は未実施。

### 追記

- #3782・#3783・#3860・#3740 の「閉じたまま（受け皿 #3693）」の CTAS の行は #4336 で受理した。

## #4337 の実装記録

> **現状（#4335 で改めた）**: `removed` のカーソルが閉じるのは改名の 3 形と SCHEMA 配下の形だけ（「#4335 の実装記録」）。

- 関連: SQL-80・WIRE-15 のポインタ。親 #3533。DDL を積んだ Tx のカーソル（`DECLARE`・`FETCH`・`MOVE`・`CLOSE`）を受理する。
- 「結線しない形」「未対応の形」の「カーソル」は、表・ビュー・`dropped` 系の DDL の後は受理済み。guarded の種別の後は #3533（専用の受け皿は未起票。#4346 の記録を参照）、`removed` の後は改名の 3 形（意図的な拒否）と SCHEMA 配下の結線していない形（#3533）、SCHEMA の DDL の後は #3533、`WITH HOLD`・`CLOSE ALL` は #3534 のまま閉じる。

### 受理した形

| DDL の種類 | 宣言 | 取得・移動 |
| ---------- | ---- | ---------- |
| `CREATE TABLE`・`ADD COLUMN`・`DROP CONSTRAINT`・`DROP TABLE`・`DROP VIEW`・`CREATE VIEW` | `NO SCROLL`／`SCROLL`、表・ビュー・集計・JOIN・集合演算 | 前方・`ABSOLUTE`・後退（`SCROLL`）・`MOVE`・`CLOSE` |

### 読み取り箇所の監査

| 段 | 読み取り元 |
| -- | ---------- |
| 内側 SELECT の検証（`validate_declare_inner`） | write txn（`ViewWriteSnapshot::over(writer)`） |
| 内側の形ゲート（`check_post_ddl_cursor_inner`） | 最上位の読み取りと同じ判定（`post_ddl_top_level_read_allowed`） |
| 行の生成（`declare_cursor_source`） | write txn（RLS は呼び出し元の `ctx`） |
| `FETCH`／`MOVE` | 宣言時に確定した行（カタログを読まない） |

確定済みカタログで判定・解決する経路は足していない。

### 宣言の後に DDL が入る形（意図的な差）

- 実装は `DECLARE` の時点で行を確定するため、PG17 が DDL 側で返す `55006`（使用中の関係）の仕組みを持たない。
- 宣言時の Tx の版（`TxnCatalogView`）と、`FETCH`／`MOVE` 時の版が食い違う個体は、固定文言の `0A000` で拒否する（Tx は `Failed`。`COMMIT` は `ROLLBACK` になり、PG17 が `55006` で Tx を中断する形と最終状態が一致する）。
- PG17 が行を返す形（`DROP VIEW`・無関係な DDL・`RENAME`）は過剰拒否側の差になる。DDL 側で `55006` を返すことは対応しない（上記の理由）。
- `ROLLBACK TO` と何も変えない DDL は版を進めるため、宣言済みの個体は過剰拒否になる（fail-closed。専用の巻き戻し可能なカウンタは作らない）。DDL を積まない間は版が `None` 同士で、従来の挙動は変わらない。
- 不在の名前は版の照合より先に `34000`。held 登録簿の個体は、DDL 済みの Tx では再検査が確定済みの読み取り Tx を開くため `0A000` で閉じる。
- `scripts/pg17_compare/txn_ddl/cursor_after_ddl.scn` に形を置いた。本実装側の突合は未実施（実測は計画時の PG17.11 の結果）。

### 注記の付け替え

| テスト | 変更 |
| ------ | ---- |
| `sql3720` の `trigger_bodies_routines_and_cursors_never_read_the_dropped_view` | #4337 の注記を外し `intentional:` のみ。生きている表の宣言の受理・消えたビューの宣言の `42P01` を足した |
| `sql3740_drop_constraint_matrix` | 受理側（DROP の後の宣言）と拒否側（宣言の後の DROP。`intentional:`）に分けた |
| `sql3740_txn_after_drop_constraint` | 印の探針を「DDL を積む前に宣言したカーソル」に替え、`intentional:` にした |

テストは `sql4337_txn_cursor_after_ddl`（オラクル一致・拒否側・3 テナントと未確定 DDL の不可視）。

## #4340 の実装記録（表の DDL を積んだ Tx の `CREATE MATERIALIZED VIEW`。SQL-80・TABLE-42・SQL-31 のポインタ。親 #3533）

- **受理した形**: 表・列・索引・制約の DDL、改名（`RENAME TO`・`RENAME COLUMN`）、`ALTER COLUMN TYPE`、`DROP`（表・索引・ビュー・列）、同名の作り直し（`recreated`）、先行する CREATE（matview を葉にする本文を含む）の後の `CREATE MATERIALIZED VIEW`（`WITH [NO] DATA`・`IF NOT EXISTS`・列別名）。結果・SQLSTATE・COMMIT 後の各文脈の読み取りは、同じ DDL を autocommit で先に確定させた世界と一致する（`table_rls/sql4340_txn_matview_after_table_ddl.rs`）
- **判定順**: DDL 権限 → 作成先の検査 → 本文の静的検査 → SCHEMA 配下は `0A000` → 多重防御（閉じる印は `0A000`。writer 取得前）→ 実体化の認可（`42501`。writer・名前の判定より前）→ writer → 名前の存在確認（DDL 後は write txn 上で関係・索引・SEQUENCE を確認）→ DROP した名前の取り直しは `0A000` → 重ね見の区間の確認 → 本文の束縛（出力列・評価計画・照合順序。DDL 後は共有 write txn を読む `MatviewBinding::Writer`）→ DDL 後は本文の形のゲート（CTAS の内側と同じ述語）→ DDL の印 → 本体。形のゲートは束縛の後（`42P01`・`42703` をオラクルと同じ順で返す）
- **読み取り元**: 出力列・評価計画・名前の確認・照合順序の検査・実行者の文脈の評価のすべてが共有 write txn。確定済みカタログで判定・解決する経路は新設していない。世代を鍵にするキャッシュへ write txn の内容は載せない
- **境界**: 同期で評価するのは実行者の文脈だけで、他文脈の印は COMMIT の成功後にだけジョブへ積む（#3945 の設計のまま）。実行者が注入された全文脈を包含しない構成は、DDL の有無によらず固定の `42501`
- **閉じたまま**（`0A000`。受け皿 #3533）: 権限・ポリシー・ロール・トリガ・関数の DDL の後、`removed`（結線していない名前を消す DDL）の後、SCHEMA の DDL・SCHEMA 配下の関係の作成・削除の後、SCHEMA 配下の CREATE、同じ Tx で DROP した名前の取り直し、V2（ACL の照会を要する束縛ロール）、一時表の経路、DDL 後の REFRESH・DROP MATERIALIZED VIEW
- **拡張クエリ**: 版の刻印のある準備済み portal は簡易クエリと同じ許可リストを通る。版の刻印が無い生の解析結果は従来どおり閉じたまま。wire の結合テストは簡易クエリ（明示・暗黙 Tx）のみ固定し、拡張クエリの実機での確認は未実施
- **試験**: engine の `sql4340_txn_matview_after_table_ddl`（オラクル比較・拒否の固定・ROLLBACK／`ROLLBACK TO`・3 テナント×有無・期限切れ）と、`sql80_txn_matview_ddl`・`sql3552_txn_matview_interplay`・wire の `sql80_txn_matview_ddl` の対象行の更新。PG17 の実機照合は未実施
- **注記**: `tracked: #4340` を `crates/` から全て外し、閉じたままの行は `tracked: #3533` へ付け替えた

## #4342 の実装記録（guarded の許可リストと読み取り元の述語を種別の和を入力にした形へ整理。SQL-80・SQL-40・RLS-13・TABLE-45 のポインタ。親 #3533）

挙動・SQLSTATE・文言は変えない（リファクタのみ）。

- 単位: `GuardedUnit`（`SchemaUsage`・`AclCatalog`・`Policy`・`Trigger`）が、種別の集合・clean 要否・読み取り元・COPY の永続限定・拡張クエリ・簡易クエリの許可リストの能力を 1 か所の表で持つ。`Policy` だけ clean を要求しない（従来の非対称を保存）。
- clamp: `guarded_wired_unit` が「和がちょうど 1 つの単位に収まる」ときだけ単位を返す。単位をまたぐ混在は今日と同じく閉じたまま。混在の受理（#4345）はこの 1 か所だけを緩める。許可リストと読み取り元の述語が同じ判定を共有する。
- 関数の対応: `policy_marks_allow`・`acl_catalog_marks_allow_in`・`trigger_marks_allow_in` は `guarded_followers_allow` へ統合。`ddl_schema_usage_only`・`ddl_acl_catalog_only`・`ddl_trigger_only`・`ddl_acl_writer_wired` は名前を残した薄いラッパー。
- fail-closed: 新しい種別はどの単位の kinds にも入れない限り `None` で閉じる。
- テスト: 128 集合 × DDL 状態の参照モデル照合（旧式をそのまま書いた期待値）、名前付きの組、単位の kinds の互いに素、許可リスト・COPY・拡張クエリの開閉の総当たり。既存の結合テストは無変更。
- 対象外: 混在の受理は #4345。

## #4343 の実装記録

SQL-80・SQL-40 のポインタ。親 #3533。ACL の対象（束縛済みで所有者相当でない主体）の拡張クエリを、DDL 済みの Tx で受理する。

### 選択点

- 簡易クエリ・`COPY`・関数 EXECUTE の拒否集合: 従来どおり `txn_ddl::acl_source_for_wired_txn`（結線済みの形だけ write txn）。
- 拡張クエリ（Parse・Describe(S)・Bind・Execute 前の再検査・USAGE の再検査・同一性の照会）: `txn_ddl::acl_source_for_txn`。結線済みの形は `Writer`、それ以外の DDL 済みの Tx は `WriterGuarded`。
- 簡易クエリの選択を広げなかった理由: 広げると簡易クエリの既存の固定値（閉鎖が先の `0A000`）が動き、#4344（SQLSTATE をオラクルへそろえる）の範囲に入るため。拡張クエリの値は広げた結果オラクルと一致する側へ動いた。

### `WriterGuarded`（拒否専用の存在照合）

- 判定は write txn で行う。確定済みカタログに無く、解析が実在を確認した名前を文が直接参照していれば `42P01`（同じ Tx で作った表への意図的な拒否を保つ。committed の `ALTER DEFAULT PRIVILEGES` で付与済みでも同じ）。
- 確定済みカタログは存在の照合にだけ使い、受理には使わない（拒否を足す側にしか働かない）。`intentional: docs/design/explicit-transaction.md`。

### 受理・拒否

- 受理: 表・索引・列の DDL、Policy・Trigger 単位、AclCatalog・SchemaUsage 単位の後。結果・COMMIT 後の行はオラクルと一致。
- 反映: 同じ Tx の `GRANT`・`REVOKE`・メンバーシップの剥奪・作り直し・列の DROP は ACL の判定に反映される。
- 拒否のまま: 種別の混在は #4345、SCHEMA 配下の DROP・RENAME は #4338（受理済み）、DDL の後の `SET ROLE` は #4354、一時表の経路は #4341。主体に依らない固定文言の `0A000`。
- 段の変化: ACL の判定が Parse・Bind で先に走るため、権限の無い主体は閉鎖より先に `42501` になる形がある（`dropped` と関数 DDL の同居など）。DDL の前に Parse した文は、再解決が先に走り `0A000`（cached plan）か `42703`（文自身の列名）で拒否される。

### 監査表（読み取り元を変えた入口）

| 入口 | 主体 | 旧 | 新 | fail-closed の根拠 |
| ---- | ---- | -- | -- | ------------------ |
| Parse・Bind・Describe(S)・Execute 前の再検査 | ACL の対象 | 確定済み（`Latest`） | write txn（`Writer`／`WriterGuarded`） | 未結線の形は後続の閉鎖ゲートが主体に依らず効く。write txn が無い・`Failed` は従来経路 |
| USAGE の再検査 | ACL の対象 | 確定済み | write txn | 生存確認 → USAGE の順は不変 |
| 同一性の照会 | 束縛済みの全主体 | 確定済み | write txn | Bind と Execute の版の照合が先に効く |
| 簡易クエリ・COPY・関数 EXECUTE | ACL の対象 | 変更なし | 簡易・COPY は #4344 で変更。関数 EXECUTE は変更なし | #4344 の実装記録を参照 |
| `txn_ctas`・`txn_matview_ddl` の多重防御 | ACL の対象 | 拒否 | 変更なし | `require_ddl` を通らないため残す |

### 注記の処置

`tracked: #4343` の 19 行は 0 行にした。受理へ変えた行は注記を外し、閉じたままの行は #4338・#4345・#4354 へ付け替えた。

### 対象外

- #4344（同じ Tx の `REVOKE` の後の SQLSTATE をそろえる）、#4352・#4353・#4354（DDL の後の `SET ROLE`・`RESET ROLE`）、#4345（種別の混在）、#4341（一時表の経路）、#4338（SCHEMA 配下の DROP・RENAME。受理済み）。

## #4344 の実装記録

SQL-80・SQL-40 のポインタ。親 #3533。同じ Tx の `REVOKE`・メンバーシップの剥奪・所有者の変更の後、権限を失った主体の簡易クエリ・`COPY` の SQLSTATE を、DDL を確定させた世界（オラクル）の `42501` にそろえる。

### 選択点

- 簡易クエリ（`parse_tokens_gated`）と `COPY` の権限判定の読み取り元を `txn_ddl::acl_source_for_txn` へそろえた。結線済みの形は `Writer`、それ以外の DDL 済みの Tx は `WriterGuarded`、DDL を積んでいない Tx は従来どおり。
- `COPY`: 閉鎖ゲート（`check_post_ddl_copy`）が拒否する形でも、永続の宛先で ACL の対象の主体なら、write txn で権限だけを先に判定する。表に出すのは `42501` だけで、成功・他のエラーは捨てて固定文言の `0A000` を返す（閉じた形は受理に化けない）。
- 関数 EXECUTE の拒否集合は変更しない。結線していない形では閉鎖ゲートが先に効き、見える SQLSTATE が変わらない。

### 受理・拒否

- 剥奪・所有者の喪失・メンバーシップの剥奪で権限を失った主体は、結線していない DDL（表の列追加・作り直し・関数 DDL など）と同居しても、簡易クエリ・`COPY` ともオラクルと同じ `42501`。
- 同じ Tx の `GRANT`（権限を得る側）は、結線していない混在では write txn で通るため、従来の `42501` から閉鎖ゲートの `0A000` へ変わる（拒否同士の差。受理しない形は固定文言の `0A000`）。
- SCHEMA の USAGE の剥奪と結線していない表の DDL の混在は、簡易クエリの SCHEMA 解決が確定済みカタログを読むため `0A000` のまま（受け皿は #4345）。古い USAGE で受理には化けない。
- `sql3982` のトリガ本体の権限（`audit` への `REVOKE INSERT`）は評価時の判定のため `0A000` のまま。`tracked: #4345` へ付け替えた。

### 監査表

| 入口 | 主体 | 旧 | 新 | fail-closed の根拠 |
| ---- | ---- | -- | -- | ------------------ |
| 簡易クエリの ACL | ACL の対象 | 確定済み（結線していない形） | write txn（`WriterGuarded`） | 拒否を足す側にだけ働き、後続の閉鎖ゲートが主体に依らず効く。他テナントのキーは引かない |
| `COPY` の ACL（結線済みを含む） | ACL の対象 | 確定済み | write txn | 同上 |
| `COPY` の閉鎖時の事前判定 | ACL の対象 | なし | `42501` のみ表に出す | 成功は捨てて `0A000`。文言は固定で名前・存在を含まない |

### 注記の処置

Issue #4344 を受け皿にした注記 3 行を 0 行にした（2 行は受理側の `42501` に更新して注記を外し、`sql3982` の 1 行は #4345 へ付け替え）。

### 対象外

対象外は #4345（種別の混在・SCHEMA の USAGE の混在・トリガ本体の権限）、#4346・#4347（列挙外の形）、#4354（`SET ROLE`）、#4341（一時表）、#4338（SCHEMA 配下の DROP・RENAME。受理済み）。

## #4345 の実装記録（guarded の種別の混在と、表・SCHEMA の追加・dropped・改名の DDL との混在の受理。SQL-80・SQL-40・RLS-13・TABLE-45 のポインタ。親 #3533）

「#4155 の整理記録」の未対応の形と「#3713 のまとめ」の結線しない形のうち、種別の混在と表・SCHEMA の追加・`dropped`・改名との混在を受理に改めた（#4342 の clamp は `guarded_wiring` へ一般化し、#4343・#4344 が受け皿に挙げた混在もここで受理する）。

### 上限の規則

混在の Tx が受理するのは、(a) guarded 部の許可リスト（`schema_usage_only_allows` の列挙）が受理する形で、かつ (b) 非 guarded の DDL だけの Tx が今日受理する形に限る。

- `guarded_wiring()` は、印の和が結線単位（`SchemaUsage`・`AclCatalog`・`Policy`・`Trigger`）の和に収まり、かつ次のどれも積んでいないときだけ `Some` を返す: 関数 DDL・`removed`・SCHEMA の改名／削除／要素つき作成・SCHEMA 配下の作成／DROP・追加後の作成。それ以外は `None`（fail-closed。固定文言の `0A000`）。
- `Policy` だけの和は従来どおり、他の DDL を積んでいても結線する（回帰なし）。
- 能力の合成: `acl_reads_writer` と `copy_needs_classified_target` は「どれかの単位が真」、許可リストの本体は結線の有無だけで開く。`requires_clean` は廃止した。
- `ddl_schema_usage_only`・`ddl_acl_catalog_only`・`ddl_trigger_only` は clean な単独の単位のまま。SchemaUsage 単独の早期の受理は残した。

### 選択点の監査表

| 選択点 | 変更 |
| ------ | ---- |
| `guarded_marks_all_wired` | 「全種別が結線済み」（`SchemaUsage` を含む）。許可リストの開閉は `guarded_wiring` が決める |
| `check_post_ddl_statement`・`check_post_ddl_copy` | 合成した能力を使う。SchemaUsage の混在も同じ判定へ進む |
| `ddl_schema_added_only` | 「印が空、または `guarded_wiring` が `Some`」へ。空の SCHEMA の追加と guarded の混在で、解決器・`search_path`・COPY の宛先が write txn にそろう |
| `ddl_acl_writer_wired`（`schema_usage_writer`・`schema_added_path_src`・`copy_path_src`） | 混在でも write txn にそろえる |
| `acl_source_for_wired_txn` | clean な混在だけ `Writer`。関係の DDL を積んだ混在は `acl_source_for_txn` の `WriterGuarded`（同じ Tx で作った表への ACL の対象の `42P01` を保つ。`Writer` へ上げて消さない） |
| 関数 EXECUTE の拒否集合 | 関係の DDL を積んだ混在も `WriterGuarded` の write txn から引く |
| `renamed_acl_writer`・`insert_select_writer` | 述語の追従のみ（SchemaUsage の混在で確定済みへ落ちない） |
| `txn_ctas.rs`・`txn_matview_ddl.rs`・ビュー定義の precheck | `has_guarded_ddl`（和）のまま。CTAS は #4347 で `guarded_marks_open` へ置換。ビュー定義の precheck は閉じたまま |

### 検証

- `sql4345_guarded_mixtures`: 混在 13 組 × 読み取り・書き込み・EXPLAIN・COPY の全セルが、同じ DDL を autocommit で先に確定させた世界（オラクル）と結果・SQLSTATE・Tx の状態まで一致する（`42501` の観測を含む）。関数 DDL・SCHEMA の削除／改名との混在は、オラクルより拒否側にしか倒れない。未確定の DDL は他セッションから見えず、他テナントの有無で応答は変わらない。
- lib の参照モデル（印の全 128 集合 × DDL の状態）は、能力を単位の表を使わずに独立に求めて照合する。
- 拒否は固定文言の `0A000` で名前・テナント名・件数を含まない。PG17 の実機照合は未実施。

### 注記の処置

`tracked: #4345` の 46 行を仕分けた。受理に変わった行はオラクル一致のアサーションへ更新して注記を外し、閉じたままの行は受け皿へ付け替えた。

- 関数 DDL: #4350
- 結合 DML・`MERGE`・データ変更 CTE: #4346
- ビュー定義の precheck・SCHEMA 配下の作成との混在: #3533
- `SET ROLE`: #4354
- #4338・#4335 は従来の併記を維持

### 対象外

- 列挙外の形（結合 DML・`MERGE`・データ変更 CTE）: #4346。CTAS・SEQUENCE 関数・式の中の UDF 呼び出し: #4347
- 関数の DDL との混在: #4350。`removed` の残形: #4335（受理済み。改名の 3 形は意図的な拒否）。SCHEMA 配下の DROP・RENAME: #4338（受理済み）。一時表の経路: #4341。DDL の後の `SET ROLE`: #4354
- 混在での SCHEMA 配下の作成・追加後の作成（`schema_relations_created` 等）: 読み取り元を write txn にそろえる監査が済んでいないため `None` に残した（受け皿は #3533）

## #4346 の実装記録（guarded の種別の Tx の結合 DML・`MERGE`・データ変更 CTE）

結線済みの guarded の Tx で、結合 DML（`UPDATE ... FROM`・`DELETE ... USING`）・`MERGE`・データ変更 CTE とそれらの `EXPLAIN` 系を受理した（SQL-80・SQL-40・RLS-13・TABLE-45）。

### 受理の規則

- 許可リスト `schema_usage_only_allows` が、`GuardedWiring::is_open()` のときだけ新しい形を通す。`Policy` だけの和で `is_open()` が偽の状態（関数 DDL・`removed`・SCHEMA の改名／削除／要素つき作成・SCHEMA 配下の作成との同居）は、従来どおり固定文言の `0A000`
- 形の述語は本体の腕と共有する。結合 DML・`MERGE` は `joined_dml_shape_allowed`、データ変更 CTE は `schema_added_write_form_allowed`、`EXPLAIN` は `explain_allowed_after_ddl`。許可リストが本体より広がらない
- 一時表の経路（`temp_routed`）は許可リストの先頭で閉じたまま
- 新しい `ParsedSql` の変種は網羅 match の既定で偽（fail-closed）

### 読み取り元の監査

束縛・元の走査・ポリシー・ACL・トリガは、すでに `has_ddl` 系の述語で write txn を選ぶ（#3718・#3735・#3736・#3967・#4343・#4345 で結線済み）。確定済みカタログで判定する経路は足していない。ACL の読み取り元はテストのオラクル一致（`REVOKE` の後の `42501` を含む）で確かめた。

### 判定順の変化

`REVOKE` の後の結合 DML は、従来の固定文言の `0A000` から、オラクルと同じ `42501` へ変わる。

### テスト

- `sql4346_oracle`: 結合 DML・`MERGE`・データ変更 CTE・EXPLAIN 系の 14 シナリオを、`sql4345_guarded_mixtures` の受理する混在と単位ごとの代表の状態で、同じ DDL を autocommit で先に確定させたオラクルと突き合わせる。閉じる混在（関数 DDL・`removed`・SCHEMA の改名／削除）は名前を含まない固定文言。他テナントの有無と未確定の DDL の可視性も固定する
- 既存の「閉じたまま」のテストのうち、guarded の行は受理側（`sql4050_rejections`・wire の `sql4040`）か、まだ閉じる状態（名前を消す DDL との同居）へ付け替えた

### 対象外

- guarded の Tx のカーソル: #3533（専用の受け皿は未起票。#4337 は close 済みで受け皿にならない）
- CTAS・SEQUENCE 関数・式の中の UDF 呼び出し: #4347 で受理済み。関数 DDL との同居: #4350。`removed` の残形: #4335（受理済み。改名の 3 形は意図的な拒否）。一時表の経路: #4341
- COPY は既存の結線（#4154・#4345）のまま。ゲートの変更なし

## #4347 の実装記録（guarded の種別の Tx の CTAS・SEQUENCE 関数・式の中の UDF 呼び出し。SQL-80・SQL-40・SQL-52・SQL-63・RLS-13・TABLE-45 のポインタ）

結線済みの guarded の Tx で、CTAS・`setval`／`lastval`・`nextval`／`currval`（FROM なしの定数 SELECT と、投影に採番を持つ単一表の走査）を受理した。宣言的 UDF の式は従来から読み取りの許可形として通り、関数 EXECUTE の拒否集合は write txn から引く。

### 受理の規則

- 許可リスト `schema_usage_only_allows` に 4 本の腕を足した（CTAS・`SequenceFunction`・採番だけの `ConstSelect`・採番つき `Scan`）。条件は `GuardedWiring::is_open()` と、本体の腕と共有する状態述語（`post_ddl_ctas_state_allowed`・`post_ddl_sequence_state_allowed`）。許可リストが本体より広がらず、`ddl_schema_usage_only` の早期 `Ok` でも状態条件を飛ばさない
- ルーチンを呼ぶ `ConstSelect`（最上位の `SELECT f()` の `LANGUAGE sql|plpgsql`）は従来どおり固定文言の `0A000` で閉じる（意図的な拒否。DDL 済みの Tx でルーチン本体を評価しない決定。#3729・#3854）
- CTAS 入口の多重防御は `has_guarded_ddl` から `guarded_marks_open`（印が無い、または全種別が結線済みで `is_open`）へ置き換えた。許可リストと同じ判定
- ACL で判定される主体（運用者権限が無い、または `SET ROLE` 後）の CTAS は、DDL 権限の検査（`42501`）が先に拒否し、DDL 済みの Tx の V2（`extended_after_ddl_needs_acl`。固定文言の `0A000`）へは届かない（オラクルも `42501`）。V2 は多重防御として残した。内側の SELECT・作成先の事前検査を write txn にそろえた監査が無いため、V2 を外さない
- 関数 EXECUTE の拒否集合: 結線済み（`guarded_wiring` が `Some`）の Tx は `Latest` へ落とさず `acl_source_for_txn` で引く。`Policy`・`Trigger` だけの Tx は ACL を変えないため結果は変わらず（変異で赤くならない防御）

### 読み取り元の監査

| 読み取り点 | 読み取り元 | 根拠 |
| --- | --- | --- |
| 解決器・`search_path`・SCHEMA の USAGE | write txn（`ddl_acl_writer_wired`） | #4343・#4345 |
| 表 ACL・既定権限 | write txn | 同上。`REVOKE`・`ALTER DEFAULT PRIVILEGES` の後の応答をオラクルと突き合わせた |
| SEQUENCE の USAGE・SELECT・UPDATE | write txn | `catalog::sequence::*_in_txn(write_txn)`。`GRANT`／`REVOKE` の組をオラクルと突き合わせた |
| 関数 EXECUTE | write txn | `execute_parsed_in_txn_inner` の `function_acl_src` |
| ポリシー | write txn | #4150 |
| 作成先の事前検査（CTAS） | `schema_added_writer`（guarded では `None`）。SCHEMA 配下は取得後に `recheck_schema_creation_in_write_txn` が write txn で判定 | `CREATE TABLE` の腕と同じ。実測でずれは見つからなかった |
| 名前の存在確認・内側の検証 | write txn・重ね見の区間 | `txn_ctas.rs` |

### 判定順の変化

`REVOKE` の後の CTAS・採番は、従来の固定文言の `0A000` から、オラクルと同じ `42501` へ変わる。SCHEMA 配下に CTAS で作った後の後続文は、`CREATE TABLE s.x` と同じく固定文言の `0A000`（`is_open` が偽。受け皿は #4355）。`schema_added` を積んだ Tx の採番つき `Scan`・拡張クエリの採番は、guarded に依らない従来の SCHEMA の文言のまま。改名の結線（`Writer`）の Tx で、同じ Tx で別ロールが作った表を `rb` が読むと `42P01` ではなく `42501` になる（どちらも拒否で、`CREATE TABLE` の後の読み取りと同じ）。

### テスト

- `sql4347_oracle`: 受理する混在 13 組と単位ごとの代表・SEQUENCE／関数の権限の DDL の状態で、CTAS・採番・UDF の形をオラクルと突き合わせる。COMMIT 後の状態、拡張クエリ、`SAVEPOINT`／`ROLLBACK TO`、閉じる混在（関数 DDL・`removed`・SCHEMA の改名／削除・`Policy` だけで `is_open` が偽の状態）の固定文言、3 テナントと他セッションからの不可視を固定する
- 既存の固定: CTAS を受理側へ更新（`sql3934_schema_followups`・`sql4039_closed`・`sql4040_closed`・`sql4150`・`sql4151`・`sql4153`）、`sql4280` の guarded の採番つき走査を受理へ、`function_execute_follows_the_write_txn` の弱い選言を厳密化
- 変異確認: 腕から `open` を外すと `closed_states_*`（`Policy` だけで `is_open` が偽の状態）が赤になる。`txn_ctas.rs` の `guarded_marks_open` と早期 `Ok` の経路は、前段の許可リストが先に閉じるか、`ddl_schema_usage_only` が関係の DDL を積まない状態に限られるため、結合テストでは赤くならない（変異は実行していない）。述語は lib の `ctas_and_sequence_state_predicates_follow_the_marks` で固定したが、許可リストが本体の腕より広がらないことの網羅した単体テストは無い（腕が述語を共有する構造で担保）。関数 EXECUTE の読み取り元を `Latest` へ戻しても結果は変わらない（上記）

### 対象外

- 最上位のルーチン呼び出しと `DO`: 意図的な拒否（#3729・#3854）
- 関数 DDL の後の UDF 呼び出し: #4350。SCHEMA の DDL の後の CTAS: #4339 で受理（guarded との併用は対象外）。SCHEMA 配下の作成の後の後続文: #4355
- guarded の Tx のカーソル: #3533（専用の Issue は未起票）
- 改名の結線（`Writer`）の Tx で、同じ Tx で別ロールが作った表を読むと `42P01` でなく `42501` になる差（`CREATE TABLE` でも同じ既存の差）: 受け皿の Issue は未起票
- 一時表の経路: #4341。`removed` の残形: #4335（受理済み。改名の 3 形は意図的な拒否）。DDL の後の `SET ROLE`: #4354
- PG17 の実機照合は未実施

## #4348 の設計記録（Tx 対応の UDF refresh。SQL-80・SQL-66・SQL-40・TASK-349 のポインタ。親 #3533 の F3）

設計だけを記録する。コード・テストは変えない。実装は engine が #4350、wire-server が #4351。`Function` の印は #4350 まで未結線のまま（固定文言の `0A000`）。（改訂: engine は #4350 で実装済み。「#4350 の実装記録」参照）

### 現状と fail-open の経路

- 関数の解決はセッションの `UdfRegistry` を読む。wire-server は Query・Parse の前に `EngineCore::refresh_session_udfs` を呼び、`udf_load::refresh` が `storage.function_generation(tenant)` と `registry.catalog_generation()` の差を見て、**確定済みカタログ**から読み直す。
- Tx 内の `CREATE`／`DROP FUNCTION` は共有 write txn へ書き、`session.udfs_mut()` を直接変える。このときレジストリは実在の世代 g0 を持ったまま残る。世代は COMMIT 成功の後に `function_scopes` の分だけ進む。
- fail-open の経路:
  1. 他セッションの関数 DDL が commit して permit を解放する。
  2. 本 Tx が writer を取得し、`DROP FUNCTION f` を実行する。
  3. 他セッションの世代の更新（bump）が遅れて入る。
  4. 本 Tx の次のメッセージの refresh が世代の差を見て確定済みカタログから読み直し、f が復活して同じ Tx で作った関数が消える。
- 根本原因は 2 点。(1) Tx 中の再ロード元が確定済みカタログであること。(2) write txn の内容を反映したレジストリが実在の世代を持ち続けること（世代キャッシュに未確定の定義を載せない V4 の趣旨に反する）。
- 付随する欠落: Tx 内の `DROP SCHEMA ... CASCADE` は配下の関数行を消す（`functions_touched`）がレジストリを更新しない。`DROP FUNCTION ... CASCADE` は依存トリガを消すが `Trigger` の印が立たない。`CREATE FUNCTION` は `mark_ddl_started` を呼ばず `view_epoch` が進まないため、準備済み文の版の照合（`TxnCatalogView`）にかからない。

### D1: Tx 対応モードと読み取り元

- モードに入る条件は `SessionTransaction::has_function_ddl()`（`function_scopes` が非空）。関数行を共有 write txn へ書く経路はすべて `mark_function_written` を通る。監査対象は `txn_security_ddl.rs` の `CREATE [OR REPLACE] FUNCTION` と `DROP FUNCTION`、`txn_ddl_objects.rs` の `DROP SCHEMA ... CASCADE`、暗黙 Tx（#2882）の同じ入口。新しい書き込み経路は必ず `mark_function_written` を通す（規則）。
- `function_scopes` は `ROLLBACK TO` で戻らない。取り消した後もモードは残るが安全側である。writer を保持している間、write txn の関数行は確定済みカタログと同一になるため。

| Tx の状態 | 再ロード元 |
| --- | --- |
| `Active` かつ `has_function_ddl` | write txn（`catalog::function::list_functions_in_source(write_txn, tenant)`） |
| `Active`（関数 DDL なし） | 従来の確定済みカタログ |
| `Failed`・`FailedRecoverable` | 何も読まない（後続文は `25P02`。`ROLLBACK`／`ROLLBACK TO` が複製で戻す） |
| `Idle` | 従来の確定済みカタログ |

- 関数 DDL の本体の直後に、engine が write txn からカタログ由来の登録を入れ直す（4 つの経路すべて。`DROP SCHEMA ... CASCADE` の欠落もこれで解消する）。セッション内由来・WASM UDF は従来どおり残す（`remove_catalog_entries` の規則）。毎文の再ロードはしない（Tx 対応モードの毎文の `refresh_session_udfs_in_txn` は、出所が `Txn` なら何もせず、`Committed`・`Stale` のときだけ write txn から 1 回再ロードして出所を `Txn` にする。世代は見ない）。件数は `MAX_FUNCTIONS` で抑えられる。
- 関数本体は既存の許可リストパーサーで再パースする規則を変えない（write txn から読む場合も同じ検証）。

### D2: 世代の扱い（束縛の出所）

- `UdfRegistry` の束縛を「scope ＋ 出所」にする。出所は `Committed { generation }`・`Txn`・`Stale` の 3 つ。`Txn` は実在の世代を持たない。
- 確定済み側の refresh（従来の `udf_load::refresh`）は、出所が `Txn` の間は何もしない（確定済みカタログも世代も読まない）。
- 再ロードを省く世代照合の fast path は確定済み側の refresh で `Committed` のときだけ成り立つ。Tx 対応モード（`_in_txn`）では世代を見ず、出所が `Txn` なら skip、`Committed`・`Stale` なら write txn から再ロードする。`ROLLBACK TO` で出所が `Committed` へ戻った後も、モードが残る間は次の `_in_txn` が write txn から再ロードする（write txn も同じ時点へ戻っているので結果は確定済みと一致し、安全側）。前例は `load_from_snapshot` の `STALE_GENERATION`。`PartialEq` は出所を含めて比較する。
- 世代は「読み直す合図」にすぎず、読み直す元を決めるのは Tx の状態である。

### D3: engine と wire-server の分担

- #4350（engine）: 出所の型、関数 DDL の後の write txn からの入れ直し、単一の選択点の新しい公開入口 `EngineCore::refresh_session_udfs_in_txn(ctx, session, txn)`（D1 の表をここ 1 か所に置く）、既存の `refresh_session_udfs` を出所が `Txn` の間は何もしないようにすること、COMMIT の後の出所の切り替え（D4）、`Function` の結線（D6・D7）。
- #4351（wire-server）: `handshake.rs` の Query・Parse の前の呼び出しを `_in_txn` に替える（`dump_restore.rs` は Tx を持たないので従来の入口のまま）。並行シナリオの wire の結合テスト。
- 中間状態の安全性: #4350 だけがマージされた時点でも、wire の従来の呼び出しは出所が `Txn` なら何もしない。確定済みカタログを読む窓は開かない。

### D4: Tx の終了と巻き戻し

- COMMIT の成功（`commit`・`commit_implicit`）: commit の後に出所を `Stale` にする。次の refresh は確定済みカタログ（自分の変更を含む）から読み直す。bump との前後に依存しない。
- COMMIT の失敗・`ROLLBACK`・暗黙 Tx の abort: 既存の `session_at_begin` の複製へ戻す。この複製は Tx に入る前に取ったもので、出所が `Txn` になることはない。世代が動いていれば次の refresh が読み直す。
- `ROLLBACK TO`: savepoint 時点の `SessionState` の複製（`savepoints.session_at`）へ戻す。write txn も同じ時点へ戻るので、レジストリと write txn の見え方は一致し、この復元に再ロードは要らない。
- 接続断: セッションごと捨てる。

### D5: Tx 内のロード失敗

- write txn からの入れ直しに失敗した文は、固定文言の `XX000`（`could not load function catalog`）にする。Tx は失敗状態にする（`ROLLBACK TO` で復帰できる）。レジストリはカタログ由来を全部消し、出所は `Txn` のままにする。確定済みカタログへは落ちない。
- `function_acl_scope_union` は `catalog_entry_count() == 0` で判定を省く。失敗状態では後続文が `25P02` で拒否されるので、この省略は効かない。

### D6: 読み手の棚卸し

| 読み手 | 方針 |
| --- | --- |
| 簡易・拡張の関数解決（レジストリ） | write txn から入れ直したレジストリを読む |
| 準備済み文・portal（Parse の後の関数 DDL） | `TxnCatalogView` に関数の版を足し、`CREATE [OR REPLACE] FUNCTION`・`DROP FUNCTION`・関数行を消す CASCADE・`ROLLBACK TO` で進める。食い違いは既存の再 Parse、照合できなければ固定文言の `0A000`。古い本体で実行しない |
| トリガの発火 | #3737 のとおり、発火元の write txn から `get_function_in_txn` で引く（変更なし） |
| 関数 EXECUTE の拒否集合 | `Function` 単位は ACL の読み取り元を write txn にする（DROP で消えた ACL 行・新しい関数の既定権限を読む） |
| 最上位のルーチン呼び出し（`LANGUAGE sql`・`plpgsql`） | 既存の意図的な拒否（#3729・#3854）を保つ |
| 世代を鍵にするキャッシュ | write txn から読んだ定義を載せない（V4）。出所 `Txn` のレジストリもこの規則に入る |

### D7: `DROP FUNCTION ... CASCADE` と Trigger の印

- CASCADE が指定され削除が起きた（`skipped` でない）とき、`Function` と同時に `Trigger` の印も立てる。実際にトリガが消えたかは問わない。過剰側に倒しても、トリガの読み手が write txn に寄るだけで受理は広がらない。
- no-op（`IF EXISTS` の skip）: 両方の印を立てる前に取った 1 つの `DdlMarkSnapshot` でまとめて巻き戻す。`ROLLBACK TO` は `ddl_guarded` の水位で両方が一緒に戻る。
- 結線（#4350 の範囲）: `GuardedUnit` に `Function` を足し、`guarded_wiring` から「関数 DDL」を除外条件として外して、`{Function, Trigger}` の和が結線単位の和に収まるようにする。`DROP SCHEMA` の除外は残す（#4345 の規則を保つ）。

### fail-open が起きない根拠

1. Tx 対応モードの間、再ロード元は write txn だけで、確定済みカタログも世代も読まない（D1・D2）。他セッションの commit と世代の bump の順序がどうであっても再ロードの結果は変わらない。
2. writer は単一で、write txn の見え方は「取得時点の確定済み状態 ＋ 自分の変更」で固定される。取得前に commit された他セッションの関数は見え、取得後は誰も commit できない。
3. 出所 `Txn` は実在の世代を持たないので、Tx の後の fast path が未確定の定義を保持し続けることはない（D2・D4）。
4. テナント境界: 再ロードの scope は認証済みの `tenant_id` だけで（`udf_load` の束縛検査は既存のまま）、write txn の読み取りも同じ scope キーに限る。`XX000`・`0A000`・`42883` は固定文言で、テナント名・関数名・存在・件数を含めない。
5. ロード失敗は確定済みカタログへ落ちず、失敗状態になる（D5。fail-closed）。

### テストの観点（#4350・#4351 が書く）

- lib（順序を決定的に作る層）: `BEGIN` → `DROP FUNCTION f` → `Storage::bump_function_generation(tenant)` を直接呼んで遅れた bump を再現 → 従来の入口と `_in_txn` の両方で refresh → f がレジストリに無く、呼び出しは `42883`。`CREATE` した g が残る。変異: Tx 対応モードの再ロード元を確定済みカタログへ戻すと赤になることを確認する。
- engine 結合（`tests/sql_t40_up` に束ねる）: autocommit で先に確定させた世界との一致（結果・SQLSTATE・COMMIT 後の状態）。`ROLLBACK`・`ROLLBACK TO` で、消した関数が戻り作った関数が消える。`DROP SCHEMA ... CASCADE` の後の解決。準備済み文が関数 DDL をまたぐ場合。CASCADE で消えたトリガが発火しない。
- 3 テナント（alice・bob・carol。他テナントが同名の関数を持つ世界と持たない世界）: 応答・Tx の状態が他テナントの有無で変わらない。未確定の関数が他テナント・同じテナントの他セッションから見えない。
- wire（#4351。ポート 0・一意な一時ディレクトリ）: 他セッションの関数 DDL の commit が Tx の途中（writer 取得の前）に入るシナリオで、削除した関数が復活しない。簡易・拡張の両方で確かめる。
- 既存の固定テスト（`sql3737_function_replace.rs`・`sql3737_boundary_texts.rs`）の拒否の固定は、#4350 で受理側へ移すか付け替える（書式は `rejection-pin-annotation.md` の D2）。

### 対象外

- 実装: #4350（engine）、#4351（wire-server）。
- autocommit の既存の窓: commit から bump までの間に、他セッションが古いレジストリで直前に消えた関数を呼べる。Tx の設計とは独立した既存の挙動で、受け皿の Issue は未起票（要承認）。
- 他セッションの DROP の後に準備済み文が陳腐化する件: `udf-catalog.md` の申し送りに記録済みの既存の未対応。
- 複製適用の世代（`REPLICA_FUNCTION_EPOCH_KEY`）: 複製側では明示 Tx の DDL が無いので変更しない。

## #4350 の実装記録（Tx 対応の UDF refresh と Function の結線。SQL-80・SQL-66・SQL-40 のポインタ。#4348 の設計の engine 側）

「#4348 の設計記録」の D1〜D7 を engine に実装した。wire-server の呼び出しの切り替えは #4351。

### 実装

- 出所: `UdfRegistry` の束縛を `CatalogBinding { Committed { generation }, Txn, Stale }` にした（`STALE_GENERATION` は `Stale` に吸収）。確定済み側の `udf_load::refresh` は `Txn` の間は何も読まない。
- 入れ直し: `udf_load::reload_from_txn(write_txn, tenant, registry)`。scope 不一致・読み取り失敗はカタログ由来を全部消して固定文言の `XX000`。未ロード（scope 未束縛）のセッションは何もしない。登録を阻む非カタログ登録（`blocked_by_local`）があっても出所は `Txn` のまま（`Txn` の間は世代を見ないため再試行の印は不要で、次の関数 DDL か COMMIT の後の `Stale` で読み直す）。
- 選択点: `EngineCore::refresh_session_udfs_in_txn`（D1 の表）。関数行を書く 4 経路（`CREATE [OR REPLACE] FUNCTION`・`DROP FUNCTION`・`DROP SCHEMA ... CASCADE`・暗黙 Tx の同じ入口）は `mark_function_written` の直後に `reload_udfs_after_function_written` を呼ぶ。
- 終了: `commit_active` が commit・世代の bump の後に、出所が `Txn` なら `Stale` にする。`ROLLBACK`・commit 失敗・暗黙 Tx の abort・`ROLLBACK TO` は既存の複製の復元（出所 `Txn` を含まない）で足りる。
- 結線: `GuardedUnit::Function`（`acl_reads_writer = false`・`copy_needs_classified_target = true`）。`DROP FUNCTION ... CASCADE` は `Trigger` の印も立てる（巻き戻しは最初の印の snapshot 1 つ）。関数 EXECUTE の拒否集合は、関数 DDL を積んだ Tx では write txn から引く（`Latest` へ落とさない）。
- 外したゲート: `ddl_guarded_mixable` と `ddl_removed` の関数 DDL の条件、`acl_writer_marks_with_function_ddl`（#4208 系の 3 か所）、`renamed_acl_writer` の関数 DDL の除外、`view_definition_precheck_blocked` の関数 DDL。#4208 系は関数 DDL × `DROP COLUMN`・`RENAME`・作り直しの組をオラクル（DDL を先に確定させた世界）と照合して一致を確認した（`sql3784_fnmix`・`sql4208`・`sql4345`〜`sql4347`）。

### 設計からの差分

- ロード失敗の Tx は復帰不可の失敗状態（`ROLLBACK` のみ）にした（`XX000` は既存の `fail_for` が復帰不可に倒す。設計の「`ROLLBACK TO` で復帰」より厳しい側）。
- 準備済み文の版は `mark_function_written` が `view_epoch` を進めるだけにした。`catalog_view()` は `ddl.started` のままで、関数 DDL だけの Tx の準備済み文・カーソルの扱いは変えない（`is_some()` を `has_ddl()` の代わりに使う読み手があり、関数 DDL だけの Tx で受理している形を閉じないため）。関数 DDL だけの Tx で Parse の後に関数が変わる形は従来どおり。

### 残る拒否と分類

- 表・索引などの DDL の後の `CREATE [OR REPLACE] FUNCTION`: 意図的な拒否（`0A000`）。理由: 定義時の検証が確定済みカタログを読む（標準形の本体の関係の名前解決と件数の事前検査）ため、fail-closed に閉じる。受け皿は無い。
- SCHEMA 配下の関数キーの未修飾名の解決（`reject_schema_keys_after_shape_change`）: #4031 の整理記録の意図的な拒否のまま。
- 実体化ビュー（`txn_matview_ddl.rs`）の `has_function_ddl` の拒否: 本体の束縛の監査が済んでいないため閉じたまま（fail-closed）。受け皿: #3533。
- 置換済みのビューの 2 回目の置換: 未対応。受け皿: #3533。
- 和を見る読み手の監査: `Function` 単位を足したため、`GUARDED_UNITS`・`WIRED_GUARDED_KINDS`・参照モデル（`transaction.rs`・`txn_ddl.rs` の単体テスト）を同じ変更で見直した。`Function` 単位の COPY は永続の宛先に限る（`Trigger` と同じ）。
- 拡張クエリの Bind・Execute の入口の一部は `function_acl_scope`（確定済みの ACL）を使う。関数 DDL を積んだ Tx がこの入口を通る形は #4351 の wire の経路の確認に回す。

### テスト

- lib: `core/udf_txn_refresh_tests.rs`（遅れた bump・ROLLBACK・COMMIT・読み取り失敗の `XX000`・scope 不一致）、`transaction.rs`・`txn_ddl.rs` の結線の参照モデル。
- 結合: `sql4350_udf_txn_refresh.rs`（オラクルとの一致・ROLLBACK／COMMIT・3 テナント・CASCADE のトリガ）。固定テストの注記は `tracked: #4350` を 0 件にした。

## #4351 の実装記録（wire-server の Tx 対応の UDF refresh。SQL-80・SQL-66・SQL-40・TASK-349 のポインタ。#4348 の設計の wire 側）

「#4348 の設計記録」D3 の wire 側を実装した。engine は「#4350 の実装記録」。

### 変更

- Query: 実行前の refresh を `refresh_session_udfs_in_txn` に替えた。失敗したら本文を実行せず、固定文言の `XX000` と、復帰不可の失敗状態（`'E'`）の `ReadyForQuery` を返す（`simple_query::respond_refresh_failure`）。
- Parse: refresh を `handle_parse` の中へ移し、フレームを読み切った後に行う。失敗は既存の `respond_error_and_await_sync` で同期回復へ入る（`XX000` は内部エラー印も立つため、`post_auth_loop` が Tx を復帰不可の `Failed` へ倒す）。
- 従来の入口 `refresh_session_udfs` は `dump_restore.rs` の 2 か所だけに残る（Tx を持たないため）。
- 選択点は engine の 1 か所に揃った。D3 により、従来の入口でも出所が `Txn` の間は何もしないため、本変更だけでは挙動の差は出ない。差が出るのは、将来 engine の分岐が変わったときで、固定テストがそれを検出する。

### 拡張クエリの関数 ACL の確認（#4350 から引き継ぎ）

- 確定済みの `function_acl_scope`（Latest）を呼ぶのは、自動コミットのセッション入口（`execute_parsed_in_session_inner`）と HTTP 用の `execute_bound_*_in_session`・`explain_bound_plan_in_session` だけ。
- `temp_route.rs` の `describe_*`・`bind_refreshed_in_txn_at`・`recheck_prepared_read_privileges_in_txn_at` は呼ばない。wire の Tx の経路は Latest に落ちない。engine の修正が要る経路は見つからなかった。

### テスト

- 結合: `wire_sql4351_txn_udf_refresh.rs`（他セッションの commit が Tx の途中に入る並行・複数文・拡張クエリ・`ROLLBACK`／`ROLLBACK TO`／`COMMIT` の後・3 テナントの応答の一致）。
- 変異の確認: engine の Tx 対応の分岐を外して確定済みカタログを読ませると、5 件中 4 件が赤になる（残る 1 件は同一 Query 内の DROP で、確定済みの読み直しの影響を受けない）。

### 対象外

- なし。

## #4352 の設計案（DDL の後の `SET ROLE`・`RESET ROLE`。SQL-80・SQL-39・SQL-40 のポインタ。親 #3533 の F3）

設計案と PostgreSQL 17 の実測だけを記録する。コード・テスト・`tracked:` の注記は変えない。受理か意図的な拒否かの決定は #4353、結線または拒否の固定は #4354。本節はどちらにも決めない。

### 現状と閉じている箇所

- 明示 Tx で DDL（表・ロール・メンバーシップの `GRANT`/`REVOKE` など）を積んだ後の `SET ROLE`・`RESET ROLE` は、簡易クエリで固定文言の `0A000` になり Tx は `Failed`（後続は `25P02`）。表だけの DDL の後も、guarded の DDL の後も同じ。`sql4154_acl_catalog_followers` の `set_role_stays_closed_after_role_and_owner_ddl` が `REVOKE`・`ALTER TABLE ... OWNER TO`・`CREATE ROLE` の後で `SET ROLE grp`・`RESET ROLE` の両方を固定し、応答にロール名を含まないことも確かめている。
- 閉じる分岐は `core/txn_ddl.rs` の `check_post_ddl_statement`。`ParsedSql::SetRole` の専用の腕は無く、許可リスト（`schema_changed`・未結線の guarded・`guarded_followers_allow`・`ddl_control_or_session_allowed`）のどれにも入らず、最後の `_ => false` に落ちる。拡張クエリの入口（`check_post_ddl_describe`・`check_extended_execute_after_ddl`）も同じ許可を通る。
- DDL の前に流した `SET ROLE` は `has_ddl` が偽なので通る（`sql3724` の自分で積む形の前提）。
- 閉じている理由は、`execute_set_role`（`sql/role_ddl.rs`）が名前の解決と認可を `storage.resolve_settable_role` で行い、これが**確定済みカタログ**を読むこと。同じ Tx の `GRANT`/`REVOKE`/`CREATE ROLE`/`DROP ROLE` が見えない。剥奪の後に古いメンバーシップで切り替える fail-open と、付与したのに切り替えられない過剰拒否の両方がありうる。`RESET ROLE` は `reset_current_role()` だけでカタログを読まない。
- 既に在る部品: `catalog/role.rs` の `resolve_settable_role_in_txn<R: ReadSource>`・`role_can_set_in_txn`、`graph.rs` の `can_set_role` は `ReadSource` に汎用で、write txn をそのまま渡せる。
- 巻き戻し: `ROLLBACK TO` は `savepoints.session_at(pos)` の複製へ `SessionState` を戻すので `current_role_id` も戻る（`sql/transaction.rs`）。`ROLLBACK` は `session_at_begin` の複製へ戻す。
- 主体の分類: `SET ROLE` の後は現在ロールで判定し、初期ロールの全権限は所有者相当から外れて ACL の照会の対象（`needs_acl_lookup`）になる。後続文の ACL の読み取り元は #4343・#4344 で write txn にそろっている（`acl_source_for_txn`）。
- `DROP ROLE` は現在ロール・セッションロールを保護しない（`drop_roles_in` は保護 ID を取らない。保護するのは改名だけ）。PG17 の `55006` は `role-privilege-model.md` が未実装として挙げている。（改訂: Issue #4537 で `55006` の保護を実装した。`role-privilege-model.md` §22。）
- 拒否を固定しているテスト（いずれも `tracked: #4354`）: `sql3724_bound_role_same_txn_table.rs`・`sql4154_acl_catalog_followers.rs`・`sql4208_column_acl_after_drop.rs`・`table_rls/sql39_role_ddl.rs`・`table_rls/sql40_default_privileges.rs`・`table_rls/sql80_txn_security_ddl.rs` の 6 か所。ほかに `sql3727_txn_guarded_kinds.rs` の `FOLLOWERS` が `SET ROLE bob` を含む。

### PG17 の実測

- 環境: `postgres:17.11`（イメージ ID `sha256:ff87138949ad…`、`PostgreSQL 17.11 (Debian 17.11-1.pgdg13+2) on x86_64-pc-linux-gnu`）、Docker 29.10.2。使い捨てコンテナ（ネットワークなし）で `psql -a` に SQL を流した。同じ入力を 2 回流して出力が完全に一致することを確かめた（#3711 と同じ扱い）。ローカルの `postgres:17` タグは別のイメージなので使っていない。
- `scripts/pg17_compare.sh` は PG 側が superuser の `postgres` で接続する。superuser はメンバーシップに関係なく `SET ROLE` でき、fandhe 側のハーネスのユーザーはロールに束縛されないので、このハーネスでは比べられない。そこで PG 側だけを別に測った。
- セッションの作り方: 準備で `owner`（`LOGIN CREATEROLE`、非 superuser）を作り、`owner` が `g`・`g2`・`kept`・`h` を作る（作成者への自動付与は ADMIN のみ。`INHERIT`・`SET` は偽）。`kept` は `SET TRUE` を、`g2` は `SET FALSE, INHERIT FALSE` を `owner` が付与済みにして確定させる。各ケースは `SET SESSION AUTHORIZATION owner` の後に `BEGIN` する。superuser の現在ロールを使う行は、superuser のロール `su3` を用意し `owner` に `SET TRUE` で付与した。
- 結果（SQLSTATE。`ok` は成功。1 つの文の失敗の後は Tx が失敗状態になり、`ROLLBACK TO` で戻る）:

| # | 形（`owner` が同じ Tx で） | PG17 の結果 | 現状（本実装） |
| - | -------------------------- | ----------- | -------------- |
| 1a | `GRANT g TO owner WITH SET TRUE` → `SET ROLE g` → `RESET ROLE` | 3 文とも `ok`。`current_user` は g → owner、`session_user` は owner のまま | 全て `0A000` |
| 1b | `GRANT g TO owner WITH SET FALSE` → `SET ROLE g` | `42501` | `0A000` |
| 1c | `GRANT g TO owner WITH INHERIT FALSE, SET TRUE` → `SET ROLE g` | `ok` | `0A000` |
| 1d | 確定済みの `SET FALSE` の `g2` へ `GRANT ... WITH SET TRUE` → `SET ROLE g2`（付与の前は `42501`） | `ok` | `0A000` |
| 2 | 確定済みの `kept` を `REVOKE kept FROM owner` → `SET ROLE kept` | `42501`（`owner` が付与した行だけが消え、作成時の ADMIN のみの行が残る） | `0A000` |
| 2b | `SET ROLE kept` → `RESET ROLE` → `REVOKE` → `SET ROLE kept` | 1 回目 `ok`、2 回目 `42501` | `0A000` |
| 3a | `CREATE ROLE n` → `SET ROLE n`（`createrole_self_grant` が既定の空） | `42501`（自動付与は ADMIN のみ） | `0A000` |
| 3b | `createrole_self_grant = 'set'` で `CREATE ROLE n2` → `SET ROLE n2` → `RESET ROLE` | `ok`（自動付与に SET が付く） | `0A000` |
| 3c | `CREATE ROLE n4` → `GRANT n4 TO owner WITH SET TRUE` → `SET ROLE n4` | `ok` | `0A000` |
| 3d | superuser が `CREATE ROLE n3` → `SET ROLE n3` → `RESET ROLE` | `ok` | `0A000`（束縛ロールは superuser ではない） |
| 4 | `SAVEPOINT sa` → `GRANT g` → `SAVEPOINT sb` → `CREATE ROLE n5` と `GRANT n5` → `SAVEPOINT sc` → `SET ROLE n5` | `ok`。`ROLLBACK TO sc` で `current_user` は owner に戻り、`SET ROLE n5` は再び `ok` | `0A000` |
| 4b | 4 の続き: `ROLLBACK TO sb` | `current_user` は owner。`SET ROLE n5` は `22023`（ロールが無い）、`SET ROLE g` は `ok` | `0A000` |
| 4c | 4 の続き: `ROLLBACK TO sa` → `SET ROLE g` | `current_user` は owner。`SET ROLE g` は `42501`（付与が戻った） | `0A000` |
| 5 | Tx の先頭で `SET ROLE kept` → `SAVEPOINT s1` → `RESET ROLE` → `ROLLBACK TO s1` | `current_user` は kept に戻る | DDL を挟まなければ通る形。戻し方は上記の `session_at` |
| 6 | `BEGIN` → `SET ROLE kept` → `ROLLBACK` / `COMMIT` | `ROLLBACK` の後は owner、`COMMIT` の後は kept が残る | 同上（DDL を挟まない形） |
| 7 | `SET ROLE su3`（superuser）→ `SAVEPOINT` → `REVOKE su3 FROM owner GRANTED BY postgres` | 剥奪は `ok`、`current_user` は su3 のまま、後続文も実行できる（再検査しない）。`RESET ROLE` の後の `SET ROLE su3` は `42501`。`ROLLBACK TO` で付与が戻り、`current_user` は su3 のまま | `0A000` |
| 8a | `SET ROLE h` → `DROP ROLE h`（現在ロール自身は `CREATEROLE` を持たない） | `42501` | `0A000` |
| 8b | `SET ROLE su3` → `DROP ROLE su3` | `55006` | `0A000`（改訂: Issue #4537 で `DROP ROLE` の `55006` の保護を実装した） |
| 8c | `SET ROLE su3` → `ALTER ROLE su3 RENAME TO su3_new` | `0A000` | `0A000` |
| 8d | `CREATE ROLE n6` → `GRANT` → `DROP ROLE n6` → `SET ROLE n6` | `22023` | `0A000` |
| 9 | autocommit（Tx なし）: `GRANT g ... WITH SET TRUE` → `SET ROLE g` / `REVOKE` → `SET ROLE g` / `CREATE ROLE n9` → `SET ROLE n9` | `ok` / `42501` / `42501` | 確定済みカタログで判定する（付与・剥奪の直後の文は別文で通る） |

- 読み取れること: (1) 到達判定は**セッションロール**（`session_user`）から `SET` オプションを許した付与だけで行い、現在ロールの付与は使わない（1b・1c・2・3a）。(2) 同じ Tx の付与・剥奪・作成・削除が次の文から見える（1a・2・3c・8d）。(3) `SET ROLE` は Tx 内の設定として `ROLLBACK TO`・`ROLLBACK` で戻り、`COMMIT` で残る（4・6）。付与や作成も同時に戻るので、現在ロールが実在しない ID を指す状態は巻き戻しでは作られない。(4) 現在ロールの切り替えの後にメンバーシップを剥奪しても、現在ロールは再検査されずそのまま残る（7）。(5) 現在ロール・セッションロールの `DROP ROLE` は `55006`、現在ロールの改名は `0A000`（8b・8c）。(6) 不在のロールは `22023`。本実装は不在と他テナントにしか無い場合を同じ `42704` にする既存の契約で、PG との既知の差であり本件で変えない。
- 現状の列の `0A000` は `sql4154_acl_catalog_followers` ほかの固定（上記 6 か所）。1a〜4 の各形を個別に固定したテストがあるわけではなく、同じ分岐に落ちることをコードで確かめた。

### 案 A: 受理する場合の意味論

- **判定元**: DDL 済みの Tx では `resolve_settable_role_in_txn(write_txn, tenant, session_role_id, name)` を使い、同じ Tx の付与・剥奪・作成・削除を反映する。確定済みカタログへ落ちない（フォールバックを持たない）。これで、剥奪の後に古いメンバーシップで切り替える fail-open と、付与したのに切り替えられない過剰拒否が同時になくなる。選択点は `execute_set_role` の読み取り元の 1 か所に寄せ、Tx の有無で呼び分ける。
- **到達判定**: セッションロール（`session_role_id`）から `SET` オプションを許した付与だけで判定する。現在ロールからは判定しない。実測 1b・1c・2・3a と一致する。
- **`RESET ROLE`**: カタログを読まないので判定元の問題はない。受理の範囲を `RESET ROLE` だけに分ける部分案も取れる（`current_role_id` をセッションロールへ戻すだけ）。
- **戻す範囲**: `ROLLBACK TO` は `session_at` の複製で `current_role_id` を戻し、write txn も同じ時点へ戻る。`ROLLBACK` は `session_at_begin` へ戻し、`COMMIT` は保持する。実測 4・5・6 と一致し、揃え方の差はない。
- **現在ロールが消える形**: 巻き戻しでは作られない（実測 4b。`SET ROLE` と作成が同時に戻る）。作られるのは `DROP ROLE` が現在ロールを指す形だけ。PG17 は `55006` で拒否するが、本実装は保護しない（`role-privilege-model.md` の未実装）。受理する場合の要件: `current_role_id` が実在しない ID を指したとき、後続文の判定は権限なしへ倒し（fail-closed）、固定文言で拒否する。権限が付いたまま残る経路を作らない。`55006` の実装を案 A の前提にするか別 Issue にするかは決定の対象。（改訂: Issue #4537 で `55006` を実装し、同じセッション自身の `DROP ROLE` ではこの形は作られない。別セッションの `DROP ROLE` では残る。）
- **メンバーシップの剥奪の後の現在ロール**: PG17 は再検査しない（実測 7）。本実装も現在ロールの再検査は不要とする案を第一候補にする。ただし再検査する案（現在ロールへ到達できなくなったら次の文を拒否）も fail-closed 側として許される。決定の対象。
- **束縛ロールとの関係**: 束縛（`session_role_id`）は変わらず、変わるのは `current_role_id` だけ。`SET ROLE` の後は主体の分類が変わる（所有者相当から ACL の照会の対象へ）。後続文の ACL・所有者・ロールの閉包は `acl_source_for_txn` で write txn から読む。準備済み文・portal・WITH HOLD カーソルは、主体が変わったときに再判定する既存の規則に従う。
- **#4354 向けの申し送り**: `check_post_ddl_statement` で `SET ROLE`・`RESET ROLE` を許可する腕の追加、`execute_set_role` の読み取り元の選択、拡張クエリの入口の同じ許可、上記 6 か所と `sql3727` の `FOLLOWERS` の固定が受理側へ移ること、`tracked: #4354` の注記を外すこと。
- **fail-open が起きない根拠**: writer は単一で write txn の見え方は固定されている。確定済みカタログへ落ちない。DDL を積んでいない Tx は従来どおり確定済みカタログを読む。

### 案 B: 意図的な拒否にする場合

- **理由**: DDL を積んだ Tx の中で主体を切り替える需要は小さい。受理すると、現在ロールが `DROP` で消える形・メンバーシップが変わった後の現在ロールの扱い・準備済み文と portal の再判定の組み合わせを、すべて固定する必要がある。拒否は fail-closed で、判定元の誤りによる fail-open を持たない。
- **折衷案**: `RESET ROLE` だけは受理する。名前の解決が要らず、カタログの読み取りは増えない。ただしセッションロールへ戻すと有効権限が増える場合があり、初期ロールへ戻ると `owner_equivalent()` が再び真になって ACL の照会を省略する。権限が増える場合も、後続文の主体の再判定が必要（受理するなら #4354 が結線する）。
- **PG17 との差**: 実測の 1a・1c・1d・3b・3c・3d・4・7 は PG17 が受理する形で、過剰拒否側の既知の差になる。拒否は `0A000` の固定文言のまま。
- **注記**: `rejection-pin-annotation.md` の D9 が求める「拒否する形・SQLSTATE・意図的である理由」を示す根拠として本節を使える。6 か所を `intentional: docs/design/explicit-transaction.md` へ付け替えるのは #4354。

### テナント境界（両案共通）

- 名前の解決は `get_role_in_txn(src, tenant, name)` で、認証済みの自テナントのキーだけを引く。write txn を読んでも scope は変わらず、他テナントのロールへは切り替えられない。
- 不在と他テナントにしか無い場合は同じ `42704`、認可の拒否は `42501`、閉鎖は固定文言の `0A000`。いずれも他テナントの名前・存在・件数を含まない。
- PG17 は単一テナントなのでテナント境界は実測できない。両案とも、3 テナント（alice・bob・carol。他テナントが同名のロールを持つ世界と持たない世界）で応答と Tx の状態が変わらないことを #4354 が固定する。

### 両案の比較

| 観点 | 案 A（受理） | 案 B（意図的な拒否） |
| ---- | ------------ | -------------------- |
| 受理する形 | 実測 1〜7 のうち PG17 が受理する形 | どちらも受理しない（折衷案では `RESET ROLE` だけ） |
| PG17 との差 | 不在のロールの SQLSTATE（`42704`）と、現在ロールの `DROP` の保護（未実装）が残る（改訂: Issue #4537 で `DROP` の保護を実装した） | 受理する形がすべて差になる |
| 変わるテスト | 6 か所と `sql3727` が受理側へ。3 テナントの観点を追加 | 6 か所を `intentional:` へ付け替え |
| fail-closed の根拠 | write txn だけを読む。実在しない現在ロールは権限なしへ倒す | 固定文言で閉じる |

### 対象外

- 受理か拒否かの決定: #4353。結線または拒否の固定とテスト・注記の更新: #4354。
- 現在ロール・セッションロールの `DROP ROLE` の保護（`55006`）: `role-privilege-model.md` に記録済みの既存の未実装。本件では起票しない（案 A を選ぶ場合に #4353 で扱いを決める）。（改訂: Issue #4537 で実装した。）

## #4335 の実装記録（DDL 済みの Tx の `removed` の残形の後の参照。SQL-80・SQL-52・TABLE-41 のポインタ。親 #3533）

比較対象は、同じ DDL を autocommit で先に確定させた世界。

### 受理した形と印の規則

- **判定の 1 か所化**: `EngineCore::classify_retake` が、同じ Tx で空けた（DROP・改名した）確定済みの名前の作成を `None`／`Wired`（`recreated`）／`Strict`（SCHEMA 配下。`removed`）に区分する。前の種類と改名の有無は問わない。`CREATE TABLE`・CTAS・`CREATE VIEW`・`CREATE SEQUENCE`・自動名の SEQUENCE・`CREATE INDEX` が使う。`CREATE INDEX` は確定済みにビューか SEQUENCE が在る名前のときだけ区分する（`DROP INDEX i` → `CREATE INDEX i` は印なしのまま）。
- **ビューの置換**: `CREATE OR REPLACE VIEW` の置換は `recreated`（`dropped` は立てない）。置換で本体の読み取り先・更新可否が変わっても、後続の解析と ACL は write txn を読む。
- **`recreated` の後に閉じる DDL**: CTAS と要素つき `CREATE SCHEMA` は従来どおり `0A000`（受け皿 #3533）。`CREATE MATERIALIZED VIEW` が消した名前を取り直す形も閉じたまま（#3533）。
- **重ね見**: `overlay_view_absent` は、同名の表が write txn に在っても、非表のキーに無ければ「ビューは無い」と答える。ビュー読み取りを開いていない区間は、同じ Tx で作ったビューを「無い」にせず `0A000` で閉じる。
- **版の差分の上限超過**: Tx が変えた relation が 1024 を超える区間は、ビューの定義を持たず、write txn のビュー名だけを控える。ビューの読み取りと書き込みは、確定済みの定義（置換前かもしれない）で検査せず `0A000` で閉じる（`tracked: #3533`。`sql4335_matrix`）。`TRUNCATE` はビューの種別の `42809` か `0A000`、カーソルは write txn の定義を読む。
- **`TRUNCATE`**: 同じ Tx で作ったビュー（取り直しを含む）は重ね見で `42809` にする。

### 意図的な拒否

| 形 | 入口 | 応答 |
| --- | --- | --- |
| 表・SEQUENCE の改名の入れ替え・元の名前への戻し・消した名前への改名（改名先が確定済みカタログに在る `RENAME TO`） | 簡易・拡張・暗黙 Tx・`COPY` | `0A000`（固定文言。名前・テナント・存在・件数を含まない） |

- **理由**: 旧名の ACL・ポリシーが別の表へ効く経路を断つ安全弁。
- **PG17 との差**: PG17 は受理する（「#4330」の実測）。
- **判断**: オーナー判断（#4331、2026-12-22）。固定は `sql3787_removed_rejections` ほか（`intentional:`）。

### PG17 との差

`postgres:17.11` との照合（`scripts/pg17_compare/txn_ddl/retake_follow_ups.scn`。ビュー→表・表→ビュー・改名後の取り直し 2 形・置換 3 形の 82 ケース）は 57 件が一致した。残り 25 件はすべて PG17 が受理し、本実装が固定文言の `0A000` で拒否する形。

| 形 | 追跡 |
| --- | --- |
| ビューを対象にする `UPDATE ... FROM`・`DELETE ... USING`・データ変更 CTE（DDL の有無によらない） | #3534 |
| 述語の部分クエリがビューを読む `SELECT`・`UPDATE`（DDL の後だけ） | #3533 |

### 確定済みカタログを名前で読む箇所の監査

| 読み手 | 確認 |
| --- | --- |
| `TableLookup for Storage` の `view_definition`・`materialized_view_columns` | 開いた区間は変更したキーを write txn の定義で返し、閉じた区間は `0A000` か「無い」。ビュー→表・matview→表を `sql4335_matrix` で固定 |
| `view_write_target`・`try_is_view_overlaid`・`reclassify_write_to_view_error_for` | ビュー→表・表→ビュー・置換で更新可否が変わる形の `42809`・`55000`・`42P01` がオラクルと一致（`sql4335_matrix`） |
| `reclassify_dropped_index_name` | 索引名を表が取った形はオラクルと一致。同じ Tx で作った索引名への書き込みは下の「残る差」 |
| `enter_for_copy_commit` | ビュー名を表が取った形の `COPY FROM` の確定を `sql4335_entries` で固定 |
| PL/pgSQL 本体の ACL の読み取り元 | トリガ本体は常に write txn を読む（旧 GRANT を引き継がないことを `sql4335_acl` で固定）。`DO` は DDL の後は `0A000` のまま |
| 消した matview の名前の取り直し（表・ビュー・SEQUENCE） | DROP が積む掃除要求は名前と世代の組で matview の実体だけを指す。取り直した表の行は掃除の後も残る（`matview_recreate_cleanup_tests`） |
| `collect_dirty_tables`・`changed_view_definitions` | 改名の旧名・新名とも世代が進み検出する（`sql4335_matrix` の改名の形） |

### 残る差

- 同じ Tx で作った索引名への書き込みは `42P01`（確定させた世界は `42809`）。取り直しに限らない従来の挙動（`tracked: #3533`）。同じ Tx で作ったビュー（取り直しを含む）への `TRUNCATE` は、DDL の後に Parse した拡張クエリだけ `42P01`（確定させた世界は `42809`。`tracked: #3533`。`sql3720`）。
- 述語の部分クエリがビューを読む文（`IN`・`EXISTS`・スカラー。データ変更 CTE と `EXPLAIN` を含む）は、DDL の後は受理せず固定文言の `0A000` を返す（確定させた世界は受理）。同じ Tx で作ったビュー（取り直しを含む）も「無い」と答えず同じ応答にする。拡張クエリの最上位の読み取りは DDL の有無によらず `42601`（`tracked: #3533`。`sql4335_matrix`）。
- DDL の後のビューを読む `COPY (SELECT ...) TO STDOUT` は、簡易クエリだけ受理し、拡張クエリは `0A000`（置換に限らない従来の範囲。`tracked: #3533`。`sql4335_entries`）。
- DDL の前に Parse した文は、置換・作り直しで結果の列が変わると「cached plan must not change result type」の `0A000`（再 Parse を求める）。

### テスト

- engine: `sql4335_matrix`（形ごとの結果・SQLSTATE・COMMIT 後の状態）・`sql4335_entries`（暗黙 Tx・`COPY`・`EXPLAIN`・拡張クエリ・3 テナント・`search_path`・巻き戻し）・`sql4335_acl`（旧 GRANT・ポリシーを引き継がない。置換と権限・ポリシー・行セキュリティの DDL の混在は後者が読み取りに効く）・`txn_overlay_probe_tests`・`sql3787_removed_rejections`（改名の入れ替え・SEQUENCE の戻しと入れ替えを追加）。
- wire-server: `sql4335_txn_removed_forms_entries`。
- ビューの列単位の権限は未対応のため、置換で増えた列への列単位の付与は対象にならない。

### 対象外

- SCHEMA 配下の形: #4338 で受理した範囲の残り（取り直し・ビューの置換など）は #3533。`recreated` の後の CTAS・要素つき `CREATE SCHEMA`、`RENAME COLUMN` と `CREATE SCHEMA` の同居: #3533。
- 置換と権限・ポリシー・行セキュリティの DDL を併せた Tx の、権限を通るビュー書き込み（`0A000`。guarded の DDL の後の扱いのまま）: #3533。
- 改名の 3 形の受理: 対応しない（上の表）。
- 依存・`unsafe`・公開 API・CI 構成の変更なし。

## #4338 の実装記録（Tx 内の SCHEMA 配下の DROP・改名・SET SCHEMA と空の DROP SCHEMA の後の後続文。SQL-80・TABLE-27 のポインタ。親 #3533）

### 受理した形

明示・暗黙 Tx で、次の DDL の後の後続文を受理する。基準は同じ DDL を autocommit で先に確定させた世界。

| DDL | 印 |
| -- | -- |
| SCHEMA 配下の `DROP TABLE`・`DROP INDEX`・`DROP VIEW`・`DROP SEQUENCE` | `public` と同じ `dropped`（`DROP INDEX` を除き、加えて `schema_relation_names_changed`） |
| SCHEMA 配下の `ALTER TABLE ... RENAME TO`・`SET SCHEMA`・`ALTER SEQUENCE ... RENAME TO` | 移したキーがすべて確定済みカタログに無いときだけ `renamed`。加えて `schema_relation_names_changed` |
| 中身の無い SCHEMA の `DROP SCHEMA`（RESTRICT） | `schema_dropped_empty` |

- `schema_relation_names_changed`（旧 `schema_relations_dropped`）は、DDL の前に Bind した portal を閉じる門だけが読む。文言は `this statement is not supported after changing relation names inside a schema in a transaction block yet`。
- DDL の前に Parse して後で Bind する文は、write txn で解決し直す。
- SEQUENCE の関数の実行時の名前解決は、簡易クエリと同じく write txn の重ね見を照会する（改名後の名前の呼び出しを閉じずに解決する）。
- `SET SCHEMA` は、索引・SEQUENCE を含む移した全キーが新規のときだけ結線し、遅延制約の指定を新しいキーへ付け替える。

### 残る拒否（SQLSTATE `0A000`）

| 形 | 分類 | 理由 |
| -- | ---- | ---- |
| 改名の入れ替え・元の名前への戻し・消した名前への改名（`SET SCHEMA` の移動先が確定済みの名前の場合を含む） | 意図的な拒否 | 旧名の ACL・ポリシーが別の表に効く経路を断つ安全弁（#4331 の決定）。PostgreSQL 17 は受理する（#4330 の実測）。閉じるのは後続の DML・読み取りなどで、DDL・`GRANT`・ポリシー・行セキュリティ・`CREATE VIEW` は受理し、autocommit の世界と同じ対象に効く |
| `DROP SCHEMA ... CASCADE`・`ALTER SCHEMA ... RENAME TO` | 意図的な拒否 | 「#4042 の整理記録」のまま。空の SCHEMA への `CASCADE` も同じ |
| 空の SCHEMA の `DROP SCHEMA` の後の、同名の SCHEMA の作り直し（CTAS・`ALTER TABLE` の列追加と型変更・SCHEMA 配下の `OR REPLACE VIEW` を除く。#4339 で受理） | 意図的な拒否 | 消した SCHEMA と作り直した SCHEMA の取り違えを避ける |
| SCHEMA 配下で消した名前の取り直し・SCHEMA 配下の `RENAME COLUMN` | 未対応（#3533 で追跡） | ACL の読み取り元を含めた照合が未了 |
| matview に届く SCHEMA 配下の `DROP`・`DROP MATERIALIZED VIEW` | 未対応（#3533 で追跡） | matview の後の結線は本件の範囲外。SCHEMA 配下の `DROP MATERIALIZED VIEW` は `removed` と `schema_relation_names_changed` を立てる |
| 空の SCHEMA の `DROP SCHEMA` の後のビュー書き込み・`CREATE MATERIALIZED VIEW` | 未対応（#3533 で追跡） | 空の SCHEMA を足した後と同じく結線が無い |
| 空の SCHEMA の `DROP SCHEMA` の後の `ALTER TABLE`（`ADD COLUMN`・`ALTER COLUMN TYPE` は #4339 で受理。行セキュリティの切り替えを含むほかの形）・`DROP TABLE`・`CREATE INDEX`・`DROP INDEX`・`CREATE VIEW`（SCHEMA 配下の `CREATE OR REPLACE VIEW` は #4339 で受理）・`DROP VIEW`・SEQUENCE の DDL・`GRANT`／`REVOKE`・ロールとポリシーの DDL・`currval`・`DECLARE CURSOR` | 未対応（#3533 で追跡） | 空の SCHEMA を足した後と同じ範囲の文だけを通す。作成先・採番の解決などが write txn を読まない。PostgreSQL 17 との差は過剰拒否側（実機照合は未実施） |

文言は固定で、名前・存在・件数・テナントを含まない。

`schema_alter_shape_allowed` の真偽表で偽になる `RowSecurity` は、呼び出し元が先に分岐するため到達しない（意図的な固定）。

### テスト

- `sql4338_matrix`: 簡易クエリ・拡張クエリ・暗黙 Tx での autocommit の世界との一致（結果と `COMMIT` 後の状態。`TRUNCATE`・`MERGE`・後続の DDL を含む）と、残る拒否。
- wire の `sql4338_txn_schema_ddl_followup`: `SET SCHEMA` と空の `DROP SCHEMA` の後の簡易クエリ・拡張クエリ・暗黙 Tx・`COPY`。
- `sql4338_isolation`: DDL の前に Bind した portal、ACL の対象、後続の `GRANT`、`COPY`、3 テナント、空の `DROP SCHEMA`、遅延制約、`ROLLBACK TO`、権限 DDL との混在、名前を再利用する改名の後の DDL・権限系の文、`search_path` 上の移動先が `public` の同名を隠す形。
- PostgreSQL 17 との照合は本件では実行していない（改名の再利用の形は #4330 の実測を参照）。

## #4339 の実装記録（Tx 内の SCHEMA 配下の OR REPLACE VIEW と、SCHEMA の DDL の後の CTAS・ALTER TABLE。SQL-52・SQL-80・TABLE-27・TABLE-41 のポインタ。親 #3533）

### 受理した形

基準は同じ DDL を autocommit で先に確定させた世界。受理の根拠は本 Issue の受入基準と #4331 の決定。

| 形 | 条件 |
| -- | ---- |
| SCHEMA 配下の `CREATE OR REPLACE VIEW` | DDL を積む前と、表の DDL・`dropped`・作り直し・結線済みの改名の後。置換の後の後続文は閉じたまま（#3533。public の置換の後は #4335 で受理済み） |
| SCHEMA の DDL（追加・削除・改名・要素つき作成・作り直し）の後の、SCHEMA 配下の `CREATE OR REPLACE VIEW` | 名前を消す DDL・guarded を伴わないこと。表の改名・列の削除と SCHEMA の改名・`CASCADE`・要素つき作成の併用は除く |
| 結線済みの `RENAME TO`・`RENAME COLUMN` の後の `CREATE OR REPLACE VIEW`（public も同じ） | 名前を取り直す改名（`removed`）は除く |
| SCHEMA の DDL の後（配下へ表・型を作った後を含む）の `ALTER TABLE` | `ADD COLUMN`（複数アクションは全部が `ADD COLUMN`）と単独の `ALTER COLUMN TYPE`。`SERIAL`・`IDENTITY`・`DEFAULT` の SEQUENCE 呼び出し・一時表を除く。SCHEMA を作り変えた後は、下の CTAS と同じ併用の条件 |
| `ALTER SCHEMA ... RENAME TO`・要素つき `CREATE SCHEMA`・`DROP SCHEMA ... CASCADE`・同名 SCHEMA の作り直しの後の CTAS | 本文と作成先を共有 write txn で解決する。名前を消す DDL・改名・列の削除・作り直し・guarded を伴わないこと |

- SCHEMA の改名の後は、旧名のままの `search_path` では未修飾名が解決できず `42P01`（autocommit の世界と同じ）。`#3547` が固定していた「確定済みカタログで解決して `0A000`」は本節で置き換えた。
- エラー文言の SCHEMA 名は、改名の後は新名、削除した SCHEMA は確定済みの名前を使う。

### 読み取り元の監査

| 箇所 | 読み取り元 | 根拠 |
| ---- | ---------- | ---- |
| `replace_view_in_write_txn`（SCHEMA 配下と DDL 済みの Tx） | 作成先・旧定義・循環・宣言・計画とも write txn | DDL を積む前の SCHEMA 配下も同じ経路にし、確定済みカタログの判定を増やさない |
| `EngineCore::reshaped_writer` | SCHEMA を作り変えた Tx は write txn | CTAS の作成先の判定と、下の対象の文の修飾名の解決が使う |
| `schema_added_path_src`（簡易・拡張の Parse・Bind・Describe の未修飾名） | 同上（CTAS・`ALTER TABLE`・`CREATE OR REPLACE VIEW`） | ほかの文の解決源は変えない（`is_reshaped_writer_statement`） |
| `txn_display_names` | 確定済みの名前に write txn の名前を重ねる | 自テナントの名前だけを引く |
| `ALTER TABLE` の型名・表名 | 解決は上の 2 行、SCHEMA の判定は `recheck_alter_table_schemas_in_write_txn` | 受理する形は `schema_added_alter_allowed` |
| ACL を引く主体 | 読み取りを足さない | SCHEMA の DDL の後の `OR REPLACE VIEW` と、作り変えの後の `ALTER TABLE` は閉じる |

### 残る拒否（SQLSTATE `0A000`）

| 形 | 分類 |
| -- | ---- |
| 改名の入れ替え・元の名前への戻し・消した名前への改名の後の `CREATE OR REPLACE VIEW` | 意図的な拒否（旧名の ACL・ポリシーが別の表に効く経路を断つ安全弁。#4331 の決定） |
| SCHEMA の DDL の後の `CREATE VIEW`（`OR REPLACE` なし。`OR REPLACE` は未使用の名前ならビューを作る） | 意図的な拒否（「#4042 の整理記録」のまま） |
| SCHEMA の DDL の後の public のビューの `CREATE OR REPLACE VIEW` | 未対応（#3533） |
| guarded の DDL の後の `CREATE OR REPLACE VIEW`、guarded と SCHEMA の作り変えを併せた CTAS・`ALTER TABLE`・`OR REPLACE VIEW` | 未対応（#3533） |
| CTAS の本文の `current_schema()` 系・SEQUENCE の関数、`SERIAL` などを足す `ALTER TABLE` とその他のアクション | 未対応（#3533） |
| `CREATE SCHEMA` の後の `DECLARE CURSOR` | 未対応（#3533） |

文言は固定で、対象の名前・存在・件数・テナントを含まない。

### 注記の処置

- `#4339` を指していた `tracked:` 注記は、受理した固定は外し、閉じたままの固定は #3533 へ付け替えるか `intentional:` だけを残した。
- 本件で足した固定のうち `intentional:` は、名前を取り直す改名の後の `OR REPLACE VIEW` だけ。SCHEMA の DDL の後の public のビューの `OR REPLACE VIEW` と、列挙外の `ALTER TABLE` は `tracked: #3533`。

### テスト

- `sql4339_replace_view`・`sql4339_alter_table`・`sql4339_ctas`: 簡易クエリと拡張クエリで autocommit の世界との一致（結果・SQLSTATE・Tx の状態・`COMMIT` 後の状態）と残る拒否。`OR REPLACE VIEW` は `BEGIN` を使わない autocommit の世界と比べる（列別名・`CHECK OPTION` つきを含む）。
- `sql4339_tenants`: bob・carol が同名の SCHEMA・表・型・ビューを持つ世界と持たない世界で alice の応答が一致すること、未確定の DDL が別セッションから見えないこと。
- wire の `sql4020_txn_schema_view`: psql 形の `COMMIT` と `ROLLBACK`。
- CTAS の解決源を確定済みカタログへ戻すと `sql4339_ctas` が失敗することを、手元の一時的な変更で確かめた。
- PostgreSQL 17 との実機照合は未実施。

### 対象外

- `CREATE SCHEMA` の後のカーソル・guarded の後の `OR REPLACE VIEW`・SCHEMA の DDL の後の public のビューの `OR REPLACE VIEW`: #3533。SCHEMA 配下の置換の後の後続文: #3533（public は #4335 で受理済み）。残る拒否の突合: #4355。

## #4341 の実装記録（`removed`・SCHEMA・guarded の Tx の一時表だけの文と、権限 DDL の後の一時表の `COPY`。SQL-80・SQL-53・SQL-40・WIRE-17 のポインタ。親 #3533）

### 受理した形

基準は同じ DDL を autocommit で先に確定させた世界。

| 形 | 条件 |
| -- | ---- |
| 一時表だけの `INSERT`（`VALUES`）・`UPDATE`・`DELETE`・`TRUNCATE`・`UPDATE ... FROM`・`DELETE ... USING`・最上位の読み取り（`SELECT`・集計・走査・結合・集合演算）・`EXPLAIN` と `FORMAT JSON` | DDL の状態に依らない。UDF を呼ばないこと。簡易・拡張クエリ（DDL の前に Bind した portal を含む） |
| 一時表の `COPY`（両方向） | 権限・ロール・ポリシー・トリガ・関数の DDL の後。UDF を呼ばないこと。簡易クエリと暗黙 Tx |

### 根拠

- 一時表の文は一時コアが一時 DB（別の `Storage`）だけを読み書きする。明示 Tx の中の一時表の DDL は拒否するため、一時カタログは Tx の間変わらない。
- 判定は `temp_route::is_self_contained_temp` の 1 か所。後続文ゲート（`check_post_ddl_statement`）と portal の版の照合が共有する。形は許可リストで、列挙外の新しい形は閉じる。
- portal の版の照合は、一時表の `UPDATE ... FROM`・`DELETE ... USING` を UDF の有無に依らず除外する（#3970 の扱いを保つ）。可否は後続文ゲートが判定し、関数 EXECUTE は write txn の ACL で判定する。
- UDF を呼ぶ文は EXECUTE 権限と名前の解決が永続側の状態に依るため、この受理に含めない。字句列の「`(` の直前の名前」を登録簿と突き合わせ、修飾名の呼び出し形は一律に UDF とみなす。一時表名と同名の関数がある場合も閉じる（拒否側の過大判定）。
- 一時表の定義（`CHECK`・`DEFAULT`・生成列・索引式）は UDF を書けないため、文の字句列の照合で足りる。
- 関数 EXECUTE の拒否集合は、DDL を積んだ Tx では必ず共有 write txn から引く（`function_acl_source_for_txn`）。`removed` と guarded の混在で確定済みの ACL へ落ちる経路を閉じた。
- `COPY` の宛先は字句列で「永続」「一時」「判別できない」に分け、権限系の DDL の後は「判別できない」だけを閉じる。字句解析できない文と、UDF を呼ぶ一時表の `COPY` が「判別できない」にあたる。

### 残る拒否（SQLSTATE `0A000`）

| 形 | 分類 |
| -- | ---- |
| 一時表と永続表・ビューの混在 | 意図的な拒否（DDL の有無に依らず、autocommit でも同じ） |
| 一時表と `USING OPERATION_ID` の組 | 意図的な拒否（本実装の独自構文で PostgreSQL 17 に対応形が無い。一時表の書き込みは台帳の対象外で、ID を黙って捨てないために拒否する） |
| `removed`・SCHEMA の DDL の後の一時表の `COPY` | 未対応（#3533）。`begin_copy_temp` の前の `search_path` の検査をこの状態では監査していない |
| UDF を呼ぶ一時表の文のうち、従来の許可リストが閉じる状態のもの | 未対応（#3533） |
| 一時表の行ロック句・`MERGE`・カーソル | 未対応（#3533） |
| 一時表の DDL・CTAS | 意図的な拒否 |

拡張クエリの一時表の `COPY` は、DDL の有無に依らず Parse が `0A000`（本件では変えていない）。文言は固定で、対象の名前・存在・件数・テナントを含まない。

### テスト

- `sql_t40_up` の `sql4341_temp_after_ddl`: DDL の状態 × 文の形 × 入口（簡易・DDL の前に Bind・DDL の後に Parse）の行列がオラクルと一致。残る拒否、同じ Tx で作った・消した表との混在、UDF を呼ぶ結合 DML の版の照合の除外、3 テナント（他テナントが同名の一時表と行を持つ世界と持たない世界の一致、未確定の改名・`DROP SCHEMA`・`REVOKE` が他から見えないこと）。
- `sql_t40_up` の `sql4341_copy_and_udf`: 権限系の DDL の後の `COPY` のオラクル一致、閉じる `COPY`、同じ Tx の `REVOKE EXECUTE`・`DROP FUNCTION` の後の UDF 呼び出し。
- `txn_ddl` の lib テスト: `removed` と guarded の混在でも関数 ACL の読み取り元が write txn であること。
- wire の `sql4341_txn_temp_after_ddl`: 簡易・拡張・簡易 `COPY`・複数文の暗黙 Tx を 3 接続で固定。
- 変異の確認: 早期受理を外す・版の照合の除外を結合 DML に戻す・呼び出し名の照合を外すと結合テストが、読み取り元を結線済みの形だけに戻すと lib テストが赤になることを確かめた。字句解析できない `COPY` を「一時」に分類すると結合テストが赤になることも確かめた。
- PostgreSQL 17 との実機照合は未実施。

### 対象外

- 上の「未対応」の形: #3533。

## #4354 の実装記録（DDL の後の `SET ROLE`・`RESET ROLE`。SQL-80・SQL-39・SQL-40・RLS-12 のポインタ。親 #3533）

「#4352 の設計案」の案 A（#4353 の決定）を結線した。

### 受理する形と判定元

- `SET ROLE`・`RESET ROLE` は、DDL の積み方（表・SCHEMA・guarded・改名・DROP）に依らず受理する。版が食い違う portal でも受理する。
- 名前とメンバーシップは、占有中の Tx では共有 write txn から、それ以外は確定済みから引く。DDL を積んだ Tx は確定済みへ落ちない。
- 判定はセッションロールからの `SET` オプション付きの付与だけで行う。切り替えた後のメンバーシップの剥奪では、現在ロールを再検査しない。
- 後続文の主体ごとの受理は従来の後続文ゲートが決める。関係の DDL の後の ACL の対象は、ACL を write txn から読む（`acl_source_for_txn`・`function_acl_source_for_txn`）。
- SCHEMA の USAGE は、表の DDL だけの Tx では確定済みから引く。USAGE・メンバーシップを変える文は guarded の印を立て、読み取り元を write txn へそろえるか、後続文を閉じる。
- `DO`・PL/pgSQL 本体の中の `SET ROLE` は従来どおり `0A000`。

### ロール内部 ID の再利用の禁止

- 採番カウンタは write txn の中にあり、破棄した Tx で巻き戻る。`Storage` がプロセス内の下限（`RoleIdFloor`）を持ち、払い出しの時点で進める。次の ID はカウンタと下限の大きいほうで、確定するカウンタにも書く。桁あふれは拒否する。
- 払い出す経路は `create_role_in_txn` の 3 つ（`CREATE ROLE`、`IN ROLE`・`ROLE`・`ADMIN` つきの `CREATE ROLE`、users ファイルの起動時投入）。ダンプの復元は SQL の `CREATE ROLE` を通る。

### 切り替え中の現在ロールの実在確認

- ロールに束縛した全セッションが対象（改訂 #4713。#4354 の時点では、現在ロールがセッションロールと異なるセッションだけ）。実行・拡張クエリの Parse・Describe（文と portal の両方）・Bind・Execute・`COPY` の開始と確定の入口で、ID の実在を確かめる（確かめ方は下）。無ければ固定文言の `42501`、読み取りの失敗は `XX000`。解析に失敗する文も、構文の誤り（`42601`）以外は同じ `42501` にする（表・列の有無を返さない）。
- `SET ROLE`・`RESET ROLE`・`DISCARD ALL`・トランザクション制御は通す。`DISCARD ALL` は接続プールが接続を返すときに使うため通し、現在ロールはセッションロールへ戻る。Tx の中の `DISCARD ALL` は従来どおり `25001`。
- `SET CONSTRAINTS`・`DEALLOCATE ALL` は通さない（`42501`）。
- 実在確認は、Tx がロールの定義を変えた後だけ write txn を読み、それ以外は最新の確定済みを読む（改訂 #4713。以前は占有中の Tx なら write txn）。一時表の経路は、永続側のコアで先に確かめる。HTTP の表層には切り替えの経路が無い。
- 中断した portal の残りの行も、返す前の再検査で `42501`。PostgreSQL 17 との意図的な差（狭い側）で、`REVOKE` の反映と同じ扱い。
- PostgreSQL 17.11 の実測（使い捨てコンテナ。`SET ROLE gone` の後に別の接続が `DROP ROLE gone`）: 中断した portal は続きの行を返す。新しい `SELECT`（PUBLIC に付与した表）も成功し、`SELECT current_user` だけが `42704`。`RESET ROLE` で戻る。本実装はこの 3 つをどれも `42501` にする（`RESET ROLE` で戻るのは同じ）。
- 解析に失敗する文: 削除された現在ロールには、簡易クエリ・拡張クエリの Parse・`COPY` のどの入口でも、構文の誤り以外は `42501`。Tx の中の `SET ROLE` の後は、切り替えた後のロールと同じ Tx の付与・剥奪で判定する（試験は `sql4354_set_role_after_ddl.rs`）。
- 占有を待つ間の削除: 文の区間は、張るときに現在ロール（`StatementRole`）を必ず受け取る。占有を取った直後に、区間が判定し直さない理由を持つ文・要求が `PUBLIC` の付与で満たされる文でも ID の実在を確かめる。分割実行はチャンクの占有ごとに確かめ、削除されていれば権限の剥奪と同じ止まり方（最初のチャンクの前は `42501`、途中は `VD001`）にする。確かめる占有の入口と確かめない理由は `privilege-check-paths.md` の「占有を取る入口の一覧」。順番は、占有を取れなければ `55P03`、取れれば `42501` が先。DDL は、切り替え先で成功する形を作れず試験に含めていない（`CREATE` を `PUBLIC` に付与した SCHEMA の `CREATE TABLE` も `42501`）。
- 分割実行の取り消しの後始末の占有を待つ間の削除: 後始末は拒否し、commit 済みなら `VD001` を返してジョブを中断（`interrupted`）のまま残す。自動では掃除しない。権限のある側の `CANCEL PARTITIONED DML` で取り消し済みになり、同じ文の再実行は続きから完了する（取り消しの要求は記録に残らない）。権限の剥奪では後始末が通り、取り消し済み（`VD002`）になる（剥奪の扱いは変えていない）。
- 確かめ方: `SET ROLE` で指定した名前をセッションが持ち、(テナント, 名前) のキーを 1 件引いて、行の ID が現在ロールと一致すれば実在とする。行が無い・ID が違う（改名・同名の作り直し）ときは、`Storage` の覚え（Issue #4731。`role-privilege-model.md`「Issue #4731 実装記録」）を使い、覚えが無ければテナントの ID の走査に落とす。実在とするのはどの経路も ID の一致を表で確かめたときだけで、同名で作り直したロールは通さない。読み取り元は 1 つの write txn か 1 つの確定済みのスナップショット。索引は持たない。1 件引きが当たった場合は、同じ ID を持つ行が他にある破損（走査は検出する）を検出しない。
- 切り替えていないセッションは読み取りの前に戻るため増えない（ロールに束縛したセッションは Issue #4713 以降、切り替えていなくても確かめる。`role-privilege-model.md`「Issue #4713 実装記録」）。
- 走査に落ちるのは、切り替えた後に現在ロールが改名されたセッションと、削除されて拒否する文の、それぞれ最初の 1 回（改訂 #4731。以前は文ごと）。
- 実測（2027-01-01。test プロファイル〔最適化あり〕、同じ機械、自動コミットの `SELECT 1` を 500 回の 7 組の最小値。1 文あたり）:

| テナントのロール数 | 切り替えていない | 切り替え中 | 差 |
| ---- | ---- | ---- | ---- |
| 4 | 4.43 µs | 6.13 µs | 1.71 µs |
| 100 | 4.43 µs | 6.35 µs | 1.92 µs |
| 1,000 | 4.29 µs | 6.74 µs | 2.45 µs |
| 4,000 | 4.40 µs | 6.79 µs | 2.39 µs |

- 拡張クエリは Parse・Describe・Bind・Execute の段ごとに確かめるため、1 文の追加は段の数だけ重なる（段ごとの合計は未実測）。

### 拡張クエリの Parse の SCHEMA の USAGE

- DDL を積んだ Tx の Parse は、解析に成功した文の SCHEMA の USAGE を、Describe・Bind と同じ読み取り元で確かめる。同じ Tx の `REVOKE` を反映する。
- 残り: DDL を積んでいない Tx と自動コミットの Parse、および解析に失敗する Parse の応答の順番は Issue #4532 の範囲。

### 意図的な差（同じ Tx で新しい名前に作った表）

- 同じ Tx で**新しい名前**に作った表を切り替え先（ACL の対象）から参照すると `42P01`。同じ Tx で `GRANT` した後も `42P01`。同じ DDL を先に確定させた世界の `42501`・成功とは一致しない。受理の範囲を広げないための意図的な差（#4155・#4343 の規則のまま）。
- 確定済みにある名前を同じ Tx で `DROP TABLE` して作り直した表は、この差に当たらない。付与が無ければ `42501`、同じ Tx で `GRANT` すれば読める（どちらも先に確定させた世界と一致。旧い表への付与は引き継がない）。

### 切り替えた後に閉じる後続文

切り替えの有無に依らない従来の後続文ゲート。同じ DDL を先に確定させた世界とは一致せず、固定文言の `0A000` で Tx が失敗状態になる。

| 形 | 条件 | 分類 |
| ---- | ---- | ---- |
| 本体を持つ SQL 関数の最上位の呼び出し | DDL を積んだ Tx | 意図的な拒否（#3854 の記録） |
| ビュー経由の `INSERT`・`UPDATE`・`DELETE` | 権限の DDL を積んだ Tx で、権限を通る形 | 意図的な拒否（独自の read txn を開くため） |
| `DECLARE` | 権限・ポリシーの DDL を積んだ Tx で、権限を通る形 | 未対応（受け皿 #3533。#4355 で整理） |

### 検証

- engine: `sql_t40_up/sql4354_set_role_after_ddl.rs`（PG17 の実測と同じ形、オラクル〔表・ビュー・SEQUENCE・関数・`USING PLAN`・カーソル〕、3 テナント、巻き戻し、ID の再利用、削除された現在ロール、`DISCARD ALL`、Parse の USAGE、列数の誤りを返さないこと、未確定の DDL と他テナントの同名オブジェクト）、`catalog/role/tests.rs`（下限と桁あふれ、名前の手掛かり）、`core/writer_precheck_tests.rs`（占有を待つ間の削除）、`core/txn_duration_tests.rs`（時間の上限で終わった Tx の後の現在ロール）。
- wire-server: `wire_proto/sql4354_set_role_after_ddl.rs`（暗黙 Tx、`Sync` 区間、DDL より前の portal、別接続の `DROP ROLE`、中断した portal、`DISCARD ALL`）。

## 暗黙 Tx の占有の時点（Issue #4675）

SQL-31・WIRE-16 ポインタ。

| 形 | 占有を取る時点 |
| ---- | ---- |
| 複数文の簡易クエリ（`begin_implicit_transaction`・`begin_implicit_transaction_for`） | 最初の書きうる文（行を書く文・`DO`・ルーチンや採番を呼ぶ文・DDL・ロックの文）の実行の前 |
| 上の形で、接続の既定の分離レベルが `REPEATABLE READ` 以上 | 変えない |
| 自動コミットの文と `Sync` の区間 | 開始で取る（変えていない） |

- `SessionTransaction::begin_implicit` は開始で取る（開始の直後から共有 write txn を読む内部の経路が使う）。複数文の暗黙 Tx は `begin_implicit_deferred`。
- 占有を持たない間は、1 つの文の解析・判定・実行の前に読み取りスナップショットを開き直す。登録と読み取り集合は持たない。
- 書き込みの前の暗黙 Tx は、読み取りの権限を文の時点だけで判定する。
- 書きうる文（`EngineCore::takes_writer_at_start`）は、占有の前の事前判定の後、束縛と読み取りの前に占有を取る。読み取りを記録しないので、読んだ後では間の変更を見つけられないため。`nextval` を含む読み取りも同じで、行ポリシーと権限は占有の後の状態で読む。解析が展開したビューの定義が変わっていれば `40001`。
- 待機方針（`NOWAIT`・`SKIP LOCKED`）は、書く文が自分の指定で反映する。
- 時間の上限は、占有を待った時間だけ起点を後ろへずらす。占有は 1 回しか取らないので、ずらすのも 1 回。文の期限（`statement_timeout`）は変えない。
- 一意キー索引の作り直しは、暗黙 Tx の占有の取得では進めない。
