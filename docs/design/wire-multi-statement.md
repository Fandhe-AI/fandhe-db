# 簡易クエリのセミコロン区切り複数文実行

- ステータス: **Accepted（実装既定値）**
- 対応: Issue #938
- ポインタ: `docs/spec/04-behavior/wire-protocol.md` WIRE-16・`docs/spec/05-tasks.md` TASK-219
- 関連ポインタ: WIRE-4（1 メッセージ長上限）・SQL-8（許可リスト構造検証・単一文契約）・
  SQL-31（`BEGIN`/`COMMIT`/`ROLLBACK`。Issue #942 で実装済み）・RECOVER-12（複数文単位トランザクション・
  Issue #942・#1175 で実装済み）・ERR-1／ERR-2（`wire_code` 契約）

## 背景・目的

`'Q'`（簡易クエリ）本文全体を 1 文として `EngineCore::execute_sql_in_session`
へ渡す既存実装（TASK-73・WIRE-1）は、末尾の 1 個の `;` は許容するが、その後ろに
余剰トークンがあると `sql::allowlist::Parser::expect_end_of_statement` が
「複数文は未対応」として `42601` で拒否していた（SQL-8）。本 Issue は、1 つの
簡易クエリメッセージに含まれるセミコロン区切りの複数文を順に実行し、各文の
応答を順に返した後、`ReadyForQuery` を 1 回だけ返す（WIRE-16）。

## 分割の実装

分割・文種別分類は `crates/engine/src/sql/statement_splitter.rs`
（`split_statements`・`classify_statement`・`check_write_placement`）が担い、
wire 層（`crates/wire-server/src/simple_query.rs`）は SQL の字句知識を持たない
まま呼び出すだけの構成にした（既存の責務境界を維持）。

### 分割規則

- 字句走査は 5 状態（通常／`'...'`〔`''` エスケープ〕／`"..."`〔`""` エスケープ〕／
  `--` から `\n` または `\r` まで／`/* ... */`〔PostgreSQL と同じく入れ子を数える〕）。
  通常状態の `;` だけを区切りとし、コメント・引用の内部の `;` は区切りにしない
  （Issue #1175。従来はコメント・二重引用符を見つけると分割せず全文を `Single` に
  していた）。入れ子を数えないと `/* a /* b */ ; INSERT ... */` の `INSERT` が
  分割されて実行される（区切りの密輸）ため、深さを飽和演算で数える。
- 各断片は加工せず（コメントを除去せず）engine へ渡し、lexer がコメントを空白と同様に
  読み飛ばす（Issue #1346。従来はコメント・二重引用符識別子を `42601` で拒否していた）。
  コメントと `"..."` の終端走査は lexer と同じ関数（`lexer::line_comment_end`・
  `block_comment_end`・`quoted_identifier_end`）を共有し、分割器と lexer の解釈が
  食い違わないようにした。コメントと空白だけの断片（`SELECT 1; -- done` の後半）は
  空文として無視し、全体がコメントだけなら EmptyQueryResponse になる（拡張クエリの
  Parse も `lexer::is_effectively_empty` で同じく空文扱い）。
- 二重引用符識別子は、中身が引用符なしでもそのまま 1 個の識別子として字句解析できる語
  （英数字と `_` のみ・先頭は英字か `_`・予約語でない）に限って受理する。ビュー本体と
  CHECK 式は識別子を引用符なしで永続 SQL へ描画して再解析するため、中身を自由にすると
  再解析で別の文・別のトークンに化ける。それ以外（空・空白・`.`・`""`・予約語・非 ASCII）
  は `42601`（PostgreSQL との既知の相違。引用符なし識別子を小文字へ畳み込まない点も同じ）。
- **PostgreSQL と分割結果が食い違いうる構文では分割しない**（fail-closed）。
  未終端の `'...'`・`"..."`・`/* */`、通常状態の `$`（ドル引用）、E 文字列の接頭辞
  （`E'`／`e'`）を検出した場合は `SplitOutcome::Single` を返し、全文を engine へ
  そのまま渡す（lexer が拒否して `42601`、1 文も実行されない）。
  単体テスト（`statement_splitter.rs::tests` の
  `unterminated_constructs_and_ambiguous_syntax_fall_back_to_single`・
  `nested_block_comments_do_not_smuggle_a_statement` 等）と wire 結合テスト
  （`wire16_implicit_transaction.rs`）で固定した。
- 非空文（前後空白 trim 後）の上限は `MAX_STATEMENTS_PER_QUERY = 16`
  （実装既定値）。超過は `54000`（`PayloadTooLarge`）で 1 文も実行しない。
- 空文（`;;`・先頭の `;`・末尾の余剰 `;`・空白のみの区間）は無視する。
  非空文が 0 個なら `EmptyQueryResponse` を返す。
- 既存の単一文契約（`;` なし、または末尾に 1 個だけの `;`）は
  `SplitOutcome::Single` として元テキストを無加工のまま渡す。これにより
  単一文の応答バイト列・エラーコード・メッセージは構造的に不変のまま保たれる
  （`crates/wire-server/tests/wire16_multi_statement.rs::
  single_statement_behavior_is_unchanged` で固定）。

### 文種別分類と「書き込みは最後の 1 文のみ」の制約

明示トランザクション（`BEGIN`/`COMMIT`/`ROLLBACK`。SQL-31・TASK-221。Issue #942）
実装後は、複数文メッセージ内で `BEGIN` から `COMMIT`/`ROLLBACK` までの区間
（`Active` 相当）にある書き込み系文は位置に関わらず許可する。`BEGIN` を含まない
複数文メッセージでは、従来どおり「書き込みが最後の 1 文に限られる」形のみを
受理する（fail-closed のまま）。詳細な状態機械は
[`explicit-transaction.md`](./explicit-transaction.md) 参照。

判定の正は `crates/engine/src/sql/statement_splitter.rs` の `classify_statement`
（本節は要約。差異があればコードが優先）。

- `StatementEffect::ReadOnly`: `SELECT`（検索・集計・広域取得）・`EXPLAIN`・
  `SHOW`（`SHOW PARTITIONED DML`。Issue #1129）・`DECLARE`／`FETCH`／`CLOSE`
  （カーソル。WIRE-15）・`WITH`（非再帰 CTE。主クエリは広域取得に限る）・
  `COPY ... TO STDOUT`（Issue #1175）。
- `StatementEffect::SessionLocal`: `SET ...`・`RESET ROLE`（`CREATE FUNCTION` は UDF カタログへ書くため
  `Write`。Issue #2882）。
- `StatementEffect::TransactionControl(TxnControl)`: `BEGIN`／`COMMIT`／
  `ROLLBACK`（SQL-31・TASK-221）。`check_write_placement` がトランザクション
  状態を模擬する際の遷移点になる。
- `StatementEffect::Write`: `INSERT`（UPSERT 含む）・`UPDATE`・`DELETE`・
  `TRUNCATE`・`COPY ... FROM STDIN`（方向語なしを含む）・`CREATE FUNCTION`（Issue #2882）・DDL 系（`CREATE`・`DROP`・`ALTER`）・`CANCEL`、および読み取り専用・セッション局所・
  トランザクション制御のいずれとも判定できない未知の先頭語（fail-closed の既定。将来 engine に
  書き込み系構文が追加された場合に誤って許可しないための安全側の既定）。
- `StatementEffect::Rejected`: 字句解析に失敗する文、および字句解析には
  成功しても構造上どの `core.rs::execute_sql_in_session` の分岐にも到達し
  得ない先頭トークン形（`Token::Number`・`Token::Punct`・`Token::StringLiteral`・
  `Select` 以外の `Keyword`・`QualifiedIdent` 等）。実行すれば必ず
  `validate_sql` の許可リスト外（`42601`）で拒否され副作用が起きないため、
  位置に関わらず許可する（`check_write_placement` の対象外）。

`check_write_placement(stmts, initially_in_txn)` は、本メッセージの先頭文
実行前に接続が既に明示トランザクション中（`Active`）かどうかを
`initially_in_txn` で受け取り、`BEGIN` で「トランザクション内」、`COMMIT`／
`ROLLBACK` で「トランザクション外」という遷移をメッセージ内で先頭から模擬
する。トランザクション外で `Write` が最後の文以外の位置にある場合は
`0A000`（`FeatureNotSupported`）で 1 文も実行せずに拒否する。`COMMIT` は
トランザクション状態によらず必ず最後の文でのみ許可する（1 メッセージにつき
commit は高々 1 回という既存の不変条件を維持するため）。

## 原子性（暗黙トランザクション。Issue #1175）

`statement_splitter::plan_multi_statement(stmts, session_in_txn)` が、複数文
メッセージの実行方式を選ぶ。

| 条件 | 方式 | 挙動 |
| ---- | ---- | ---- |
| セッションが `Idle` でない（明示トランザクション中・`Failed`）、またはメッセージに `BEGIN`／`COMMIT`／`ROLLBACK` を含む | `Sequential` | 上記の `check_write_placement` をそのまま適用（従来と同一） |
| 書き込みが最後の 1 文だけ、または書き込みなし | `Sequential` | 文ごとの autocommit（従来と同一） |
| 上記以外（`Write` が最後以外にある） | `ImplicitTransaction` | メッセージ全体を 1 つの暗黙トランザクションで実行 |

- **既存経路を包み直さない**: `Active` の間は許可リスト内の文しか実行できないため、
  今動いているメッセージ（`SELECT ...; UPDATE ...` 等）を暗黙トランザクションで
  包むと `0A000` に後退する。`Sequential` が受理する形は必ず `Sequential` のまま残す。
- **暗黙トランザクションの開始点はメッセージの先頭**。メッセージ全体が 1 つのトランザクションに
  なる。単一ライタは `READ COMMITTED` では最初の書き込みの文で取り、それより前の読み取りは保持しない
  （Issue #4675。[explicit-transaction.md](explicit-transaction.md)「暗黙 Tx の占有の時点」）。既定の分離レベルが
  `REPEATABLE READ` 以上のセッションは開始で取る。保持時間は `max_duration`（20 秒）と文数上限 16 で有界。
- **状態機械**（`sql::transaction`）: `SessionTransaction::begin_implicit`（`Idle` から
  のみ）→ 各文を通常の `execute_sql_in_txn` で実行 → 最後の文の成功後に
  `commit_implicit`（遅延 `FOREIGN KEY` 検査・commit を 1 回）。エラー・上限超過・
  `operation_id` 再利用（`25000`）は `Failed` ではなく `Idle`（write txn を abort し
  ライタを解放）へ戻る。クライアントが `ROLLBACK` を発行できないため、`'E'` で固まらない。
  行・`operation_id` 台帳とも同一の write txn なので、ロールバックで一括して消える。
- **commit は最後の文の応答を書く前に、緊急応答登録の内側で 1 回だけ**行う
  （`run_statement_as` の `StatementRole::ImplicitFinal`）。これで RECOVER-6（commit
  後の panic への緊急応答）が commit 点を覆い、`_response_boundary` は変えずに
  「1 メッセージにつき commit は高々 1 回」が保たれる。commit に失敗した場合は
  `CommandComplete` を送らず ErrorResponse＋`ReadyForQuery('I')`。commit 後の応答
  エンコード失敗は「書き込みは確定したが応答はエラー」（既存の autocommit 単一文と
  同じ契約）。
- **原子的に実行できる複数書き込みは、明示トランザクションと同じ許可リストに限られる**
  （Issue #1179 で拡大済み）。`INSERT`（単一行・複数行・UPSERT）・`UPDATE`・`DELETE`・
  `TRUNCATE` と、全 DML の `RETURNING`（`UPDATE`・`DELETE` は Issue #1272、UPSERT は
  Issue #1273）を受理する。ファイル形 `INSERT` も Issue #1353 で受理に変わった（文の実行ディスパッチは
  起源を区別しない。`explicit-transaction.md`）。表・索引の DDL（`CREATE TABLE`・`DROP TABLE`・`ALTER TABLE` の一部・`CREATE INDEX`・`DROP INDEX`）は Issue #3313 で
  受理に変わった（明示 Tx と同じ入口を通る。`explicit-transaction.md`「#3313 の実装記録」）。後続の文が失敗すれば表・索引ごと
  メッセージ全体をロールバックする。VIEW・SEQUENCE・SCHEMA・型の DDL も Issue #3315 で受理に変わった（`explicit-transaction.md`「#3315 の実装記録」）。
  他種別の DDL（関数以外のカタログ。マテビューを含む）と、受理した種別の未対応の形は `0A000` で暗黙トランザクション全体を
  ロールバックする（fail-closed。許可リストが広がれば自動的に広がる。受け皿は #3533。#3311・#3316 の残り）。
- **書き込み済みテーブルの読み取り**: Issue #1179 で解消済み（未 commit 変更を反映して
  読む。キャッシュ・HNSW は使わず brute-force。`explicit-transaction.md` §6）。
  例: `INSERT INTO t ...; SELECT ... FROM t` は書き込み結果を読める。
- **fail-closed の不変条件**: `classify_statement` は未知の先頭語を `Write` とみなす。
  そのため `ImplicitTransaction` へ振り分けられ、`Active` の許可リストに一致しなければ
  `0A000` になる。未知の書き込み構文が autocommit で素通りする経路は生まれない。
  各文の後に暗黙トランザクションが `Active` のままかも確認する（後続の書き込みが
  autocommit で実行されないよう、失われていたら `XX000` で打ち切る）。
- **セッション状態**（`SET`／`CREATE FUNCTION`）は、失敗時にメッセージ受信前の
  スナップショットへ無条件に復元する（`MessageSnapshot` は `Active` → `Idle` の遷移で
  復元を省くため暗黙モードでは使わず、専用の `run_implicit_transaction` が担う）。
- 途中の文の緊急応答登録・障害注入点は、commit が起きないため設けない
  （`StatementRole::ImplicitIntermediate`）。

`Sequential`（`BEGIN` を含むメッセージ・書き込みが最後だけのメッセージ）では従来どおり、
先行文がエラーになれば書き込み文はまだ実行されておらず、最後の書き込み文自身が
エラーになればその文の redb トランザクションが単独で原子的に失敗する。

### セッション状態の巻き戻し

複数文メッセージの途中でエラーが発生した場合、`SET search_mode` によるセッション局所の変更と、
`CREATE FUNCTION` のセッションへの登録もメッセージ受信前の値へ巻き戻す
（PostgreSQL の暗黙トランザクション内で `SET` が巻き戻るのと同じ意味論）。
`execute_and_respond` が複数文モードへ入る際に `SessionState`（`Clone`
導出済み）のスナップショットを取得しておき、いずれかの文が失敗した時点で
復元する。単一文経路（`SplitOutcome::Single`）はこの clone を行わないため、
既存の単一文レイテンシ・アロケーションコストは不変。

### 制約を緩める条件（Issue #942・#1175 で緩和済み）

SQL-31（`BEGIN`/`COMMIT`/`ROLLBACK`）・RECOVER-12（複数文単位の
トランザクション機構の一部）は Issue #942 で実装済みとなり、`BEGIN` を含む
メッセージ内では「書き込みは最後の 1 文のみ」の制約を外した（上記
「文種別分類」節参照）。Issue #1175 で `BEGIN` を含まないメッセージも、書き込みが
最後以外にある形は暗黙トランザクションで原子的に実行する（上記「原子性」節）。
制御文を含むメッセージでの `check_write_placement`（`WriteNotLast`。`0A000`）は
従来どおり。

## 応答順序

各文の応答（`RowDescription`/`DataRow`*/`CommandComplete`、または
`ErrorResponse`）を順に送出し、`ReadyForQuery` は最後の文の応答にのみ付ける
（`crates/wire-server/src/simple_query.rs::Finish` 引数。`ReadyForQuery`／
`Continue` の 2 値）。途中の文がエラーになった場合は、その時点で
`ErrorResponse`＋`ReadyForQuery` を送って打ち切り、残りの文は実行しない
（`respond_error_and_ready` は `finish` に関係なく常に `ReadyForQuery` を
送る——途中エラーで打ち切るため、その時点で応答が確定する）。

`respond_command_complete`／`respond_query_result`／`respond_rows_with_tag`
はいずれも `StatementStatus`（`Completed`／`Failed`）を返し、複数文
オーケストレーション（`execute_and_respond`）がこれを見て次の文へ進むか
セッション状態を巻き戻して打ち切るかを判定する。単一文の応答バイト列
（`Finish::ReadyForQuery` 固定）は分割前と完全に同一。

## RECOVER-5/6 との関係

- `_response_boundary`（RECOVER-5 (3)。commit 成功境界と応答一意性）は
  `'Q'` 本文 1 通全体を覆ったまま変更しない。上記のとおり 1 メッセージに
  つき commit は高々 1 回に限られるため、既存の保証範囲をそのまま維持できる。
- 緊急応答の登録（RECOVER-6・`EmergencyResponseRegistration::register`）は
  文ごとに独立して張り直す（`run_statement` 内。旧 `execute_and_respond`
  本体から抽出）。書き込み文は最後の 1 文に限られるので、実質的に意味を
  持つのは最後の文の登録だけになる。
- 先行文の応答は `ResponseBuffer::push_frame`／`flush`（Issue #481）によって
  完全なフレーム単位でしかソケットに出ない。そのため、最後の文の commit 後に
  panic しても、緊急応答が書きかけのフレームに混入することはない（常に
  フレーム境界の後に続く）。

## スコープ外

- 拡張クエリプロトコル（WIRE-11）。
- `EngineCore::execute_sql`（非セッション API）・`execute_sql_in_session` の
  engine 側単一文契約。複数文対応は wire の `'Q'` 経路のみに実装し、
  `crates/engine/tests/rls_implicit.rs` の「`...; SELECT 1` → `42601`」という
  engine API 契約は不変のまま残す。
- HTTP／NoSQL 表層。SQL テキストを受けず束縛済み計画で動くため WIRE-16 の
  対象外であり、HTTP への射影変更もない。
- 3 クライアント e2e（`three_client_e2e.rs` 等）への追加は opt-in の任意
  追加に留め、本 Issue では必須にしない。
- 暗黙トランザクション内での表・索引・VIEW・SEQUENCE・SCHEMA・型以外の DDL（表・索引は #3313、VIEW・SEQUENCE・SCHEMA・型は #3315 で対応済み。他種別は #3316・#3311 が積む。`explicit-transaction.md` D5。それまでは現行の `0A000`）（`CREATE [OR REPLACE] FUNCTION` は Issue #2882 で対応済み。`udf-catalog.md`。COPY は Issue #1773 で対応済み。ファイル形 `INSERT` と書き込み済みテーブルの読み取りは
  #1179・#1353 の成果を自動的に引き継いで受理済み）。`BEGIN` より前の書き込みを明示ブロックへ昇格させる PostgreSQL の
  意味論（`INSERT; BEGIN; ...`）、lexer でのコメント・二重引用符識別子・ドル引用・
  E 文字列の受理、簡易クエリでの昇格は対象外のまま。拡張クエリプロトコルの Sync 単位の暗黙トランザクションは #4321 で実装済み（`wire-extended-query-bind-execute-sync.md` の「実装記録（#4321）」節。固定は `crates/wire-server/tests/wire_proto/wire11_idle_sync_implicit_txn.rs`）。

## COPY の文単位化（Issue #1175）

`COPY`（WIRE-17・TASK-220・Issue #939）は、従来は `handshake::post_auth_loop` が
メッセージ全文へ覗き見判定を適用して `crate::copy::run` へ分岐していたため、複数文
メッセージの 2 文目以降の `COPY` は `42601` だった。Issue #1175 で判定を文単位へ移し、
`simple_query::run_copy_statement`（状態検査＋`crate::copy::run`）が担う。

- `SELECT ...; COPY t FROM STDIN ...` → SELECT の応答、CopyIn、`COPY n`、`ReadyForQuery`
  （PostgreSQL と一致）。`COPY (SELECT ...) TO STDOUT; SELECT 1` → CopyOut、`COPY n`、
  SELECT の応答、`ReadyForQuery`（PostgreSQL と一致）。`copy::run` は `Finish` を受け取り、
  途中の COPY では `CommandComplete` の後に `ReadyForQuery` を送らない。
- `classify_statement` は括弧の深さ 0 で最初に現れる `TO` なら `ReadOnly`、`FROM`・
  どちらも無い場合は `Write`（fail-closed）に分類する。
- 暗黙トランザクション内の COPY（Issue #1773・WIRE-20 ポインタ）: `COPY t FROM STDIN ...; SELECT 1`・
  `INSERT ...; COPY t FROM STDIN` は暗黙トランザクションになるが、COPY の文で CopyIn／CopyOut へ入り、
  CopyDone の後に続きの文へ進む（当初は `0A000` で拒否していた）。最後の文が COPY のときの commit 位置・
  保留データの上限は [wire-copy-protocol.md](wire-copy-protocol.md) の「Issue #1773」節を参照。
  失敗時の原子性と `25P02` の整合は同ファイルの「Issue #1774」節。

## 挙動変化の明記（受理範囲の拡大）

以前は `42601` だった一部の入力が、本変更で受理側へ変わる（空文を無視する
帰結・単一文契約の外側を複数文経路が拾う帰結）。

- `SELECT 1;;`（末尾の余剰 `;`）・`;SELECT 1`（先頭の `;`）・`;`・`; ;`
  （非空文 0 個。`EmptyQueryResponse` を返す）。
- セミコロン区切りの複数文そのもの（本 Issue の主目的）。

これらはいずれも受理範囲の拡大であり、RLS・fail-closed・テナント境界の
契約を緩めるものではない（各文は独立に既存の許可リスト検証・RLS 暗黙適用を
通る）。

Issue #1175 による変化:

- 受理側へ変わるもの: 書き込みが最後以外にある複数文のうち、明示トランザクションと同じ許可リスト内の組み合わせ（`INSERT`・`UPDATE`・`DELETE`・
  `TRUNCATE`。従来 `0A000`）。コメント・二重引用符識別子を含むメッセージの
  分割（断片ごとの `42601`。従来はメッセージ全体で `42601`）。2 文目以降の `COPY`。
- エラーコードの位置・種別が変わるもの: 書き込みが最後以外にある複数文のうち暗黙
  トランザクションで対応できない形は、従来「1 文も実行せず `0A000`」だったが、
  対応できない文の位置で `0A000`（それ以前の文の応答は届き、全体をロールバックする）。
  通常状態に `$` を含むメッセージは分割されず全文が `42601`（従来は断片ごとに実行を
  試みた）。`COPY ...; 他の文`（COPY が書き込みの場合）は `42601` から受理（Issue #1773）。

## 検証

- `crates/engine/src/sql/statement_splitter.rs`（単体テスト）: 分割規則・
  文種別分類・書き込み配置検査・上限。
- `crates/wire-server/tests/wire16_multi_statement.rs`（層 A 結合テスト）:
  応答順序・エラー時の打ち切り・セッション状態の巻き戻し・RLS 不変
  （RLS-9/10 の応答同一性を含む）・単一文の既存挙動の不変性。
- `crates/wire-server/tests/wire16_implicit_transaction.rs`・
  `crates/engine/tests/wire16_implicit_txn.rs`: 暗黙トランザクションの原子的な commit・
  途中エラーでの全体ロールバック（行・`operation_id` 台帳・セッション状態）・
  `ReadyForQuery('I')`・RLS・区切りの密輸防止。`wire_fault_injection_cli.rs` は
  暗黙トランザクションの commit 後 panic の緊急応答が 1 回だけ送られること。
- `crates/wire-server/tests/recover12_explicit_txn_resend.rs`（Issue #1433）:
  暗黙トランザクション内の 0 行 `DELETE`（`RETURNING` 有無）の再送が台帳由来の
  `23505`・`ReadyForQuery('I')` になること、途中エラーで全体ロールバックされた場合は
  台帳が残らないこと。
- `crates/wire-server/tests/wire20_copy_atomicity.rs`（Issue #1774）: 暗黙トランザクション内の COPY の
  失敗要因 × 位置ごとのロールバックと、明示トランザクションの `Failed`／`25P02` の整合。
- 回帰: `crates/engine/tests/rls_implicit.rs`（engine API の単一文 `42601`
  契約）・既存 wire 結合テスト一式（`wire1_simple_query.rs` 等）・
  `wire_fault_injection_cli.rs`（commit 後 panic の緊急応答経路が文単位の
  登録でも成立すること）。

## 実装記録（#4570: 確認が取れない状態の `state` と状態バイト）

WIRE-16・WIRE-11・ERR-5・RECOVER-15 ポインタ。同期レプリケーションの確認が取れないときの欠陥が 2 つあった。

- engine: OID の予約（writer を取る前の独立した commit）の LSN が確認待ちの対象になっていた。最初の文が読み取り・失敗でも、本来の結果やエラーが `XX000`・`may_be_committed` に差し替わった。簡易クエリのほか、明示 Tx の最初の writer 取得、拡張クエリの Sync 区間、自動コミットの DDL も同じ
- wire: 確認が取れない分岐だけが Tx を失敗にせず、暗黙 Tx では `ReadyForQuery` が `T`、明示 Tx は `Active` のまま残った

判断（自動運転下の判断。オーナーの確認待ち）:

- 内部の commit（`commit_cleanup`・`commit_cleanup_then`。OID の予約・下限の運搬・matview の掃除）は確認待ちの対象にしない。変更ログ・LSN の採番は変えない
  - 利用者の commit の確認待ちは変わらない。内部の commit に依存する利用者の commit はより大きい LSN を持ち、その確認待ちが覆う
  - 予約が届かないまま昇格した場合の OID の再利用は、停止の印（`system-catalog-tenant-boundary.md` D4）が防ぐ
- wire は確認が取れない応答の前に `fail_unrecoverable` を呼ぶ（`respond_not_confirmed`）。修正後の通常の経路では届きにくいが、独立した commit が増えたときの守りとして残す
- 採らなかった案: 結果が `Err` なら wire 側で待たない。分割実行の DML はチャンクの commit 後に `Err` を返しうるため、確定の有無を断定する方向へ緩む

対象外:

- 内部の commit の後、利用者の commit の前に panic した場合の緊急応答・プロセス終了の判定（RECOVER-5・RECOVER-6）は変えない（対応しない）。panic 時に限った保守側の扱いで、緩めると確定の有無を断定する方向になる
- 同期の上限時間・設定は変えない（対応しない。Issue の指定）

試験: `wire_proto/wire16_sync_unconfirmed_state.rs`、`simple_query` と `commit_boundary` の単体テスト。
