# Changelog

`crates/engine`（`fandhe-db-engine`）・`crates/wire-server`
（`fandhe-db-wire-server`）の公開 API に影響する変更を記録する。
両クレートは同一バージョンで同期して公開する（`crates/wire-server/Cargo.toml`
の `engine` path 依存が完全固定バージョンで参照するため）。

## 0.2.0

### Security

- `SELECT` 権限の無いロールが、部分クエリ・カーソル・`UPDATE`／`DELETE` の条件・関数の本体などを通して、同じテナントの表の行を読める誤りを直した（PR #4695・SQL-40・RLS-12 ポインタ）。読めたのは同じテナントの表だけで、テナントの境界と行ポリシーは効いていた。あわせて、未修飾の名前が `search_path` の順に解決されず、別の SCHEMA の同じ名前の表を読むことがある誤りも直した。2026-11-02（PR #2864。名前の解決の誤りは 2026-10-21〔PR #2588〕）から PR #4695 までの main を自分でビルドし、ロールごとに `SELECT` を分けて運用している場合は、直した版へ更新する。**crates.io で公開した 0.2.0 のクレートには含まれない。** データや権限の設定の移行は要らない。範囲と確かめ方は [privilege-check-paths.md](docs/design/privilege-check-paths.md)「直した問題（PR #4695）」にある。

### Changed

- LATERAL を含むビューの依存先を、字句走査ではなく構文解析で列挙するようにした（Issue #4584・TABLE-18 ポインタ。[lateral-derived-table.md](docs/design/lateral-derived-table.md)「Issue #4584 追記」）。依存先の表が既に無いビューの参照は、`XX000` ではなく固定文言の `42P01` になる。もともと拒否していた一部の `CREATE VIEW` は、拒否の code・文言が変わる。
  BREAKING CHANGE: 構文の語と同じ綴りの引用つきの表（`"lateral"`）を LATERAL のビューが読むとき、その表の `DROP TABLE` などが `2BP01` などで拒否されるようになる（これまでは通り、ビューが読めなくなっていた）。
- 裸の `current_date`・`current_time`・`current_timestamp`・`localtime`・`localtimestamp` を値として読むビュー・マテリアライズドビュー（`ORDER BY`・`FILTER` など）は、作成の時点で拒否する（Issue #4662・SQL-37 ポインタ。[datetime-scalar-functions.md](docs/design/datetime-scalar-functions.md)「実装記録（#4662）」）。保存した本文は値の語を持てず、読むと `42703`・`42883` になるか、同名の列を読んでいた。列名だけが入る位置（`GROUP BY`・`DISTINCT` の 2 項目目以降など）の語は作成できる。例外として、次の形は列名の位置の語でも `42601` になる（列名を引用すれば作れる。以前の版が書き出した論理ダンプに裸のまま含まれる場合の復元も同じ）: `LATERAL` を含む本文の括弧の中の語（`ON (...)`・`WHERE (...)` など）と、集計の `FILTER` の中の副問い合わせの `GROUP BY` の語。
  BREAKING CHANGE: これらの `CREATE VIEW`・`CREATE MATERIALIZED VIEW` は `42601` になる（これまで作成の時点で `42703` などで失敗していた形と、matview で別の `42601` だった形を含む。文言は、列名なら引用する旨の固定文言）。同名の列を読んでいた定義を作り直すときは、列名を引用する。保存済みのビューの結果は変わらない。以前の版が書き出した論理ダンプに該当の本文が裸のまま含まれると、復元は `42601` になる（この版で書き出し直す）。
- 定数式（`VALUES`・`DEFAULT` など）の引用付きの `"current_user"`・`"session_user"`・`"user"`・`"current_role"`・`"current_catalog"` を、名前として読む（Issue #4662・SQL-37 ポインタ）。裸の語の結果は変わらない。
  BREAKING CHANGE: これらは `42601` でなく `42703`（列が無い）になる。PL/pgSQL の本体に直接書いた文は、`CREATE FUNCTION` の時点の `42601` でなく、作成できて実行時に `42703` になる。SQLSTATE で分岐する例外処理は結果が変わる。以前も今も文は成功しない。
- SQL の接続の受信の期限（トランザクションの時間の上限と、切断の前の読み捨ての時間）を、TLS の接続でも平文と同じに効かせるようにした（Issue #4710・SQL-31・WIRE-9 ポインタ。[explicit-transaction.md](docs/design/explicit-transaction.md)「5. 上限」）。期限を過ぎたときの応答（応答なしの切断）は変わらない。
- HTTP の接続の受信の期限（1 要求を受け取り終えるまでの期限と、切断の前の読み捨ての時間）も、TLS で平文と同じに効かせるようにした（Issue #4710・HTTP-10・WIRE-9 ポインタ。[tls-wire-connection.md](docs/design/tls-wire-connection.md)「HTTPS 表層」）。
- SQL の接続で、認証の完了までの時間に上限を付けた（Issue #4710・WIRE-5 ポインタ。[wire-connection-model.md](docs/design/wire-connection-model.md)「現状の防御機構」）。接続の受付から最初の `ReadyForQuery` までの受信が合計で 60 秒を過ぎると、応答なしで切断する（TLS ハンドシェイクを含む。起動オプションは無い）。読み取りタイムアウト（`--read-timeout-secs`）が先に来れば、これまでどおりそちらで切れる。
  BREAKING CHANGE: 読み取りタイムアウトを 60 秒より長くした構成でも、認証の完了までは 60 秒で切れる。`handshake::handle_connection*`・`server::accept_loop*` を直接呼ぶ組み込みの利用にも効く（読み取りタイムアウトを設定していないソケットも同じ）。
- 結果の送信中にも、トランザクションの時間の上限を効かせる（Issue #4714・SQL-31・SQL-38・WIRE-5 ポインタ。[explicit-transaction.md](docs/design/explicit-transaction.md)「5. 上限」）。
  BREAKING CHANGE: 上限（`--max-transaction-duration-ms`。既定 20 秒）を過ぎた後に送信の待ちが必要になったら、接続を閉じる。送信に失敗した接続は閉じる（拡張クエリを含む）。
  公開 API に、engine の `sql::writer_hold::WriterHold`（書き込みの占有を持つ間の、時間の上限の時刻を読む）と `SessionTransaction::writer_hold` を追加した。
- メッセージの受信中にトランザクションの時間の上限（`--max-transaction-duration-ms`）を過ぎたとき、メッセージが 2 秒の猶予の内に届き終われば接続を続けるようにした。`54000` は、その要求か次の文への応答で返る（Issue #4710・SQL-31・WIRE-11・WIRE-17 ポインタ。[explicit-transaction.md](docs/design/explicit-transaction.md)「5. 上限」）。簡易クエリ・拡張クエリ・`COPY FROM STDIN` で同じ。
  BREAKING CHANGE: 猶予の内に届き終わらなければ、FATAL の `54000` を返してから閉じる（これまでは上限の時点で応答なしで閉じていた）。`COPY FROM STDIN` の猶予は残りの全体で 1 回。
- 明示トランザクションの中の読み取りも、文の開始時点の確定済みの権限を満たすときだけ通すようにした（Issue #4726・SQL-39・SQL-40・RLS-12 ポインタ。[privilege-check-paths.md](docs/design/privilege-check-paths.md)）。
  BREAKING CHANGE: `BEGIN` の後に権限が取り消された文は `42501`、表が削除・改名された文は `42P01` になる。`BEGIN` の後に参照する表やビューの定義が変わった文は `40001` になる（拡張クエリの `0A000` を含む。`BEGIN` からやり直すと通る）。行の見え方に関係しない定義の変更（既定値・制約・一意索引など）でも、`READ COMMITTED` を含むどの分離レベルでも `40001` になる。対象は権限を判定するセッション（表の所有者と付与を受けたロールを含む）で、運用者・初期ロール・ロールに束縛しないセッションは、表の削除・定義の変更の応答が変わらない。開いている Tx の後の文には、表・列の権限の後の `GRANT` は効かない（PostgreSQL 17 との差）。
- 拡張クエリの `Sync` 区間の途中で `BEGIN` したトランザクションで、`SET ROLE` で切り替え中に `SAVEPOINT` を置くと `ROLLBACK TO SAVEPOINT` へ戻れないことがある不具合を直した（Issue #4354・#4713・SQL-39 ポインタ）。
- ログインしたロールが削除された後の接続は、以後の文を固定文言の `42501` で拒否するようにした（Issue #4713・SQL-39・SQL-40・RLS-12 ポインタ。[role-privilege-model.md](docs/design/role-privilege-model.md)「Issue #4713 実装記録」）。`SET ROLE NONE`・`RESET ROLE`・`DISCARD ALL`・トランザクション制御は通る。
  BREAKING CHANGE: ロールが削除された接続は、`SELECT 1`・`SHOW`・`current_schema()` や `current_catalog` などの関数・語だけの文・`PUBLIC` の表の読み取り・中断した portal・カーソルの続き・実行中の `COPY FROM` の確定も `42501` になる（HTTP のトークンも同じ）。組み込み利用で、実在しないロール ID を束縛したセッションと、ロールに束縛して解決テナント（`SessionState::bind_resolution_tenant`）を持たないセッションの Parse・Describe も `42501` になる。
  公開 API に、engine の `EngineCore::require_session_role_exists` を追加した。
- 接続の後に改名・削除されたロールと、ロール名を持たないセッションで、文ごとのロールの実在確認の時間がテナントのロール数に比例しないようにした（Issue #4731・SQL-39・RLS-12 ポインタ）。
  応答の変化: 同じテナントの別のロールの定義が壊れている場合に限り、改名後の接続は `XX000` でなく通り、削除済みのロールの接続は `XX000` でなく `42501` になる（名前の 1 件引きが当たる経路と同じ扱い）。
- ビューの本文が読む表の権限を、参照の時点のビューの所有者で判定する（Issue #4693・SQL-40・RLS-12 ポインタ。PostgreSQL 17 と同じ規則。求める権限の表と PG17 との差は [privilege-check-paths.md](docs/design/privilege-check-paths.md)「ビューの本文の権限」）。利用者に本文の表の権限を求めないのは変わらない。
  BREAKING CHANGE: ビューの所有者が本文の表に必要な権限を持たなければ、ロールに束縛したセッションの文は `42501` になる。初期ロール・`--ddl-allowed-users` の利用者・ビューの所有者本人が実行しても同じ。
  - ビューを読む `SELECT`・`EXPLAIN`・`COPY (SELECT ...) TO`・カーソルの宣言・部分クエリ・`INSERT ... SELECT`・`CREATE TABLE AS`・`CREATE MATERIALIZED VIEW` と、ビューを読むマテリアライズドビューの `REFRESH`（要るのは `SELECT`）
  - ビューを読む `SELECT ... FOR UPDATE`・`FOR SHARE` など（`SELECT` と `UPDATE`）
  - ビューへの `INSERT`・`UPDATE`・`DELETE`・`MERGE`（文がビューに求めるのと同じ権限。文が `INSTEAD OF` のトリガーで動くときは、表への書き込みの権限を求めない。`MERGE` はトリガーでは動かない）
  - 持ち越したカーソル（`WITH HOLD`）の、所有者が権限を失った後の `FETCH`
  - 書き込みの占有を待つ間に、ビューの所有者や、所有者の権限が変わった文（占有を取った直後に、実行する本文と最新の本文の権限を確かめる）
  - ビューを使う、解析が失敗する文（所有者が、本文の読む物のどれかに権限を 1 つも持たないとき。元の誤りの代わりに `42501` になる）
  直し方は 2 つある。ビューの所有者に表の権限を付ける（`GRANT SELECT ON docs TO view_owner;`。書き込むビューなら `INSERT` なども）か、表の権限を持つロールへ所有者を変える（`ALTER VIEW docs_v OWNER TO docs_owner;`）。入れ子のビューは、内側のビューごとに確かめる。
  所有者の権限が `--ddl-allowed-users` の指定だけに由来するビューは、所有者本人だけが使える。ほかのロールに使わせるには、所有者へ表の権限を `GRANT` する。
  所有者の記録が無いビュー（ロールに束縛しないセッションが作ったものなど）は、ビュー自身の権限だけを判定する。`ALTER VIEW docs_v OWNER TO docs_owner;` で所有者を設定するまで、本文の表の権限は判定されない。その本文が所有者のあるビューを読むときは、内側のビューの所有者の権限を判定するので、足りなければ `42501` になる（`LOCK TABLE` も同じ）。
- DDL を積んだ明示トランザクションでも `SET ROLE`・`RESET ROLE` を受理するようにした（Issue #4354・SQL-39・SQL-40・SQL-80 ポインタ。[explicit-transaction.md](docs/design/explicit-transaction.md)「#4354 の実装記録」）。
  BREAKING CHANGE: `SET ROLE` で切り替え中のロールが削除されると、以後の文は固定文言の `42501` になる（占有を待つ間の削除を含む。分割実行は途中なら `VD001`）。`SET ROLE`・`RESET ROLE`・`DISCARD ALL`・トランザクション制御は通る。以前は `PUBLIC` の権限で実行できた。
  公開 API に、engine の `EngineCore::check_current_role_for_portal_describe` を追加した。
- トランザクションの時間の上限（`--max-transaction-duration-ms`。既定 20 秒）を、書き込みの占有を持つトランザクションの文の実行中にも効かせるようにした（Issue #4661・SQL-31・SQL-46 ポインタ。[explicit-transaction.md](docs/design/explicit-transaction.md)「占有を持ち続けられる時間」）。これまで、占有を取った後の長い `SELECT`・`DO`・関数・`UPDATE` などは上限を過ぎても最後まで動き、ほかの書き込みを止め続けた。過ぎた文は `54000` で終わり、占有をその場で放す。`COMMIT` の中の遅延 `FOREIGN KEY` の検査と、占有を待つ間にも効く。一部の処理は、終わるまで止まらない（ベクトル索引の構築・索引を使う検索・近い順で `LIMIT` のある総当たりの距離計算など。Issue #4691 で扱う）。遠い順か `LIMIT` を省いた総当たりは、4,096 行ごとに確かめて止まる。
  BREAKING CHANGE: 書き込みの占有を持つトランザクションで、開始から上限を過ぎても成功していた文は `54000` になる（その後の文と `COMMIT` は、これまでも `54000` になっていた）。`ROLLBACK TO SAVEPOINT` では戻れず、ルーチンの `EXCEPTION` 節でも捕まえられない。明示トランザクションの文が占有を待つのも残り時間までになり、上限の内側で始まった文が待つうちに上限を過ぎると、占有が空くのを待って成功する代わりに `55P03` で失敗する（そのトランザクションの確定は、これまでも必ず `54000` だった。DDL はこれまでどおり `54000`）。長い文が要るなら上限を上げる。占有を持たないトランザクション（読み取り専用・まだ書いていない）の文は変わらない。
  BREAKING CHANGE: engine の公開 enum `InterruptReason` に `TransactionTimeout` を追加した（網羅 `match` の下流は腕の追加が必要）。
  動作の変更: 自動コミットを含むベクトル検索（距離計算の前後・索引の反復・再順位付けの前後）と、トランザクションの中の `COPY FROM` の確定の入口で、クライアントの切断と取り消しも確かめる（SQL-71 ポインタ）。これまでは文の期限だけを見ていた。止まった文は `57014` で終わる。
  動作の変更: engine の `TransactionLimits::max_duration` に、時刻で表せないほど長い値（`Duration::MAX` など）を渡すと、上限なしになる。これまでは、トランザクションの中の DDL と権限・ロールの文だけが `54000` で失敗していた。wire-server のフラグは範囲（100〜60,000 ミリ秒）を検証するので変わらない。
- `USING PLAN`（`EXPLAIN` と、`DO`・関数の本体の中を含む）が LLM の応答を待つ間にも、`statement_timeout`・取り消し・切断と、書き込みの占有を持つトランザクションの時間の上限を効かせるようにした（Issue #4661・SQL-31・SQL-71・PLAN-9 ポインタ。[explicit-transaction.md](docs/design/explicit-transaction.md)「占有を持ち続けられる時間」）。これまでは応答が返るまで止まらず、応答を少しずつ返す相手なら 30 秒を超えて待ち、占有を持つトランザクションはほかの書き込みを止め続けた。効くのは pg wire の接続と、engine をライブラリとして使い、期限か中断のスコープ（`DeadlineScope`・`InterruptScope`）を張るか明示トランザクションの中で実行する入口。HTTP（NoSQL）表層の `plan` 指定には `statement_timeout` も切断の検知も無いので変わらない（Issue #4716 で扱う。トランザクションを開かないので、占有は持たない）。
  BREAKING CHANGE: LLM を待つうちに `statement_timeout` を過ぎた文・取り消された文は、応答を待たずに `57014` で終わる（自動コミットの文も同じ）。占有を持つトランザクションが時間の上限を過ぎると `54000` で終わり、占有を放す。LLM 自体の時間切れと失敗は、これまでどおり `XX000`。ただし、失敗して戻ったときに期限か上限も過ぎていれば、`57014` か `54000` になる。
  公開 API: engine の trait `LlmClient` に `complete_interruptible` を、既定の実装つきで足した。既存の実装はそのまま動くが、待つ間は止められず、戻った直後に止まる。外部を待つ実装は、上書きして中断を確かめる。
  公開 API: `EngineCore::plan_query`・`plan_query_with_mode`・`plan_query_with_classification`・`plan_and_embed_query` は、期限か中断のスコープの中で LLM を待つうちに中断されると、`CoreError::Catalog(CatalogError::Interrupted(_))` を返す。型は変わらない。
- 大文字と小文字だけが違う名前の列・表（`val` と `"Val"`、`t` と `"T"`）が並ぶとき、別の列に書く・別の列や表を読む・行を書き飛ばす誤りを直した（Issue #4697・TABLE-6・TABLE-16・TABLE-45・SQL-62・SQL-68 ポインタ。直した箇所・残した箇所・動作が変わる文の一覧は [identifier-case-folding.md](docs/design/identifier-case-folding.md) §9）。対象は PL/pgSQL の `NEW."Val" := x`・`EXECUTE ... INTO r."Val"`・`%TYPE`・`%ROWTYPE`、トリガの `WHEN`、`LATERAL` の外側の列、データ変更 CTE、参照アクションの連鎖。公開 API と保存形式は変えていない。
  BREAKING CHANGE: `val` と `"Val"` の両方がある表では、`NEW."Val" := x` が `val` でなく `"Val"` に書く。どちらの綴りでもない `NEW."VAL" := x` は `42703` になる。PL/pgSQL の本体は呼ぶたびに読み直すので、保存済みの関数とトリガも更新した時点で変わる。
  BREAKING CHANGE: 引用なしで書いた名前の指す列も、次の 2 か所で変わる。(1) `%TYPE`: 列が `"Val" TEXT, val INTEGER` の順の表で、`t.val%TYPE` は `TEXT` でなく `INTEGER` になる（文字列を入れる関数は `22P02` で失敗するようになる）。(2) `LATERAL` の本文と `unnest` の引数から読む外側の列: 先に並ぶ列でなく、普通の列参照と同じ綴りどおりの列を読む。`a.k` は `k`、`a.K` は `"K"` になり、その綴りの列が無く大小だけ違う列が複数ある `a.VAL` は `42703` になる。保存済みのビューは、`a.k` のように修飾して書いたものだけが更新した時点で変わる。
  **外側の列を修飾せずに書いたビュー（`LATERAL (... WHERE x.n = k)`・`LATERAL unnest(arr)`）は、更新しても、ダンプして復元しても直らない。** 以前の版が、先に並ぶ列の名前（`a.K`）へ書き換えて保存しているため。保存されている本文からは元の綴りが分からないので、作ったときの SQL を `CREATE OR REPLACE VIEW` で流し直す（依存するビューと付与した権限は残る）。`DROP VIEW` と `CREATE VIEW` で作り直すと、依存するビューと権限も作り直すことになる。
  BREAKING CHANGE: `CREATE TRIGGER ... WHEN` の列名を、発火時と同じく小文字で確かめる。小文字の列が無い表（`"Val"` だけの表の `WHEN (NEW.Val > 0)`）は定義時に `42703`、小文字の列が生成列の `BEFORE` トリガは `42P17` になる。前者は以前も作れるだけで、発火する書き込みがすべて `42703` になっていた。該当のトリガは既存の DB に残っていてもそのまま開けるが、そのダンプの `dump-restore` は終了コード 1 で止まり、何も公開しない。大小だけ違う列が複数ある表の列を `a.VAL` のように別の綴りで読む `LATERAL`・`unnest` のビューも、復元が `42703` で止まる（既存の DB では、そのビューを読むと `42703`）。`WHEN` が読む列の `DROP COLUMN` は `2BP01`、`RENAME COLUMN` は `0A000` になる（以前は大文字を含む綴りで書くと通った）。
  更新の前に確かめる方法: 以前の版で `dump --schema-only` を `schema.sql` へ書き、`grep -E '^CREATE TRIGGER .*([Nn][Ee][Ww]|[Oo][Ll][Dd])\.[A-Za-z0-9_]*[A-Z]' schema.sql` を実行する。出たトリガのうち、小文字の列が無い表のものと、小文字の列が生成列で `BEFORE` のものが該当する。新しい版の `dump-restore` で別のファイルへ復元してみるのが確実。失敗の文言は番号だけを示すので、`grep -n '^-- @' dump.sql | sed -n <番号>p` で対象の行を探す。ほかの文（`NEW."Val" := x`・`%TYPE`・`%ROWTYPE`・`LATERAL`・`unnest`）は、大小だけ違う列や表の組がある DB だけが対象になる。組と、使っている関数・ビューの探し方は identifier-case-folding.md §9.6 にある。
  直し方: 復元を止めるビューは、以前の版で、読みたい列の綴りに直して `CREATE OR REPLACE VIEW` を流してからダンプする。トリガは、以前の版では `DROP TRIGGER` の後に `ALTER TABLE t RENAME COLUMN "Val" TO val` を実行してトリガを作り直す（列名を引用付きで使っている文も直す）。新しい版で DB をそのまま開いた後なら、トリガを残したまま改名できる。ただし、同じ列を `UPDATE OF "Val"` にも書いたトリガがあると改名は `0A000` になるので、先に `DROP TRIGGER` する。生成列を読む `BEFORE` トリガは、元の列を使う式（`g` が `v + 1` なら `NEW.v + 1`）に書き換える。
  大小だけが違う列がある表の `CHECK` は、使っていない側の列（`CHECK (val > 0)` に対する `"Val"`）を依存先に数えなくなり、`DROP COLUMN "Val"` が通る。以前の版で作った制約には余分な依存先が残って `2BP01` になるので、`ALTER TABLE t DROP CONSTRAINT ck` と `ADD CONSTRAINT ck CHECK (val > 0)` で作り直す（ダンプして復元しても直る）。
  BREAKING CHANGE: 大小だけが違う列がある表に新しい版で作った（復元した場合を含む）`CHECK` は、以前の版に戻すと、その表への `INSERT`・`UPDATE` が `XX000` で失敗することがある。以前の版で制約を作り直すと直る。
- 新しく作る `CHECK`・式索引・部分索引・行ポリシーの、整数どうしの算術を PostgreSQL 17 と同じく整数で計算する（Issue #4647・TABLE-16・INDEX-10・INDEX-11・RLS-13 ポインタ。[stored-definition-arithmetic.md](docs/design/stored-definition-arithmetic.md)）。以前の版で作った定義は、作り直すまで以前の計算のまま変わらない。関数の本体はまだ変えていない。
  BREAKING CHANGE: 新しく作る定義では `3 / 2` が 1.5 でなく 1 になる。検査に通る行・一意キーが重複とみなす行・ポリシーが見せる行と書かせる行が変わり、`smallint`・`integer`・`bigint` の範囲を超える中間値は `22003` になる。ポリシーの式が範囲外になる可視の行が 1 行でもあると、主キーの等値で 1 行を読む `SELECT` などを除き、その表への多くの文が `22003` で失敗する（ゼロ除算の `22012` は以前から同じ）。`ALTER POLICY` で `USING` か `WITH CHECK` を指定すると、指定しなかった式も合わせて新しい計算になる。
  動作の変更: 行ポリシーの式の評価が行の値を原因とするエラー（`22003`・`22012`、結果の長さの上限の `54000` など）になっても、ほかの条件で隠れると決まる行なら、文を失敗させずに行を隠す（以前の版で作ったポリシーも同じ）。評価の順も、`SELECT` のポリシーと `RESTRICTIVE` を先にした。見える行は変わらない。以前は最初に失敗した行で止まっていた文が、失敗する隠れた行があっても最後まで走査するので、そのぶん時間がかかる（失敗した行の条件の評価は最大で 2 回分。[row-security-policy-composition.md](docs/design/row-security-policy-composition.md)）。
  BREAKING CHANGE: 新しい計算の定義を 1 つでも作ったデータベースは、以前の版のバイナリでは使えない。`CHECK` のある表は読み書き、索引のある表は書き込みと `DROP INDEX`、ポリシーのある表はそのテナントの読み書きが `XX000` で失敗する。以前の版に戻す可能性があるなら、更新の前にバックアップを取る。
  BREAKING CHANGE: `dump` は新しい計算の定義の直前に `-- @typed ...` のコメント行を書く。`v3` を読める以前の版の `dump-restore` も、この行のあるファイルを終了コード 4 で拒否する。
  BREAKING CHANGE: engine の公開 enum `DdlObjectKind` に `TypedMark` を追加した。`export_schema_ddl`・`export_logical_dump` の出力を自分で流し直すコードは、この行を、追加した `ArithmeticDirectives::push_typed` で溜め、続く `CREATE` 文と一緒に `EngineCore::restore_definition` へ渡す。wire-server の `dump_file::StmtKind::from_ddl` は `Option<StmtKind>` を返すようになり（`TypedMark` は枠を持たないので `None`）、公開 enum `dump_file::Record` に `TypedMark` を追加し、`dump_file::FileError` から `TypedDefinition` を削除した（網羅 `match` の下流は腕の変更が必要）。
  公開 API に、engine の `restore_directive::TYPED_MARK_PREFIX`・`EngineCore::restore_statement`・`RestoredStatement` と、wire-server の `dump_file::FileWriter::typed_mark` を追加した。
  BREAKING CHANGE: 分割 DML（`PARTITIONED`）の途中か中断中に行ポリシーが作り直され、計算の仕方が変わったら、続きを実行せずに `22023`（commit 済みのチャンクがあれば `VD001`）で止める。以前の計算と新しい計算のポリシーが並ぶ表では、途中のポリシーの追加・削除・作り直しでも止まる。この版で実行中・中断中の分割 DML は、以前の版のバイナリでは再開できない（`22023`）。
- `dump-restore` は、`schema`・`foreign-key`・`row-security` の枠を、それぞれ要素の無い `CREATE SCHEMA`・外部キーの追加 1 つ・行セキュリティの有効化だけに絞った（Issue #4647・RECOVER-16 ポインタ。[logical-dump.md](docs/design/logical-dump.md) §16.4）。コメントに隠した `CHECK` の追加などを含む、手で書き換えたファイルを終了コード 4 で拒否する。`dump` が書いたファイルの復元は変わらない。
- 権限検査の対象の表を、実行する構文木から集めるようにした（SQL-40・RLS-12 ポインタ。[privilege-check-paths.md](docs/design/privilege-check-paths.md)「実行する構文木から集める対象」）。部分クエリ・カーソルの問い合わせ・書き込み文の中の問い合わせが読む表の `SELECT` を、実行の段でも確かめる。未修飾の表の名前は `search_path` の順に解決する（PostgreSQL 17 と同じ）。
- JOIN を持つ単一の `SELECT` の `WHERE` の最上位の `AND` の要素で、定数 `true` と `<列> = NULL` を受理した（Issue #4532・SQL-67 ポインタ。範囲と PG17 との差は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md)「P9 の実装（#4532）」）。引用付きの `"true"`・`"false"`・`"null"` は列参照のまま。公開 API の変更はない。
  BREAKING CHANGE: この位置の裸の `true`・`false`・`<列> = null` は定数の形として扱い、列を読まない。参照する表に `true`・`false`・`null` という名前の列がある文や、派生表・CTE・書き込みの文などの内側の JOIN では `42703` になる（これまで列を読んでいた形を含む）。保存済みのビュー・関数の本体も `42703` になる（列を読む意図なら `"true"` のように引用して作り直す）。
  BREAKING CHANGE: 単一の `SELECT` の JOIN のこれらの定数は `42703` から結果を返すようになる。
- 明示 Tx の `MERGE` の束縛が失敗するとき、束縛の誤りは `BEGIN` の時点と最新の両方の権限を満たすときだけ返す（Issue #4532・SQL-40 ポインタ）。公開 API の変更はない。
  BREAKING CHANGE: この場合、どちらかで権限が無ければ `42501` を返す。
- 明示 Tx の `COPY ... FROM STDIN` の開始は、表・列の権限を `BEGIN` の時点と最新の両方で判定する（Issue #4532・SQL-40 ポインタ）。公開 API の変更はない。
  BREAKING CHANGE: どちらかで権限が無ければ、開始で `42501` を返す。
- 準備した文の Execute の直前は、参照先の同一性より先に、今の定義と束縛のときに展開した本文の両方の権限を判定する（Issue #4532・SQL-40 ポインタ）。公開 API の変更はない。
  BREAKING CHANGE: 権限を満たさない場合は、参照先の状態による `0A000`・`54000` でなく、権限の判定の `42501`・`42P01` を返す。
- 明示 Tx の、実行する `EXPLAIN` の読み取りの文は、素の `SELECT` と同じく `BEGIN` の時点の定義で検証・計画する（Issue #4532・SQL-40 ポインタ）。公開 API の変更はない。
  BREAKING CHANGE: 誤りの SQLSTATE と計画の内容は `BEGIN` の時点の定義に対するものになる。
- 明示 Tx の実行しない `EXPLAIN` の検証が失敗するときの誤りは、権限を判定する時点（最新）の定義に対するものにした（Issue #4532・SQL-40 ポインタ）。公開 API の変更はない。
  BREAKING CHANGE: この場合の SQLSTATE と文言は、最新の定義に対するものになる。
- 明示 Tx の行ロック句（`FOR SHARE`・`FOR KEY SHARE`）を持つ文の解析の失敗は、`FOR UPDATE` と同じく `BEGIN` の時点と最新の両方の権限で判定する（Issue #4532・SQL-40 ポインタ）。公開 API の変更はない。
  BREAKING CHANGE: この場合、`BEGIN` の時点と最新のどちらかで権限が無ければ `42501` を返す。
- 解析の誤りより先に権限を判定する（Issue #4532・SQL-40・RLS-12 ポインタ。判定の順番と PG17 との差は [privilege-check-paths.md](docs/design/privilege-check-paths.md)「拡張クエリの Parse の権限の順番（Issue #4532）」）。参照する表のどれかに権限を 1 つも持たないロールには、解析が失敗する文でも `42501` を返す。拡張クエリ・簡易クエリ・`COPY`・PL/pgSQL と SQL の関数の本体で同じ。明示 Tx では、成功した文と同じ時点の権限で判定する。公開 API の変更はない。
  BREAKING CHANGE: ロールに束縛したセッションでは、参照する表のどれかに権限を 1 つも持たない文が解析で失敗したとき、元の誤りの種類（`42601`・`42883`・`42703`・`0A000` など）によらず `42501` になる。拡張クエリの Parse だけでなく、準備した文の Bind・Describe の中の束縛と解決のし直しの失敗、簡易クエリ（一時表を持つセッションの文を含む）、PL/pgSQL の本体の文、`COPY` も同じ。`DO`・関数・トリガの本体のデータ変更 CTE は、本体の検証でなく、その文を実行したときに `42501` になる（実行しなければ誤りにならない）。無い表だけを参照する文は `42P01` のまま。明示 Tx の簡易クエリで、`BEGIN` の後に別の接続が消した表へ書き込む文は、`BEGIN` の時点で権限の無かったロールには `42P01` でなく `42501` になる。PostgreSQL 17.11 は、表の権限が無くても Parse で型や構文の誤りを返す。
  BREAKING CHANGE: ロールに束縛したセッションの Parse は、文が参照する SCHEMA の `USAGE` が無ければ `42501` になる。表の権限だけがあるロールも、Describe・Bind でなく Parse で `42501` を受け取る。無い表（`s.nosuch`）も `42501`。PostgreSQL 17.11 の Parse も、どちらも `42501`（`TRUNCATE` だけは Execute で `42501`）。`USAGE` を付ける前に文を準備していた場合は、先に `GRANT USAGE ON SCHEMA s TO app` を実行してから準備する。
  BREAKING CHANGE: `search_path` に `public` が無いとき、ロールに束縛したセッションの、未修飾の `public` の表を参照して解析で失敗する文は、型の合わない文も構文の誤りの文も `42601` でなく `42P01` になる。表を引く前に見つかる構文の誤り（`SELECT id, FROM t` など）だけは `42601` のまま。PostgreSQL 17.11 の Parse は、型の合わない文は `42P01`、構文の誤りはすべて `42601`。`public` の表を読む意図なら `SET search_path = s, public` のように加える。
- 名前が `true`・`false`・`null`・`default`・`array`（大小を問わない）の表・列・ロールなどが 1 つでもあると、テナントの論理ダンプ全体が `name cannot be represented in SQL by this engine` で失敗する誤りを直した（Issue #4620・RECOVER-16 ポインタ。[logical-dump.md](docs/design/logical-dump.md) §5.1）。ダンプの形式と公開 API は変えていない。あわせて、以前の版が引用なしで保存した列 `"true"`・`"false"`（行値の比較の中など）を引用して書き、復元先のポリシーやビューの条件が真偽の定数に変わらないようにした（同じ意味で書けない本文は、種別を示して拒否する）。
  BREAKING CHANGE: 復元の文が受理しない名前（SCHEMA の中で構文の語へ改名した表・SEQUENCE、SCHEMA `authorization`、マテリアライズドビュー `concurrently`）があると、`dump` が終了コード 1 で失敗し、原因の語を示す。以前は `dump` が成功し、できたファイルを `dump-restore` が拒否していた。`dump --data-only` も同じ名前で失敗する。名前の直し方は §5.1 にある。
  `"true"`・`"false"` という列を使うポリシーのダンプは、PR #4678 から #4649 までの間の main のビルドで復元しない（真偽の定数と読み、所有者でない利用者に見える行が増える。公開した版は該当しない）。以前の版で作った `WHERE (true, a) = (true, 1)` の形のビューは、復元した後も `42703` で読めないので、いまの版で作り直す。
- `--ddl-allowed-users` のユーザーが `SET ROLE` で別のロールに切り替えている間は、元の権限ではなく切り替え先のロールの権限で判定する（Issue #4676・SQL-39・SQL-40・SQL-23・RLS-12 ポインタ。[role-privilege-model.md](docs/design/role-privilege-model.md)「Issue #4676 実装記録」）。PostgreSQL 17 と同じ動作。`SET ROLE` を使わない接続と、ロールの無いテナントの動作は変わらない。
  BREAKING CHANGE: 切り替えている間の DDL・`GRANT`・`REVOKE`・ロールとポリシーの操作・`REFRESH` と、切り替え先に権限の無い表などの読み書きは `42501` になる。`RESET ROLE` で元の権限に戻る。続け方は次のとおり。
  DDL は `RESET ROLE` してから実行する（例: `RESET ROLE; ALTER TABLE docs ADD COLUMN note TEXT;`）。切り替え先のロールで読み書きするなら、先に `GRANT SELECT, INSERT ON docs TO app` のように必要な権限を付ける。別のロールの所有物として作るために `SET ROLE app; CREATE TABLE docs (...)` としていた場合は、`CREATE TABLE docs (...); ALTER TABLE docs OWNER TO app;` に置き換える（スキーマは `CREATE SCHEMA s AUTHORIZATION app`）。
  BREAKING CHANGE: 切り替え先が別の `--ddl-allowed-users` のユーザーでも、DDL の権限は引き継がない。
  BREAKING CHANGE: engine の公開メソッド `SessionState::ddl_allowed` を無くし、`operator_privilege_active` に置き換えた。`SET ROLE` で切り替えている間は `false` を返す。
- 権限の無いロールの文が、拒否される前に書き込みの占有を取り、明示トランザクションを開いたままにすると別テナントの書き込みを止められる誤りを直した（Issue #4675・SQL-40・RLS-12・SQL-80 ポインタ。[privilege-check-paths.md](docs/design/privilege-check-paths.md)「占有の前の判定」）。`ALTER ... OWNER TO`・`DROP SCHEMA`・`ALTER SCHEMA ... RENAME`・`DROP FUNCTION`・`GRANT`・`REVOKE`・`ALTER DEFAULT PRIVILEGES`・`nextval`・`setval`・`INSERT ... VALUES` の中の SEQUENCE・`TRUNCATE ... CASCADE` は、ほかの書き込みの最中でも `55P03` でなく本来の `42501`・`42P01` などを返す。対象の無い `IF EXISTS` のように何も変えない文は、占有を待たずに成功する。`INSERT ... SELECT` の中の `nextval`・複数文の簡易クエリなどは #4675 で続ける。公開 API の変更はない。
- `LOCK TABLE` に権限の検査を足した（Issue #4675・SQL-38・SQL-40 ポインタ。モードと権限の表・PG17 との差は [privilege-check-paths.md](docs/design/privilege-check-paths.md)「`LOCK TABLE` の権限」）。これまでは対象に何の権限も無いロールでも成功し、ほかのテナントの書き込みを止められた。拒否は、書き込みの占有を取る前に返る。
  BREAKING CHANGE: ロールに束縛したセッションの `LOCK TABLE` は、対象の表に必要な権限が無ければ `42501` になる。既定の `ACCESS EXCLUSIVE` など `SHARE UPDATE EXCLUSIVE` 以上のモードは `UPDATE`・`DELETE`・`TRUNCATE`・`MAINTAIN` のどれか、`ROW SHARE`・`ROW EXCLUSIVE` はそれらか `INSERT`、`ACCESS SHARE` はさらに `SELECT` でもよい（いずれも表単位の付与。列だけの付与は数えない）。ロックだけを取らせるロールには `GRANT MAINTAIN ON t TO app`、行も変えるロールには `GRANT UPDATE ON t TO app` を実行する。`SELECT` しか持たないロールは `LOCK TABLE t IN ACCESS SHARE MODE` だけが通る。所有者とそのメンバー・`--users` で作った初期ロール・`--ddl-allowed-users` の利用者は、これまでどおり（`SET ROLE` で切り替えている間は、切り替え先のロールで判定する）。
  BREAKING CHANGE: ビューへの `LOCK TABLE` は `42809` でなく成功する。ビュー自身の権限に加えて、ビューの所有者が本文の表に同じモードの権限を持つことが要る（足りなければ、初期ロールが実行しても `42501`）。
- 書き込みの占有を待つ間に取り消された権限を、占有を取った直後に確かめ直す（Issue #4675・SQL-40・RLS-12 ポインタ。[privilege-check-paths.md](docs/design/privilege-check-paths.md)「占有の後の再判定」）。SQL と HTTP の書き込みは、待つ間に必要な権限が取り消されると `42501` を返す。明示トランザクションでも、直列化の衝突（`40001`）より先に `42501` を返す。自動コミットの `INSERT ... SELECT` は、待つ間に、読む表の読み取りに効く行ポリシー（`FOR SELECT`・`FOR ALL`）が変わると `40001` を返す。文を再実行すれば、新しいポリシーで読む。実行のときに決まる `SEQUENCE` の名前（`nextval($1)` など）は、待った後にもう一度解決し、別の `SEQUENCE` を指すようになっていれば `40001` を返す。公開 API の変更はない。
- 書き込みの占有を待つ間に、文が使うビューの定義が変わったら、その文を `40001` で拒否する（Issue #4675・SQL-31・SQL-40・TABLE-18 ポインタ。[privilege-check-paths.md](docs/design/privilege-check-paths.md)「ビューの定義の照合」）。所有者・権限だけの変更と、同じ定義での作り直しは、定義の変更として扱わない。
  BREAKING CHANGE: これまで成功していた文や、束縛の誤りを返していた文が `40001` になることがある。文（明示トランザクションの中ならトランザクション）を再実行すれば、変わった後の定義で動く。名前つきの準備済みの文は、定義の変更で結果の列が変わると `0A000` になる（準備し直す）。
- 引用付きの `"user"`・`"current_user"`・`"session_user"`・`"current_role"`・`"current_catalog"` を列名や別名に使い、条件に裸の `true`・`false` を書いたマテリアライズドビューがあると、テナントの論理ダンプ全体が `stored body cannot be restored with the same meaning` で失敗する誤りを直した（Issue #4620・RECOVER-16 ポインタ。[logical-dump.md](docs/design/logical-dump.md) §15.8）。ダンプの形式と公開 API は変えていない。
- 論理ダンプの形式を `v3` にし、`CHECK`・式索引・部分索引・行ポリシーの計算の仕方（計算の版）をダンプと復元で保つようにした（Issue #4647・RECOVER-16 ポインタ。[logical-dump.md](docs/design/logical-dump.md) §16）。`v2` のダンプはこれまでどおり復元でき、定義はすべてこれまでと同じ倍精度で計算する。
  BREAKING CHANGE: `dump` が書くファイルの見出しは `v3` になる。以前の版の `dump-restore` は `v3` を終了コード 4 で拒否し、何も公開しない。以前の版で復元する予定のダンプは、以前の版で取る。
  BREAKING CHANGE: 式を持つ定義の直前に、復元専用の指示 `RESTORE ARITHMETIC FLOAT FOR ...` が入る。SQL ではないので、ファイルを `psql` へ流すと構文エラーになる。これまで指示を含まなかった `--shared-only` のダンプも同じ。`psql` は既定ではエラーの後も続けて定義を作るので、流し込む場合は `-v ON_ERROR_STOP=1` を付ける。
  BREAKING CHANGE: `dump-restore` は、表の枠に書かれた `CREATE TABLE ... AS` を拒否する（`dump` は出力しない）。
  BREAKING CHANGE: engine の公開 enum `DdlObjectKind` に `Arithmetic` を追加した。`export_schema_ddl`・`export_logical_dump` の出力を自分で流し直すコードは、この指示と続く `CREATE` 文を、追加した `EngineCore::restore_definition` へ一緒に渡す。`ParsedCheck` は構造体リテラルで作れなくなった。wire-server の公開 enum `dump_file::StmtKind` に項目を追加し、`dump_file::MAGIC` の値を変えた（網羅 `match` の下流は腕の追加が必要）。
- 変更ログが有効な大きい表で、改名や型の変更の後の `INSERT`・`UPDATE`・`DELETE` が `54000` で失敗し続ける誤りを直した。外部キー用と GIN の索引は、作ると 1 commit の上限に当たるときは作らず、全行走査で同じ結果を返す。作る途中で文の期限と取り消しが効く。以前の版で改名して書き込めなくなった表も書けるようになる。外部キーの遅延検査が索引を作る場合は、`COMMIT` も `statement_timeout` と切断で `57014` になりうる。GIN 索引を作れなかった場合は、書き込みが成功した後に別の commit で少しずつ作り（成功した書き込みの応答が 1 回分まで遅れうる）、完成すると検索に使う。索引を作らない間は遅くなる: 大きさで作らなかった索引は書き込みのたびに数え直し、外部キーの判定と GIN の索引を使う `SELECT` は全行走査になる。覚えで索引を作らなかった Tx がなお大きさで拒否されたら覚えを外し、小さい索引は確定が続いた後にも作り直す。この作り直しの次の書き込みが大きいと、1 回 `54000` になりうる（再実行で通る）。保存形式は、GIN のマーカーに作りかけの値を足す（以前の版は完成と読まないので、作り直すかマーカーを消す）（Issue #4669・TABLE-17・INDEX-8 ポインタ。[key-gin-index-rebuild.md](docs/design/key-gin-index-rebuild.md)）。
- `CREATE INDEX ... USING gin` の列を `RENAME COLUMN` で改名した後、変更ログが有効な大きい表で、`INSERT` と `UPDATE` が `54000` で失敗し続ける誤りを直した（Issue #4669・INDEX-8 ポインタ。[key-gin-index-rebuild.md](docs/design/key-gin-index-rebuild.md)）。改名は GIN 索引を作り直さず、そのまま使う。変更ログが有効なときは、テナント数 × その列の GIN 索引数のマーカーが、同じ commit のほかの書き込みと合わせて 1 commit の上限を超えると、改名は `54000` で拒否される。保存形式と公開 API の変更はない。以前の版で改名して書き込めなくなった表と、外部キー用の索引は、この項目の対象外。
- 主キー・`UNIQUE`・一意索引の列を `RENAME COLUMN` で改名した後、変更ログが有効な大きい表で、`INSERT` と一意キーを変える `UPDATE` が `54000` で失敗し続ける誤りを直した（Issue #4661・TABLE-16・TABLE-38 ポインタ。[alter-table-rename-column.md](docs/design/alter-table-rename-column.md)「Issue #4661 追記」）。改名は一意キーの索引を作り直さず、そのまま使う。索引の作り直しは、接続の切断と `statement_timeout` で途中で止まるようになった。保存形式と公開 API の変更はない。以前の版で改名して書き込めなくなった表の回復は、次の項目で行う。
- 大きい一意キー索引（主キー・`UNIQUE`・一意索引）の作り直しが、変更ログの 1 commit の上限や `statement_timeout` に当たると、その表へ書き込めないままになる誤りを直した（Issue #4661・TABLE-16 ポインタ。[unique-index-split-rebuild.md](docs/design/unique-index-split-rebuild.md)）。大きい作り直し（1,024 行かキー 4 MiB を超えるもの。変更ログの 1 commit の上限を小さく設定していれば、この値も縮む）は、小さい commit に分けて進め、失敗しても進んだ分を残す。自動コミットの 1 文は、作り直した後に内部でやり直すので失敗を見せない。すでに書き込めなくなった表も、普通に書き直すだけで回復する。
  動作の変更: `COPY`・HTTP・公開 API・ルーチンやトリガを実行した文・複数文の簡易クエリ・1 つの Sync 区間の 2 文目以降は、大きい作り直しが要るときに 1 回だけ `54000`（固定文言）を返し、再試行で通る（これまでは、上限の内側なら文の中で作り直していた）。明示トランザクションの中の文は、これまでどおり文の中で作り直しを試み、`BEGIN` からの再試行で少しずつ進む（次の Tx の開始で進めるのは、直前に進めた後の短い休みの間を除く。休みは進めるのに使った時間の 10 倍で、5 秒まで）。時間の上限や `statement_timeout` で終わった文は、作り直しを少なくとも 1 行分進めてからエラーを返すので、短い期限でも再試行のたびに進む（その分、応答が期限より遅れることがある。その時点でほかの書き手が占有している回と、始まる前に時間の上限を過ぎていて何も実行しなかった文では進まない）。その文から `ROLLBACK TO` で復帰した明示トランザクションは、成功した `COMMIT` の後に同じ量を進めるので、`COMMIT` の応答が占有の待ち 2 秒・読み取り 1 秒と 1 commit の時間まで遅れうる（`COMMIT` の結果は変わらない）。取り消し・切断と、`23505` など作り直しと関係の無い失敗では進めない。1 文で 8 つを超える表の大きい作り直しが要る文も `54000` を返し、再試行で通る。ルーチンの `EXCEPTION` 節は、作り直しのための `54000` をどの条件名でも捕まえない。作り直しの途中の索引を以前の版で開くと、最初から作り直す。
  BREAKING CHANGE: 対象を省いた `ON CONFLICT DO NOTHING` は、重複して飛ばす行も `CHECK` 制約で検査し、違反を `23514` で拒否する（これまでは飛ばしていた。`CHECK` を衝突判定より先に評価する順は PostgreSQL と同じ。`NOT NULL` との順の差は残る。[sql-upsert.md](docs/design/sql-upsert.md)）。
- 順位付け窓関数を持つ JOIN の本文の選択リストに、pgjdbc の `getColumns` が併せる 3 形の式（`<列> OR (<列> = '<文字列>' AND <列>)`・`nullif(<列>, '<文字列>')`・`current_database()`）を受理した（Issue #4533・SQL-64・SQL-67 ポインタ。範囲と PG17 との差は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md)「P10 の実装（#4533）」）。公開 API の変更はない。
  BREAKING CHANGE: この形の文は `42601` でなく結果を返す。同じ形で列・型・上限に誤りがある文は、`42601` でなく `42703`・`42P01`・`42702`・`42501`・`0A000`（`text`・`boolean` でない列）・`54000` になる。
- 選択リストの相関 `ARRAY(SELECT ... FROM unnest(<外側の配列列>) WITH ORDINALITY ... ORDER BY <序数>)`（Django の制約の内省の形）を受理した（Issue #4533・SQL-62・SQL-67 ポインタ。範囲と PG17 との差は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md)「P10 の実装（#4533）」）。公開 API の変更はない。
  BREAKING CHANGE: この形の文は `0A000`・`42601`（外側が JOIN の形）でなく結果を返す。同じ形で名前・型・上限に誤りがある文は、`0A000`・`42601` でなく `42703`・`42P01`・`42883`・`42702`（`ORDER BY` が曖昧）・`42P10`（序数が範囲外）・`42501`（権限が無い）・`54000` になる。
- 所有者や権限が記録されたマテリアライズドビューを含むテナントの論理ダンプが、書き出しは成功するのに復元（`dump-restore`）で `42704` になる誤りを直した（Issue #4656・RECOVER-16 ポインタ。[logical-dump.md](docs/design/logical-dump.md) §15.6）。ダンプの形式は変えていないため、修正前に書き出したダンプもそのまま復元できる。公開 API の変更はない。
- `REFRESH MATERIALIZED VIEW` を実行できるロールを、所有者・`MAINTAIN` の保持者・初期ロールに限り、本文を実行者ではなく所有者で評価する（Issue #4665・SQL-40・RLS-12・RLS-13・TABLE-42 ポインタ。[role-privilege-model.md](docs/design/role-privilege-model.md)「Issue #4665 実装記録（matview の REFRESH）」）。これまでは DDL 権限のあるロールなら誰でも実行でき、`TO <ロール>` のポリシーで実行者にだけ見える行が、マテリアライズドビューを読むほかのロールへ見えていた。DDL 権限の無い所有者・`MAINTAIN` の保持者は、REFRESH できるようになった。公開 API に `EngineCore::restore_refresh_materialized_view` を追加した（論理ダンプの復元専用）。
  BREAKING CHANGE: DDL 権限があっても、所有者・そのメンバー・`MAINTAIN` の保持者・初期ロールのどれでもないロールの REFRESH は `42501` になる。続けて REFRESH させるロールには `GRANT MAINTAIN ON <マテリアライズドビュー> TO <ロール>` を実行する。`--users` で作った初期ロールは全員 REFRESH できる。
  BREAKING CHANGE: 所有者以外が REFRESH していたマテリアライズドビューは、次の REFRESH で中身が所有者に見える行に変わる。更新前の中身は所有者に見えない行を含みうるので、更新の後に一度 REFRESH する。
  BREAKING CHANGE: 所有者が本文の表・ビューの `SELECT` を持たないと、誰が REFRESH しても `42501` になる。所有者へ `GRANT SELECT` を実行する。所有者の権限の根拠が `--ddl-allowed-users` だけの場合は、所有者本人の REFRESH だけが通る。
  複数のテナントで共有するマテリアライズドビューの所有者は、作成したテナントの分だけ記録される。ほかのテナントではこれまでどおり DDL 権限で REFRESH でき、実行者で評価する。テナントごとに `ALTER MATERIALIZED VIEW <名前> OWNER TO <ロール>` を実行すると、そのテナントでも上の規則になる。DDL 権限の無い所有者・`MAINTAIN` の保持者は、共有するマテリアライズドビューの `WITH NO DATA` を実行できない（`42501`）。実体化の文脈を注入しない埋め込み利用では、共有していなくても同じ。
- 所有者の記録が無く、`TO <ロール>` のポリシーがある表を読むマテリアライズドビューを含む論理ダンプが、復元（`dump-restore`）で全体ごと `0A000` になっていたのを、そのビューとそれを読むビューだけを中身なし（読むと `55000`）で戻すようにした（Issue #4666・RECOVER-16 ポインタ。[logical-dump.md](docs/design/logical-dump.md) §15.7）。評価するロールを推測して中身を作ることはしない。名前と直し方（`ALTER MATERIALIZED VIEW ... OWNER TO` の後に `REFRESH`。所有者にするロールには、本文が読む表・ビューの `SELECT` が要る）を標準エラーに出し、終了コードは新しい値の 6 になる（公開は済んでいる）。ダンプの形式は変えていないので、修正前に書き出したダンプもそのまま復元できる。`EngineCore::restore_refresh_materialized_view` は、中身を作ったかどうかを表す `RestoredMatview` を返す。
  文脈を注入しない埋め込み利用では、DDL 権限の無い所有者・`MAINTAIN` の保持者の `REFRESH ... WITH NO DATA` を、SCHEMA 配下でも `42501` で拒否する。
- 引用付きの `"current_date"`・`"current_time"`・`"current_timestamp"`・`"localtime"`・`"localtimestamp"` を、常に名前として読む（Issue #4636・SQL-37 ポインタ。範囲と PG17 との差は [datetime-scalar-functions.md](docs/design/datetime-scalar-functions.md)「実装記録（#4636）」）。同じ名前の表・別名・列は、SCHEMA 配下の表の作成と PL/pgSQL の変数名を含めて、ほかの名前と同じく扱う。裸の 5 語の読み方（値の位置は値、`GROUP BY`・`DISTINCT`・JOIN・`UPDATE ... FROM`・`MERGE` などの列名だけが入る位置は同名の列）は変えない。
  BREAKING CHANGE: 引用付きの名前が今日の日時の値として読まれていた文の結果が変わる（集合演算の枝・`UPDATE ... FROM`・`MERGE` の代入などは、同名の列を読む）。
  BREAKING CHANGE: 関数の本体などの保存済みの定義に引用付きの 5 語を書いていた場合も、開き直すと名前として読む。同名の列が無ければ、今日の値を返さず `42703` などになる。今日の値が要る定義は、引用を外して作り直す。
  BREAKING CHANGE: `VALUES`・列の `DEFAULT` などの定数式の引用付きの 5 語は、`42601` でなく普通の名前と同じ `42703` になる。PL/pgSQL で同名の変数を `VALUES` に書く形は受理する。
  BREAKING CHANGE: 集計と併用する窓の `PARTITION BY`・`ORDER BY` に、同じ語を裸と引用付きの両方で書く形は `0A000` になる。どちらか一方の書き方にする。
  BREAKING CHANGE: 名前の位置に裸の 5 語を書く文（別名・表名など）を以前の版で実行した `OPERATION_ID` の再送は、別の文として `22023` になる。公開 enum `Token` に `TimeValue` を追加した（網羅 `match` の下流は腕の追加が必要）。
  論理ダンプは、同名の列を持つ表・ビューを書き出せるようになった（これまでは失敗した）。以前の版が引用を落として保存した `CHECK` の列名と、裸のままでは作り直せないビュー本文の列名は、引用して出す。
- 派生表を含む文の `WHERE` の最上位の `AND` の要素で `<列> LIKE $n` を受理した（Issue #4532・SQL-67・WIRE-12 ポインタ。位置と PG17 との差は [wire-extended-query-param-binding.md](docs/design/wire-extended-query-param-binding.md)「Issue #4532 追記」）。派生表と実表の JOIN の外側、JOIN を本文に持つ派生表の本文と外側で使え、順位付け窓関数（`row_number`・`rank`・`dense_rank`）を持つ本文でもよい。`CASE` の中の `$n` は受理しない。パターンの型は `text`、`NULL` の束縛は該当なし。順位付け窓関数を持つ本文の `<実表の列> = $n` も受理する。公開 API の変更はない。
  BREAKING CHANGE: これらの位置の `LIKE $n` と、順位付け窓関数を持つ JOIN の本文の `WHERE` の `<実表の列> = $n` は、`42601` から結果を返すようになる。これらの文で `bpchar` を宣言した `$n` と、整数の列の等値と `LIKE` の両方に使う `$n` は受理しない（`42601`・`42883`）。
- JOIN を本文に持つ派生表 1 つだけの `FROM` で、本文の `WHERE` の `<実表の列> = $n` を受理した。派生表を含む文の受理位置の `$n` は `NULL` を束縛でき、該当なしになる（Issue #4532・SQL-67・WIRE-12 ポインタ。[wire-extended-query-param-binding.md](docs/design/wire-extended-query-param-binding.md)「Issue #4532 追記」）。公開 API の変更はない。
  BREAKING CHANGE: 本文の `$n` と受理位置への `NULL` の束縛は、`42601`・`0A000` から結果を返すようになる。本文の受理位置の `$n` を持つ文で、比較相手の列が無い・曖昧な場合は `42601` から `42703`・`42702` になる。
- 集計とウィンドウ関数を併用する文の `WHERE` の `$n` で、`Describe(Statement)` が型の入力検査に落ちて失敗していたのを直した（Issue #4622・SQL-64 ポインタ。[wire-extended-query-param-binding.md](docs/design/wire-extended-query-param-binding.md)「Issue #4622 追記」）。公開 API の変更はない。
  BREAKING CHANGE: `GROUP BY` の無いウィンドウ併用文の `HAVING` より後ろの `$n` は、Parse で `42601` になる（整数列・文字列列では従来成功していた）。
- ENUM 型・ビュー・索引・SEQUENCE・matview の数の上限を、テナントの全 SCHEMA の合計と共有の `public` ごとに起動時の `--max-catalog-objects-per-tenant`・`--max-public-catalog-objects` で下げられるようにした（Issue #4551・SQL-46 ポインタ。[schema-limits-cli.md](docs/design/schema-limits-cli.md)）。未指定の挙動は変わらない。公開 API に `schema_limits::ObjectCountLimits` と `SchemaLimits::with_object_counts` を追加した。
  BREAKING CHANGE: ENUM 型の数の上限の超過は `42601` でなく `54000` になり、`CatalogError` は `Invalid` でなく `ViewLimitExceeded` になる。`SchemaLimitsRawFlags` にフィールドを 2 つ追加した（構造体リテラルで組み立てる下流は追記が必要）。
- 文の条件（`WHERE`・`HAVING`・`FILTER`・`ON CONFLICT DO UPDATE ... WHERE` など）と、集計・ウィンドウ集計の引数・集計の内側の `ORDER BY` の整数どうしの算術を、投影と同じく整数で計算する（Issue #4647・SQL-24・SQL-42・SQL-57・SQL-58 ポインタ。残る差は [select-distinct-on.md](docs/design/select-distinct-on.md) §11）。
  BREAKING CHANGE: **条件に整数の除算を使う `SELECT`・`UPDATE`・`DELETE` の対象の行が、エラーにならずに変わる。** `DELETE FROM t WHERE a / 2 = 1` は `a = 2` だけでなく `a = 3` の行も消す。小数で割りたい箇所は `a / 2.0` と書くこと。ビュー・マテリアライズドビュー・関数の中の文の条件も同じ（マテリアライズドビューの中身は次の `REFRESH` で変わる）。`REAL` どうしの演算は単精度で計算する。
  BREAKING CHANGE: `SMALLINT`・`INTEGER` の式を引数に取る集計を結果の列にすると、値と型が変わる。`sum(a / 2)` は `double precision` から `bigint`、`avg`・分散系は `numeric`、`min`・`max` は式の型になる。集計を読む式（`HAVING`・`ORDER BY`・`sum(a / 2) / 2` のような投影）は、`sum`・`min`・`max` を整数で、`avg`・分散系を倍精度で計算する。`BIGINT`・`REAL` の式の集計は値だけが変わり、型は `double precision` のまま。変わるのは最上位の文の結果の列だけで、派生表・CTE・部分クエリ・集合演算の枝・`WITH RECURSIVE`・関数の本文・カーソル・`COPY (...) TO`・`CREATE TABLE AS`・`INSERT ... SELECT`・`MERGE` の中と、`GROUP BY` とウィンドウ関数を併用する文・データ変更 CTE の主クエリ・行ロック（`FOR UPDATE` など）を付けた文の式引数の集計は、値も型も変わらない（受け皿 #4647）。
  BREAKING CHANGE: 条件・集計の引数の中間の値が式の型（`SMALLINT`・`INTEGER`・`BIGINT`）の範囲を超えると `22003` になる。`AND` は書いた順に評価するので、`a * 2 > 0 AND g = 2` は `g = 2` 以外の行の範囲外でも失敗する。行を絞る条件を先に書くこと。
  BREAKING CHANGE: 整数の算術を含む式索引・部分索引は、条件の絞り込みに使われず全走査になる（結果は正しい。`CHECK`・索引・関数の本体・ポリシーの式の計算はこれまでと同じ）。
  BREAKING CHANGE: 次の文は、更新前の `OPERATION_ID` の再送が `23505` でなく `22023` になる（どちらも二重には適用しない）。`22023` を見て新しい `OPERATION_ID` で送り直すと二重に適用されるので、更新をまたぐ再送は適用済みかを確かめること。(1) 述語形の `UPDATE`・`DELETE` と `ON CONFLICT DO UPDATE ... WHERE` のうち、条件の算術・関数の引数・条件式などの内側に `2.0`・`0.0` のような整数値の小数リテラルを含むもの（`a / 2.0 = 1`・`coalesce(d, 0.0) > 1`）。`a / 2` と `a / 2.0` を別の内容として区別するため。(2) `PARTITIONED` の `UPDATE`・`DELETE` のうち、条件に算術・`CASE`・`COALESCE`・`abs`・`GREATEST`・`LEAST` を含むもの。
  BREAKING CHANGE: (2) の `PARTITIONED` のジョブは、更新前に中断したものを更新後に再開できない（`22023`）。カーソルの前後で計算の違う行を変更しないため。更新の前に完了させるか、`CANCEL PARTITIONED DML` で取り消すこと。更新後も取り消しはできる。取り消しは適用済みの行を戻さないので、`SET n = n + 1` のような文を新しい `OPERATION_ID` で実行し直すと、適用済みの行へ二重に適用される。
  BREAKING CHANGE: 条件・集計の引数でのユーザー定義関数の結果は、`RETURNS` があれば宣言した型、無ければ `double precision` として計算する。`RETURNS int` の `f(a) / 2` は整数の除算、`RETURNS` の無い `f(a) / 2` はこれまでどおり小数を切り捨てず、`f(a / 2)` の実引数の計算もこれまでどおり。投影の計算は、本体の最上位が `abs`・`GREATEST`・`LEAST` で、別の引数の型を結果の型と取り違えていた形だけを直した。`CREATE FUNCTION lo(x, y) AS least(y, x)` の `lo(CAST(a AS int), d) / 2` は小数を切り捨てなくなり、整数と決められない結果を `%` の被演算子にする文は `42883` になる。
- `CHECK`・索引・ポリシー・関数の定義が、式の計算の仕方（計算の版）を持つようにした（Issue #4647・TABLE-16・INDEX-10・RLS-13・SQL-9 ポインタ。[stored-definition-arithmetic.md](docs/design/stored-definition-arithmetic.md)）。どの定義も計算はこれまでと同じで、文の結果は変わらない。保存済みの DB の形式も変わらず、索引の作り直しは起きない。公開 API に `sql::udf_call::ExprArith` を追加した。
  BREAKING CHANGE: `catalog::IndexExpressionDef`・`catalog::IndexPredicateDef`・`sql::udf_call::UdfDefinition` に `arith` フィールドを追加した（構造体リテラルで組み立てる下流は `ExprArith::Float` の追記が必要）。
- 失敗した明示トランザクションの Describe(Statement) と空文の Bind を PostgreSQL 17 に揃えた（Issue #4583・WIRE-11・SQL-31 ポインタ。[sql-cursor-with-hold.md](docs/design/sql-cursor-with-hold.md)「実装記録（#4583）」）。公開 API に `PreparedSql::returns_rows` を追加した。
  BREAKING CHANGE: 失敗した Tx で受理していた、結果列を持つ文の Describe(Statement) と空文の Bind が `25P02` になる。`$n` を持つ文と Parse 時にセッション TimeZone を読んだ文は、Parse の時点で Describe できなかった主体には、結果列を持たなくても `25P02` になる。
- 引用付きの `"null"`・`"true"`・`"false"` を、値を書く位置のどこでも列参照として読む（Issue #4620・SQL-25・SQL-26 ポインタ。残る拒否は [case-coalesce-nullif.md](docs/design/case-coalesce-nullif.md)「引用付きの列」）。以前は `coalesce`・`CASE`・CTE の本文などで `NULL`・真偽の定数になっていた。`sql::lexer::tokenize` は値の位置の 3 語を `Token::QuotedNull` で返す（名前の位置は `Token::Ident` のまま）。`tokenize_marked`・`tokenize_with_params` も、引用付きのどの語も名前の位置では `Token::Ident` で返す（値の位置の `"array"`・`"default"`・`"case"` は `Token::QuotedNull` のまま）。
  BREAKING CHANGE: これらを式に書いた `SELECT`・`UPDATE`・`MERGE`・SQL／PL/pgSQL 関数・`CHECK` などは列の値を使い、同名の列が無ければ `42703` になる。引用符を保って保存された既存のビューなどの結果も変わりうる。定数のつもりで引用符を付けていた場合は外すこと。`BOOLEAN` 列の `"true"`／`"false"` を値の式に置く形は `22000` になる。
  BREAKING CHANGE: 行ポリシーの `USING ("true")`・`USING (NOT "false")` などを列の値で判定する。以前は定数の真として保存し、全行を見せていた。保存済みのポリシーは定数のまま残るので、この形で作ったものは作り直すこと。以前の版へ戻すときは、戻す前にこの形のポリシーを消すか作り直すこと（以前の版は定数の真として読み、見える行が増える）。
  BREAKING CHANGE: 行値の比較 `(b, n) = ("true", 1)`、`INSERT ... VALUES` の `"true"`、`nextval`・`setval`・アドバイザリロック・`generate_series`・設定関数・`jsonb_path_*` の silent の引数、`CYCLE` 句の `TO`・`DEFAULT` の値の引用付きの 3 語を、定数として実行しない（列として読むか拒否する）。`USING OPERATION_ID "null"` は、`INSERT`・`UPDATE`・`DELETE`・`MERGE`・`TRUNCATE`・`CREATE TABLE ... AS` のどれでも、指定なしと読まず `42601` にする。以前の版が列 `"true"`・`"false"` を引用なしで保存した `CHECK`・索引・ビュー・標準形の関数本体は、引き続き列として読む。行値の比較の裸の `true`・`false` は、同名の列があっても真偽の定数として比べる。両辺とも裸の語の組（`(true, a) = (true, 1)`）も受理し、同名の列が無い表でも `42703` にしない。以前の版がこの組を含む定義を保存していた場合だけは、作り直すまで列として読む。以前の版が `CHECK`・索引の記録に数えた余分な参照は、読み込むときに外す。`(b, a) <> (true, 1)` の `CHECK` がある表の列 `"true"` は、改名・型の変更・削除ができる。
  BREAKING CHANGE: `CREATE SCHEMA s CREATE TABLE "array" ...` など、引用付きの予約語を名前にした SCHEMA の要素を、`public` ではなくその SCHEMA に作る。`"null"`・`"default"` は `42601` になる。
  BREAKING CHANGE: 引用付きの `"null"`・`"default"`・`"true"`・`"false"`・`"case"` を、文法が予約語を待つ位置で予約語として読まない。`IS [NOT] "null"`、列制約の `NOT "null"`、`ON DELETE SET "null"`、`ALTER COLUMN c SET "default"`、`PASSWORD "null"`、`GRANT ... WITH ADMIN "true"`、`DELETE FROM t WHERE "case" n WHEN ...`（`EXPLAIN`・`EXPLAIN ANALYZE` の対象にした形も同じ）、問い合わせと `MERGE` の `USING`・CTAS・`INSERT ... SELECT`・`COPY (SELECT ...)` の `"case" n WHEN ...`（裸の `CASE` の内側に書いた形も同じ）などは `42601`、トリガーの `WHEN (NEW.a IS NOT "null")`・`WHEN ("true")` は `0A000`、`SET role TO "default"` はその名前のロールの指定、`SET statement_timeout TO "default"` などは `22023` になる。以前は裸の語と同じに実行していた（`DELETE FROM t WHERE n IS NOT "null"` と `EXPLAIN ANALYZE DELETE FROM t WHERE "case" n WHEN ...` は行を消し、`SET role TO "default"` はロールを外していた）。本体にこの形を書いて作成済みの関数は、呼ぶと `42601` になる。保存済みのビュー・`CHECK`・行ポリシー・トリガーの条件と、`LANGUAGE` を書かない関数の意味は変わらない。`SET search_path TO "default"` は `default` という SCHEMA の指定になる。
  BREAKING CHANGE: `"array"`・`"null"`・`"default"` などを名前にした CTE と `public.` 修飾の同名を併記した問い合わせは、他の名前と同じく `0A000` になる。`CREATE FUNCTION ... BEGIN ATOMIC` の本体では、どの名前でも検査が外れて表ではなく CTE の行を返していたので、同じ `0A000` にする。この形で作成済みの関数は、作り直すまで CTE の行を返す。
  BREAKING CHANGE: `"null"`・`"array"`・`"default"`・`"case"` などの引用付きの予約語を名前にした表・列も、別名付きの `UPDATE`・`DELETE`、`DELETE ... USING`、CTAS の列名リスト、`OWNER TO`、CTE・サブクエリ・集合演算・関数の本文で、他の名前と同じに読む。これまで `42601` などで拒否していた書き込みが実行される。
  BREAKING CHANGE: 引用付きの `"null"`・`"true"`・`"false"`・`"array"`・`"default"`・`"case"` を含む文を、更新前と同じ `OPERATION_ID` で再送すると、別の文として `22023` になりうる。これらの語を引用付きで含まない文のハッシュは変わらない（裸の `true`・`false` や `'true'::boolean` を行値の比較に書いた文を含む）。ただし、列 `"true"` がある表で裸の `true` を列と読ませていた `DELETE FROM t WHERE (a, true) = (99, 1)` などは、照合の前に型の検査で拒否するので、再送の応答が `23505` から `42883` に変わる。どちらも二重には適用しない。
- 全テナントの表の合計が 1 万件を超えても、名前つき `SET CONSTRAINTS`・SEQUENCE の削除と改名・SEQUENCE を伴う `SET SCHEMA`・外部キーの参照先の検査・`DROP TABLE`・論理ダンプ・`Storage::list_tables` が失敗しないようにした（Issue #4550・TABLE-27 ポインタ。[schema-tenant-namespace.md](docs/design/schema-tenant-namespace.md)「追記（Issue #4550）」）。公開 API の形の変更はない。
- 単一表の `DISTINCT ON`・`ORDER BY` と集計文の `ORDER BY` の整数の式キーを、整数除算で計算する（Issue #4621・SQL-25・SQL-42 ポインタ。PG17 との差は [select-distinct-on.md](docs/design/select-distinct-on.md) §11）。走査の `ORDER BY` で列名に `+ - * / %` が続くキーを受理した。公開 API の変更はない。
  BREAKING CHANGE: 整数の式キーで返る行数・代表・順序が変わる。これまで成功した文が、中間の値のあふれで `22003` になることがある。`ORDER BY <列> <算術演算子> ...` は `42601` でなく結果を返す（集合演算の全体と `INTERVAL` のキーは `0A000`。CTE の本文や集合演算の全体などの入口も、関数で始まるキーと同じ応答になる）。集計文の `ORDER BY` で numeric の集計を読む式は SQLSTATE が変わる（`sum(b) + 1` は `22000` から `0A000`）。`INTERVAL` の集計を読む式も同じく変わる（`max(iv) - min(iv)` は `22000` から `0A000`）。`REAL` どうしの演算の式キー（`r + r`・`r * r`）も、倍精度でなく単精度で計算する。丸めで組や順序が変わり得て、単精度の範囲を超えると `22003` になる。
- 評価後射影形の本文（`ORDER BY`・`LIMIT`・JOIN・集合返却関数など）を持つ派生表の外側の `array_agg(<列>)`・`array_agg(CAST(<列> AS text))` と `bool_and`・`bool_or`・`every` を受理した。JOIN を本文に持つ派生表の直下の `LATERAL` を付けない `unnest` と、その本文の `SELECT *` も受理した（Issue #4533・SQL-62・SQL-64 ポインタ。範囲と PG17 との差は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md)「P10 の実装（#4533）」）。公開 API の変更はない。
  BREAKING CHANGE: 従来の `42601`・`0A000` の一部が結果を返す。拒否のままの本文は SQLSTATE が変わることがある。
- `current_schema()`・`current_schemas()` を派生表の中（組み込みの `generate_series` を本文に持つ形と、JOIN を本文に持つ形の `ON`・`WHERE`）で受理した（Issue #4530・TABLE-27 ポインタ。範囲と PG17 との差は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md)「P6 の実装（#4530）」）。公開 API の変更はない。
  BREAKING CHANGE: 従来の `0A000` が結果を返す。JOIN の入力の系列の派生表で受理しない形の 2 関数は、同じ `0A000` のまま文言が JOIN の入力の固定文言になる。
- `CREATE TABLE ... AS` の内側の `nextval`・`currval` を受理した（Issue #4587・SQL-52・TABLE-24 ポインタ。範囲と PG17 との差は [sequence-namespace-and-ledger.md](docs/design/sequence-namespace-and-ledger.md)「CTAS の内側」）。公開 API の変更はない。
  BREAKING CHANGE: これまで `0A000` だった形が値を消費して表を作る。これまで成功していた `WITH NO DATA` も、内側の SEQUENCE 名が不在なら `42P01`、SEQUENCE でなければ `42809` になる。
- JOIN の選択リストの `<列参照> = <定数>` を受理した（Issue #4532・SQL-67・TABLE-35 ポインタ。範囲と PG17 との差は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md)「P9 の実装（#4532）」）。公開 API の変更はない。
  BREAKING CHANGE: 従来の `42601` が結果を返すか、`0A000`・`42883`・`22003`・`42P01` などになる。
- 裸の `current_user`・`session_user`・`user`・`current_role`・`current_catalog` を、表を読む文と式の内側で値として読む（Issue #4609・SQL-39 ポインタ。範囲と PG17 との差は [role-privilege-model.md](docs/design/role-privilege-model.md)「Issue #4609 実装記録」）。
  BREAKING CHANGE: **引用しない列名 `user`（ほか 4 語）を条件に使う `UPDATE`・`DELETE` は、エラーにならずに対象の行が変わる。** `DELETE FROM t WHERE user = 'alice'` は列ではなく接続中のユーザー名と比べるため、`alice` のセッションでは全行を消し、ほかのセッションでは 1 行も消さない。更新する前に、列を指す箇所を `WHERE "user" = 'alice'` のように引用符付きへ直すこと。
  BREAKING CHANGE: 同名の列を裸の語で参照していたほかの文も、セッションの値になるか拒否される（`SELECT user` は値、索引キー `(user)`・`ON CONFLICT (user)`・JOIN の `ORDER BY` は `0A000`）。表名・別名・列リストなど名前の位置の裸の語は変わらない。値の位置に裸の語を持つ新しい定義（ビュー・`CHECK`・関数本体・`DO` など）は `0A000` で拒否し、保存済みの定義は従来どおり同名の列・引数・変数を読む。例外として、保存済みの関数でも `EXECUTE 'SELECT user FROM t'` のように動的 SQL の文字列に持つ裸の語は `0A000` になる（`"user"` と書く）。
  BREAKING CHANGE: 更新前に裸の語を列として含む文を実行した `OPERATION_ID` の再送は、別の文として `22023` になる。以前の版で書き出した DDL に値の位置の裸の語が残る場合は、復元が `0A000` になる（引用符を付けて復元する）。公開 enum `Token` に `SessionValue`、`ValueFunctionKind` に `CurrentUser`・`SessionUser`・`User`・`CurrentRole`・`CurrentCatalog` を追加した（網羅 `match` の下流は腕の追加が必要）。
- 裸の `current_user` などを、JOIN・`UPDATE ... FROM`・`DELETE ... USING`・`MERGE` の条件（列との比較）、JOIN の選択リスト、単一表の `IN`・`BETWEEN`、`INSERT ... VALUES` の要素でも値として読む（Issue #4609・SQL-39 ポインタ）。
  **挙動の変更**: これまで拒否していた文が実行される。`DELETE ... USING`・`MERGE`・`INSERT` などの書き込みは行を変える。
  BREAKING CHANGE: 公開 enum `InsertLiteral` と `VolatileColumn` に `SessionIdentity` を追加した（網羅 `match` の下流は腕の追加が必要）。
- `SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY` を、明示の `BEGIN` を伴わない文にも効かせた（Issue #4627・SQL-38・ERR-6 ポインタ。PG17 との差は [explicit-transaction.md](docs/design/explicit-transaction.md)「既定 READ ONLY の自動コミット・暗黙のトランザクション」）。公開 API に `SessionTransaction::enter_autocommit_block`・`leave_autocommit_block` を足した。
  BREAKING CHANGE: 既定を READ ONLY にしたセッションでは、これまで成功していた明示の `BEGIN` を伴わない書き込みが `25006` になり、`SHOW transaction_read_only` は `on` を返す。書き込むには、先に `SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE` か `RESET ALL` で既定を戻す。
- `AS` の無い `CASE` の既定の列名を、PostgreSQL 17 と同じく `ELSE` の式の名前（無ければ `case`）にした（Issue #4608・SQL-26 ポインタ。[case-coalesce-nullif.md](docs/design/case-coalesce-nullif.md)「既定の列名」）。`CASE` を包む `CAST` も同じ。公開 API の形の変更はない。
  BREAKING CHANGE: 結果・CTAS・新しいビュー・CTE の列名が `case` から変わる。同じ名前の `ORDER BY`・`DISTINCT ON` は入力列ではなく `CASE` の値を指し、同名の別の出力があれば `42702`、ウィンドウ関数との併用は `42601` になる。その名前を修飾付きと修飾なしの列キーの両方で書く形（`ORDER BY a, t.a`・`DISTINCT ON (a) ... ORDER BY t.a`）も `42601`。新しいビューは列名が重複すれば `42701`、既存ビューを同じ本文で `CREATE OR REPLACE` すると `42P16`。保存済みのビューと表の列名は変わらない。SQL／PL 関数の本文で列名 `"case"` を参照する形は書き換えが要る。
- `set_config()`・`current_setting()` の引数の引用付き `"null"`・`"true"`・`"false"` を、定数ではなく列参照として拒否するようにした（Issue #4597・SQL-43 ポインタ。範囲は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md)「P4 の実装（#4528）」）。公開 API の変更はない。
  BREAKING CHANGE: 従来は成功した形（`set_config('TimeZone', "null", false)` で既定へ戻す、`current_setting("null")` が NULL を返す、ルーチン本体の同じ形など）が `42601`・`42703`・`0A000` になる。もとから拒否だった形も、`UNION` の枝や定義の文脈などで SQLSTATE が変わる。
- `current_schema()`・`current_schemas()` を結合 DML（`UPDATE ... FROM`・`DELETE ... USING`）の `WHERE`、`MERGE` の `ON`・`WHEN ... AND`、JOIN の選択リストで受理した（Issue #4530・TABLE-27 ポインタ。範囲と PG17 との差は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md)「P6 の実装（#4530）」）。公開 API の変更はない。
  BREAKING CHANGE: 従来の `42601` が結果を返す。
- JOIN を本文に持つ派生表（列参照と `WHERE` だけの形。集合返却関数の派生表を入力にする JOIN も含む）と、派生表と実表の JOIN の外側の `WHERE` の `<実表の列> = $n` を受理した（Issue #4532・SQL-67・WIRE-12 ポインタ。範囲と PG17 との差は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md)「P9 の実装（#4532）」）。公開 API の変更はない。
  BREAKING CHANGE: 受理しない形の JOIN 本文の派生表は、`42601` から `0A000` になる。
- `SELECT` の JOIN の `WHERE` で、実表の整数列の等値を受理した（Issue #4532）。
  BREAKING CHANGE: 従来の `42601` が結果を返す。`OR` の下の整数の比較は `42601` のまま文言が変わる。
- `INSERT ... SELECT` の内側の `nextval`・`currval` を受理した（Issue #4587・SQL-80・TABLE-24 ポインタ。範囲と PG17 との差は [sequence-namespace-and-ledger.md](docs/design/sequence-namespace-and-ledger.md)「Issue #4587 実装記録」）。公開 API の変更はない。
  BREAKING CHANGE: これまで `0A000` だった形が値を消費して書き込む。
- `GROUP BY` を持つ JOIN の `DISTINCT ON` で、ON キーと `ORDER BY` に集計呼び出し 1 つ（選択リストに無い集計を含む）と `GROUP BY` キー列だけを読む組み込みの式を受理した（Issue #4586・SQL-25 ポインタ。判断は [select-distinct-on.md](docs/design/select-distinct-on.md) §10）。公開 API の変更はない。
  BREAKING CHANGE: 従来の `0A000`／`42601` が結果を返す。拒否のままの形も SQLSTATE が変わる（`GROUP BY` キー以外の列を読む式は `42803`、集計を含む未対応の `ORDER BY` キーは `42601` から `0A000`）。
- 派生表の本文で選択リストの `unnest`・`generate_subscripts` と JOIN の順位付け窓関数を受理した。単一表か JOIN を読む集合返却関数の派生表は JOIN の入力にもできる（Issue #4533・SQL-62・SQL-64 ポインタ。従来は `42601`）
  BREAKING CHANGE: 従来 `42601` だった形が結果を返す。該当する本文が CTE を読む形は `0A000` になる。
- 選択リストの `unnest`・`generate_subscripts`、`FROM` の `LATERAL` を付けない `unnest` と複数引数の `unnest`、JOIN の選択リストの順位付け窓関数を受理した（Issue #4533・SQL-62・SQL-64 ポインタ。範囲と PG17 との差は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md)「P10 の実装（#4533）」）。
  BREAKING CHANGE: 同じ名前のユーザー定義関数があるセッションでは、選択リストで列を引数にした `unnest`・`generate_subscripts` は `0A000` になる。JOIN の名前付きウィンドウは、`WINDOW` の定義に修飾した列を書ける。
- テナントで名前空間を分けた `pg_advisory_lock`・`pg_try_advisory_lock`・`pg_advisory_unlock`・`pg_advisory_unlock_all` を追加した（Issue #4531。範囲と PG17 との差は [advisory-lock.md](docs/design/advisory-lock.md)）。`READ COMMITTED` の明示 Tx は、表を読む前（`READ ONLY` は読んだ後でも）なら、ロックを取得した時点の確定状態から読み直す。
  BREAKING CHANGE: アドバイザリロックの関数名 11 個は予約名になり、同名の関数は作れない（保存済みの同名の関数は読み込まない）。公開 enum `sql::allowlist::SqlSurfaceError` に `DeadlockDetected`・`AdvisoryLockNotAvailable`、`error_format::ErrorClass` に `DeadlockDetected` を追加した（網羅 `match` の下流は腕の追加が必要）。
- 組み込みの整数 `generate_series` を FROM に持つ派生表（単独と JOIN の入力）と、`LATERAL generate_series(整数, array_upper(左側の配列列, 整数) [, 整数])` を受理した（Issue #4532・SQL-67 ポインタ）。系列の引数の UDF・WASM UDF は `0A000` に揃えた。JOIN の入力の派生表は、系列の列・序数列と定数配列の添字だけを受理し、`WHERE`・集計・ウィンドウ・`ORDER BY`・`LIMIT`・ほかの式は `0A000`。評価後射影形（ビュー・CTE・派生表の外側）の射影の出力行の大きさ（行とセルの固定分と本体の合計）が 1 GiB を超える文は `54000`。同名の `generate_series` を持つセッションの系列の派生表と LATERAL の系列は `0A000`。公開 API の変更はない。
  BREAKING CHANGE: `generate_series(1, idf(array_length(..)))`・`idf(cardinality(..))`（`idf` は `AS x` の宣言的 UDF）は `0A000` になる。
- `array_upper(配列, 次元)` を追加した（Issue #4532・TABLE-35 ポインタ。PG17 との差は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md)「P9 の実装（#4532）」）。
  BREAKING CHANGE: `array_upper` は予約名になり、同名の関数は作れない（保存済みの同名の関数は読み込まれない）。
- `current_schema()`・`current_schemas()` を書き込み文の式（`UPDATE`・`DELETE`・`RETURNING`・`ON CONFLICT DO UPDATE`・結合 DML・`MERGE`・データ変更 CTE の副文）と行ロック句つき `SELECT` で受理した（Issue #4530・TABLE-27 ポインタ。範囲と PG17 との差は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md)「P6 の実装（#4530）」）。公開 API の変更はない。
- `setval` の式に 2^53 を超える整数を渡す形が内部エラーにならず、値か定義済みの SQLSTATE を返すようにした。`abs` などの整数の式の `oid`・`reg*` への変換も内部エラーにしない（Issue #4599・SQL-80・TABLE-24 ポインタ。範囲と PG17 との差は [sequence-namespace-and-ledger.md](docs/design/sequence-namespace-and-ledger.md)「Issue #4599 実装記録」）。公開 API の変更はない。
  BREAKING CHANGE: `setval` の引数で `9223372036854775808` を被演算子にする整数演算は、字面の `0 - 9223372036854775808` を除き `22003`。型が合わない `setval` の引数は、評価時のエラーより先に `42883`。`INSERT`・`DEFAULT` で、評価されない引数に 2^53 超を含む整数の式は、整数除算になる。
- CTE・派生表・JOIN の評価済みの行に対する述語・集計が `XX000` になる不具合を直した（Issue #4598・SQL-62 ポインタ。範囲は [cte.md](docs/design/cte.md)「Issue #4598 追記」）。
  BREAKING CHANGE: `HALFVEC`・`INT8VEC`・`SPARSEVEC` などセルから写せない型の列の評価は、実行前に `0A000` になる（値がすべて NULL で成功していた文も含む）。
- `current_schema()`・`current_schemas()` を表を読む `SELECT`（選択リスト・`WHERE`・`JOIN` の条件）で受理した（Issue #4530・TABLE-27 ポインタ。範囲と PG17 との差は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md)「P6 の実装（#4530）」）。公開 API の変更はない。`current_schemas` の引数の引用付き `"true"`・`"false"`・`"null"` は、定数ではなく列参照として `0A000` にする（FROM の無い `SELECT` も同じ。従来は定数として値を返した）。
  BREAKING CHANGE: FROM の無い `SELECT` の `current_schemas("true")`・`("false")`・`("null")` は `0A000` になる。受理しない文脈の拒否の文言を `current_schema() is not supported in this context` に変えた。ビュー・matview の本文の 2 関数は、作成時に定義の形によらず `0A000` になる（保存済みのビューは参照・削除できる）。
- `current_schema()`・`current_schemas()` を `EXPLAIN`・`COPY (SELECT ...) TO`・`DECLARE ... CURSOR`・`INSERT ... SELECT`・`CREATE TABLE ... AS`・採番項目の式の内側と、値が左の `JOIN` の条件で受理した（Issue #4530・TABLE-27 ポインタ。範囲と PG17 との差は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md)「P6 の実装（#4530）」）。公開 API の変更はない。**挙動の変更**: 従来の `0A000`／`42601` が結果を返す。
- `SELECT DISTINCT ON` を `WITH` 主クエリ（派生表の外側を含む）とその JOIN・LATERAL の内側・CTE→CTE の連鎖・`GROUP BY`（サブクエリ内側・CTE 本文・派生表・集合演算の枝・JOIN も。`ROLLUP` 系は JOIN を除く）との併用、FROM なしと集合演算の定数枝の `ORDER BY`・式キーで受理した（Issue #4586・SQL-25 ポインタ。判断は [select-distinct-on.md](docs/design/select-distinct-on.md) §9〜§11）。公開 API の変更はない。**挙動の変更**: 従来は `0A000`。ビュー本文の非相関 LATERAL の内側の `DISTINCT ON` を持つ `CREATE VIEW` は、従来の受理から `0A000` になる。その形で保存済みのビューは従来どおり参照でき、依存検査を通る DDL も変わらない。 あわせて、`DISTINCT ON` で未知列（投影・`WHERE`・`ORDER BY`・ON）と `ORDER BY` 先頭不一致が同時にある文は、FROM の公開列名が静的に決まる場合に `42P10` から `42703` に変わる（`WITH` 主クエリ・単一表・ビュー・派生表・集合演算の枝）。大文字の列名や裸の `current_user` のように本実装が列として解決できない名前も同じく `42703` になる（PostgreSQL との差。§9）。FROM なしの `DISTINCT ON` の文字列・`NULL`・小数のリテラルの ON キーは `42601`。
- `DISTINCT ON` を持つ非集計の JOIN で、ON キーと `ORDER BY` に式を受理した（Issue #4586・SQL-25 ポインタ。判断は [select-distinct-on.md](docs/design/select-distinct-on.md) §7）。公開 API の変更はない。**挙動の変更**: 従来は ON キーが `0A000`、`ORDER BY` が `42601`。`DISTINCT ON` の無い JOIN の式 `ORDER BY` は `42601` のまま。 引用付きの列 `"true"`・`"false"`・`"null"` は、`DISTINCT ON`／`ORDER BY` のキー位置で列参照として読む（JOIN の式キーのほか、単一表・派生表・LATERAL・`GROUP BY` 併用で `coalesce("null", ...)` 等のキーを `NULL` リテラルとして読んでいた場合は結果が変わる。CTE の本文は従来どおり）。引用なしの `CURRENT_DATE` 等だけの JOIN のキーも受理する。
  BREAKING CHANGE: `DISTINCT ON` のキーとその `ORDER BY` の引用付き `"true"`・`"false"`・`"null"` は列参照になり、`coalesce("null", ...)` などをリテラルとして読んでいた文は結果が変わる（CTE の本文は従来どおり）。
- 一般の設定の `SHOW`・`SET`・`RESET` と `pg_is_in_recovery()` を受理した（Issue #4529・SQL-43 ポインタ。範囲と PG17 との差は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md)「P5・P8 の実装（#4529）」）。変えられるのは `application_name`・`client_min_messages`・`extra_float_digits`・`IntervalStyle`・`standard_conforming_strings`（`set_config` はこれと `TimeZone`）。`client_min_messages` は通知の下限として作用する。起動パラメータの `application_name` は表示専用の値として `SHOW`・`current_setting` が返し、`RESET` の戻り先になる。
  BREAKING CHANGE: 公開 enum `sql::allowlist::Statement` に variant `ShowSetting`・`SetSetting`、`sql::SqlOutcome` に `SetSetting` を追加した（網羅 `match` の下流は腕の追加が必要）。`pg_is_in_recovery` は予約名になる。一覧に無い名前の `SHOW` は `42601` ではなく `42704` を返す。公開 API に `sql::session_settings::SettingKey`・`notice::MinMessages`・`notice::StatementNotices::enter_with`・`sql::mode::SessionState::client_min_messages`・`sql::mode::SessionState::apply_startup_application_name` を追加した。
- `EXPLAIN`・`EXPLAIN ANALYZE`・`COPY (SELECT ...) TO STDOUT` の内側で、永続表の採番つき単一表走査を受理した（Issue #4587・SQL-40・SQL-80・TABLE-24 ポインタ。範囲と PG17 との差は [sequence-namespace-and-ledger.md](docs/design/sequence-namespace-and-ledger.md)「Issue #4587 実装記録」）。公開 API に `sql::mode::SessionState::set_copy_binary_support` を追加した。**挙動の変更**: 従来の `0A000` が結果を返し、`EXPLAIN ANALYZE`・`COPY` は値を消費する。`engine` を直接使う呼び出し元は、採番つきのバイナリ形式の `COPY TO` の前にこのメソッドで出力できる列の判定を渡す（未設定は `0A000`）。あわせて、関数の EXECUTE 権限の無い主体の `COPY`（採番の無い形も）を素の `SELECT` と同じく `42501` で拒否する。
- 一時表の単一表走査の `nextval`・`currval` を受理し、定数の `NULL` との演算・単純形 `CASE`（被演算子が定数の `NULL`、または比較値がすべて定数の `NULL`）・`NULLIF` で PostgreSQL が呼ばない採番を行わないようにした（Issue #4587・SQL-40・TABLE-24・TABLE-44 ポインタ）。公開 API の変更はない。**挙動の変更**: 一時表の採番が `0A000` から結果を返す。`NULL::int + nextval('s')` などは値を消費しない。
- `SELECT` の中の採番の受理を広げた（Issue #4587・SQL-40・SQL-80・TABLE-24 ポインタ。範囲と PG17 との差は [sequence-namespace-and-ledger.md](docs/design/sequence-namespace-and-ledger.md)「Issue #4587 実装記録」）。行に依存する式、`CASE`・`COALESCE` の枝、`FROM` なしの `WHERE`、採番項目を参照する `ORDER BY`、`WITH TIES`、行ロック句を受理する。あわせて `setval` の `NULL`・定数式・`EXECUTE ... USING` の引数を受理する。公開 API の変更はない。**挙動の変更**: 従来の `0A000` が結果を返す。`SELECT setval('s', 50, 1)` は `0A000` ではなく `42883`。
- `version()`・`current_database()`・`current_setting()`・`set_config()` を FROM の無い `SELECT` で受理した（Issue #4528・SQL-43 ポインタ。範囲と PG17 との差は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md)「P4 の実装（#4528）」）。`set_config` で変えられるのは `TimeZone` だけ。起動パラメータ `database` を `current_database()` の値にする。
  BREAKING CHANGE: 4 名は予約名になり、同名の関数は作れない（保存済みの同名の関数は読み込まない）。公開 enum `sql::allowlist::SqlSurfaceError` に variant `UndefinedSetting` を追加した。`database` を重複指定した StartupMessage は拒否する。公開 API に `sql::session_settings`・`SessionState::bind_database_name`・`SessionState::current_database` を追加した。
- `OPERATOR(pg_catalog.~)`（`~*`・`!~`・`!~*` も）と `COLLATE pg_catalog.default`／`"default"` を受理するようにした（Issue #4527・SQL-55・TABLE-28 ポインタ。範囲と PG17 との差は [regex-matcher.md](docs/design/regex-matcher.md)・[icu-collator-adoption.md](docs/design/icu-collator-adoption.md)）。一覧外の `OPERATOR()` と索引要素の `default` は `0A000`。
  BREAKING CHANGE: 公開 enum `collation::Collation` に variant `Default` を追加した（網羅 `match` の下流は腕の追加が必要）。
- `UPDATE ... FROM`・`DELETE ... USING`・`MERGE` の `RETURNING` の式で、VECTOR・HALFVEC・INT8VEC・BIT の source 列を `SELECT` が受理する位置で参照できるようにした（Issue #4588・SQL-53・SQL-79 ポインタ。範囲は [sql-returning.md](docs/design/sql-returning.md)「Issue #4588」）。公開 API の変更はない。**挙動の変更**: 従来 `0A000` だった文が対象行を書き換える。結合 DML の `RETURNING` の `<列> <距離演算子> <文字列>` は従来の `42601` から受理または `0A000` になる。
- `RESET ALL` と `DEALLOCATE ALL` を受理した（Issue #4575・WIRE-27 ポインタ。範囲と PG17 との差は [discard-all.md](docs/design/discard-all.md)「実装記録（#4575）」）。`RESET ALL` は設定だけを起動時の値へ戻し、`DEALLOCATE ALL` は名前付きの準備済み文を消す。あわせて、先行 Execute のある Sync サイクルへ割り込んだ簡易クエリの `DISCARD ALL` を `25001` にした。
  BREAKING CHANGE: 公開 enum `sql::allowlist::Statement`・`sql::SqlOutcome` に variant `ResetAll`・`DeallocateAll` を追加した（網羅 `match` の下流は腕の追加が必要）。割り込んだ `DISCARD ALL` は成功しなくなる。公開 API に `SessionTransaction::take_deallocate_all`・`sql::statement_splitter::starts_with_discard_all_statement` を追加した。
- 同期レプリケーションの確認が取れない状態で、何も確定していない要求が `state=may_be_committed` を返さないようにした（Issue #4570・WIRE-16・ERR-5・RECOVER-15 ポインタ。判断は [wire-multi-statement.md](docs/design/wire-multi-statement.md)「実装記録（#4570）」）。**挙動の変更**: 内部の予約の commit は確認を待たず、失敗した文は本来の SQLSTATE を返す。確認が取れないエラーの後は、暗黙 Tx が破棄されて `ReadyForQuery` が `I`、明示 Tx は失敗状態の `E` になる。公開 API の変更はない。
- 拡張クエリの Sync 区間で、書き込みをする利用者定義関数を呼ぶ `SELECT`（`FROM` なし・`WHERE` 内・`FROM` の集合返却）を区間の暗黙 Tx に載せた（Issue #4569・SQL-71・WIRE-11 ポインタ。判断は [wire-extended-query-bind-execute-sync.md](docs/design/wire-extended-query-bind-execute-sync.md)「実装記録（#4569）」）。**挙動の変更**: 後の文の失敗や `ROLLBACK` で関数の書き込みが残らない。呼び出しの後は Sync まで writer を保持し、同じ区間の後続の文は Tx の中の扱いになる。Sync の前に割り込んだ簡易クエリは `0A000` になる。組み込みの `generate_series` を `FROM` に置く文は、簡易クエリの自動コミットを含めて writer を待たなくなる。
  BREAKING CHANGE: 公開 API `core::EngineCore::sync_section_starts_with` の引数に `&sql::mode::SessionState` を追加した（呼び出し側は実行に使うセッションを渡す）。
- 失敗した Tx の中の、結果列を持つ portal の Describe(Portal) を `25P02` にした（Issue #4574・WIRE-27・WIRE-11 ポインタ。判断は [sql-cursor-with-hold.md](docs/design/sql-cursor-with-hold.md)「実装記録（#4574）」）。結果列の無い portal（`ROLLBACK` など）は `NoData` のまま。**挙動の変更**: Sync を挟まずに Bind した後の簡易クエリの失敗や期限切れの後に `SELECT` などの portal を Describe すると、列情報ではなく `25P02` が返る。公開 API の変更はない。
  BREAKING CHANGE: 失敗した Tx の中で `SELECT` などの portal を Describe すると、列情報ではなく `25P02` が返る。
- 拡張クエリの Sync 区間で後の文が失敗したとき、区間の開始前の `SET`／`RESET` を元に戻すようにした（Sync の前に割り込んだ簡易クエリの失敗も同じ。Issue #4554・SQL-71 ポインタ。判断は [wire-extended-query-bind-execute-sync.md](docs/design/wire-extended-query-bind-execute-sync.md)「実装記録（#4554）」）。自動コミット済みの DDL・関数・一時表は残る。
  BREAKING CHANGE: 失敗した区間で実行した `SET`／`RESET` は残らなくなる。区間 Tx を開始していない区間の `ROLLBACK` が `25P01` で拒否された場合（`SKIP LOCKED` で writer を取れなかった行ロックの文の後など）も、従来残っていた `SET` は戻る。公開 API に `sql::mode::SessionState::restore_settings_from` を追加した。
- 失敗した Tx の中の、見つからない portal の Describe(Portal) を `25P02` にした（Issue #4571・WIRE-27・WIRE-11 ポインタ。判断は [sql-cursor-with-hold.md](docs/design/sql-cursor-with-hold.md)「実装記録（#4571）」）。Sync を越えて保持し、失敗で破棄された portal が対象で、同じ portal の Execute と揃う。**挙動の変更**: 従来は `08P01`。未登録・Close 済みの名前、Sync で破棄された無名 portal も同じ。`ROLLBACK`・`ROLLBACK TO` の後は `08P01` のまま。公開 API の変更はない。
- Tx の外の `COMMIT`・`ROLLBACK`（`END`・`ABORT` を含む）を、PostgreSQL 17 と同じ警告つきの成功にした（Issue #4540・SQL-31・WIRE-11 ポインタ。判断は [wire-extended-query-bind-execute-sync.md](docs/design/wire-extended-query-bind-execute-sync.md)「実装記録（#4540）」）。**挙動の変更**: 従来の `25P01` のエラーは、NoticeResponse（`WARNING`・`25P01`）とコマンドタグになる。拡張クエリで取り消せない効果（DDL・`COPY` 等の自動コミット）の後の `ROLLBACK` と、`DECLARE` の後の `ROLLBACK` は `25P01` のエラーのまま。`nextval`／`setval` の後の `ROLLBACK` は警告つきの成功（値は戻らない）。
  BREAKING CHANGE: `sql::transaction::SessionTransaction::commit`／`rollback` は `Idle` で `Err(NoActiveSqlTransaction)` ではなく `Ok(())` を返す。公開 API に `EngineCore::rollback_leaves_no_effect`・`sql::statement_splitter::is_declare_statement`・`sql::transaction::is_plain_rollback_statement` を追加した。
- 自テナントの SCHEMA の `regnamespace` の入出力を受理した（Issue #4553。従来は `0A000`。判断は [cast-conversion-rules.md](docs/design/cast-conversion-rules.md)「Issue #4386 で確定した差分」）。公開 API の変更はない。**挙動の変更**: `regtype` の ENUM 型の表示は、非予約以外のキーワードの名前（`user` など）を PostgreSQL 17 と同じく引用する。
- 利用者の SCHEMA に OID を割り当てるようにした（Issue #4552。作成で払い出し、削除で消し、起動時に既存の SCHEMA へ付与する。判断は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md) D4 の「実装記録（#4552）」）。公開 API の変更はない。**挙動の変更**: 復元・昇格の後の停止中は、新規の `CREATE SCHEMA` も `55000` になる。SCHEMA を持たないテナントの明示 Tx が DML で始まると、後に続く `CREATE SCHEMA` はプロセス内の初回だけ `54000` になる（再試行で成功する）。
- 実行中のセッションの現在ロール・セッションロールの `DROP ROLE`／`DROP USER` を `55006` で拒否するようにした（Issue #4537・SQL-39 ポインタ。判断は [role-privilege-model.md](docs/design/role-privilege-model.md) §22）。**挙動の変更**: 従来は削除していた。依存のある名前と不在の名前が混ざる文は `2BP01` ではなく `42704` になる。
  BREAKING CHANGE: 公開 enum `error_format::ErrorClass` に variant `ObjectInUse`、`sql::allowlist::SqlSurfaceError` に variant `RoleInUse` を追加した（網羅 `match` の下流は腕の追加が必要）。
- カーソル（`DECLARE`）の合計 16 MiB の上限が、値の長さに加えて行とセルの構造体を数えるようになった（Issue #4535・WIRE-27 ポインタ。判断は [sql-cursor-with-hold.md](docs/design/sql-cursor-with-hold.md)「実装記録（#4535）」）。**挙動の変更**: 値が小さく列の多い行（`NULL` が多い行など）では、`DECLARE` が `54000` になる行数が減る。上限の値・SQLSTATE・文言は変えていない。避けるには、不要なカーソルを `CLOSE` する・`LIMIT` で行数を絞る・列を絞る。
- `oid` 型（符号なし 32 ビット。式・結果列専用）を追加した。text 入出力（`'123'::oid`・`CAST(.. AS oid)`）、int2・int4・int8・text・varchar とのキャスト、`oid` どうしと整数・型なし文字列リテラルとの比較（`= <> < <= > >=`）を受理する。RowDescription の型 OID は 26（Issue #4385・SQL-47 ポインタ。判断は [cast-conversion-rules.md](docs/design/cast-conversion-rules.md)「Issue #4385 で確定した差分」）。binary 形式・列型・並べ替えなどは `0A000`（#3562）。
  BREAKING CHANGE: 公開 enum `catalog::ColumnType`・`sql::exec::Cell`・`sql::cast::CastType`・`sql::cast::CastKind`・`sql::cast_value::CastSrc`・`CastDst`・`sql::ddl_column_type::SqlColumnTypeName`・`sql::udf_call::ExprType`・`ExprValue` に variant `Oid` を追加した（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加）。
- `regtype`・`regproc`・`regnamespace` の入出力を追加した（Issue #4386）。FROM なしの最上位 SELECT で、組み込みの固定行（型・入出力関数・名前空間）と自テナントの可視集合だけを使って名前と OID を相互に解決する。他テナントの名前・OID は不在と同じ応答。RowDescription の型 OID は 2206・24・4089。組み込み型の情報源は `engine::builtin_catalog` の 1 つで、wire-server の `WireType` との双方向一致を単体テストで固定した。FROM つき・DML・永続定義・binary 形式・宣言 OID・UDF 名・OID を持たない可視オブジェクトは `0A000`（#3562。判断は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md) D3 の「実装記録（#4386）」）。
  BREAKING CHANGE: 公開 enum `catalog::ColumnType`・`sql::exec::Cell`・`sql::cast::CastType`・`sql::cast::CastKind`・`sql::cast_value::CastSrc`・`CastDst`・`sql::ddl_column_type::SqlColumnTypeName`・`sql::udf_call::ExprType`・`ExprValue` に variant `Reg` を追加した（#4386。移行は腕の追加）。
- `DISCARD ALL` を受理し、セッションの状態（持ち越したカーソル・名前付きの準備済み文・ロール・設定・一時表・採番状態ほか）をまとめて初期化するようにした（Issue #3545・WIRE-27 ポインタ。範囲と PG17 との差は [discard-all.md](docs/design/discard-all.md)）。Tx の中・複数文・先行 Execute のある Sync 区間は `25001`、個別形（`PLANS`・`SEQUENCES`・`TEMP`）は `0A000`。
  BREAKING CHANGE: 公開 enum `core::ParsedSql`・`sql::SqlOutcome`・`sql::allowlist::SqlSurfaceError`・`sql::statement_splitter::MultiStatementError` に variant `DiscardAll`・`DiscardAll`・`DiscardAllInTransaction`・`DiscardAllInMultiStatement` を追加した（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加。`25001`）。`sql::transaction::SessionTransaction::take_discard_all` を追加した。
- `ALTER COLUMN TYPE` を含む `ALTER TABLE` の複数アクションを受理した（autocommit・明示 Tx。Issue #4370・TABLE-39・TABLE-40 ポインタ。判断は [alter-table-multi-action.md](docs/design/alter-table-multi-action.md)）。**挙動の変更**: 従来固定文言の `0A000` だった形が、PostgreSQL 17 と値が一致するものに限り適用される。同じ列への重複と USING が同じ文の別の変更対象列を読む形は `0A000` のまま。公開 API の変更なし。
- Sync 区間の暗黙 Tx の上限超過（`54000`）を明示 Tx と同じエラーにした（Issue #4322・WIRE-11 ポインタ）。公開 API に `sql::transaction::transaction_limit_exceeded_error` を追加した。
- `SessionTransaction::implicit_has_writes` を追加した（Issue #4323。Sync 区間が書き込みを持つかを commit 前に読む。行ロックだけの区間では commit 後 panic の注入を行わない）。
- テスト専用の fault-injection（feature `fault-injection`）の commit 後 panic の注入点を、拡張クエリの Sync 区間では Sync の commit 成功直後へ移した（Issue #4323・WIRE-11・RECOVER-6 ポインタ。判断は [wire-extended-query-bind-execute-sync.md](docs/design/wire-extended-query-bind-execute-sync.md)）。
- 拡張クエリの Sync 区間（Idle で最初の書き込み Execute から Sync まで）を暗黙トランザクションで実行するようにした（Issue #4321・WIRE-11 ポインタ。判断は [wire-extended-query-bind-execute-sync.md](docs/design/wire-extended-query-bind-execute-sync.md)）。**挙動の変更**: 区間内の失敗で先に成功した書き込みも rollback され、書き込みは Sync まで他接続に見えず、Sync で commit する。区間内の `BEGIN` は明示 Tx へ昇格し `COMMIT`・`ROLLBACK` は区間を確定・破棄する。公開 API に `EngineCore::sync_section_starts_with`・`begin_sync_section_transaction`、`SessionTransaction::is_sync_section_active`・`take_implicit_expired` を追加した。
- 復元・昇格の後で OID の払い出しが停止中のまま起動したとき、`wire-server`（サーバーの全構成・`replica` サブコマンド）が標準エラーへ固定文言の警告を 1 行出すようにした（Issue #4459。判断は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md) D4 の「実装記録（#4459）」）。公開 API に `EngineCore::oid_allocation_suspended` を追加した。**挙動の変更**: プライマリの起動で出ていた「object identifier assignment skipped: allocation is suspended」の行は廃止し、上の警告に置き換えた。
- 共有の `public` のオブジェクトの OID の払い出し方式が無い構成のため、`wire-server` は起動時（プライマリ・レプリカ）に「system catalog stays disabled」の警告を 1 回出すようにした。`EngineCore::system_catalog_availability` を追加した（Issue #4384。判断は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md) D4 の「実装記録（#4384）」）。
- 起動時に、OID 台帳の結線より前に作られたオブジェクトとその従属物へ OID を冪等に付与するようにした（Issue #4380。判断は [system-catalog-tenant-boundary.md](docs/design/system-catalog-tenant-boundary.md) D4 の「実装記録（#4380）」）。`wire-server` はプライマリの起動で、初期ロールのブートストラップの後・listen の前に 1 回だけ実行し、付与が起動の commit と標準エラーの 1 行（件数だけ）として現れる。読み取りレプリカ・停止中は何もしない。公開 API に `EngineCore::assign_missing_object_identifiers`・`OidBackfillSummary`・`OidBackfillError` を追加した。
- `DECLARE ... WITH HOLD` と `CLOSE ALL` を既定で受理するようにした（従来は `0A000`／`42601`。Issue #4408・WIRE-27 ポインタ。判断は [sql-cursor-with-hold.md](docs/design/sql-cursor-with-hold.md)）。`BINARY`・一時表を含む形・行ロック句つきは拒否のまま。
  BREAKING CHANGE: `EngineCore::accept_with_hold_cursors_for_tests`（`#[doc(hidden)]`）を削除した。
- `ALTER TABLE ... ADD COLUMN` の SERIAL 系（SMALLSERIAL・SERIAL・BIGSERIAL）と IDENTITY 列を受理した（Tx 内・autocommit・複数アクションのすべて。Issue #3605・SQL-80・TABLE-24・TABLE-5 ポインタ。判断は [explicit-transaction.md](docs/design/explicit-transaction.md) の「#3605 の実装記録」節）。暗黙 SEQUENCE の作成・列の追加・既存行への採番の埋め戻し（テナントごとに START から）を 1 つの write txn で行う。
  BREAKING CHANGE: `sql::allowlist::ValidatedAlterTableAddColumn` に公開フィールド `serial`・`identity` を追加した（構造体リテラルで生成する外部コードは追随が必要）。
- `MERGE ... RETURNING` と `merge_action()` を実行するようにした（Issue #3356・SQL-79・SQL-53 ポインタ。判断は [sql-merge.md](docs/design/sql-merge.md) の §12）。INSERT・UPDATE は書いた後の値、DELETE は削除前の値を返し、元の列も返せる（BY SOURCE の行では NULL。裸の `*` は元の全列に続けて対象の全列）。コマンドタグは `RETURNING` の有無によらず `MERGE n`。**挙動の変更**: 従来固定文言の `0A000` だった `RETURNING` つきの MERGE が実行される。`merge_action()` を MERGE の `RETURNING` の外で使うと `42601`。該当トリガを持つ表との併用・式の内側の `merge_action()`・台帳記録は `0A000` のまま。
  BREAKING CHANGE: 公開 enum `sql::returning::DmlCommand`（`#[non_exhaustive]` ではない）に variant `Merge` を追加した（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加。タグは `MERGE <n>`）。
- `MERGE` を、対象がビュー・対象表に文トリガ・対象表に利用者ポリシー（RLS）の形でも実行するようにした（Issue #3355・SQL-79・TABLE-43・TABLE-45・RLS-13 ポインタ。判断は [sql-merge.md](docs/design/sql-merge.md) の §11）。文トリガは WHEN 句に現れた操作の種類ごとに 1 回発火し、利用者ポリシーは SELECT の USING で対象を絞って UPDATE・DELETE の USING・WITH CHECK の違反を `42501` で拒否し、ビュー対象はビュー述語と `WITH CHECK OPTION`（`44000`）に従う。**挙動の変更**: 従来これらの形は固定文言の `0A000` だった。INSTEAD OF トリガを持つビューは対応せず `0A000` のまま。公開 API の変更なし。
- `MERGE ... WHEN NOT MATCHED [BY TARGET] THEN INSERT` と `WHEN NOT MATCHED BY SOURCE THEN UPDATE|DELETE|DO NOTHING` の実行を追加した（Issue #3354・SQL-79 ポインタ。判断は [sql-merge.md](docs/design/sql-merge.md) の §10）。元だけにある行（結合キーが NULL の行を含む）は BY TARGET の句、元に一致が無い対象行（結合キーが NULL の行を含む）は BY SOURCE の句で評価する。INSERT は既存の挿入経路（採番・DEFAULT・生成列・制約・トリガ）を通り、コマンドタグ `MERGE n` の n は UPDATE・DELETE・INSERT の実変更行数の合計（DO NOTHING は含めない）。適用順は UPDATE → DELETE → INSERT。上限（走査・影響行数〔INSERT を含む〕・INSERT の行数）の超過は `54000` で副作用なし。**挙動の変更**: 従来 `0A000` だった `WHEN NOT MATCHED` を含む MERGE が実行される。INSERT 側の利用者ポリシーが適用される表・`RETURNING`・`USING OPERATION_ID`・ビュー対象・文トリガのある表は固定文言の `0A000` のまま（受け皿は #3355〜#3357）。公開 API の型変更・依存の追加はない（`tenant::merge_target_preflight` は crate 内部関数）。
- `MERGE ... WHEN MATCHED`（UPDATE・DELETE・DO NOTHING）の実行と多重一致の拒否を追加した（Issue #3353・SQL-79 ポインタ。判断は [sql-merge.md](docs/design/sql-merge.md) の §9）。`WHEN MATCHED` だけの MERGE は autocommit・明示 Tx で実行され、コマンドタグは `MERGE n`（UPDATE と DELETE の実変更行数の合計。DO NOTHING は含めない）。1 つの対象行について UPDATE か DELETE を選んだ組が 2 つ以上あれば文全体が `21000`（文言 `MERGE command cannot affect row a second time`）で失敗し、行・台帳・世代に何も残さない。元は実表・単純形ビュー・部分クエリ。生成列・行トリガ・制約は既存の書き込み経路を通る。**挙動の変更**: 従来 `0A000` だった `WHEN MATCHED` だけの MERGE が実行される。`WHEN NOT MATCHED`・`RETURNING`・`USING OPERATION_ID`・ビュー対象・文トリガのある表・利用者ポリシーのある表は固定文言の `0A000` のまま（受け皿は #3354〜#3357）。暗黙 Tx を通らない経路（ネストした実行）の文言は `MERGE is not supported for this statement` になった。
  BREAKING CHANGE: 公開 enum `sql::SqlOutcome`・`sql::allowlist::SqlSurfaceError`（いずれも `#[non_exhaustive]` ではない）に variant `Merge(exec::MergeOutcome)`・`MergeCardinalityViolation` を追加した（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加。`MergeCardinalityViolation` の `wire_code` は `21000`・`ErrorClass::CardinalityViolation`）。
- `MERGE` の束縛（対象と元の列解決・型照合）を追加した（Issue #3352・SQL-79・TABLE-43 ポインタ。判断は [sql-merge.md](docs/design/sql-merge.md) の §8）。`ON`・`WHEN ... AND` の条件・UPDATE SET・INSERT の値の列参照を解決し、型を照合する。束縛エラー（`42703`・`42702`・`42P01`・`42804`・`22000`・`55000` 等）は書き込みより前に返り、束縛を通った Execute・明示 Tx は固定文言の `0A000` のまま（実行は #3353 以降）。**挙動の変更**: 従来 `0A000` だった構文上正しい `MERGE` のうち、未知の列・型の不一致などを含む形は該当する SQLSTATE になる。Describe は `RETURNING` なしの束縛を通る形で結果列なしに成功し、`UPDATE SET <列> = $n`・`INSERT ... VALUES ($n, ...)` の `$n` を Parse で受理して対象の列型を ParameterDescription に載せる（条件内・式の内側・部分クエリの元の `$n` は `42601` のまま）。新しい公開型 `sql::merge_bind::{BoundMerge, BoundMergeClause, BoundMergeAction, BoundMergeInsert, BoundMergeView, BoundAssignments, MergeInsertSlot, MergeIdValue}`。
  BREAKING CHANGE: 公開 enum `sql::allowlist::ViewWriteOp`（`#[non_exhaustive]` ではない）に variant `Merge` を追加した（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加）。
- 生成列（`GENERATED ALWAYS AS (<式>) STORED`）の計算を COPY FROM・NoSQL（insert・update・upsert）・自動更新可能ビュー経由・BEFORE／AFTER ROW トリガ付きの表・トリガ本体の書き込み・FK の参照アクションの連鎖へ広げた（Issue #3329）。COPY の列リスト・NoSQL のキーに生成列を指定すると `428C9`、BEFORE トリガの WHEN が NEW の生成列を参照する定義は `42P17`。
- `ALTER TABLE ADD COLUMN ... GENERATED ALWAYS AS (<式>) STORED` を受理した（Issue #3330・TABLE-50・RECOVER-11・TASK-345 ポインタ。判断は [generated-column.md](docs/design/generated-column.md) の「Issue #3330 で確定した事項」節）。既存の全行（全テナント・全可視性）を 1 つの write txn で計算して書き直し、評価エラー・NOT NULL 違反ではカタログも行も変えない。従来方式の表・一時表・明示 Tx は `0A000`。生成列を持つ表への COPY・NoSQL・ビュー・トリガ経由の書き込みは #3329 まで `0A000` のまま。
  BREAKING CHANGE: `sql::allowlist::ValidatedAlterTableAddColumn` に公開フィールド `generated` を追加した（構造体リテラルで生成する外部コードは追随が必要）。
- 生成列 `GENERATED ALWAYS AS (<式>) STORED` の計算を SQL の INSERT（単一行・複数行・`INSERT ... SELECT`）・UPDATE（式・述語形・`UPDATE ... FROM`・分割実行）・UPSERT（挿入側・`DO UPDATE`）へ結線した（Issue #3328・TABLE-50・RECOVER-11・TASK-345 ポインタ。判断は [generated-column.md](docs/design/generated-column.md) の「Issue #3328 で確定した事項」節）。生成列の値は行の通常列が確定した後に計算し、RETURNING・UNIQUE・CHECK・FK・RLS の `WITH CHECK` は計算後の値を見る。評価エラーは文全体を失敗させ行・台帳を残さない。生成列への値の指定は `428C9`（`DEFAULT` は受理）。**挙動の変更**: これまで `0A000` だった SQL の INSERT・UPDATE・UPSERT が通る。COPY・NoSQL・ビュー・トリガ・FK の参照アクション・ファイル形 INSERT は結線されるまで（Issue #3329）固定文言の `0A000` のまま。依存の追加・unsafe はない。
- 生成列が参照する列の変更・削除・改名の依存検査を最終形にした（Issue #3331・TABLE-50 (3)・TABLE-38・RECOVER-11・TASK-345 ポインタ。判断は [generated-column.md](docs/design/generated-column.md) の「Issue #3331 で確定した事項」節）。参照列の `RENAME COLUMN` は生成式と参照列へ追随し（失敗は `0A000` で全体を破棄）、`DROP COLUMN ... CASCADE` は依存する生成列を連鎖削除する（生成列以外の依存があれば `2BP01` で何も削除しない）。`ALTER COLUMN <生成列> DROP EXPRESSION [IF EXISTS]` は値を保ったまま通常の列にし、最後の生成列が消えた表は書き込みの暫定停止が外れる（生成列でない列は `55000`）。参照列・生成列自身の `ALTER COLUMN TYPE` は `0A000`、`SET EXPRESSION` は `0A000`（これまでは `42601`）、`SET／DROP DEFAULT` は `42601` のまま。**挙動の変更**: これまで `0A000` だった参照列の `RENAME COLUMN` と、`42601` だった `DROP COLUMN ... CASCADE／RESTRICT`（依存の無い列を含む）が通る。依存の追加・unsafe はない。
  BREAKING CHANGE: `sql::allowlist::ValidatedAlterTableDropColumn` に公開フィールド `behavior` を追加した（構造体リテラルで生成する外部コードは追随が必要）。公開 enum `ValidatedAlterTable`・`sql::ddl::AlterTableAction`・`allowlist::SqlSurfaceError` に variant `AlterColumnDropExpression`・`AlterColumnDropExpression`・`ColumnNotGenerated` をそれぞれ追加した（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加）。
- 生成列 `GENERATED ALWAYS AS (<式>) STORED` の宣言（`CREATE TABLE`）とカタログの永続形（v16）を追加した（Issue #3327・TABLE-50 (1)(4)(5)・RECOVER-11・TASK-345 ポインタ。判断は [generated-column.md](docs/design/generated-column.md) の「Issue #3327 で確定した事項」節）。式は構文段（カタログ非参照）で決定性・組み込み関数のみ・先読み検査を行い、DDL 権限ゲートの後に全列そろった定義へ束縛して正規描画と参照列をカタログへ永続化する。再起動後と `export_schema_ddl` の往復後も生成式が保たれ、論理ダンプのデータ出力は生成列の列名と値を除く。**挙動の変更**: これまで `0A000` だった生成列の宣言が通る（不正な式・組み合わせは `42601`／`42703`／`42804`／`42P17`／`54000`／`0A000` で拒否する）。計算（Issue #3328 以降）が結線されるまで、生成列を持つ表への行の書き込み（INSERT・UPDATE・UPSERT・COPY・ビュー・トリガ・FK の参照アクション・NoSQL）は固定文言の `0A000` で拒否する（黙って NULL を書かない。DELETE・TRUNCATE・SELECT は通る）。参照列の `DROP COLUMN` は `2BP01`、`RENAME`・型変更は `0A000`。依存の追加・unsafe はない。
  BREAKING CHANGE: `catalog::ColumnDef` に非公開フィールド `generated` を追加した（外部 crate は構造体リテラル・構造体更新構文で構築できなくなる。移行は `ColumnDef::new` と `with_*` を使う）。`sql::allowlist::ValidatedCreateTable` に公開フィールド `generated_columns` を追加した（構造体リテラルで生成する外部コードは追随が必要）。公開 enum `tenant::TenantWriteError`（`#[non_exhaustive]` ではない）に variant `GeneratedColumnWriteUnsupported` を追加した（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加）。

- `MERGE` 文の構文解析を追加した（Issue #3351・SQL-79 ポインタ。判断は [sql-merge.md](docs/design/sql-merge.md)）。解析を通った文は Execute・Describe・明示 Tx のいずれも固定文言の `0A000` で止まり、行・台帳には触れない。**挙動の変更**: 従来 `42601` だった構文上正しい `MERGE` が `0A000` になる（構文エラーは `42601` のまま）。新しい公開型 `ValidatedMerge`・`MergeSource`・`MergeWhenClause`・`MergeMatchKind`・`MergeAction`・`MergeInsertValues` と `ParsedSql::Merge`（`ParsedSql` は `#[non_exhaustive]` のため下流の網羅 `match` は壊れない）。値位置の `$n` は後続（#3352）まで Parse で `42601`。
- `UPDATE ... FROM`／`DELETE ... USING` の `$n` を拡張クエリで受理し、結合 DML の公開名重複を `42712` にした（Issue #3297・SQL-53 (b)・RLS-10 ポインタ。判断は [update-from-delete-using.md](docs/design/update-from-delete-using.md) の「`$n` と公開名重複」節）。SET 右辺・WHERE の `<列|公開名.列> = $n`・`USING OPERATION_ID $n` が通り。整数・浮動小数列の WHERE の等価比較も受理する。**挙動の変更**: これまで Parse で `42601` だった `$n` を受理し、結合 DML の公開名重複は `42601` から `42712` になる（SELECT の JOIN・派生表は `42601` のまま）。依存の追加はない。
  BREAKING CHANGE: 公開 enum `allowlist::SqlSurfaceError`・`error_format::ErrorClass`（`#[non_exhaustive]` ではない）に variant `DuplicateAlias` を追加した（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加）。
- 別名つき単一表の `UPDATE`／`DELETE`（`FROM`／`USING` なし）を受理するようにした（Issue #3291・SQL-53・RLS-10・RECOVER-10/11 ポインタ。判断は [update-from-delete-using.md](docs/design/update-from-delete-using.md) の「別名つき単一表 DML」節）。入口のトークン正規化で別名なしの同じ文へ書き換え、WHERE・SET 右辺・RETURNING の別名修飾が別名なし文と同じ結果になる。別名を付けた表を本名で修飾すると `42P01`。**挙動の変更**: 従来 `42601` で拒否していた `UPDATE t AS x SET ...`・`DELETE FROM t x WHERE ...` が通る。公開 API の型変更はない。
- `--max-insert-rows` の起動時警告を、行の形の一括投入の実効上限である INDEX-4 ④（`max_batch_chunks`。既定 4096）の超過だけを判定するようにした（Issue #3310・WIRE-17・INDEX-4・SQL-16 ポインタ。判断は [sql-multi-row-insert.md](docs/design/sql-multi-row-insert.md) の「Issue #3310 追記」）。従来は ①（`max_files_per_batch`）も実効上限に含めており、`--max-insert-rows 100` で誤って警告した。警告は `FANDHE_DB_BATCH_MAX_CHUNKS` だけを案内し、`--batch-max-files` は案内しない。公開関数のシグネチャの変更・依存の追加はない。行数を増やした入力・巨大な 1 行に対する ②③④・文長・トークン数の拒否と副作用ゼロの試験、大量 COPY の ③ の計測ベンチ（`make bench-copy-volume`）を追加した。

- `COPY FROM STDIN`（text・CSV・binary）の行数に、INDEX-4 ①（`--batch-max-files`／`FANDHE_DB_BATCH_MAX_FILES`。既定 64）を適用しないようにした（Issue #3309・WIRE-17・INDEX-4・NOSQL-6 ポインタ。判断は [wire-copy-protocol.md](docs/design/wire-copy-protocol.md) の既知の相違 5）。NoSQL `rows[]` は #3308 の変更どおりで、既定構成での 65 行以上の受理と SQL 経路との一致を結合テストで固定した。**挙動の変更**: 65 行以上の COPY が既定構成で受理される。行数の上限は `--max-insert-rows` を指定した場合だけ掛かり（従来 COPY には効かなかった）、超過は CopyData 受信中に `54000`・副作用ゼロ。②③④と 1 メッセージ上限は従来どおり、未指定時の実効上限は ④（既定 4096）。`dump-restore` の COPY 分割幅も ① でなく実効上限から求める。公開 API に `CopyInSession::max_rows_per_batch` を追加した。依存の追加はない。
  BREAKING CHANGE: 従来 `54000` で拒否していた 65 行以上の COPY が成功するようになり、`--batch-max-files` の解決値は COPY に効かなくなる。`--max-insert-rows` は COPY にも効くようになる。
- 複数行 `VALUES`・UPSERT（`RETURNING` 付き・INSERT…SELECT を含む）と NoSQL `insert`／`upsert` の `rows[]` に、INDEX-4 ①（`--batch-max-files`／`FANDHE_DB_BATCH_MAX_FILES`。既定 64）を適用しないようにした（Issue #3308・SQL-16・INDEX-4・NOSQL-6 ポインタ。判断は [sql-multi-row-insert.md](docs/design/sql-multi-row-insert.md) の「Issue #3308 追記」）。**挙動の変更**: 65 行以上の複数行 `VALUES`・UPSERT が既定構成で受理される。行数の上限は `--max-insert-rows` を指定した場合だけ掛かる。②③④・SQL 文長の上限は従来どおり `54000` で拒否し、④は 1 行 = 1 チャンクで数えるため既定の実効上限は `max_batch_chunks`（既定 4096）になる。ファイル形の一括投入（`execute_insert_sql_batch`）と `COPY FROM` は従来どおり ① が掛かる（COPY は Issue #3309）。公開 API の変更・依存の追加はない。
  BREAKING CHANGE: 従来 `54000` で拒否していた 65 行以上の複数行 `VALUES`・UPSERT・`rows[]` が成功するようになり、`--batch-max-files` の解決値は行の形に効かなくなる。
- `UPDATE ... FROM` の SET が、行値代入 `(a, b) = (u.x, u.y)`／`= ROW(...)` と FROM 側の列を含む式（`SET a = u.x + 1`。修飾あり・なし）を受理するようにした（Issue #3296・SQL-53 (b)・SQL-28 ポインタ。判断は [update-from-delete-using.md](docs/design/update-from-delete-using.md) の「SET の行値代入と FROM 側の式」）。従来 `0A000` だった形が通り、型検査・暗黙キャストは単一表の SET と同じ。列数の不一致は `42601`、型の不整合は `42804`。`RETURNING` の式中の FROM／USING 側の列参照は従来どおり `0A000`。
  BREAKING CHANGE: 公開 enum `sql::allowlist::DmlFromSetValue`（`#[non_exhaustive]` ではない）に variant `Expr { expr, refs }` を追加した（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加）。
- `INTERVAL[]` を配列要素型として受理するようにした（Issue #3234・TABLE-14・TABLE-34・TABLE-35 ポインタ。判断は [array-column-type.md](docs/design/array-column-type.md) の「Issue #3234 追記」）。CREATE TABLE・ADD COLUMN・INSERT・UPDATE・UPSERT・列 DEFAULT・SELECT・配列リテラル・`ARRAY[...]` 構築子・添字（`interval`）・スライス・`CAST(... AS interval[])`・`array_agg(<interval 列>)` が通り、等価・比較・UNIQUE はスカラー INTERVAL と同じ正規化キー（1 か月 = 30 日）で判定する。書式不正は `22007`、フィールドあふれは `22015`、`infinity` は `0A000`。wire の `RowDescription` は OID 1187（`_interval`）を公告する。`INTERVAL(p)[]`・フィールド制限付き配列・`interval[]` を含む集合演算・`array_agg(DISTINCT／ORDER BY <interval>)`・配列のバイナリ形式は `0A000` のまま。**挙動の変更**: これまで `0A000` だった `INTERVAL[]`・`INTERVAL[n]` の宣言が通る。
  BREAKING CHANGE: 公開 enum `catalog::ArrayElemType`・`row_codec::ArrayValue`・`result_encoder::WireType`（いずれも `#[non_exhaustive]` ではない）に variant `Interval`・`Interval(Vec<Option<Interval>>)`・`IntervalArray` を追加した（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加）。`ArrayElemType::ALL_KINDS` の要素数が 1 件増える。
- `BIT[]`・`BIT(n)[]` を配列要素型として受理するようにした（Issue #3235・TABLE-14・TABLE-35・TABLE-48 ポインタ。判断は [array-column-type.md](docs/design/array-column-type.md) の「Issue #3235 追記」）。CREATE TABLE・ADD COLUMN・INSERT・UPDATE・UPSERT・列 DEFAULT・SELECT・配列リテラル・添字（`bit(n)`）・スライスが通り、長さなしの `BIT[]` は `BIT(1)[]`。文字種違反は `22P02`、長さ不一致は `22026`。wire の `RowDescription` は OID 1561（`_bit`）・typmod `n` を公告する。等価比較（`=`・`<>`・UNIQUE・集合演算。長さを含む正準ペイロードで判定）は対応済み。順序比較・並べ替え・包含・量化比較（`@>`・`&&`・`ANY`）・集計・CAST・`ARRAY[...]` 構築子は未対応で fail-closed。`VARBIT[]`・`BIT VARYING[]` は `0A000` のまま。**挙動の変更**: これまで `0A000` だった `BIT[]`・`BIT(n)[]` の宣言が通る。
  BREAKING CHANGE: 公開 enum `catalog::ArrayElemType`・`row_codec::ArrayValue`（いずれも `#[non_exhaustive]` ではない）に variant `Bit(u32)`・`Bit(Vec<Option<BitString>>)` を追加した（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加）。`ArrayElemType::ALL_KINDS` の要素数が 1 件増える。
- `TIMESTAMPTZ[]`・`TIMESTAMPTZ[n]`・`TIMESTAMP WITH TIME ZONE[]` を配列要素型として受理するようにした（Issue #3233・TABLE-14・TABLE-35・TABLE-33 ポインタ。判断は [array-column-type.md](docs/design/array-column-type.md) の「Issue #3233 追記」）。従来 `0A000` だった形が通り、wire は `_timestamptz`（OID 1185）を公告する。テキスト出力はセッション TimeZone に従い、engine に `ArrayValue::to_pg_text_in_tz`・`to_pg_text_bounded_in_tz` を追加した（既存の `to_pg_text`・`to_pg_text_bounded` は UTC で委譲し、他の要素型の出力は不変）。永続バイト列・一意キー・content hash の既存の値は変えない。`TIMESTAMPTZ(p)[]` は `0A000` のまま。
  BREAKING CHANGE: 公開 enum `catalog::ArrayElemType`・`row_codec::ArrayValue` に variant `TimestampTz`、wire-server の公開 enum `result_encoder::WireType` に variant `TimestampTzArray` を追加し、定数 `ArrayElemType::ALL_KINDS` の要素数を 1 件増やしした（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加）。
- NoSQL（HTTP）`create_table` の `constraints[].kind == "check"` が、`predicate` に `filter` と同じ語彙（`ne`・`like`・`in`・`between`・`is_null`・`not_null`・`or`・`not` 群）を受理するようにした（Issue #3246・TABLE-16・NOSQL-13 ポインタ。判断は [nosql-ddl-mapping.md](docs/design/nosql-ddl-mapping.md)）。**挙動の変更**: これまで `42601` で拒否していた `in`・`or` を受理する。TEXT 列の `between` などの列型違反は SQL 表層と同じ `wire_code`（`22000` 等）で拒否する。公開型のシグネチャの変更・依存の追加はない。
- `VARCHAR[]`・`VARCHAR(n)[]`・`CHAR(n)[]` を配列要素型として受理するようにした（Issue #3231・TABLE-14・TABLE-31・TABLE-35 ポインタ。判断は [array-column-type.md](docs/design/array-column-type.md) の「Issue #3231 追記」）。CREATE TABLE・ADD COLUMN・INSERT・UPDATE・SELECT・配列リテラル・`ARRAY[...]`・添字・CAST・比較が通り、要素ごとの長さ検査（超過は `22001`・末尾空白のみの超過は切り詰め・`CHAR(n)` は空白詰め。明示 CAST は黙って切り詰め）はスカラーの `VARCHAR(n)`・`CHAR(n)` と同じ。wire の `RowDescription` は OID 1015（`_varchar`）・1014（`_bpchar`）と typmod（`n + 4`。長さなしは -1）を公告する。**挙動の変更**: これまで `0A000` で拒否していた `VARCHAR[]` 系の宣言・CAST を受理する。長さなしの `CHAR[]` は従来どおり `0A000`。既存の配列型の永続バイト列・一意キー・OID は変えない。
  BREAKING CHANGE: 公開 enum `catalog::ArrayElemType`（`#[non_exhaustive]` ではない）に variant `Varchar(Option<u32>)`・`Bpchar(u32)` を追加した（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加）。`ArrayElemType::ALL_KINDS` の要素数は 15 から 17 になる。
- データ変更 CTE の副文・ビュー経由の INSERT／UPDATE／DELETE・`UPDATE ... FROM`／`DELETE ... USING` の `RETURNING` が、別名・式・組み込み関数・UDF を受理するようにした（Issue #3251・SQL-21・SQL-53 ポインタ。判断は [sql-returning.md](docs/design/sql-returning.md) の「各面への展開」節）。基表 DML と同じ束縛・評価を共有し、CTE は全副文の `RETURNING` を書き込み前に束縛する。FROM／USING 形は任意の relation の列への別名と対象表だけを参照する式を受理し、FROM／USING 側の列を式の中で参照する形は `0A000` のまま。NoSQL の `returning` は変更しない（対応しない）。**挙動の変更**: これまで `0A000`／`42601` で拒否していたこれらの形を受理する。公開 API の変更・依存の追加はない。
- `RETURNING` がスカラー式と組み込み関数を評価するようにした（Issue #3249・SQL-21 ポインタ。基表への INSERT・UPDATE・DELETE・UPSERT。判断は [sql-returning.md](docs/design/sql-returning.md) の「式・組み込み関数の評価」節）。結果の型・値・列名は同じ式の `SELECT` と一致する。UDF 呼び出し・サブクエリ・集計は従来どおり拒否し、採番列・`id` 省略の INSERT との組み合わせは `0A000` で拒否する。依存の追加はない。
  BREAKING CHANGE: 公開 enum `tenant::TenantWriteError`（`#[non_exhaustive]` ではない）に variant `ReturningExpressionFailed` を追加した（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加。内側の `SqlSurfaceError` をそのまま透過する）。
- `RETURNING` で UDF を評価するようにした（Issue #3250・SQL-21 ポインタ。判断は [sql-returning.md](docs/design/sql-returning.md) の「UDF の評価」）。宣言的 UDF・WASM UDF は SELECT と同じ型・値・列名で評価し、`LANGUAGE sql|plpgsql` 関数は書き込み前に `0A000` で拒否する（行・台帳を残さない）。EXECUTE 権限・引数列の SELECT 権限は呼び出しロールで判定する。**挙動の変更**: これまで `42883` で拒否していた定義済み UDF の呼び出しを受理する。NoSQL は従来どおり。
- `RETURNING` が `AS` 別名付きの列参照を受理するようにした（Issue #3248・SQL-21 ポインタ。基表への INSERT・UPDATE・DELETE・UPSERT。判断は [sql-returning.md](docs/design/sql-returning.md) の追記節）。式と `AS` なしの暗黙の別名は従来どおり `42601`。**挙動の変更**: 拒否の文言を原因別に改め、「function-call items」を廃止した。公開 API の変更はない。依存の追加はない。
- NoSQL（HTTP）表層の書き込み入口（`insert`・単一行／述語形の `update`・`delete`）でトリガを発火させるようにした（Issue #3282・TABLE-45 ポインタ）。engine の `EngineCore::execute_bound_update_in_session` に SET 列名の引数 `set_columns: &[&str]` を追加した（`VectorCore` ではなく `EngineCore` 固有メソッドのため API スナップショットの対象外。移行は SET する列名の列を渡す）。`RETURNING` 付き・UPSERT・分割実行・生の行 API は従来どおり `0A000`。
- FK の参照アクション（CASCADE・SET NULL・SET DEFAULT）が書き換える子表の ROW トリガを、子行ごとに発火させる（Issue #3284・TABLE-45）。従来は子表に該当イベントのトリガがあると親の UPDATE／DELETE を `0A000` で拒否していた。**挙動の変更**: 結線済みの経路（SQL の UPDATE／DELETE）では BEFORE の書き換え・`NULL` 返却（子行が残れば `23503`）と AFTER が発火し、子の AFTER は親の AFTER より先に発火する。子表の FOR EACH STATEMENT トリガと、結線の無い経路（RETURNING 付き・分割実行・UPSERT の `DO UPDATE`・NoSQL の `RETURNING`／分割実行／UPSERT・生の行 API）は従来どおり `0A000`。NoSQL（HTTP）表層の単一行／述語形の `update`・`delete`（#3282 で結線済み）は SQL と同じ経路を共有するため、子表の ROW トリガも発火する。公開 API の変更はない。
- `backup` と `replica-resync` が、一時ファイル・一時ベースを 0700 の作業ディレクトリ（`.fandhe-snapshot-*.d`・`.fandhe-replica-resync-*.d`）に置き、保持した fd 経由で開いて公開の前後に inode を照合するようにした（Issue #3135・RECOVER-13・RECOVER-15 のポインタ）。**挙動の変更**: 出力先の親ディレクトリがグループ・その他から書き込める（`/tmp` のような sticky bit 付きを含む）か他ユーザー所有の場合は、何も作らず終了コード 2 で拒否する。次の `backup`・`replica-resync` の実行が残った作業ディレクトリを自動で掃除する（`replica-resync` の作業ディレクトリの中に入れ子で残ったプライマリ側のスナップショット作業ディレクトリも 1 段まで回収する）。engine に `is_snapshot_work_dir_name`・`is_snapshot_temp_name`・`is_replica_resync_work_dir_name`・`is_replica_resync_base_name`・`make_temp_name`・`sweep_stale_temps_with_work_dir_children` を追加し、新しい作業ディレクトリ名と旧形式の `.fandhe-snapshot-<pid>-<seq>.tmp` を予約名にした。依存の追加は無い。
  BREAKING CHANGE: 公開 enum `storage::SnapshotExportError`（`#[non_exhaustive]` ではない）に variant `InsecureParent`・`TempReplaced`・`UncheckedContentPublished` を追加した（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加）。公開構造体 `replica_resync_opt::ReplicaResyncOptions` に必須フィールド `input_files: Vec<PathBuf>` を追加した（全フィールドを書く構造体リテラルの下流はコンパイルできなくなる。移行は、読み込み済みの入力ファイル〔`--credentials`・`--primary-tls-cert` のパス〕を `input_files` に設定する。起動時の自動掃除はこのパスを保護対象にして消さない。入力がなければ `Vec::new()`）。
- `restore` と `verify` のコピー経路が、一時コピーを 0700 の作業ディレクトリに置き、保持した fd 経由で開いて公開の直前に inode を照合するようにした（Issue #3102・RECOVER-13 のポインタ。パスの差し替えで別のファイルを検査・公開しない）。**挙動の変更**: 復元先（verify のコピー経路では DB）の親ディレクトリがグループ・その他から書き込める、または他ユーザー所有の場合は、何も作らず終了コード 2 で拒否する。engine に `is_restore_work_dir_name`・`sweep_stale_temps_with_work_dirs` を追加し、次の `restore` が残った作業ディレクトリを掃除する。`RestoreError::InsecureParent` を追加（`#[non_exhaustive]` のため非破壊）。依存の追加は無い
- レプリケーション接続の認証と TLS を強制するようにした（Issue #2177・RECOVER-15 (3)・WIRE-9 ポインタ。親 #2171。判断は [replication-streaming.md](docs/design/replication-streaming.md) の「実装判断（Issue #2177）」）。送信側に `--replication-tls-cert`・`--replication-tls-key`（両方指定か両方なし）を追加し、構成すると全接続を TLS 1.3 必須にして非ループバックの bind を許す（平文の接続は何も返さず閉じる。TLS 未構成の非ループバックは従来どおり起動拒否）。受信側（`replica`・`replica-resync`・読み取りレプリカモード）に `--primary-tls-cert`（読み取りレプリカでは `--replica-primary-tls-cert`）を追加し、プライマリの証明書をピン留めで検証してから資格情報を送る（ピン不一致は終了コード 11。ピンなしの非ループバックは起動拒否）。wire-server に公開モジュール `tls::client_handshake`（TLS 1.3 のクライアント側ハンドシェイクとピン）と `replication_conn` を追加し、`ReplicationRoles`・`ReplicationSettings` の `Debug` を手書きにして PHC を出さない。依存の追加はない。
  BREAKING CHANGE: 公開構造体 `replication_opt::ReplicationSettings` にフィールド `tls: Option<Arc<TlsServerConfig>>` を、`replica_opt::ReplicaOptions` と `replica_resync_opt::ReplicaResyncOptions` にフィールド `primary_tls: Option<Arc<PinnedServerCertificate>>` を追加した（全フィールドを書く構造体リテラルの下流はコンパイルできなくなる。移行は `tls: None`／`primary_tls: None` の追加）。`replication_opt::ALL_FLAGS` の要素数は 11 から 13 になった。
- 復元の完了時に変更ログの timeline を分岐させ、同じ DB 識別子・timeline での履歴の分岐を検出するようにした（Issue #3100・RECOVER-14・RECOVER-17 ポインタ。判断は [change-log-pitr.md](docs/design/change-log-pitr.md) の「D5 の実装判断（Issue #3100）」）。`restore`（物理・増分・PITR）と `Storage::advance_restore_generation*` は、変更ログを有効にしたことのある DB で timeline を新しい値へ上げ、`change_log` 表を空にして起点を分岐点へ移す。元の系統と復元した系統の増分・アーカイブの混在は既存の検査が拒否する。公開 API の追加・変更はない。復元した DB の増分・PITR は復元後に取ったフルバックアップを起点にする。依存の追加はない。
- 異常終了で残った一時名の残骸を、次の起動または `restore` の実行で自動的に掃除するようにした（Issue #3094・RECOVER-13・RECOVER-14 ポインタ。判断は [change-log-pitr.md](docs/design/change-log-pitr.md) の「残骸の掃除（Issue #3094）」）。engine に `storage::{sweep_change_log_archive_temps, sweep_stale_temps, StaleTempSweep, SweepOutcome, TempDirLock}` を、wire-server に `restore_opt::sweep_stale_restore_temps`・`change_log_archive::stale_temp_report_lines` を追加した（追加のみ）。消すのは、名前が一時名の形式に厳密一致し、通常ファイル・グループ/その他の権限なし・自分の所有で、親ディレクトリが共有でなく、他の書き込みが進行中でないものだけ。消した名前と件数は stderr に出る。`wire-server` の起動（`--change-log-archive-dir`）と `restore` が対象で、`backup`・`verify`・`dump` の一時名は従来どおり手動。依存の追加はない。。掃除の予約名の形式（復元・アーカイブの一時名・uid 確認用ファイル）を、永続ファイル・入力ファイルのパス（通常起動の `--db`・`--users`、`restore --db`・`backup --out`・`restore --generation-state`、既存の入力ファイル等。新規・既存を問わず、シンボリックリンクの実体も検査）に使うと引数エラー（終了コード 2）で拒否する。掃除は保護パス（起動中の DB 等。実体・dev/inode でも照合）を消さない（`sweep_stale_temps`・`sweep_change_log_archive_temps` は保護パスの引数を取る）
- 論理の復元（`dump-restore`）の完了時に復元の世代番号を進めるようにした（Issue #2451・RECOVER-17・TASK-340 のポインタ。親 #2446。[logical-dump.md](docs/design/logical-dump.md) §12）。**破壊的変更**: ダンプ形式を版 2 にしてヘッダに `-- restore-generation: <整数>` を必須で追加し、版 1 のファイルは拒否する（元の DB から取り直す）。engine に `Storage::advance_restore_generation_from_source` を追加した。
  BREAKING CHANGE: wire-server の公開構造体 `dump_file::Header` に必須フィールド `restore_generation: u64` を追加した（`Header { .. }` と全フィールドを書く構造体リテラルの下流はコンパイルできなくなる。移行は書き出し元 DB の世代（`EngineCore::restore_generation()` の値）を `restore_generation` に設定する）。公開 enum `dump_run::DumpError` に variant `Generation`、`dump_restore::RestoreError` に variant `GenerationFailed` を追加した（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加）。
- 論理ダンプにマテリアライズド VIEW と SCHEMA 配下の SEQUENCE を含めた（Issue #3097・RECOVER-16 ポインタ。親 #2159。判断は [logical-dump.md](docs/design/logical-dump.md) §14）。マテリアライズド VIEW は `CREATE MATERIALIZED VIEW ... WITH NO DATA` で出し、実体の再計算（`REFRESH MATERIALIZED VIEW`）は `export_logical_dump` の末尾に、選択したテナント自身の実体があるものだけ出す。SCHEMA 配下の SEQUENCE は定義・現在値とも `schema.name` 形式で戻る。wire-server の `dump-restore` は新しい種別語 `materialized-view`・`materialized-view-refresh` と SCHEMA 修飾の `setval` を受理する。
  BREAKING CHANGE: 公開 enum `catalog::ddl_export::DdlObjectKind` に variant `MaterializedView`・`MaterializedViewRefresh` を、wire-server の公開 enum `dump_file::StmtKind` に同名の variant を追加した（網羅 `match` の下流はコンパイルできなくなる。移行は腕の追加）。
- レプリカの再同期（ベースバックアップからの再構築）を追加した（Issue #2176・RECOVER-15・RECOVER-13 ポインタ。親 #2171。判断は [replication-streaming.md](docs/design/replication-streaming.md) の「実装判断（Issue #2176）」）。engine に `storage::replica_base_point_of`・`Storage::check_replica_base`・`EngineCore::check_replica_base`・`ReplicaApplyError::BaseDiscontinuous` を追加した（追加のみ）。wire-server に `wire-server replica-resync --socket <path> --out <path> --primary <ip:port> --credentials <file>` と公開モジュール `replica_resync_opt`・`replica_resync`（unix 限定）を追加した。稼働中のプライマリからフルバックアップを取り、整合・変更ログの連続性・プライマリへの確認を通ったものだけを新しいレプリカ DB として公開する（復元の世代番号は進めない）。`replica` は適用の開始時に連続性を検査し、`RESYNC_REQUIRED` のときは標準エラーに固有の文言を出す（終了コードは 11 のまま）。依存の追加はない。
- 刈り込み済みの区間をアーカイブから補って増分を作れるようにした（Issue #3099・RECOVER-14 ポインタ。判断は [change-log-pitr.md](docs/design/change-log-pitr.md) の「D7 の実装判断（Issue #3099）」）。engine に `Storage::export_incremental_with_archive`・`ReadOnlyStorage::export_incremental_with_archive` を追加した（追加のみ。`export_incremental` は挙動を変えない）。wire-server の `backup-incremental` に任意の `--change-log-archive-dir <dir>` を追加した。アーカイブの欠落・破損・改ざん・DB の行との食い違いは何も公開せず拒否する。依存の追加はない。
  BREAKING CHANGE: 公開構造体 `incremental_opt::IncrementalArgs`（wire-server）にフィールド `archive_dir: Option<PathBuf>` を追加した（構造体リテラルの下流はコンパイルできなくなる。移行は `archive_dir: None` の追加）。
- 稼働中のサーバーから増分バックアップを取得できるようにした（Issue #3098・RECOVER-13・RECOVER-14 ポインタ。親 #2164。判断は [change-log-pitr.md](docs/design/change-log-pitr.md) の「D7 の実装判断（Issue #3098）」）。wire-server に `backup-incremental --socket`（`--db` と排他）と `backup_socket::{request_incremental, IncrementalResponse, incremental_code_message}`・`backup_opt::absolutize_for_socket` を追加し、ソケットの要求に `incremental <db_id hex> <timeline> <end_lsn> <出力先>` を足した（フルの要求は変えない）。engine に `EngineCore::export_incremental` と `IncrementalError::InProgress` を追加した。書き出しはフル・増分を通じて同時 1 本になる（`Storage::export_incremental` も `InProgress` を返しうる）。依存の追加はない。
  BREAKING CHANGE: 公開構造体 `incremental_opt::IncrementalArgs` のフィールド `db: PathBuf` を `target: backup_opt::Target` に置き換えた（`Target::Db(path)` が従来の `db`。`IncrementalError` は `#[non_exhaustive]` なので variant の追加は影響しない）。移行は `args.db` を `match args.target { Target::Db(p) => p, Target::Socket(_) => .. }` に置き換える。
- レプリケーションの障害注入・追従検証の回帰試験 `scripts/crash_test_replication.sh` を追加した（Issue #2178・RECOVER-15 ポインタ。親 #2171。内容は [replication-streaming.md](docs/design/replication-streaming.md) の「実装判断（Issue #2178）」）。`make crash-test-replication` を `crash-test` の前提ターゲットにして既存の CI の crash-test ジョブで実行する（新しい CI ジョブは足していない）。試験のみの変更で、公開 API・依存は変えない。レプリカの SIGKILL・接続断・遅延・書き込み中の DDL・プライマリの SIGKILL と再起動・同期レプリケーションでのプライマリ喪失の後に、追従して全表の内容がプライマリと一致することを確かめる。
- 同期レプリケーション（オプション）を追加した（Issue #2245・RECOVER-15 ポインタ。親 #2171。判断は [replication-streaming.md](docs/design/replication-streaming.md) の「実装判断（Issue #2245）」）。engine に `storage::{SyncCommitCoordinator, SyncCommitConfig, SyncCommitStage, SyncTimeoutAction, SyncWaitOutcome, AttachError, StandbyHandle}`・`EngineCore::{with_sync_commit, sync_commit}`・`recovery::commit_boundary::take_pending_sync_lsn` を追加した（いずれも追加のみ。既定の非同期の経路で増えるのはスレッドローカルの読み書き 1 回ずつ）。wire-server に `--replication-sync-standby`・`--replication-sync-commit`・`--replication-sync-timeout-secs`・`--replication-sync-on-timeout` と公開モジュール `sync_commit_wait` を追加し、レプリケーションのプロトコルを版数 2 にした（受信済みの位置 `R` の追加。版数 1 のレプリカも従来どおり接続できる。レプリカ側は版数 2 を送るため、混在時はプライマリを先に更新する）。確認が取れないまま上限を超えると `state=may_be_committed` のエラーにする（`reject`）か、成功を返して縮退する（`degrade`）。依存の追加はない。
  BREAKING CHANGE: 公開構造体 `replication_opt::ReplicationSettings`（wire-server）にフィールド `sync: Option<engine::storage::SyncCommitConfig>` を追加した（`ReplicationSettings { .. }` と全フィールドを書く構造体リテラルの下流はコンパイルできなくなる。移行は従来の非同期設定に `sync: None` を足す。`None` は従来どおり非同期のまま）。
- アーカイブ済み変更ログのセグメントの保持と削除を追加した（Issue #3092・RECOVER-14 (7) のポインタ。判断は [change-log-pitr.md](docs/design/change-log-pitr.md) の「D6 の実装判断（Issue #3092）」）。engine に `storage::{retention_point_of, plan_archive_cleanup, execute_archive_cleanup, RetentionPoint, CleanupPolicy, CleanupPlan, CleanupReport, CleanupError}` と `Storage::verify_change_log_archive_from`・`ReadOnlyStorage::verify_change_log_archive_from` を追加した（追加のみ。`CleanupError` は固定文言の `Display`）。wire-server に `change-log-cleanup`（既定は dry-run。`--execute` で、保持するフルバックアップ `--backup` の終点以前の先頭からの連続区間だけを昇順に 1 件ずつ消す。バックアップが 0 件・識別子の不一致・増分ファイル・アーカイブの検証失敗・他者が書けるアーカイブ先では何も消さない）と、`change-log-verify --db <db> --base <backup>`（意図して消したアーカイブの連続性検査）を追加した。既定ではセグメントを消さない点は変わらない。依存の追加はない。
  BREAKING CHANGE: 公開構造体 `change_log_opt::VerifyArgs` にフィールド `bases: Vec<PathBuf>` を追加した（`VerifyArgs { dir, db }` と書く構造体リテラルの下流はコンパイルできなくなる。移行は `bases: Vec::new()` の追加）。
- 未アーカイブの変更ログ量に上限を設け、超過時に書き込みを拒否するようにした（Issue #3091・RECOVER-14 (2) ポインタ。判断は [change-log-pitr.md](docs/design/change-log-pitr.md) の「D6 の実装判断（Issue #3091）」）。engine に `Storage::{enable_change_log_with_unarchived_limit, change_log_unarchived_status}`・`EngineCore::change_log_unarchived_status`・公開型 `storage::{UnarchivedLimit, UnarchivedStatus}` を追加した（`enable_change_log` の挙動は変えない）。上限以上の間の書き込みは `54000`（commit 前に拒否。アーカイブが進めば再開）。wire-server に `--change-log-max-unarchived-bytes <n>`・`--change-log-max-unarchived-records <n>` を追加した。**挙動の変化**: `--change-log-archive-dir` を指定した既存の起動には、バイト上限の既定 4 GiB が適用される。
  BREAKING CHANGE: wire-server の公開 API `change_log_archive::run_once` の戻り値を `Option<String>` から `Vec<String>` に変えた（失敗・見送りの文言に、上限の到達・解消の遷移文言を足すため）。`change_log_opt::ArchiveSettings` に必須フィールド `max_unarchived_records: Option<u64>`・`max_unarchived_bytes: Option<u64>` を追加した。
  移行: `run_once` の呼び出し側は戻り値を `for msg in run_once(..)` で順に出力する（従来の `Some(msg)` は 0 件または 1 件の `Vec` に対応する）。`ArchiveSettings` を構造体リテラルで作る側は両フィールドを足す（従来どおりにするなら両方 `None`。ただしバイト上限を `None` にすると既定 4 GiB が適用される）。
- 変更ログを無効化する手順を追加した（Issue #3093・RECOVER-14 ポインタ。親 #2166。判断は [change-log-pitr.md](docs/design/change-log-pitr.md) の D13）。wire-server に `change-log-disable --db <path> [--discard-unarchived]` を追加し（`change_log_opt::{parse_disable, DisableArgs}` ほかの公開定数）、engine に `Storage::disable_change_log` と公開型 `storage::{DisableOptions, DisableError}` を追加した（追加のみ。`DisableError` は `#[non_exhaustive]`・固定文言の `Display`）。未アーカイブのレコードがあると既定では拒否し、無効化後の増分・PITR は `NotEnabled` で拒否される。フラグなし起動の拒否文言（`change_log_opt::REQUIRED_MESSAGE`）の末尾に無効化の案内を足した。依存の追加はない。
- 復元をまたぐ世代の高水位を保持できるようにした（Issue #3105・RECOVER-17・TASK-340 のポインタ。親 #2446。[restore-generation.md](docs/design/restore-generation.md)）。`wire-server restore` に `--generation-state <path>` を追加し、指定すると状態ファイル（自分所有・0600・固定長 64 バイトの 2 スロット）の高水位より大きい世代へ進めて高水位を更新してから公開する（読めない・壊れている・ロックを取れない・書けないときは何も公開しない。`RestoreError` に `GenerationStateInUse`・`GenerationStateRejected` を追加。`restore_opt::restore_with_args` と `RestoreArgs::generation_state` を追加）。engine に `Storage::advance_restore_generation_above` と、コーデック `storage::{decode_high_water, encode_next_slot, HighWaterState, HIGH_WATER_FILE_LEN}` を追加した（追加のみ）。指定しなければ従来どおり。依存の追加はない。
  BREAKING CHANGE: 公開構造体 `restore_opt::RestoreArgs` にフィールド `generation_state: Option<PathBuf>` を、公開 enum `RestoreError`（wire-server）に variant `GenerationStateInUse`・`GenerationStateRejected` を追加した（`RestoreArgs { from, db, incrementals, pitr }` と書く構造体リテラルの下流はコンパイルできなくなる。移行は `generation_state: None` の追加。`RestoreError` の網羅的 `match` の下流は 2 variant の追随が必要）。
- 読み取りレプリカモードを追加した（Issue #2175・RECOVER-15 ポインタ。親 #2171。判断は [replication-streaming.md](docs/design/replication-streaming.md) の「実装判断（Issue #2175）」）。wire-server に `--replica-primary`・`--replica-credentials`・`--replica-max-backoff-secs`・`--replica-batch-records`・`--replica-batch-bytes` を追加した。指定すると通常のテナント向けリスナーと適用ループを同じプロセスで動かし、書き込み・DDL・`COPY FROM`・明示 `READ WRITE` は `25006` で拒否する（`--change-log`・`--replication-*`・`--backup-socket` との併用とベースでない DB は起動拒否。適用が停止したらプロセスを終了する）。engine に `EngineCore::{with_read_replica, is_read_replica}`・`Storage::is_read_replica` を追加した（追加のみ）。依存の追加はない。
- 物理の復元の完了時に復元の世代番号を進めるようにした（Issue #2448・RECOVER-17・TASK-340 のポインタ。親 #2446。[restore-generation.md](docs/design/restore-generation.md)）。engine に読み取りと進行の API `Storage::{restore_generation, advance_restore_generation}` を追加し、wire-server の `restore` が公開前に呼ぶ（進められなければ何も公開しない。`RestoreError` に `GenerationFailed` を追加）。redb に表 `restore_generation` が増える。PITR（増分つき）も同じ完了点で進むことを #2450 のテストで固定した。論理の復元は #2451。依存の追加はない。
- ストリーミングレプリケーションの受信側（レプリカ）の適用ループを追加した（Issue #2174・RECOVER-15 ポインタ。親 #2171。判断は [replication-streaming.md](docs/design/replication-streaming.md) の「実装判断（Issue #2174）」）。engine に `Storage::{apply_replicated_records, replica_applied_lsn, replica_identity}`・`EngineCore` の同名の入口と公開型 `storage::{ReplicaApplyError, ReplicaApplyReport}`・定数 `MAX_APPLY_RECORDS` を追加した（いずれも追加のみ。`ReplicaApplyError` は固定文言の `Display`）。wire-server に `wire-server replica --db <path> --primary <ip:port> --credentials <file>` と公開モジュール `replica_opt`・`replica`（unix 限定）を追加した。受信したレコードを commit 番号順に原子的に適用して適用位置（DB の世代）を永続化し、再接続・再起動で適用位置から再開する。順序違反・分岐・識別子や版数の不一致・チェックサム不正は何も適用せず固定の終了コード（10）で停止し、プライマリの拒否は終了コード 11 で報告する。接続先はループバックのみ（TLS は #2177）。依存の追加はない。
- ストリーミングレプリケーションの送信側 endpoint を追加した（Issue #2173・RECOVER-15・WIRE-9 ポインタ。親 #2171。判断は [replication-streaming.md](docs/design/replication-streaming.md) の「実装判断（Issue #2173）」）。engine に `Storage::{read_change_log_from, pin_change_log_for_replica, change_log_stream_identity}`・`EngineCore` の同名の入口と公開型 `storage::{ChangeLogBatch, ReplicaPin, StreamError, StreamIdentity}`・定数 `MAX_RECORD_BYTES` を追加した（いずれも追加のみ。`StreamError` は固定文言の `Display`）。保守 commit の刈り込みは、接続中のレプリカが確認応答していない区間を消さない。wire-server に `--replication-bind`・`--replication-roles`・`--replication-allow`・`--replication-max-connections`・`--replication-max-unacked-bytes`・`--replication-ack-timeout-secs`・`--replication-max-lag-records` と公開モジュール `replication_opt`・`replication`（後者は unix 限定）を追加した。テナント向けとは別のリスナーで、専用ロールの認証と許可リストを通った接続へ変更ログのレコードを LSN 順に送り、ack で位置を管理し、未確認量の上限と待機時間を超えたレプリカ、または確認応答済みの位置からの遅れが上限を超えたレプリカだけを切る。非ループバックの bind は起動拒否（TLS は #2177）、不正値・前提の欠落（`--change-log` なし等）は DB を開く前に起動拒否する。依存の追加はない。
- 変更ログ・PITR の crash 耐性とラウンドトリップの回帰試験 `scripts/crash_test_pitr.sh` を追加した（Issue #2170・RECOVER-14 ポインタ。親 #2164。内容は [backup-restore-operations.md](docs/design/backup-restore-operations.md) の 7.1 節）。`make crash-test-pitr` を `crash-test` の前提ターゲットにして既存の CI の crash-test ジョブで実行する（新しい CI ジョブは足していない）。試験のみの変更で、公開 API・依存は変えない。`--change-log` と `--change-log-archive-dir` のサーバーを追記の最中に SIGKILL し、ベース + アーカイブからの `restore --until-lsn|--until-time` の結果が記録した状態と一致すること、`restore` 中の kill で何も不完全に公開されないこと、アーカイブの欠落・1 バイト反転・並べ替え・切り詰めを `change-log-verify` と `restore` の両方が終了コード 1 で拒否することを確かめる。補助の pg wire クライアントは #2157 のものを再利用した。
- 指定 LSN／時刻までの PITR 復元を追加した（Issue #2169・RECOVER-14 ポインタ。設計は [change-log-pitr.md](docs/design/change-log-pitr.md) の D12）。engine に `storage::{restore_to_point, PitrTarget}` を追加し、`IncrementalError` に `InvalidTarget`・`TargetOutOfRange` を足した（`#[non_exhaustive]`）。ベースの複製へ増分バックアップとアーカイブのセグメントを、指定した LSN のコミット直後、または指定時刻（レコードに記録済みのコミット時刻）を超える最初のコミットの直前まで再生する。範囲外の目標は拒否し、末尾まで黙って適用しない。wire-server の `restore` に `--change-log-archive-dir <dir>`・`--until-lsn <n>`・`--until-time <RFC 3339・ゾーン必須>` を追加した（`restore_opt::{PitrSpec, parse_until_time, restore_with_pitr}`）。引数の不正は DB を開く前に終了コード 2、範囲外・欠落・破損は 1。手順は [backup-restore-operations.md](docs/design/backup-restore-operations.md) の 4.5 節。
- 論理ダンプの往復試験を追加した（Issue #2163・RECOVER-16 ポインタ。親 #2159。設計は [logical-dump.md](docs/design/logical-dump.md) §13）。全列型・制約・外部キー・索引・VIEW・ENUM・採番・SCHEMA・関数・トリガ・ポリシーを併せ持つ fixture を、engine の API と CLI（`dump` → `dump-restore`）で COPY・INSERT の両形式について往復させ、壊れたダンプ（切り詰め・1 バイト反転・枠の入れ替え・重複）の拒否を確かめる。公開 API の変更と依存の追加はない。
- wire-server に論理ダンプのサブコマンド `dump --db <path> --out <file> (--tenant <id> | --shared-only) [--schema-only | --data-only] [--format copy|insert]` と `dump-restore --from <file> --db <new path> [--expect-tenant <id>]` を追加した（Issue #2162・RECOVER-16 ポインタ。親 #2159。設計は [logical-dump.md](docs/design/logical-dump.md) §12）。公開モジュール `dump_opt`・`dump_file`・`dump_run`・`dump_restore`（後二者は unix 限定）の追加のみで、engine の公開 API は変えない。`dump` は停止中の DB から `export_logical_dump`（片方だけのときは `export_schema_ddl`／`export_table_data`）を呼び、版つきヘッダと長さ付きの枠の SQL スクリプトを 0600 の一時名へ書いて成功したときだけ公開する（既存の出力先は上書きしない）。範囲指定は必須で、全テナントのダンプは対象外。`dump-restore` は新規パスだけを受け付け、一時名の新規 DB へ枠ごとに流し込み（本文は字句解析器で 1 文と確認し、種別ごとの許可表に合うものだけを実行。COPY は engine のバッチ上限に分けて commit）、整合検査に通ったときだけ公開する。途中の失敗は何も公開しない。復元先の親がグループ・その他から書き込める（または所有者が自分と異なる）場合は拒否し（終了コード 2）、一時 DB は復元先の親の中の 0700 の作業ディレクトリに置き、COPY は engine のバッチ上限（行数・チャンク数・合計バイト）に合わせて分ける。枠は作成 → データ → 後段の順にしか受け付けず（データの枠は DDL 権限なしのセッションで実行）、ヘッダの範囲・内容・書式と枠の食い違いは拒否する。終了コードは 0〜5。`--users` 起動のサーバーが作った DB はブートストラップ権限が未対応のため `dump` が拒否する。依存の追加はない。
- engine に表データの書き出し `Storage::export_table_data(&SchemaDdlScope, TableDataFormat, sink)` と、定義とデータを単一スナップショットで出す `Storage::export_logical_dump`（いずれも `EngineCore` が同名で委譲）を追加し、公開モジュール `catalog::ddl_export` に `TableDataFormat`・`TableDataPart`・`TableDataItem`・`TableDataSummary`・`LogicalDumpItem`・`LogicalDumpSummary` を加えた（Issue #2161・RECOVER-16 (1)(2)(3)・WIRE-13 ポインタ。設計は [logical-dump.md](docs/design/logical-dump.md) §11）。指定テナントの行だけを 1 行ずつ `COPY ... FROM STDIN` の text 形式または `INSERT` 文としてシンクへ渡す（メモリは表の大きさに比例せず、行数の上限なし）。書き出せないもの（暗黙 `id` の表・`Private` 以外の可視性の行・`INSERT` 形式での `GENERATED ALWAYS` 列・NUL を含む値）は `SchemaDdlError::Unsupported` で全体を失敗させる。
- 増分バックアップを追加した（Issue #2168・RECOVER-13・RECOVER-14 ポインタ。設計は [change-log-pitr.md](docs/design/change-log-pitr.md) の「D7 の実装判断（Issue #2168）」）。engine に `Storage::export_incremental`・`ReadOnlyStorage::export_incremental`（ベースの終点の次から最新までのログ区間を、アーカイブと同じセグメント形式の 1 ファイルとして書き出す）・関数 `storage::{chain_point_of, apply_incremental_segments}` と公開型 `storage::{ChainPoint, IncrementalSummary, ApplySummary, IncrementalError}` を追加した（いずれも追加のみ。`IncrementalError` は `#[non_exhaustive]`）。連鎖（DB 識別子・timeline・終点 LSN の連続）が切れている出力・適用は専用のエラーで fail-closed に拒否する（別 DB／別 timeline・ベースが先に進んでいる・区間が空・刈り込み済み・順序違反・欠落・重複・破損・途中切れ・形式不正）。チェックサムは鍵なしで、破損・不整合の検出であり認証ではない（細工して計算し直したファイルは通るため、増分はベースと同じ信頼境界で受け渡す。適用時はレコードの表名・型・キー／値のバイト列を事前検証し、panic させず拒否する）。適用は素の redb に対して行い、適用した行は適用先の `change_log` 表にも追記して再有効化の連続性検査を保つ。wire-server にサブコマンド `backup-incremental --db <path> --base <path> --out <path>`（停止中の DB を読み取り専用で開く。既存の出力先は上書きせず、他者が書き込めるディレクトリへは書かない）と、`restore` の繰り返し指定できる `--incremental <path>`（古い順に一時コピーへ適用してから検査・公開。失敗時は何も公開しない）、公開モジュール `incremental_opt`、公開関数 `restore_opt::restore_with_incrementals`、`RestoreArgs::incrementals`、`RestoreError::Chain` を追加した（`RestoreArgs` の構造体リテラルの下流はフィールド追加への追随が必要）。稼働中のサーバーからの取得・刈り込み済み区間をアーカイブから補う経路・指定 LSN／時刻での停止（#2169）・復元後の世代番号の進行（#2446）は未対応。依存の追加はない。
- engine にスキーマの DDL 書き出し `Storage::export_schema_ddl(&SchemaDdlScope, sink)`（`EngineCore::export_schema_ddl` も同じ）と公開モジュール `catalog::ddl_export`（`SchemaDdlScope`・`DdlSection`・`DdlObjectKind`・`DdlStatement`・`SchemaDdlSummary`・`SchemaDdlError`・`UnsupportedSchemaObject`）を追加した（Issue #2160・RECOVER-16 (1) ポインタ。親 #2159。設計は [logical-dump.md](docs/design/logical-dump.md)）。読み取りトランザクション 1 本の上でカタログを走査し、スキーマ・ロール・ENUM・SEQUENCE（現在値を含む）・表（列・既定値・制約）・VIEW・関数・外部キー・索引（HNSW の演算子クラスと `WITH` を含む）・トリガ・ポリシー・行セキュリティを、依存順の DDL 文として 1 文ずつシンクへ渡す（`PreData`／`PostData` の区分つき）。書き出せないもの（暗黙 `id` の表・マテリアライズド VIEW・権限・メンバーシップ・所有者など）と未知の redb 表は省かず `SchemaDdlError::Unsupported` で全体を失敗させる。識別子・文字列リテラルは安全にクォートし、字句解析器が読み戻せない名前は拒否する。テナント固有のオブジェクトは `SchemaDdlScope` で選んだテナント分だけを出し、他テナントの存在を示さない。
- 取得・整合検査・復元と変更ログの運用手順書を追加した（Issue #2158・RECOVER-13・RECOVER-14 ポインタ。親 #2154。設計は [backup-restore-operations.md](docs/design/backup-restore-operations.md)）。ドキュメントのみの変更で、コード・依存・CI は変えない。
- レプリケーションの運用手順書を追加した（Issue #2179・RECOVER-15 ポインタ。親 #2171。設計は [replication-operations.md](docs/design/replication-operations.md)）。ドキュメントのみの変更で、コード・依存・CI は変えない。
- 変更ログのアーカイブと保持管理を追加した（Issue #2167・RECOVER-14 ポインタ。設計は [change-log-pitr.md](docs/design/change-log-pitr.md) の D6 と「D6 の実装判断（Issue #2167）」）。engine に `Storage::{archive_change_log, verify_change_log_archive}`・`EngineCore::archive_change_log`・関数 `storage::verify_archive_dir` と公開型 `storage::{ArchiveOptions, ArchiveReport, ArchiveSummary, ArchiveExpectation, ArchiveError}`・定数 `DEFAULT_SEGMENT_BYTES`・`DEFAULT_PRUNE_RECORDS`・`DEFAULT_PRUNE_BYTES`・`SEGMENT_FORMAT_VERSION` を追加した（いずれも追加のみ）。`change_log` 表のレコードを、チェックサム付きの外部セグメントファイルへ書き出し（既存ファイルは上書きせず `hard_link` で公開）、書き出し済みの水位を保守 commit（世代を進めずレコードも生まない）で永続化し、保持設定があれば水位以下だけを上限つきで刈り込む。アーカイブの欠落（LSN の飛び・チェックサム不一致・別 DB／別 timeline・先頭や末尾の紛失）は検証で非 `Ok` になる。wire-server に `--change-log-archive-dir <dir>`・`--change-log-retain-records <n>`・`--change-log-archive-interval-secs <n>`（`--change-log` が前提。保持・周期はアーカイブ先が前提。重複指定・不正値・前提の欠落は起動拒否）、アーカイブ常駐スレッド（公開モジュール `change_log_archive`）、サブコマンド `change-log-verify --archive-dir <dir> [--db <path>]` を追加した。保持の既定は「刈り込まない」で、フラグなしの起動の挙動・無効時の経路は変わらない。再有効化の連続性検査は、表が空になっても水位を最後の LSN として扱う。`change-log-verify --db` は読み取り専用 open で開く（engine に `ReadOnlyStorage::verify_change_log_archive` を追加）。刈り込みは現在のアーカイブ先のセグメントが DB のレコードと一致するときだけ行い、書き出しは差し替えを検出して取り消し、グループ・その他が書き込めるアーカイブ先を拒否する。アーカイブファイルの保持（削除）・未アーカイブ容量の上限・無効化は未実装（設計書 7 節）。依存の追加はない。
- DB ファイルを読み取り専用で開く経路を追加し、`wire-server verify` が元ファイルを書かず、コピーも作らずに検査するようにした（Issue #3074・RECOVER-13 ポインタ。親 #2154）。engine に公開型 `storage::{ReadOnlyStorage, ReadOnlyOpenError}` を追加した（`ReadOnlyStorage::open` は redb の読み取り専用 open で、書き込み権限なしで開き共有ロックを取る。公開面は `verify_integrity` だけで書き込み API を持たない。修復・形式更新が要る状態は `NeedsWrite`、書き込み用に開かれている DB は `InUse`、その他は `Failed` で書かずに拒否する）。`Storage::open` の挙動は変えない。wire-server は公開関数 `restore_opt::verify_db` と公開型 `restore_opt::VerifyMode` を追加し、`verify` は読み取り専用で直接検査して、`NeedsWrite` のときだけ従来の一時コピー方式へ切り替える。標準出力の末尾に検査経路の行 `verify_mode=read_only|copy` を足した（終了コードの意味は変えない）。旧形式の `id` の表は移行せずに検査する。
- wire-server にサブコマンド `verify --db <path> [--memory-budget-bytes <n>]` と `restore --from <backup> --db <path>` と公開モジュール `verify_opt`・`restore_opt` を追加した（Issue #2156・RECOVER-13 ポインタ。親 #2154）。`verify` は停止中の DB を開いて `Storage::verify_integrity` の報告を `key=value` 行で出し、終了コードは 0=整合（Warning のみ含む）・1=実行時の失敗（稼働中は拒否）・2=引数／パスの拒否・4=矛盾・5=検査できなかった項目のみ。`restore` はバックアップを一時名へコピーして検査し、通った場合だけ `hard_link` で新規パスへ公開する（既存の出力先は上書きしない。上書きのフラグは設けない。通らなければ公開せず 4／5 で終了）。`backup_opt::{validate_db, validate_existing_file, validate_new_path}` を公開し、`validate_db` は長さ 0 のファイルも拒否するようになった（`backup --db` を含む）。復元後の世代番号の進行（#2446）は未接続。
- 変更ログ（永続・増分バックアップと PITR の土台）を opt-in で有効にできるようにした（Issue #3069・RECOVER-14 ポインタ。設計は [change-log-pitr.md](docs/design/change-log-pitr.md) の D10・D11）。wire-server の `--change-log` が engine の `Storage::enable_change_log`（公開 API として追加）へ結線され、有効にすると各 commit のレコードがデータと同じ redb トランザクションで `change_log` 表へ追記される。既定は無効で、無効時の挙動・結果・redb の内容は変えない。一度有効にした DB は、フラグなしでは起動を拒否し（固定文言。engine も書き込みを `54000` で拒否する。読み取りと `backup` は可）、再有効化では記録の連続性を検査する（LSN の欠落があれば拒否）。有効化した DB では、open が行っていた旧形式の表の移行を有効化の直後（記録される状態）へ移す。エラーは `StorageError::CommitFootprintUnrecordable`（`54000`）のまま分けず、原因は stderr の固定文言 1 行で区別できる。**アーカイブ・保持・増分バックアップ・PITR はまだできない**（#2167 以降）。オラクル試験（各 commit のレコードと `table_image::capture` の実差分の突き合わせ）を feature `change-log-oracle` として追加した（既定 off。テスト専用）。内部では `catalog::changed_table_generations_in_write_txn` を、世代表を 1 回だけ開いて突き合わせる実装にした（結果は同じ。表が多い DB での commit が速くなる）。公開 API の変更は、engine の `Storage::enable_change_log`・`Storage::change_log_required`・`EngineCore::change_log_required` と、wire-server の公開モジュール `change_log_opt` の定数 `REQUIRED_MESSAGE`・`ENABLED_MESSAGE` の追加のみ。`change_log_opt` の公開定数 `AVAILABLE` と `REJECT_MESSAGE` は削除した（#3067 で追加した未提供の間の拒否用で、有効化により到達不能になったため。リリース前の追加）。
- engine に DB ファイルの整合検査 `Storage::verify_integrity(&IntegrityOptions)` と公開型 `storage::{IntegrityReport, IntegrityFinding, IntegrityOptions, IntegrityError, FindingKind, Severity}` を追加した（Issue #2155・RECOVER-13 ポインタ。親 #2154）。読み取りトランザクション 1 本の上で、全 redb 表の可読性と未対応型、カタログと行ストアの対応、全行の復号とテナント整合、主キー・UNIQUE の重複、永続一意索引と GIN 相当索引の行との双方向の突き合わせ、`FOREIGN KEY` の孤児行、採番方式の表の rowid 採番状態を検査する。DB は変更しない（書き込みロックも使わない）。報告は表の識別・矛盾の種類・件数だけで、行の値・キー・テナント名を含まない。重複・参照先キーの集合は `memory_budget_bytes` を上限にハッシュ分割で再走査し、報告の組の数は `max_finding_groups` で打ち切る（打ち切りは `findings_truncated` で示す）。判定できなかったもの（未対応の型・読み取り失敗・予算超過）は `Incomplete` で、`IntegrityReport::is_consistent` は矛盾と未検査がどちらも 0 件のときだけ真になる。追加のみで、運用者用 CLI は #2156。行ストアの消失の検出には限界がある: 採番方式の表は rowid 採番状態、全方式で一意索引・GIN 索引の行の痕跡があるときだけ `RowStoreMissing`（矛盾）とする。従来方式・移行済みの表で索引にも痕跡が無い場合は消失を検出できず、`RowStoreAbsentUnverified`（警告。整合の判定は覆さない）で見せるだけである。`FindingKind`・`Severity`・`IntegrityError` は `#[non_exhaustive]`。カタログを経ない行ストア（`rows` 表とマテリアライズドビューの実体）の行の復号・テナント一致、索引カタログのエントリ単位の復号も検査する（`FindingKind::IndexCatalogEntryUndecodable` を追加）。
- 内部の書き込み点を変更ログのラッパ経由へ移した（Issue #3068・RECOVER-14 ポインタ。設計は [change-log-pitr.md](docs/design/change-log-pitr.md)）。公開 API・無効時の挙動・redb の内容は変えない。`redb::WriteTransaction` の `open_table` 等の直呼びは `clippy.toml` で禁止し、変更ログ有効時は commit 前に捕捉の漏れを検査する（既定は無効で、運用者の CLI からは #3069 まで有効にできない）。
- wire-server に `--change-log` と公開モジュール `change_log_opt` を追加した（Issue #3067・RECOVER-14 ポインタ。設計は [change-log-pitr.md](docs/design/change-log-pitr.md)）。永続変更ログ（増分バックアップ・PITR の土台）の opt-in だが、既存の書き込み点の移行とオラクルが済むまでは指定すると固定文言で起動エラーにする（fail-closed）。engine には変更ログの土台（書き込み側の表ハンドルのラッパ・capture frame・レコード形式・DB 識別子）を crate 内部の実装として追加した。engine の公開 API の変更はなく、wire-server の公開 API は `change_log_opt`（`main.rs` が別クレートとして使うため `pub mod`）の追加のみ。無効時（既定）の挙動・結果は不変。
- wire-server にサブコマンド `backup --db <path> --out <path>` を追加した（Issue #2152・RECOVER-13 ポインタ）。停止中の DB を開いて `Storage::export_snapshot` で一貫スナップショットを新規ファイルへ書き出す。稼働中のサーバーが使用中の DB は非 0 で拒否する。稼働中のサーバーからは、opt-in の `--backup-socket <path>`（unix 限定・既定は無効）で作る運用者専用の Unix ドメインソケットへ `backup --socket <path> --out <path>` で依頼する（`--db` と排他。認可は親ディレクトリ 0700 相当・ソケット 0600 のファイルシステム権限。書き込みを止めない）。engine に `EngineCore::export_snapshot` を追加した。`--out` の既存パス・`..` 成分・親の不在は DB を開く前に拒否する。終了コードは 0=成功・1=実行時の失敗・2=引数／パスの拒否・3=出力は公開済みだが後始末を確かめられなかった。公開モジュール `backup_opt` を追加した（追加のみ）。`--users` ファイルは対象外。
- engine に稼働中バックアップ向けの一貫スナップショット書き出し `Storage::export_snapshot(dest)` と公開型 `storage::{SnapshotSummary, SnapshotExportError}` を追加した（Issue #2151・RECOVER-13 ポインタ。方式は [backup-snapshot.md](docs/design/backup-snapshot.md)）。読み取り Tx 1 本の上で全 redb 表を新ファイルへ複製し、書き込みゲートを通らないため書き込みを止めない。出力先に何かあれば書かずに拒否し、一時名（0o600）へ書いて `hard_link` で公開するため最終名に不完全なファイルは残らない。未知の型の表があれば中止する。追加のみで、運用者用 CLI（#2152）が呼ぶまで表層からは使えない。
- NoSQL `search` に `highlight: {column, options?}` を追加した（Issue #3056・SEARCH-14 ポインタ）。`hybrid.text` を検索語として、SQL の `ts_headline(<column>, '<text>'[, '<options>']) AS highlight` と同じ値の `highlight` 列を応答の末尾へ足す（オプション語彙 `22023`・上限超過 `54000`・列型 `42804` も SQL と同じ。上限は CLI の設定を共有する）。`hybrid` なし・`plan` 併用・`highlight` 同名の列は `42601`。`highlight` を省略した要求の応答は不変。公開 static `http::query::schema::HIGHLIGHT_SCHEMA` と engine の公開関数 `sql::udf_call::bind_ts_headline_projection` を追加し、`SearchError`（`#[non_exhaustive]` 済み）に variant `HighlightRequiresHybrid`・`HighlightWithPlan`・`HighlightColumnConflict` を追加した。
- `EXPLAIN` の検索計画に、リランクが有効なとき末尾へ `rerank: method=...,window=...[,mmr_lambda=...],status=...` の 1 行を追記した（Issue #2147・SEARCH-15 ポインタ）。off では出力は不変で、実行時の縮退は含まない。NoSQL `search`（`vector` 指定）の explain にも載る。公開 API の変更はない。
- 英語ステミングを opt-in で実装した（Issue #3050・SEARCH-16 ポインタ）。engine に feature `english-stemmer`（既定 off。承認済みの `rust-stemmers =1.2.0` を optional 依存で追加）と `TextAnalysis::{with_english_stemmer, english_stemmer_enabled}`・`sparse::analysis::{english_stemmer_available, MAX_STEM_INPUT_BYTES}` を追加した。公開 enum `TextAnalysisFile`・`TextAnalysisReason` に variant `EnglishStemmer`・`EnglishStemmerUnavailable` を追加した（`TextAnalysisFile` を網羅的に match している下流は arm の追加が必要）。公開構造体 `text_analysis_opt::TextAnalysisRawFlags` にフィールド `english_stemmer: bool` を追加した（構造体リテラルの下流は `false` の追加か `..Default::default()` が必要）。wire-server の `--english-stemmer` は `--features engine/english-stemmer` ビルドでのみ受理する（既定ビルドは従来どおり起動エラー）。既定ビルドの結果は変わらない。
- `EXPLAIN` の `HYBRID` 検索計画に、`scalar_plan:` の後ろへ `hybrid_rrf:`・`hybrid_bm25:` の 2 行を追記した（Issue #3051・SEARCH-13 ポインタ）。BM25（`k1`・`b`）と RRF（`rrf_k`・`window`・`weights`）の実効値を、指定値か既定値かの区別（`[specified]`／`[default]`）付きで表示する。既存の行は不変で、公開 API の変更はない。
- MMR リランカーを追加した（Issue #2143・SEARCH-15 ポインタ）。engine に `rerank::{MmrReranker, validate_mmr_lambda, mmr_budget_allows, DEFAULT_MMR_LAMBDA, MMR_PAIR_BUDGET}` と `RerankMethod::{Mmr, CustomEmbedding}` を追加した。ハイブリッドに加えて密のみ（`ORDER BY embedding <=> ...` 等）にも適用し、計算量は `W × min(k_eff, W) ≤ 1,000,000` に抑える（超過は縮退 `mmr_budget`）。密のみの縮退は `k_eff` で再検索して off と同一の結果へ戻す。wire-server に `--reranker mmr` と `--rerank-mmr-lambda <0..1>`（既定 0.5）を追加した（`mmr` 以外での λ 指定・範囲外・不正書式は起動エラー）。
  BREAKING CHANGE: 公開構造体 `rerank::RerankCandidate` にフィールド `embedding: Option<&[f32]>` を、公開 enum `rerank::RerankError` に variant `InvalidEmbedding` を追加した（構造体リテラル・網羅的 `match` の下流は追随が必要。`RerankError` は今後も `#[non_exhaustive]` を後付けしない方針）。
  BREAKING CHANGE: 公開モジュール `rerank_opt` の公開構造体 `RerankRawFlags` に必須フィールド `mmr_lambda: Option<&str>` を追加した（`RerankRawFlags { reranker, window }` と書く構造体リテラルの下流はコンパイルできなくなる。移行は `mmr_lambda: None` の追加）。
- `HYBRID` の検索語引数（SQL）と NoSQL `search` の `hybrid.text` を、全文検索のクエリ構文（フレーズ `".."`・`or`・除外 `-語`・前方一致 `語*`）として解釈するようにした（Issue #2116・SEARCH-12／SQL-4／NOSQL-2 ポインタ。設計は [fulltext-query-syntax.md](docs/design/fulltext-query-syntax.md)）。演算子を含まない検索語（単独の語 `or` も含まない）は従来と同一の順位・スコア。単独の語 `or`・先頭や空白直後の `-語`・語末の `*`・閉じていない `"` を含む検索語は結果が変わりうる。項数・フレーズ長・前方一致の展開数の上限超過は `54000`（既存のバイト長・一意語数の超過は従来どおり `22000`）。可視行に本文が 1 件もない表（密のみへ縮退）でも項数・フレーズ長の上限は検査するため、従来は成功していた上限超過の検索語が `22000`／`54000` で拒否される。`USING PLAN` の検索語は構文を解釈せず従来どおり語列として扱い、EXPLAIN の出力は変えない。公開 API の追加・変更はない（`pub(crate)` のみ）。
- クロスエンコーダのリランカーを wire-server から結線した（Issue #2144・SEARCH-15 ポインタ）。engine に `rerank::{RerankMethod::CrossEncoder, RerankMethod::cross_encoder, CrossEncoderReranker::with_timeout, CrossEncoderFile, read_bounded_model_file, onnx_cross_encoder_method, cross_encoder_available, validate_rerank_timeout_ms, DEFAULT_RERANK_TIMEOUT_MS}` と、feature `cross-encoder` 限定の `OnnxCrossEncoderBackend::from_bytes` を追加した。公開 enum `CrossEncoderError` に variant `Timeout`・`ModelFile` を追加した（外部から網羅 match している場合は arm の追加が必要）。wire-server に `--reranker cross_encoder`・`--rerank-model`・`--rerank-tokenizer`・`--rerank-timeout-ms` を追加した（engine の `cross-encoder` feature 付きビルドのみ。無効ビルドは起動エラー）。推論の期限超過は検索を拒否せずリランキング前の順位に縮退する。
  BREAKING CHANGE: 公開構造体 `rerank_opt::RerankRawFlags` にフィールド `model: Option<&Path>`・`tokenizer: Option<&Path>`・`timeout_ms: Option<&str>` を追加した（`RerankRawFlags { reranker, window, mmr_lambda }` と書く構造体リテラルの下流はコンパイルできなくなる。移行は 3 フィールドに `None` を足すか `..Default::default()` を付ける）。
- ハイブリッド検索の後段にリランカーを結線した（Issue #2142・SEARCH-15 ポインタ）。engine に `rerank::{RerankMethod, RerankSettings, RerankStats, RerankDegradeReason, validate_rerank_window, DEFAULT_RERANK_WINDOW}` と `EngineCore::{with_rerank, rerank_settings, rerank_stats}` を追加した（追加のみ。既定は off で結果・レイテンシは不変）。契約違反・テキスト長上限超過は検索を拒否せずリランキング前の順位で応答し、縮退はログとカウンタに残る。密のみと `precision` はリランクしない。wire-server に `--reranker off|lexical`・`--rerank-window` を追加した（`mmr`・`cross_encoder` は未対応の起動エラー）。公開モジュール `rerank_opt` を追加した。
- ハイブリッド検索の投影で系統別順位と融合スコアを返す引数なし関数 `hybrid_dense_rank()`・`hybrid_sparse_rank()`・`hybrid_score()` を追加した（Issue #2137・SEARCH-17 ポインタ）。順位は int8（その系統の候補に無ければ NULL）、スコアは float8。`ORDER BY HYBRID(...)` を持つ検索 SELECT の最上位項目だけが使え、他の位置は `42601`。NoSQL は `search` の `hybrid` に `explain_score: true` を付けると同名の 3 列を応答へ足す（表のいずれかの列が同名なら `columns` の指定に関わらず `42601`）。結果の行・順序は不変。
  BREAKING CHANGE: 公開 enum `sql::parser::ProjectedColumn` に variant `HybridDetail`、公開 enum `SearchError`（wire-server）に variant `ExplainScoreColumnConflict` を追加した（網羅的 `match` の下流は追随が必要。`SearchError` は今回 `#[non_exhaustive]` 化したため以降は `_` 腕が必須）。引数なしの `hybrid_dense_rank()`・`hybrid_sparse_rank()`・`hybrid_score()` は予約され、同名の引数なし UDF は `42601` になる（引数付きの同名 UDF は従来どおり解決される。移行は UDF の改名）。
- NoSQL `search` の `hybrid` オブジェクトが調整キー `k1`・`b`・`rrf_k`・`window`・`weights`（`{"dense","sparse"}`）を受け付けるようにした（Issue #2122・NOSQL-2・SEARCH-13 ポインタ）。SQL の `HYBRID(..., name => value)` と同じ意味・同じ結果で実行する。値の範囲外は `22000`、未知キー・型や形の不正は `42601`。公開 static `http::query::schema::HYBRID_WEIGHTS_SCHEMA` を追加した（追加のみ）。
- wire-server に `--english-stemmer` を追加した（Issue #2129 Phase A・SEARCH-16 ポインタ）。依存の承認と feature 有効化の前は値の有無にかかわらず固定文言で起動エラーにする（従来は未知引数として拒否）。公開モジュール `english_stemmer_opt` を追加した。
- `HYBRID`／`hybrid_rrf` の調整引数 `k1`・`b` をクエリ時の BM25 計算へ接続した（Issue #2121・SEARCH-13 ポインタ）。従来の `0A000` から変わり、索引・キャッシュは再構築せず再利用する。`k1` は `1e200` 以下、範囲外・非有限スコアは `22000`。公開 API に `sparse::Bm25Params`・`SparseIndex::params`・`SparseIndex::score_within_with_params`・`hybrid::hybrid_search_with_bm25` を追加した（追加のみ）。
- 公開 struct `hybrid::HybridHit` にフィールド `dense_rank: Option<u32>`・`sparse_rank: Option<u32>` を追加した（Issue #2136・SEARCH-17 ポインタ）。融合に使った 1 始まりの実効順位（`GroupEnd` では同点グループ末尾）で、その系統の候補に無ければ `None`。融合スコア・順序は不変。
  BREAKING CHANGE: 構造体リテラルで構築している下流は追随が必要。
- `HYBRID`／`hybrid_rrf` の調整引数 `rrf_k`・`window`・`weights` を実行するようにした（Issue #2120・SEARCH-13 ポインタ）。従来の `0A000` から変わる。`window` が `LIMIT + OFFSET` 未満または `--max-result-rows` 超なら `22000`。`k1`／`b` は `0A000` のまま。公開関数 `hybrid::RrfConfig::new` は片側 0 の重みを受理する（両方 0・負・非有限は従来どおり `Err`。受理範囲の拡大のみ）。
- NoSQL の `create_index`／`drop_index` op を実行するようにした（Issue #2108・NOSQL-19・INDEX-7・INDEX-8・HTTP-15 ポインタ）。JSON をトークン列へ写像し、SQL 表層の `CREATE INDEX`／`DROP INDEX` と同じ構造検証・実行器・DDL 権限ゲートを通る（成功は `{"ok":true}`、権限のない主体は存否に関わらず `42501`）。従来の語彙外 `0A000` は返さない。`drop_index` は `table` を持たないため、`tables` 制限のあるセッションスコープでは常に `42501`。engine の `sql::allowlist::validate_create_index_tokens`／`validate_drop_index_tokens` を公開した（追加）。
  BREAKING CHANGE: 公開 enum `http::query::op::Op` に `CreateIndex`／`DropIndex` を追加し、`Op::ALL` の型を `[Op; 12]` から `[Op; 14]`、`http::query::schema::OP_SCHEMAS` の型を `[...; 12]` から `[...; 14]` へ変えた（網羅的 `match` の下流は追随が必要）。`create_index`／`drop_index` は `0A000` ではなく実行される。
- `GET /v1/openapi.json` で OpenAPI 3.1 文書を配信するようにした（Issue #2244・NOSQL-20 (3) ポインタ）。有効な Bearer を必須とし、欠落・不正・期限切れ・close 済みは `28000`（401）。本文はビルド時に埋め込んだ静的文書で、主体・テナントによらずバイト同一。`Content-Length` は省略または `0` のみで、本文あり・このパス以外への `GET`・このパスへの `GET` 以外は認証前に `08P01`。応答に `Cache-Control: no-store` を付ける。
  BREAKING CHANGE: 公開 enum `http::request::Method` に `Get` を追加した（網羅的 `match` の下流は追随が必要）。
- wire-server の公開関数 `http::query::gate::handle` に引数 `cursor_key: Option<&KeysetSealKey>`（`engine` の次、`now_wall` の前）を追加し、公開構造体 `http::session::store::SessionGrant` にフィールド `user: Option<String>` を追加した（Issue #2094・NOSQL-23 ポインタ）。`scan` のカーソルを認証ユーザーへ束縛するため。
  BREAKING CHANGE: `gate::handle` の引数と `SessionGrant` のフィールドが増えた（呼び出し・構築している下流は追随が必要）。
  BREAKING CHANGE: 公開モジュール `http::query::scan` も変わった。`execute` は引数 `cursor_key: Option<&KeysetSealKey>` が増え、戻り値が `QueryResult` から `ScanOutcome` になった（従来の結果は `outcome.result` から取る。カーソルは `outcome.next_cursor`）。`explain`・`handle`・`handle_explain` にも同じ `cursor_key` 引数が増えた（`handle` は `now_wall` の前）。公開 enum `ScanError` に variant `CursorWithOffset`・`InvalidCursor`・`CursorUnavailable` を追加した（網羅的 `match` の下流は追随が必要）。非キーセットの呼び出しは `cursor_key` に `None` を渡せば従来と同じ挙動になる。
- セッションのスコープを `POST /v1/query` の要求ごとに強制するようにした（Issue #2101・HTTP-15・ERR-4 ポインタ）。スコープ外の op・表・`read_only` 違反は実行前に固定文言の `42501`（HTTP 403）で拒否し、副作用はない。スコープ外の表は存在の有無に依らず同一応答で、スコープ内の存在しない表はスコープなしと同じ `42P01`。`POST /v1/session` のスコープ付き発行は `0A000` ではなく 200 でトークンを返す。
  BREAKING CHANGE: スコープ付きの `POST /v1/session` が `0A000` から成功に変わり、スコープ外の `POST /v1/query` が `42501` で拒否される。
- NoSQL の `upsert` op を実行するようにした（Issue #2087・NOSQL-21・SQL-20・SQL-49 ポインタ）。SQL 表層の `INSERT ... ON CONFLICT` と同じ束縛関数・実行器を通り、応答は `{"upserted":n}`。従来の固定文言 `0A000` は返さない。`Idempotency-Key` ヘッダを `upsert` でも受け付ける。
  BREAKING CHANGE: wire-server の公開定数 `http::query::gate::UPSERT_NOT_YET_AVAILABLE_MESSAGE` を削除した。
- `halfvec_*_ops` を VECTOR 列の `USING hnsw` に指定したときのエラーを `42704` から `42804` へ変えた（Issue #2016・TABLE-46 (3)・INDEX-7 ポインタ。PostgreSQL と同じ）。`vector_*_ops` を HALFVEC 列に指定した場合も `42804`。未知の演算子クラスは従来どおり `42704`。
- `BatchSearchError` に `ZeroNormQuery { query_index }` を追加した（Issue #2003・CORE-6・CORE-16・SQL-33 ポインタ）。コサイン metric のバッチにゼロノルム（アンダーフロー・オーバーフロー含む）のクエリが含まれると、primary へ渡す前に入力エラーで拒否する（縮退イベント・ラッチは起きない）。内積・L2 では従来どおり受理する。
  BREAKING CHANGE: 公開 enum `BatchSearchError` に variant `ZeroNormQuery` を追加した（網羅的 `match` の下流は追随が必要）。
- `<=>` の実行をコサイン距離（`1 - cos`）の昇順へ切り替え、`<#>` を負の内積の昇順として実行経路へ接続した（Issue #1991・SQL-33 ポインタ）。ゼロノルムの行は距離 NaN で昇順の末尾（`DESC` では先頭）に並び、同点は行の順序キー昇順。従来の `<=>` の順位（内積の降順）は `<#>` で得られる。`ResultRow.score` は演算子の距離値（`<=>` は `1 - cos`、`<#>` は `-dot`）に変わる。`<->`／`<+>` は従来どおり `0A000`。`USING MODE 'precision'` と `<#>` の併用は `0A000`。HNSW の opt-in は内積グラフのまま返った候補を厳密なコサイン距離で再採点する（入力は L2 正規化済みが契約）。互換スイッチは無い。正規化済みのベクトルでは新しい `<=>` でも従来と同じ順位になる（ほぼ同点の境界を除く）。返る値の符号と大きさは変わる。移行ガイド（#1995）: `docs/design/cosine-operator-migration.md` の「移行ガイド（#1995）」節。
  BREAKING CHANGE: `<=>` の結果の順位と `ResultRow.score` の値が変わる。公開 trait `SearchProvider` に既定実装付きのメソッド `search_cosine`／`search_cosine_subset` を追加した。
- `engine::kernel::cosine_top_k` がゼロノルム（行・クエリ）の距離 NaN を除外せず、昇順の末尾に返すようにした（Issue #2240・SQL-33 (3) ポインタ）。NaN 同士は順序キー昇順で、NaN 行も `k` を消費する。挙動の変化: ゼロノルムのクエリは空ではなく先頭 `k` 行（距離 NaN）を返す。クエリの非有限成分は従来どおり `NonFiniteQuery`。公開シグネチャの変更はない。
- コサイン用 HNSW の構築が、正規化できない行（ゼロノルム、ノルム²のアンダーフロー／オーバーフロー）で失敗せず、その行を索引から除外するようにした（Issue #2241・INDEX-7・SQL-33 ポインタ）。除外した行は HNSW 経由の結果に現れない（全走査では距離 NaN で昇順の末尾）。挿入・更新で行が正規化できなくなる／できるようになる場合も追随する。f16・SQ8 常駐でも同じ。SQL の HNSW opt-in は内積グラフのままのため、SQL からの挙動は変わらない（コサイン用の結線は #2000）。公開 enum `HnswError::NonNormalizableVector` は互換のため残すが、構築は返さない。

### Fixed

- 接続を処理するスレッドを OS が作れないとき、SQL wire の待受が panic し、サーバーのプロセスごと終了する不具合を直した（Issue #4657・WIRE-6 ポインタ）。失敗した接続は応答なしで閉じて枠を解放し、待受を続ける。SQL wire と HTTP の accept ループは、accept のエラーとスレッドの生成失敗の後に 50ms 待ち、連続する失敗の記録を最初の 1 件と復帰時の件数にまとめる。公開 API と応答の変更はない。
- 並列検索・HNSW の索引の構築と修復・レプリケーションの送信で、OS がスレッドを作れないと panic し、サーバーのプロセスごと終了する不具合を直した（Issue #4660・CORE-3・SEARCH-4 ポインタ）。検索と HNSW は、作れなかった分を呼び出し元のスレッドで処理する（検索の結果は並列度に依らず同じ）。レプリケーションは、ack の読み取りか監視を作れなければ、レコードを送らずにその接続だけを閉じる。公開 API の変更はない。
- 壊れたアロケータ状態表を持つ DB ファイルで、redb の内部が panic してプロセスが落ちる経路を、固定のエラーでの拒否に倒した（Issue #3101・RECOVER-13 ポインタ。#3074 のレビューで指摘）。`Storage::open`・`ReadOnlyStorage::open`・両者の `verify_integrity` の入口で panic を受け止め、`StorageError::Backend`・`ReadOnlyOpenError::Failed`・`IntegrityError::Backend` を返す（公開 API の形は変えない）。`wire-server verify` / `restore` は落ちずに終了コード 1 で拒否する。依存の追加はない。
- 外部キーを持つ表に行があると、`export_schema_ddl`・`export_logical_dump` が逆引き索引の物理表（`key_index_rev/`）を未分類として全体を失敗させる不具合を直した（Issue #2163・RECOVER-16 ポインタ。論理ダンプの往復試験で発見。分類の接頭辞に加えた）。
- 複数文メッセージで `CREATE [OR REPLACE] FUNCTION` の後続文が失敗したとき、関数がカタログに残る不具合を直した（Issue #2882・SQL-66・WIRE-16・RECOVER-12 ポインタ）。`CREATE FUNCTION` を書き込み扱いにして暗黙トランザクションの共有 write txn へ書き、後続文の失敗でカタログ・セッションごと巻き戻す。世代は commit 成功後にだけ進める。挙動の変化: `CREATE FUNCTION f ...; <後続文>` は暗黙トランザクションに入り（後続が未対応の DDL・`DROP FUNCTION` なら `0A000` で全体をロールバック）、`CREATE FUNCTION f ...; BEGIN; ...` は `0A000`。明示トランザクション内と暗黙トランザクション内の `DROP FUNCTION` は従来どおり `0A000`。公開 API の変更はない。

### Added

- レプリカを運用者の明示操作で昇格する `wire-server replica-promote --db <path>` を追加した（Issue #3132・RECOVER-15 (4)(5) ポインタ。親 #2171。判断は [replication-streaming.md](docs/design/replication-streaming.md) の「実装判断（Issue #3132）」）。engine に `Storage::promote_replica` と公開型 `storage::{PromoteReport, PromoteError}`（`PromoteError` は `#[non_exhaustive]`）を、wire-server に公開モジュール `replica_promote_opt` を追加した。破壊的変更はない。

- SQL 組み込み関数 `ts_headline(doc, query[, options])` を追加した（Issue #2125・SEARCH-14 ポインタ）。一致箇所を `StartSel`／`StopSel` で囲んだ抜粋を返す。オプション 8 種（`StartSel`・`StopSel`・`MaxWords`・`MinWords`・`ShortWord`・`HighlightAll`・`MaxFragments`・`FragmentDelimiter`）と既定値は PostgreSQL 17 に合わせ、ASCII の英字・空白・基本的な句読点では出力が一致する。HTML などはエスケープしない（表示側の責務）。未知のオプション・不正な値は `22023`、書式エラーは `42601`、出力長・断片数・仕事量の上限超過は切り詰めずに `54000`。出力長と断片数の上限は新フラグ `--max-ts-headline-bytes`／`--max-ts-headline-fragments` で下げられる。公開モジュール `headline_limits`・`sparse::headline` と `EngineCore::with_headline_limits`／`headline_limits` を追加した。式索引・生成列には置けない（`42P17`）。
  BREAKING CHANGE: 公開 enum `sql::udf_call::BuiltinFn` に variant `TsHeadline2`／`TsHeadline3` を追加した（網羅的 `match` の下流は追随が必要）。
- 除外語・前方一致・`or` を可視集合の BM25 へ結線する評価経路を追加した（Issue #2115・SEARCH-12／RLS-8 ポインタ）。`SparseIndex::score_text_query_within`／`score_text_query_str_within`・`sparse::text_eval::TextSearchError`・`text_query_limits::TextQueryLimits`・`EngineCore::with_text_query_limits`、wire-server の起動フラグ `--max-text-query-terms`・`--max-text-query-prefix-expansions`（範囲 `1`〜`1024`）。上限超過は `54000`。SQL／NoSQL への配線は #2116。
- wire-server に `--stopwords-file <path>`・`--synonyms-file <path>` を追加し、疎検索（BM25）のストップワード・同義語を opt-in で設定できるようにした（Issue #2130・SEARCH-16 ポインタ）。起動時にだけ読み、不正・上限超過のファイルは起動エラー（セッション・SQL・HTTP からは変更不可）。engine に `sparse::TextAnalysis`・`SparseIndex::build_with_analysis`・`EngineCore::with_text_analysis` 等を追加した。未指定時の結果は不変。
- 疎索引に出現位置を持たせ、フレーズ一致の基本関数を追加した（Issue #2114・SEARCH-12 ポインタ）。公開モジュール `sparse::phrase` の `PhrasePattern`・`PhraseHit`・`PhraseError`・`MAX_PHRASE_REQUIRED_TOKENS` と、`SparseIndex::phrase_matches`／`phrase_matches_within`／`approx_position_heap_bytes`。位置のぶん `approx_heap_bytes` が増える（実測は docs/design/sparse-inverted-index.md）。スコアは変わらない。
- 全文検索クエリ構文のパーサ `sparse::text_query::parse_text_query` を追加した（Issue #2113・SEARCH-12 ポインタ）。引用符フレーズ・`or`・`-` 除外・語末 `*` の前方一致を構文木へ変換する純関数で、追加のみ（既存の検索経路は未結線）。
- `HYBRID`／`hybrid_rrf` に名前付き調整引数 `k1`・`b`・`rrf_k`・`window`・`weights` の構文と束縛を追加した（Issue #2119・SEARCH-13 ポインタ）。字句は空白なしの `=>` を 1 トークンにする（`= >` は従来どおり 2 トークン）。範囲外・型の不一致は `22000`、未知の名前・曖昧な構文は `42601`。実行器が未接続の間は、調整引数を指定した文を実行・EXPLAIN とも `0A000` で拒否する。名前付き引数なしの文の結果は変わらない。
  BREAKING CHANGE: 公開 enum `sql::allowlist::FunctionArg` に variant `Named` を、`sql::parser::Ranking::Hybrid` にフィールド `tuning` を、公開 enum `sql::lexer::Token` に variant `NamedArgArrow` を追加した（網羅的 `match` や構造体リテラルで構築している下流は追随が必要）。
- NoSQL の `scan` に不透明カーソル `after`／`next_cursor` を追加した（Issue #2094・NOSQL-23・TASK-253 ポインタ）。`after`（文字列または `null`）を付けた要求だけがキーセットモードで、応答の `row_count` の後ろに `next_cursor`（最後のページは `null`）が付く。`offset` との併用は `42601`、改ざん・別ユーザー・別テナント・別 `sort`・別表・別サーバー鍵のカーソルは `22000`。`after` の無い要求は不変。封緘鍵はプロセス内だけで保持し、再起動で既発行カーソルは無効になる。
- wire-server に `http::session::scope::ScopeViolation`・`SessionScope::check`・`http::query::op::Op::allowed_in_read_only` を追加した（Issue #2101・HTTP-15 ポインタ）。
- wire-server に公開モジュール `http::query::openapi` を追加した（Issue #2104・NOSQL-20 ポインタ）。`OP_SCHEMAS` から OpenAPI 3.1 の要求本文スキーマ文書を生成する `document`／`render_pretty` を提供する（手元確認用に `examples/openapi_dump.rs` も追加）。

- `EngineCore::execute_bound_upsert_in_session` を追加した（Issue #2087・NOSQL-21 ポインタ）。束縛済み UPSERT のセッション対応入口で、権限・INDEX-4 上限・台帳を SQL 表層と同じ実行器で扱う。
- `EXPLAIN (FORMAT JSON) <文>` を追加した（Issue #2059・SQL-76 (1)(6) ポインタ）。PostgreSQL 互換の JSON を 1 行 1 列（`QUERY PLAN`・型 `json`・OID 114）で返し、JSON と TEXT は同じ情報を持つ。`FORMAT TEXT`／オプションなしは従来と同一。`FORMAT XML|YAML` と未実装の既知オプションは `0A000`、`FORMAT` の不正値は `22023`、未知の名前・構文の誤りは `42601`。
  BREAKING CHANGE: 公開 enum `ParsedSql` に variant `ExplainJson(Box<ParsedSql>)` を追加した（網羅的 `match` の下流は追随が必要）。
- `EXPLAIN (VERBOSE)`／`EXPLAIN VERBOSE` を実装した（Issue #2060・SQL-76 (4)(5) ポインタ）。根の段へ `output:`（結果の列名）と、距離順位付けの検索では `distance_metric:` を足す。`COSTS` は出力を変えない。`ANALYZE` との併用・`INSERT`・分割実行・一時表は `0A000`。`ParsedSql` に variant `ExplainVerbose` を追加した（`#[non_exhaustive]` のためクレート外に非破壊）。
- DML の `EXPLAIN ANALYZE` を実装した（Issue #2055・SQL-76 (2)(3) ポインタ）。述語形の `UPDATE`／`DELETE` と `INSERT` を実際に実行し（autocommit では commit・`USING OPERATION_ID` の台帳記録を伴い、自動では巻き戻さない。明示トランザクションでは `ROLLBACK` で戻る）、`QUERY PLAN` に実測値を併記する。権限・READ ONLY（`25006`）は通常の DML と同じ。分割実行・`VERBOSE`・`FORMAT JSON` は拒否する。公開 enum `ParsedSql` に variant `ExplainAnalyzeDml` を追加した（`#[non_exhaustive]` のため非破壊）
- SELECT の `EXPLAIN ANALYZE` を実装した（Issue #2054・SQL-76 (1)(2)(3) ポインタ）。`EXPLAIN (ANALYZE ...)` と前置形 `EXPLAIN ANALYZE` で SELECT を実行し、計画の根の段に `actual_rows`／`actual_loops`／`actual_total_time_ms`、末尾に `planning_time_ms`／`execution_time_ms` を併記する（結果の行は返さない）。DML・`USING PLAN`・一時表・`VERBOSE`・`FORMAT JSON`・`$n` 付きは拒否する。公開 enum `ParsedSql` に variant `ExplainAnalyze` を追加した（`#[non_exhaustive]` のため非破壊）
- `EXPLAIN ANALYZE` が HNSW の実行時の判断を併記するようにした（Issue #2056・SQL-76 (2)(3) ポインタ）。HNSW 経路を通った文の根の段に `hnsw_index_cache`／`hnsw_exact_scan`／`hnsw_iterative_scan`／`hnsw_refetch_rounds` の行が加わる（実行した 1 文の分のみで、他テナントの行量に依存しない）。静的な `EXPLAIN` の出力は変わらない。
- `EXPLAIN (<オプション>[, ...]) <文>` を解析するようにした（Issue #2058・SQL-76 (1) ポインタ）。`COSTS`・`FORMAT TEXT`・明示的な偽は受理し、未実装の `ANALYZE`／`VERBOSE`／`SUMMARY`／`FORMAT JSON` は `0A000`。同じオプションは後の指定が勝つ。公開 API の変更はない
- `EXPLAIN INSERT` を受理した（Issue #2051・SQL-75 (2)(3)(5)(6) ポインタ）。実行せず `insert` 段の木（挿入方式・`ON CONFLICT` の対象の種別・`RETURNING`／`USING OPERATION_ID` の有無。`INSERT ... SELECT` は内側の計画）を返す。書き込み・台帳・採番は起こさない。公開 API に `ParsedSql::ExplainInsert`（`#[non_exhaustive]` への追加で非破壊）と `engine::sql::insert_explain` を追加した。ビュー・一時表は `0A000`、`$n` は `42601`。
- HALFVEC 列の HNSW 索引を追加した（Issue #2016・TABLE-46 (3)(4)(6)・INDEX-7 ポインタ）。`USING hnsw (h halfvec_{cosine,l2,ip,l1}_ops)`（省略は `halfvec_cosine_ops`）を 4,000 次元まで宣言でき、宣言済み表への `<=>` kNN が HNSW を使う（常駐はエンジン設定と独立に F16。`--hnsw-scope all` でも宣言の無い HALFVEC 表には暗黙の HNSW を作らない）。公開 API に `catalog::HnswOpClassFamily`・`VectorOpClass::resolve_family_name`・`catalog::MAX_HALFVEC_HNSW_DIM`・`ValidatedCreateIndex::hnsw_family` を追加した（追加のみ）。
- `INT8VEC(N)` 列で距離演算子 `<->`・`<#>`・`<=>` の kNN・WHERE の距離比較・投影の距離列が動くようにした（Issue #2953・TABLE-49 (1)(4)(5) ポインタ）。整数のまま厳密に計算し、距離列は float8。`<+>`・hybrid・`USING PLAN`・`USING MODE`・`HINT ORDER`・precision は `0A000`。NoSQL `search` は対象外（`0A000`）のまま。`vector` との差と量子化誤差の実測は `docs/design/column-type-extension.md` に記録。
  BREAKING CHANGE: 公開 enum `BoundExpr` に variant `Int8VecDistance { kind, index, query }` を追加した（網羅的 `match` の下流は追随が必要）。
- wire-server の公開関数 `bind_search_with_limits` は 4 引数のまま維持し（`metric` 省略時は従来どおり cosine）、索引既定の解決器付きの版を `bind_search_with_metric_resolver` として追加した（Issue #2243）。NoSQL（HTTP）表層は本リポの既存の実装範囲（NOSQL-2）であり、Web API 製品とは別である。
- 束縛済み検索の距離種別を呼び出し側から指定・既定解決できる公開 API を追加した（Issue #2243・NOSQL-2・SQL-33 (7) ポインタ）。`BoundStatement::with_distance_kind` を公開し、`EngineCore::execute_bound_search_with_index_metric_in_session`／`explain_bound_search_with_index_metric_in_session` と、索引の opclass に従う既定距離を遅延解決する `core::IndexMetricDefault` を追加した。既存の `execute_bound_search_in_session`／`explain_bound_search_in_session` は変更なし。束縛済み検索入口は非 Cosine と Hybrid・`precision` の組を `42601`／`0A000` で拒否する（SQL と同じ分類）。
- bit 列の距離 `<~>`（Hamming）・`<%>`（Jaccard）と組み込み関数 `hamming_distance`・`jaccard_distance` を SQL に接続した（Issue #2970・親 #2020・TABLE-48 (2)(4)(5) ポインタ）。広域取得の `ORDER BY` 式キー・投影・WHERE の比較の被演算子で受理し、結果は float8、NULL 行は NULL、長さ不一致は `22000`、リテラルの上限超過は `54000`・文字種違反は `22P02`、bit 以外の型は `42883`。2 関数名は予約名になり同名の `CREATE FUNCTION` は `42723`。`$n`（WIRE-12）は対象外で従来どおり `42601`。運用例（`binary_quantize` で粗選別して元のベクトルで並べ直す）は `docs/design/column-type-extension.md` に記載。
  BREAKING CHANGE: 公開 enum `BoundExpr` に variant `BitColumnRef`・`BitLiteral`、`BuiltinFn` に `HammingDistance`・`JaccardDistance` を追加した（網羅 `match` の下流は追随が必要）。VECTOR 列を持たず BIT 列だけを持つ表への NoSQL `search`／`USING PLAN` のエラーコードが `22000` から `0A000` に変わる（TABLE-48 (5)）。
- セッション変数 `hnsw.iterative_scan`（`off`／`relaxed_order`／`strict_order`。既定 `strict_order`）と `hnsw.max_scan_tuples`（1〜2,147,483,647。既定 20,000）の `SET`／`SHOW`／`RESET` を追加した（Issue #2033・親 #2031・SQL-73 ポインタ）。範囲外・不正値は `22023`、`SET LOCAL` は明示トランザクション内で適用され COMMIT 時に復元される（`hnsw.ef_search` の `SET LOCAL` は未対応で `0A000`）。設定は HNSW を使える kNN の探索経路だけに効き、DISTANCE 先行（`HINT ORDER(DISTANCE, ...)`）の SCALAR 事後フィルタで件数が目標に届かないとき、取得件数を倍々に増やして再探索する（上限は `max_scan_tuples`・SQL-46 の走査行数上限・`MAX_SEARCH_K`。到達してもエラーにせずそれまでの結果を返す）。`off` は反復せず取得件数を実効 `ef_search` で打ち切る。`relaxed_order` は現状 `strict_order` と同動作。厳密走査・ハイブリッドの結果と `USING MODE` は変えない。EXPLAIN の `hnsw_params:` 行の末尾に `iterative_scan=`・`max_scan_tuples=` の実効値を追加した。
  BREAKING CHANGE: 公開 enum `Statement`／`SqlOutcome` に variant `SetHnswScanSetting`（`Statement` はさらに `ShowHnswScanSetting`）を追加し、公開型 `HnswIterativeScan`・`HnswSessionSearch`・`HnswScanSetting` 等を新設し、`HnswIndexCacheStats` にフィールドを追加した（網羅的 `match`・構造体リテラルの下流は追随が必要）。HNSW を使える DISTANCE 先行の kNN は既定（`strict_order`）で件数が不足しなくなり、`hnsw_params:` 行の末尾が変わる。
- `VECTOR` 列の NULL を保存できるようにした（Issue #2042・TABLE-26 (1)〜(4) ポインタ）。`CREATE TABLE` の `VECTOR(n)` は `NOT NULL` を付けなければ nullable（従来は常に非 nullable）、CTAS の VECTOR 列も nullable になる。nullable な列は INSERT の省略・明示 `NULL`・`UPDATE SET v = NULL` を受理し、空 embedding として保存して NULL として読む。`NOT NULL` の列は同じ操作が `23502`（従来の `22000` から変更）。`ALTER TABLE ADD COLUMN v VECTOR(n)`（表に VECTOR 列が無い場合。`NOT NULL` 付きは `42601`）と `ALTER COLUMN DROP NOT NULL`（VECTOR 列）を受理する。`SET NOT NULL`（VECTOR 列）は従来どおり拒否。NoSQL の `create_table` は VECTOR 列の `nullable: true` を受理し、`insert` の `null`・省略は nullable 列で NULL になる。カタログの列行は VECTOR 列の nullable を `2` で書く（版は上げない）。改訂前の表の VECTOR 列（`1`）は NOT NULL として読むため既存表の挙動は変わらない。旧バイナリは `2` を拒否する（前方互換なし）。NULL 行を含む表の kNN の扱いは Issue #2043 の項目を参照。
  BREAKING CHANGE: 新規作成する表の VECTOR 列が既定で nullable になり、VECTOR 列への NULL の拒否コードが `22000` から `23502` に変わる。
- NULL の `VECTOR` 行を kNN・hybrid の密側から除外した（Issue #2043・TABLE-26 (2)(3) ポインタ）。NULL 行を含む表の `ORDER BY v <=> q`／`<#> q`／`HYBRID(...)` は `0A000` を返さなくなり、NULL 行は距離順位に現れず、NULL でない可視行が k 件に満たなければ k 件未満を返す。hybrid では NULL 行は疎側の候補にだけ残り、投影した `VECTOR` 列は NULL になる。NULL 行を含む表では HNSW 索引を使わず、NULL を除いた厳密走査で応答する（索引に NULL 行を入れない）。NULL 行を持たない表の挙動は変わらない。他テナントの NULL 行は結果・件数・エラーに影響しない。
- セッション変数 `hnsw.ef_search` の `SET`／`SHOW`／`RESET` を追加した（Issue #2030・SQL-73 ポインタ）。範囲は 1〜1000（範囲外は `22023`、`SET LOCAL` は `0A000`）、未設定時は構築時の値（既定 64）。非ハイブリッドの HNSW 探索と EXPLAIN の `hnsw_params:` 行にだけ効き、厳密走査・ハイブリッドの結果と `USING MODE` は変えない。
  BREAKING CHANGE: 公開 enum `Statement` に `SetHnswEfSearch`・`ShowHnswEfSearch`、`SqlOutcome` に `SetHnswEfSearch` を追加し、公開 enum `HnswEfSearchSetting` を新設した（網羅的 `match` の下流は追随が必要）。
- `CREATE INDEX ... USING hnsw (col) WITH (m = n, ef_construction = n)` を追加した（Issue #2029・SQL-33 (5) ポインタ）。`m` は 2〜100、`ef_construction` は 4〜1000 かつ `2 * m` 以上（省略したキーは pgvector の既定 16／64 で補う）。範囲外・未知/重複キー・整数でない値は `22023`、btree／gin への `WITH` と引用符付きの値は `0A000`、構文の不整合は `42601`。値はカタログ版 `v10` に永続化し、宣言した値で HNSW グラフを構築する（`ef_search` は従来どおり provider の値）。`EXPLAIN` の `hnsw_params:` も宣言の値を出す。`WITH` 省略の宣言は従来の `v1`／`v9` のままで挙動もバイト列も変わらない。挙動の変化: HNSW 宣言の `WITH (...)` は従来 `42601` だったが受理に変わる。旧バイナリは `v10` を未知の版として拒否する（前方互換なし）。
  BREAKING CHANGE: 公開構造体 `IndexDef` にフィールド `hnsw_options: Option<HnswIndexOptions>` を追加した（構造体リテラルで構築する下流は追随が必要。`IndexDef::new` と `with_hnsw_options` を使う）。
- ベクトル関数 `binary_quantize(vector)` を追加した（Issue #2023・TABLE-48 (3) ポインタ）。正の成分を 1、それ以外を 0 とする `bit(d)` を返す（pgvector と同じ規則。NULL は NULL）。引数は表の VECTOR 列に限り、加工したベクトル式は `0A000`、VECTOR 以外は `42804`。結果は投影の最上位と BIT 列への `UPDATE ... SET`（長さ不一致は `22026`）・`INSERT ... SELECT`・`CREATE TABLE AS` で使え、比較・並べ替え・グループ化・関数引数・`CAST` などは `0A000`。名前は予約され、同名の `CREATE FUNCTION` は `42723`。
  BREAKING CHANGE: 公開 enum `BuiltinFn` に `BinaryQuantize`、`ExprType` に `Bit`、`ExprValue` に `Bit(BitString)` を追加した（網羅的 `match` の下流は追随が必要）。
- GPU バッチ検索の f32 算術経路に L2 とコサインを追加した（Issue #2003・親 #2002・CORE-6・CORE-16・SQL-33 ポインタ）。`batch_search::BatchMetric`（`InnerProduct`〔既定〕・`L2`・`Cosine`）、`ResidentMatrix::{build_with_metric, metric}`、`BatchBackend::metric`（既定実装は内積）、`FallbackBatchEngine::{build_with_metric, build_with_gpu_metric, build_with_gpu_reference_metric}`、`GpuBatchBackend::metric`、`GpuF32ContrastBackend::try_new_with_metric` を追加した。スコアは全 metric で「大きいほど近い」（L2 は `-Σ(r-q)²`、コサインは行・クエリを正規化した内積）。既存の `build`・`try_new` は内積のまま挙動不変。GPU の f16 算術版と packed i8 版は内積専用で、L2 では選ばれず、i8 版は内積以外の行列の構築を `InitFailed` で拒否する。詳細は `docs/design/gpu-batch-metric.md`。
- `HALFVEC(N)` 列の距離計算とテキスト入出力を追加した（Issue #2015・TABLE-46 ポインタ、SQL-72・SQL-33・SQL-74 併記）。距離関数 4 種・距離演算子（WHERE／投影）・演算子形 kNN（`<=>`／`<#>`。全走査ソート）が HALFVEC 列で使え、値は f16 を f32 へ広げて VECTOR と同じ f32 カーネルで計算する（問い合わせ側のリテラルも f16 へ丸める）。`'[..]'::halfvec[(N)]`・`CAST('[..]' AS halfvec[(N)])`・`halfvec '[..]'` は文字列リテラルに限り受理し、丸め済みの `[a,b,..]` を text で返す。`<->`／`<+>` の演算子形 kNN・列の CAST・`$n`・HNSW・hybrid・`USING PLAN` は従来どおり fail-closed。精度の実測は `docs/design/column-type-extension.md` を参照。
  BREAKING CHANGE: 公開 enum `BoundExpr` に `HalfVecColumnRef`・`HalfVecDistance` を追加した（網羅的 `match` の下流は追随が必要）。
- ベクトル関数 `vector_dims`・`vector_norm`・`l2_normalize`・`subvector` を追加した（Issue #2012・SQL-72 (1)(2)(5)(6) ポインタ）。`vector_norm` は `vec_norm` の別名、`subvector` は 1 始まりで範囲外・非整数・`i32` 範囲外を `22000`／`22003` で拒否する。4 名は予約名になり、同名の `CREATE FUNCTION` は `42723`、既存の同名 UDF は組み込みが優先される。ベクトルリテラルと `$n` の引数は未対応（従来どおり `42804`）。
- `HALFVEC(N)` 列型を追加した（Issue #2014・TABLE-46 (1)(4)(5) ポインタ）。`CREATE TABLE` で宣言でき、値は IEEE 754 binary16 でスカラーペイロードに保存する。INSERT／UPDATE SET／UPSERT／NoSQL insert の入力は VECTOR と同じ検証の後に f16 へ丸め（次元不一致・非有限は `22000`、f16 範囲外は `22003`）、SELECT は f32 へ広げて返す。VECTOR と合わせて表に 0〜1 本。距離計算・CAST・HNSW・ADD COLUMN・PK/UNIQUE・索引・COPY などは fail-closed（兄弟 Issue #2015・#2016 ほかの担当）。
  BREAKING CHANGE: 公開 enum `ColumnType`・`row_codec::Value`・`row_codec::ScalarRef`・`sql::ddl_column_type::SqlColumnTypeName` に `HalfVec` を追加した（網羅的 `match` の下流は追随が必要）。
- `INT8VEC(N)` 列型を追加した（Issue #2018・TABLE-49 (1)(3)(4) ポインタ）。`CREATE TABLE` で宣言でき、要素は −128〜127 の整数で、値は i8 列としてスカラーペイロードに保存する。INSERT／UPDATE SET／UPSERT／`$n` テキスト／NoSQL insert・update の入力は範囲外 `22003`・整数でない表記 `22P02`・次元不一致 `22000`・長さ超過 `54000` で拒否し、SELECT は f32 へ広げて返す（テキスト `[1,-2,3]`、型 OID 25）。VECTOR・HALFVEC と合わせて表に 0〜1 本。`INT8` は BIGINT の別名のまま。距離計算（兄弟 Issue #2019）・CAST・ADD COLUMN・PK/UNIQUE・索引・COPY などは fail-closed。
  BREAKING CHANGE: 公開 enum `ColumnType`・`row_codec::Value`・`row_codec::ScalarRef`・`sql::ddl_column_type::SqlColumnTypeName` に `Int8Vec`、wire-server の `TypedJsonError` に `InvalidInt8VecText` を追加した（網羅的 `match` の下流は追随が必要）。
- `SPARSEVEC(N)` 列型を追加した（Issue #2025・TABLE-47 (1)(2)(5) ポインタ）。`CREATE TABLE` で宣言でき（N は 1〜1,000,000,000）、非ゼロ要素（位置・値）だけを位置昇順で保存する。INSERT／UPDATE SET／UPSERT／`$n` テキスト／NoSQL insert・update の入力 `{idx:val,...}/N`（位置は 1 始まり）は、形式不正 `22P02`・位置範囲外／重複／非有限／次元不一致 `22000`・リテラル長（512 KiB）／次元／非ゼロ数（既定 16,000）の超過 `54000` で拒否し、SELECT は同じテキスト表現で返す（型 OID 25）。VECTOR・HALFVEC・INT8VEC と合わせて表に 0〜1 本。距離計算・kNN（兄弟 Issue #2026）・CAST・ADD COLUMN・PK/UNIQUE・索引・COPY などは fail-closed。
  BREAKING CHANGE: 公開 enum `ColumnType`・`row_codec::Value`・`row_codec::ScalarRef`・`sql::ddl_column_type::SqlColumnTypeName`・`sql::exec::Cell` に `SparseVec` を追加し、公開モジュール `sparse_vector` を追加した（網羅的 `match` の下流は追随が必要）。
- 距離関数 `l2_distance`／`cosine_distance`／`inner_product`／`l1_distance` をスカラー関数として追加した（Issue #2011・SQL-72 (1)(2)・SQL-33 (3)(4) ポインタ）。引数は VECTOR 型の式とベクトルリテラル（文字列）で、投影・WHERE・ORDER BY・集計の引数で使える。戻り値は float8 で、演算子 `<->`／`<=>`／`<+>` と同じ値、`inner_product` は `<#>` の符号を反転した正の内積。引数に NULL があれば NULL、次元不一致は `22000`、ゼロノルムのコサインは NaN。非 VECTOR の引数は `42883`、VECTOR の式を含まない形（リテラル同士・NULL とリテラル）は `0A000`。式索引・CHECK・宣言的 UDF の本体では `0A000`。`ORDER BY` の関数形は全走査ソートで評価し ANN 索引は使わない。4 つの名前は組み込み関数名として予約され、同名の `CREATE FUNCTION` は拒否される（互換性変更）
  BREAKING CHANGE: 公開 enum `BoundExpr` に `VectorLiteral(Arc<[f32]>)`、公開 enum `BuiltinFn` に `L2Distance`／`CosineDistance`／`InnerProduct`／`L1Distance` を追加した（網羅的 `match` の下流は追随が必要）。
- GPU バッチ検索の距離種別 `engine::gpu_batch::GpuBatchMetric` と `GpuI8BatchBackend::try_new_with_metric` を追加した（Issue #2004・親 #2002・CORE-8・CORE-16・SQL-33 ポインタ）。i8 経路は InnerProduct・Cosine・L2 に対応し、L1 は `InitFailed` で拒否する（非破壊。`try_new` と `GpuI8Options` は不変）。
- 距離順 `ORDER BY` を持つ検索 SELECT の投影位置に距離列 `<VECTOR 列> <距離演算子> <リテラル|$n> [AS 別名]` を受理し、float8 で返すようにした（Issue #2007・SQL-33 (7) ポインタ）。列・演算子種別・クエリベクトルが `ORDER BY` と同一の形だけを受理する（種別・列の不一致や距離 `ORDER BY` のない文は `42601`、クエリベクトルの不一致は `0A000`）。値は RLS 後の行から計算し、ゼロノルムのコサインは NaN。`<->`／`<#>`／`<+>` の実行はカーネル接続（#1981・#1991）まで `0A000` のまま。従来 `42601` だった入力は受理に変わる。公開 API の変更はない。
- `avg(<VECTOR 列>)` と VECTOR 型の式（`avg(vec_div(embedding, 2))` 等）の `avg` を受け付けるようにした（Issue #2039・SQL-72 (3) ポインタ）。要素ごとに f64 で累積し、確定時に件数で割って f32 へ丸める。NULL 行は飛ばし、対象 0 行なら NULL、次元不一致は `22000`、f32 範囲超過は `22003`（和が f32 範囲を超えても平均が収まれば成功する）。`GROUP BY`・`FILTER`・他の集計への `HAVING`・`count(DISTINCT ...)` と併用できる。結果列は `vector`（wire の型 OID は 25）。挙動変更: `AVG(<VECTOR 列>)`／`AVG(<VECTOR 式>)` は `42883` から受理に変わる。`MIN`／`MAX`、NoSQL、JOIN、FROM なしの SELECT、ウィンドウ（`0A000`）、集計結果の `HAVING`／`ORDER BY`／演算は従来どおり拒否。公開 API の変更はない。
- `sum(<VECTOR 列>)` と VECTOR 型の式（`sum(vec_div(embedding, 2))` 等）の `sum` を受け付けるようにした（Issue #2038・SQL-72 (3) ポインタ）。要素ごとに f64 で累積して f32 へ丸め、NULL 行は飛ばし、対象 0 行なら NULL、次元不一致は `22000`、f32 範囲超過は `22003`。`GROUP BY`・`FILTER`・他の集計への `HAVING` と併用できる。結果列は `vector`（wire の型 OID は 25）。挙動変更: `SUM(<VECTOR 列>)` は `42883` から受理に変わる。`MIN`／`MAX`／`AVG`、NoSQL、JOIN、FROM なしの SELECT、ウィンドウ（`0A000`）、集計結果の `HAVING`／`ORDER BY`／演算（`0A000`／`42601`）は従来どおり拒否。公開 API の変更はない。
- 距離順 `ORDER BY` で `LIMIT` を省略（`LIMIT ALL`・`OFFSET` 単独を含む）できるようにした（Issue #2242・SQL-33・SQL-34・SQL-75 ポインタ）。ANN 索引を使わず可視行を厳密全走査して距離順にすべて返す。可視件数（`OFFSET` 適用後）が `--max-result-rows` を超えたら行を返さず `54000`。`USING MODE 'precision'` との併用は `0A000`。hybrid 関数形・`USING PLAN` の省略は従来どおり `42601`。`EXPLAIN` の `ann_plan:` に `plain_scan_limit_omitted` を追加した（`AnnPlan::PlainScanLimitOmitted` の追加は `#[non_exhaustive]` のため非破壊）。従来 `42601` だった入力は受理に変わる。
- kNN の `ORDER BY` と `$n` のベクトル位置が距離演算子 4 種（`<=>`／`<->`／`<#>`／`<+>`）を受け付けるようにした（Issue #1977・SQL-33・WIRE-12 ポインタ）。`ValidatedStatement::{distance_kind, with_distance_kind}` と `BoundStatement::distance_kind` を追加。`<->`／`<#>`／`<+>` は従来の `42601` から、構文・束縛を通って実行時 `0A000`（カーネル接続は後続 Issue）に変わる。`<=>` の挙動は不変。
- `WHERE` 内の距離比較（`<VECTOR 列> <距離演算子> <ベクトルリテラル> <比較> <数値>`、`[NOT] BETWEEN`、`NOT`、逆向き）を評価するようにした（Issue #2036・SQL-74。#2035 の束縛までを受けた評価）。述語は RLS 後の可視行だけに適用し、厳密に評価した場合と一致する。ゼロノルムのコサイン距離は NaN で、比較は PG の float8 順序（NaN 同士は等しく最大）。`HINT ORDER` で DISTANCE を先にしても距離述語を含む文は事前フィルタに倒し、取りこぼしを防ぐ。詳細は `docs/design/radius-search.md`。
  BREAKING CHANGE: 公開 enum `BoundExpr` に `VectorDistance { kind, query }` を追加した（網羅的 `match` の下流は追随が必要）。従来 `0A000` だった距離比較は受理に変わる。
- kNN の距離順 `ORDER BY` で `ASC`／`DESC` を受理するようにした（Issue #2009・SQL-33 (2)・SQL-75 (4)）。従来は `DESC` が `42601`。`DESC` は ANN 索引を使わず可視行を全走査し、遠い順（同点は行の順序キー昇順）で返す。`USING MODE 'precision'` との併用は `0A000`。`EXPLAIN` の `ann_plan:` は `plain_scan_descending`。公開 API の追加: `AnnPlan::PlainScanDescending`（`#[non_exhaustive]`）・`ValidatedStatement::{distance_descending, with_distance_descending}`・`BoundStatement::distance_descending`。既存の公開シグネチャの変更なし。
- セッションの UDF 数の上限をカタログ由来（`catalog::function::MAX_FUNCTIONS`）とセッション限定（`MAX_SESSION_UDFS`）で分離した（Issue #2883・SQL-66 (5)）。カタログが満杯でも公開 API の `define_function*`・`register_wasm_udf*` が通り、セッション限定が満杯でも永続 `CREATE FUNCTION`・ロードが通る。各上限の超過は `54000`。`MAX_SESSION_UDFS` の値は 64 のままで、意味が「カタログ由来を除くセッション限定の合計」に変わる。`engine::sql::udf_call::MAX_REGISTRY_UDFS` を追加した。公開シグネチャの変更はない。
- 明示トランザクションの書き込み後に作った `SAVEPOINT` への `ROLLBACK TO` と、一時表を使ったトランザクションの `ROLLBACK TO` を実装した（Issue #2879・SQL-69）。基底 savepoint への復元と内容差分の再適用で巻き戻す。差分を取れない場合（未知の型のテーブル・上限超過）は従来どおり固定文言の `0A000`。PL/pgSQL の `EXCEPTION` 節の内部 savepoint は従来のまま。
- 文単位のデッドライン（`engine::interrupt::DeadlineScope`。Issue #1951）を、書き込み・COPY・分割実行 DML・ベクトル検索・GPU バッチの経路へ結線した（Issue #1953・SQL-71・SQL-32 ポインタ）。期限切れは `57014`（固定文言）で、autocommit は副作用ゼロ・明示 Tx は `25P02`（savepoint があれば `ROLLBACK TO` で復帰）・台帳にも残らない。分割実行は実行中のチャンクだけを破棄し、最初の commit 前は `57014`・後は `VD001`（原因 `57014`）で、同じ `operation_id` の再送で再開できる。書き込みロック（writer gate）の待機は文の期限で短縮され、期限が先に来たときは `55P03` ではなく `57014` を返す。期限が無効なら従来と挙動・性能は変わらない（導入口の wire 結線は #1954）。
  BREAKING CHANGE: 公開 enum `ArenaError` に `Interrupted(InterruptReason)`、`BatchSearchError` に `QueryCanceled { reason }` を追加した（網羅的 `match` の下流は追随が必要）。
- PL/pgSQL の条件式（`IF`・`ELSIF`・`WHILE`・`EXIT/CONTINUE WHEN`・検索形 `CASE`）と値として使う論理式で `AND`・`OR`・`NOT`・`BETWEEN`・`IN (リスト)` を受理するようにした（Issue #2880・SQL-68）。従来の `0A000` から受理に変わる。NULL は 3 値論理で扱い、数値は値のまま比較する。
- PL/pgSQL の `RAISE`（全水準・書式・`USING`・条件名・`SQLSTATE`・再送出）と `EXCEPTION WHEN` ブロックを追加した（Issue #2227・SQL-70）。捕捉はブロック開始時の内部 savepoint まで巻き戻し、変数は巻き戻さない。巻き戻せない場合（書き込み後に入ったブロック・一時表を使った Tx）は固定文言の `0A000` で失敗する。`RAISE NOTICE/INFO/WARNING` は `NoticeResponse` で応答の前に届き（`DEBUG`／`LOG` は送らない）、`RAISE EXCEPTION` は利用者指定の SQLSTATE を `C` に出して `W` を付ける（本 DB 自身のエラーは 3 フィールドのまま）。`engine::notice`（`RaisedError`・`Notice`・`StatementNotices`）と `SqlSurfaceError::{raised, effective_sqlstate}` を公開した。
  BREAKING CHANGE: 公開 enum `ErrorClass` に `RaisedException`（`P0001`）、`SqlSurfaceError` に `RaisedException` を追加した。`RAISE`・`EXCEPTION` は `0A000` から受理に変わった。
- `ALTER DEFAULT PRIVILEGES [FOR ROLE ...] [IN SCHEMA ...] {GRANT|REVOKE} ... ON {TABLES|SEQUENCES|FUNCTIONS|SCHEMAS}` を追加した（Issue #2237・SQL-40・RLS-12）。実行より後に作る表（CTAS・ビュー・matview を含む）・SERIAL／IDENTITY を含む SEQUENCE・関数・SCHEMA の初期 ACL へ既定の付与を作成と同じ write txn で適用し、既存のオブジェクトと `OR REPLACE` の置換には作用しない。`FOR ROLE` は対象ロールへの SET 経路（運用者権限は免除）が要り、未束縛は `42501`・他テナントのロールは `42704`・SCHEMA は `3F000`・明示 Tx 内は `0A000`。`DROP ROLE` は既定権限の対象・付与先を `2BP01` で拒否し、`DROP SCHEMA` は当該 SCHEMA の既定権限を消す。wire のコマンドタグは `ALTER DEFAULT PRIVILEGES`。
  BREAKING CHANGE: 公開 enum `ParsedSql`・`SqlOutcome` に `AlterDefaultPrivileges` を追加した。`ALTER DEFAULT PRIVILEGES` は `0A000` から受理（または `42501`・`42704`・`3F000` 等）へ変わる。永続化: 専用表 `default_acl`・`default_acl_init` を遅延作成する（既存データは不変）。
- 利用者ポリシー（`CREATE POLICY ... USING`）を kNN・ハイブリッド検索と索引走査の経路へ適用した（Issue #2279・RLS-13 ポインタ）。ポリシー適用表のランキング付き検索（距離順・ハイブリッド・`HINT ORDER`。wire・HTTP の `op: search` を含む）は `0A000` ではなく、ポリシーを通る行だけで順位・件数・スコアを決める（除外行は上位 k の枠を消費しない）。`EXPLAIN` は適用表で `FullVisible` を報告しない。`EngineCore::search`・`PrefilterIndex`・`USING PLAN` の辞書構築は適用表で従来どおり `0A000`。公開 API の変更はない。
- `COPY ... FROM STDIN`（INSERT）・`COPY ... TO STDOUT`（SELECT）と HTTP（NoSQL）表層の bound 書き込み入口に、現在ロールが束縛済みのセッションの表単位の権限検査を結線した（Issue #1969・SQL-40・NOSQL-2 ポインタ。権限不足は `42501`）。COPY は CopyInResponse・走査より前と CopyDone 後の commit 直前に判定し、拡張クエリは Parse・Bind・Describe でも拒否する。未束縛・運用者権限のセッションは従来と同一。
  BREAKING CHANGE: `EngineCore::execute_bound_{insert,update,delete,delete_checked,predicate_update,predicate_delete,partitioned_update,partitioned_delete}_in_session` の第 2 引数に `session: &SessionState` を追加した（`ctx` の直後）。
- 現在ロールが束縛済みのセッションの読み取り（SELECT・JOIN・サブクエリ・CTE・集合演算・ビュー・EXPLAIN・`DECLARE`・行ロック句・検索・拡張クエリ・HTTP の bound 読み取り API）に、`GRANT` で付与した表単位の SELECT 権限の検査を結線した（Issue #1967・SQL-40・RLS-12 ポインタ。権限不足は `42501`）。公開メソッド `SessionState::object_privileges_enforced` を追加した。現在ロールが未束縛のセッション（現状の全セッション）の挙動は変わらない。
- 現在ロールが束縛済みのセッションの書き込み（INSERT・UPSERT・UPDATE・DELETE・TRUNCATE とその RETURNING・INSERT ... SELECT・UPDATE ... FROM・DELETE ... USING・ビュー DML・データ変更 CTE・分割実行・拡張クエリ）に、`GRANT` で付与した表単位の権限の検査を結線した（Issue #1968・SQL-40・RLS-12・SQL-19・SQL-22 ポインタ。権限不足は `42501`で、行・台帳は変化しない）。分割実行はチャンクごと、TRUNCATE CASCADE は連鎖後の全表を再判定する。現在ロールが未束縛のセッション（現状の全セッション）の挙動は変わらない。
- ロールのメンバーシップと継承を追加した（Issue #2232・SQL-39 (7)・SQL-40）。`GRANT <ロール> TO <ロール> [WITH ADMIN|INHERIT|SET ...]`・`REVOKE [<オプション> OPTION FOR] <ロール> FROM <ロール> [CASCADE]` を実行し（循環 `0LP01`・ADMIN なし `42501`・依存 `2BP01`）、`CREATE ROLE ... IN ROLE／ROLE／ADMIN` を受理する。付与権限（`GRANT <権限> ON ...`）は付与者が INHERIT で継承するロールの GRANT OPTION も使え、記録される付与者は最良のロールになる。メンバーシップ blob は版 2（付与者つき）になり、版 1 は付与者なしとして読める。
  公開 `GrantRevokeOutcome` に `is_role()` を追加した。wire のコマンドタグはロール形も権限形と同じ `GRANT`／`REVOKE`。
  挙動変更: ロール形 GRANT／REVOKE と `CREATE ROLE ... IN ROLE／ROLE／ADMIN` は `0A000` ではなく実行される（現在ロールが未束縛なら `42501`）。
  永続化: メンバーシップ blob に版 3（所有者相当を根拠とした付与の記録）を追加した。版 1・2 は従来判定で読め、版 3 は変更前のバイナリでは読めない。既存行への付与は根拠が異なる更新を拒否する（1 行 1 付与根拠。`catalog/role/membership_apply.rs`）。
- オブジェクト所有者を追加した（Issue #2236・SQL-40・RLS-12）。表・ビュー・matview・SCHEMA・関数の作成者（束縛中の現在ロール）が所有者として記録され、`DROP SCHEMA`・`ALTER SCHEMA ... RENAME`・`DROP FUNCTION` は運用者権限または所有者だけが行える（非所有者は `42501`）。`ALTER {TABLE|VIEW|MATERIALIZED VIEW|SCHEMA} ... OWNER TO` と `CREATE SCHEMA ... AUTHORIZATION` を受理し、`REASSIGN OWNED`・`DROP OWNED` は `0A000`。所有者は GRANT／REVOKE と SCHEMA の USAGE・CREATE が可能で、運用者権限は縮めない。`DROP ROLE` は所有者のロールを `2BP01` で拒否する。`GRANT ... TO PUBLIC` は同じテナントのロールにだけ作用する。CommandComplete タグは `ALTER TABLE`・`ALTER VIEW`・`ALTER MATERIALIZED VIEW`・`ALTER SCHEMA`。
  BREAKING CHANGE: 公開 enum `ParsedSql`・`SqlOutcome` に `AlterOwner`、`CatalogError` に `NotObjectOwner` を追加した。`CREATE SCHEMA ... AUTHORIZATION` と `ALTER SCHEMA ... OWNER TO` は `0A000` から受理（または `42501`・`42704`）になる。
- `GRANT`／`REVOKE` が SEQUENCE 単位（`ON SEQUENCE`。権限は USAGE・SELECT・UPDATE）と関数単位（`ON FUNCTION <名>[(<型>, ...)]`。権限は EXECUTE）を受理する（Issue #2235・SQL-40・RLS-12）。束縛ロール（DDL 権限ゲート通過の主体を除く）は、権限の無い `nextval`・`currval`・`setval`・`lastval` と関数呼び出しが `42501` になる（IDENTITY／SERIAL 列の暗黙の採番は SEQUENCE 権限なしで通る。新規の関数は PUBLIC が EXECUTE を持つ）。`ALL SEQUENCES／FUNCTIONS IN SCHEMA` は `0A000` のまま。公開 API の変更はない。
- `ROLLBACK TO` が savepoint より後に宣言したカーソルを閉じ（以降の `FETCH` は `34000`）、前に宣言したカーソルは位置を保って開いたまま残ることをテストで固定した（Issue #1946・SQL-69）。公開 API の変更はない。
- `ROLLBACK TO` の後、Tx 内の書き込み記録を savepoint 時点へ戻す。読み取りは確定状態のキャッシュ・索引を再び使い、全書き込みを巻き戻した Tx の `COMMIT` はグローバル世代を進めない（Issue #1945・SQL-69）。公開 API の変更はない。
- 失敗状態（`25P02`）の明示 Tx が、巻き戻せる savepoint を持つ間は `ROLLBACK TO` で復帰できるようにした。復帰まで writer を保持し、持続時間上限・文数上限・`40001`・`XX000`・一時表の使用では従来どおり即時に解放して `ROLLBACK` のみ受理する。公開関数 `sql::transaction::is_allowed_while_failed` を追加した（Issue #1947・SQL-31・SQL-69）。既存の公開 API の破壊的変更はない。
- `ROLLBACK TO` で巻き戻した文の `operation_id` を同一 Tx 内で再利用できるようにした。巻き戻した文の台帳記録は `COMMIT` 後に残らない（Issue #1944・SQL-69・RECOVER-1）。公開 API の変更はない。
- `GRANT`／`REVOKE` が SCHEMA 単位（`ON SCHEMA`・`ON ALL TABLES IN SCHEMA`。権限は USAGE・CREATE）を受理する（Issue #2234・SQL-40・RLS-12）。束縛ロール（DDL 権限ゲート通過の主体を除く）が USAGE の無い SCHEMA を修飾名で参照すると `42501`（他テナント・不在は `3F000`）。現在ロール未束縛のセッションの `GRANT … ON SCHEMA s` は `0A000` ではなく `42501` になる。公開 API の変更はない。
- `ALTER ROLE`／`ALTER USER`（属性・パスワードの変更と `RENAME TO`）と `SET ROLE`／`RESET ROLE` を追加した（Issue #1963・SQL-39）。`SET ROLE` はセッションのロールから `SET` 真のメンバーシップを辿れる対象にだけ切り替え、未所属は `42501`、他テナントのロールは不在と同じ `42704`。`PolicyContext`・DDL 権限は変えない。BREAKING CHANGE: 公開 enum `ParsedSql`・`SqlOutcome` に variant（`AlterRole`・`SetRole`）を追加した。
- `SAVEPOINT <名前>`・`RELEASE [SAVEPOINT] <名前>`・`ROLLBACK [WORK|TRANSACTION] TO [SAVEPOINT] <名前>` の構文と、明示 Tx の savepoint スタックを追加した（Issue #1942・SQL-69）。Tx の外は `25P01`、存在しない名前は新設の `3B001`（HTTP は 400）。巻き戻し本体は未実装（親 Issue #1941）のため、`ROLLBACK TO` は `0A000` で拒否して Tx を `Failed` にする（後続の `COMMIT` で書き込みを確定させない fail-closed）。CommandComplete タグは `SAVEPOINT`・`RELEASE`。
  BREAKING CHANGE: 公開 enum `TxnControl`（`Savepoint`・`RollbackToSavepoint`・`ReleaseSavepoint`）・`SqlOutcome`（`Savepoint`・`ReleaseSavepoint`）・`ErrorClass`（`InvalidSavepointSpecification`）・`SqlSurfaceError`（`InvalidSavepointSpecification`）に variant を追加した。公開構造体 `ValidatedTxnControl` に `savepoint_name` を追加し `Copy` を外した。`is_rollback_statement` は `ROLLBACK TO ...` で `false` を返す。3 文の SQLSTATE は `42601` から変わる。
- `ROLLBACK TO` が redb の ephemeral savepoint で永続データ表の書き込みを巻き戻すようになった（Issue #1943・SQL-69）。巻き戻せるのは writer がテーブルを開く前に作った savepoint で、成功時のタグは `ROLLBACK`。書き込み後に作った savepoint と一時表を使った Tx は従来どおり `0A000` で Tx を `Failed` にする。writer は Tx の終了まで保持する。
  BREAKING CHANGE: 公開メソッド `SessionTransaction::savepoint` に引数 `session: &SessionState`、`SessionTransaction::rollback_to_savepoint` に引数 `session: &mut SessionState` を追加した。呼び出し側は実行中の `SessionState` を渡すよう改める（savepoint 作成時点のセッション状態を複製して保持し、`ROLLBACK TO` で復元するため）。
- `SET TRANSACTION` と `SET SESSION CHARACTERISTICS AS TRANSACTION` を受理する（Issue #1939・SQL-38 (7)(a)・SQL-31 ポインタ。契約の詳細は spec 側を参照）。
  BREAKING CHANGE: 公開 enum `SqlOutcome`・`ParsedSql` に `SetTransaction`、`SqlSurfaceError` に `SetTransactionAfterQuery` を追加した。修飾子なしの `START TRANSACTION` がセッション既定を継承するようになった。
- セッション変数 `statement_timeout`（`SET`／`RESET`／`SHOW`）と起動時 CLI `--statement-timeout-ms` を追加し、wire の文ごとにデッドラインを張って期限超過を `57014` で返す（Issue #1954・SQL-71）。既定は `0`（無効）で挙動は変わらない。`SET LOCAL`・小数・`us` 単位は未対応。
  BREAKING CHANGE: 公開 enum `Statement`・`SqlOutcome` に variant（`SetStatementTimeout`・`ShowStatementTimeout`／`SetStatementTimeout`）を追加した。網羅 `match` する外部コードは腕を足す。
- `row_security`（`SET`／`RESET`／`SHOW`・StartupMessage）とポリシーの適用判定（`BYPASSRLS`・所有者・対象ロール）を追加した（Issue #2278・RLS-12・RLS-13・SQL-39）。RLS 有効な表への読み取り・書き込み・`COPY` は `row_security = off` のとき行を扱う前に `42501`（`query would be affected by row-level security policy for table "..."`。表名は自テナントのみ）で拒否する。
  BREAKING CHANGE: 公開 enum `SqlSurfaceError`・`TenantWriteError` に `RowSecurityOffRejected` を追加した（`wire_code` は既存の `42501` のまま）。網羅 `match` する外部コードは腕を足す。
- `BEGIN READ ONLY` の Tx を開始できるようにし、書き込み系の文（DML・DDL・`COPY FROM`・ロック・`USING OPERATION_ID` 付き）を `25006`（`read_only_sql_transaction`）で拒否して Tx を `Failed` にする（Issue #1934・SQL-38 (3)・ERR-6）。判定は許可リスト方式で、writer・台帳・採番・カタログへ触れる前に拒否する。HTTP は 403 に射影する。
  BREAKING CHANGE: 公開 enum `ErrorClass`・`SqlSurfaceError` に `ReadOnlySqlTransaction` を追加した。`BEGIN READ ONLY` は `0A000` ではなく開始できる。
- `LOCK [TABLE] [ONLY] <表>[, ...] [IN <モード> MODE] [NOWAIT]` を受理し、トランザクション内で writer を取得して終了まで保持する（Issue #1958・SQL-38・TABLE-3）。8 モードと表・行の粒度は区別しない。`NOWAIT` は保持者がいれば待たずに `55P03`、トランザクション外は `25P01`、不在の表は `42P01`、ビュー等は `42809`。CommandComplete タグは `LOCK TABLE`。公開 enum `ParsedSql` に `Lock`、`SqlOutcome` に `Lock` を追加した（BREAKING CHANGE）。
- 行ロック句の `SKIP LOCKED` を実行する（Issue #2231・SQL-38 (4)(5)・TABLE-3・RLS-12・RLS-13 ポインタ）。実装箇所は `crates/engine/src/core/row_lock_exec.rs` と `sql/transaction.rs`（`SessionTransaction::try_ensure_writer`・`try_begin_implicit`）。契約の詳細は spec 側を参照。公開 API の型は変わらない。
- 行ロック句つき `SELECT` が writer を取得する（Issue #2230・SQL-38 (4)・TABLE-3）。強度・`OF`・表の粒度は区別しない（`LOCK TABLE` と同じ写像）。明示 Tx では #2396 の遅延取得経路で取得して COMMIT／ROLLBACK まで保持し、先行の読み取りとの衝突は `40001`。autocommit は文単位の暗黙 Tx で取得して文の終わりに解放する。待機は書き込みロック待機上限に従い超過は `55P03`、`NOWAIT` は保持者がいれば待たずに `55P03`。READ ONLY の Tx は `25006`。結果は句のない同じ `SELECT` と同一。一時表だけを対象にした行ロック句は `0A000` のまま。`SessionTransaction::begin_implicit` は内部の `begin_implicit_with(.., nowait)` に委譲するだけで公開 API は変わらない。
- `SELECT` の行ロック句（`FOR UPDATE`／`FOR NO KEY UPDATE`／`FOR SHARE`／`FOR KEY SHARE`、`OF <名前>[, ...]`、`NOWAIT`／`SKIP LOCKED`）を構文解釈する（Issue #1957・SQL-38）。解析結果は新しい `sql::row_lock`（`LockingSelect`・`RowLocking`・`RowLockClause`・`LockStrength`・`LockWaitPolicy`）の型で `ParsedSql::LockingSelect` として実行計画へ渡す。`DISTINCT`・`GROUP BY`・`HAVING`・集計・ウィンドウ関数・集合演算・外部結合で NULL を補う側との併用は `0A000`、`OF` が FROM の参照名に無ければ `42P01`。ロックの取得は #2230、`SKIP LOCKED` の実行は #2231（下記）の担当。詳細は [explicit-transaction.md](docs/design/explicit-transaction.md)。
  挙動変更: 受理する形と併用違反は `42601` から `0A000`（`OF` の解決失敗は `42P01`）になった（構文誤りは従来どおり `42601`）。公開 enum `ParsedSql` に `LockingSelect` を追加した（BREAKING CHANGE）。
- `BEGIN ISOLATION LEVEL {SERIALIZABLE|REPEATABLE READ|READ COMMITTED|READ UNCOMMITTED}` を受理する（Issue #1938・SQL-38 (1)。要求レベルは記録のみで実行は不変）。`sql::transaction::RequestedIsolationLevel`・`SessionTransaction::begin_with_modes`（`isolation_level` 引数）・`SessionTransaction::isolation_level` を追加し、公開構造体 `ValidatedTxnControl` に `isolation_level` フィールドを追加した（BREAKING CHANGE）。
- `40001`（serialization_failure）の `wire_code` と失敗状態への遷移の入口を追加した（Issue #2398・TASK-333・ERR-7・SQL-38）。`ErrorClass::SerializationFailure`・`SqlSurfaceError::SerializationFailure`（固定文言・表名やテナントを含まない）を追加し、HTTP 射影は 409。`SessionTransaction` に crate 内部の入口を置き、`40001` の後は `ROLLBACK` 以外が `25P02`、`ROLLBACK` で復帰する。判定と送出は #2405 で結線済み（`### Breaking Changes` の明示トランザクションの項を参照）。
  公開 enum `ErrorClass`・`SqlSurfaceError` に variant を追加した（BREAKING CHANGE）。
- トランザクション制御の別名 `START TRANSACTION`・`END`・`ABORT` を受理する（Issue #1930・SQL-69 (1)・SQL-31。契約はポインタ先に従う）。`AND [NO] CHAIN` と `PREPARE TRANSACTION` の扱いを変更した。
  BREAKING CHANGE: 公開 enum `SqlOutcome`・`TxnControl` に `StartTransaction` を追加した。網羅 `match` する外部コードは腕を足す。
- `CREATE [OR REPLACE] FUNCTION` が SQL 標準形の関数本体 `RETURN <式>`・`BEGIN ATOMIC <文>; ... END` を受理する（Issue #2219・SQL-67 (2)。`LANGUAGE` 省略は sql）。標準形は定義時に名前を解決して参照先への依存辺を記録し、参照先の DROP・改名・列変更を `2BP01` で止める（CASCADE でも。連鎖削除・改名への追随は未対応）。簡易クエリの複数文メッセージは本体内の `;` で分割しない。詳細は [plpgsql-subset.md](docs/design/plpgsql-subset.md)。
  公開 enum `CreateFunctionBody` に `SqlStandard` を追加した（BREAKING CHANGE）。
- WASM UDF サンドボックスの資源上限を追加した（Issue #1927・EXT-6／EXT-9）。`wasm_udf::SandboxLimits` に `fuel` を追加（BREAKING: 公開フィールドの追加）、`SandboxLimits::clamped`・`HARD_MAX_*`・`validate_wasm_*`・`WasmLimitOutOfRange`・`TrapKind::FuelExhausted`・`EngineCore::with_wasm_limits`／`wasm_limits` を追加した。`wasm-udf` ビルドでは epoch ティッカーで実行時間上限が効き、実行時の上限超過は `54000`（従来は `22000`）。起動フラグ `--wasm-max-memory-bytes`・`--wasm-max-call-duration-ms`・`--wasm-max-fuel`（下げる方向だけ）を追加。
- WASM UDF をモジュールのバイト列から登録して SQL の結果列・`WHERE` から呼べるようにした（Issue #1926・EXT-9）。`SessionState::register_wasm_udf_from_module`・`sql::udf_call::define_wasm_function_from_module`・`wasm_udf::WasmUdfSignature`／`WasmSqlType`／`check_signature_against_abi` を追加した（追加のみ）。実体のコンパイルは feature `wasm-udf` 有効時に限り、無効ビルドでは `0A000`。
  挙動変更: `CREATE FUNCTION ... LANGUAGE wasm` の拒否が `42704` から `0A000` になった（SQL による WASM 関数の定義は未対応）。
- `CREATE FUNCTION` の `LANGUAGE sql|plpgsql` 句と関数属性（揮発性・`STRICT`・`PARALLEL`・`COST`）を受理する（Issue #2217・SQL-67 (3)）。本体は文字列リテラル（`$$...$$` 可）で原文のまま保存し、plpgsql は定義時に検証する。`RETURNS trigger` は plpgsql・引数なしだけ受理する。非 IMMUTABLE の `sql`／`plpgsql` 関数を使う式索引・部分索引は `42P17`。`sql`／`plpgsql` 関数の呼び出しは #2218 まで `42883`。
  公開 `Statement::CreateFunction` に `language`・`attributes`・`returns_trigger` を追加し、`body` を `CreateFunctionBody` に置き換えた（BREAKING CHANGE）。
- トリガ関数の内部 API と `DO` ブロックを追加した（Issue #2228・SQL-68）。`DO [LANGUAGE plpgsql] '<本体>'` を受理し、暗黙・明示トランザクションの上で本体を実行する（CommandComplete タグ `DO`。本体のエラーで副作用なし。`USING OPERATION_ID` は `0A000`）。トリガ関数は `NEW`／`OLD`／`TG_*` を使え、`RETURN NEW`・`RETURN NULL` の意味は PostgreSQL に合わせる（発火への結線は #1720）。
  公開 enum `SqlOutcome` に `Do`、`ParsedSql` に `Do` を追加した（BREAKING CHANGE）。
- DDL 権限のあるセッションで、型付き引数と `RETURNS` つきの `CREATE [OR REPLACE] FUNCTION` を UDF カタログへ永続化する（Issue #2798・SQL-66）。従来の `0A000` 拒否は無くなり、再起動後のロードで型が復元される（blob v1 は不変）。公開 API の変更はない。詳細は [udf-catalog.md](docs/design/udf-catalog.md)。
- トリガの入れ子（再帰）の発火と深さ上限を追加した（Issue #1727・TABLE-45）。トリガ本体の書き込み先のトリガも発火し、入れ子の深さが上限（既定 16）を超えると `54001` で文全体を拒否する。起動フラグ `--max-trigger-depth` と `EngineCore::with_trigger_limits`／`engine::trigger_limits::TriggerLimits` を追加（下げる方向だけ）。挙動変更: 書き込み先に INSERT トリガがある場合の `0A000` は入れ子の発火に変わる（未結線の経路は従来どおり `0A000`）。詳細は [trigger-depth-limit-cli.md](docs/design/trigger-depth-limit-cli.md)。
- PL/pgSQL インタプリタと実行上限を追加した（Issue #2225・SQL-68）。AST を辿る木構造インタプリタ（変数環境・制御構文・`INTO`／`STRICT`・`FOUND`／`ROW_COUNT`・集合返却）と、式・SQL を委ねる境界トレイトを crate 内部に置いた（`LANGUAGE plpgsql` の受理と core 実装は #2217／#2226 のため、SQL からは従来どおり利用できない）。起動フラグ `--max-plpgsql-statements`・`--max-plpgsql-loop-iterations`・`--max-plpgsql-nesting-depth`・`--max-plpgsql-body-bytes`・`--max-function-call-depth` と `EngineCore::with_plpgsql_limits`／`engine::plpgsql_limits::PlpgsqlLimits` を追加（既定はハード上限と同値で下げる方向だけ）。公開 enum `ErrorClass` に `NoDataFound`（`P0002`。`RowNotFound` と `wire_code` を共有）・`TooManyRows`（`P0003`）・`CaseNotFound`（`20000`）・`FunctionExecutedNoReturnStatement`（`2F005`）、`SqlSurfaceError` に同名の variant と `RecordNotAssigned`（`55000`）を追加した（BREAKING）。詳細は [plpgsql-subset.md](docs/design/plpgsql-subset.md)。
- UPDATE／DELETE の BEFORE・AFTER ROW トリガを発火させる（Issue #1725・TABLE-45）。SQL の `UPDATE`・`DELETE`（id 指定形・述語形・サブクエリ形）が OLD・NEW を渡して発火し（`UPDATE ... FROM`／`DELETE ... USING` は内部実行器のみ対応で、SQL からは従来どおり `0A000`）、`UPDATE OF <列>` は `SET` に書かれた列だけで発火する。分割実行 DML・RETURNING・UPSERT・NoSQL・参照アクションが及ぶ子表のトリガは `0A000`。トリガの無い表の挙動は不変。公開 API の変更はない。詳細は [trigger-update-delete.md](docs/design/trigger-update-delete.md)。
- AFTER ROW INSERT トリガを発火させる（Issue #1724・TABLE-45）。SQL の `INSERT ... VALUES`・`INSERT ... SELECT` が、全行の書き込み・FK 検査の後に、書いた行ごと・トリガ名のバイト順で AFTER ROW トリガを発火する。戻り値は無視し、トリガ内の書き込みは外側の文と同じ txn・呼び出しテナントの文脈で行う。AFTER の失敗は行・監査行・台帳を含めて文全体を取り消す。トリガが書いた表の遅延 FK も検査する。文トリガ・`WHEN` 付き・UPSERT・RETURNING 等の未結線経路は `0A000` のまま。公開 API の変更はない。
- BEFORE ROW INSERT トリガを発火させる（Issue #1723・TABLE-45）。SQL の `INSERT ... VALUES`・`INSERT ... SELECT` が、書き込みテナント自身の BEFORE ROW トリガを名前のバイト順に連鎖実行し、NEW の書き換えと `NULL` 返却による行のスキップに対応する。台帳の照合は書き換え前の値で行い、制約違反は従来の SQLSTATE のまま。トリガ関数の実体（#2228）が未整備のため、呼び出し口の既定は固定文言の `0A000`。UPSERT・RETURNING・NoSQL・ファイル形・生の行挿入・ビュー経由・データ変更 CTE と、AFTER ROW・文トリガは INSERT トリガのある表で `0A000`。公開 enum `TenantWriteError` に `TriggerFailed` を追加した（BREAKING）。
- `DROP FUNCTION [IF EXISTS] ... [CASCADE | RESTRICT]` と `CREATE OR REPLACE FUNCTION` を追加した（Issue #1917・SQL-66）。置換は同じ内部 ID のまま本体を差し替え、引数名・戻り値型の変更は `42P13`、引数の型の並びが違う同名は `42723`、呼び出しの循環を作る置換は `0A000`。`CASCADE` は依存トリガを同じ write txn で消し、`RESTRICT`（既定）は `2BP01`。公開 enum `Statement::CreateFunction` にフィールド `or_replace`、`SqlSurfaceError` に variant `AmbiguousFunction`（`42725`）、`ErrorClass` に `AmbiguousFunction` を追加し、`DropFunctionOutcome` はフィールドを持つ（`skipped()`）ため外部から `{}` で構築できなくなった（BREAKING）。
- `CREATE [OR REPLACE] TRIGGER`／`DROP TRIGGER [IF EXISTS]` と TRIGGER カタログを追加した（Issue #1722・TABLE-45）。定義は表・テナントごとに永続化され、表の DROP・改名、`DROP FUNCTION`（`2BP01`）、`DROP SCHEMA ... CASCADE` と同じ書き込みで連動する。`INSTEAD OF`・`REFERENCING`・`WHEN`・`CONSTRAINT TRIGGER` は `0A000`。`RETURNS trigger` 関数（#2228）が未整備のため、`EXECUTE FUNCTION` は関数が無ければ `42883`、あれば `42P17` で、現状は作成に成功しない。詳細は [trigger-catalog.md](docs/design/trigger-catalog.md)。
  挙動変更: `UPDATE OF` が参照する列の `DROP COLUMN` は `2BP01`、`RENAME COLUMN`・`ALTER COLUMN TYPE` は `0A000`（トリガが無ければ従来どおり）。公開 enum `SqlOutcome` に `CreateTrigger`／`DropTrigger`、`ParsedSql` に同名の variant を追加した（BREAKING）。
- 文字列関数 `left`／`right`／`reverse`／`initcap` を追加した（Issue #1902・SQL-65）。文字単位は Unicode スカラー値で、4 関数とも strict（NULL 引数で NULL）。`left`／`right` の長さは負で「除く文字数」を表し、`initcap` は英数字の連続を 1 語として扱う（ロケール非依存。PostgreSQL との既知の差は `string_fn.rs` のモジュール doc に記載）。
  挙動変更: 4 名は組み込みの予約名になり、同名の `CREATE FUNCTION` は `42723` になる。
- `ln`／`log`／`exp`／`sign` を追加する（Issue #1907・SQL-65）。`log(x)` は底 10、`log(b, x)` は底 b の対数。`ln`・`log` の 0 と負は `2201E`、`log(1, x)` は `22012`、`exp` のあふれ・アンダーフローは `22003`。NUMERIC 型の引数は従来どおり `42804`。詳細は [numeric-scalar-functions.md](docs/design/numeric-scalar-functions.md) の「Issue #1907 追記」節。
- 数値関数 `trunc(x)`／`trunc(x, n)` を追加した（Issue #1908・SQL-65）。0 方向への切り捨てで、2 引数形は小数点以下 `n` 桁（負の `n` は整数部の桁）で打ち切る。10 進数字列で処理するため桁上げ・二進誤差はない。`n` が非整数は `22000`、`i32` の範囲外は `22003`。
  挙動変更: `trunc` が組み込み関数の予約名になり、同名の `CREATE FUNCTION` は `42723`。公開 enum `BuiltinFn` に variant `Trunc1`／`Trunc2` を追加した（BREAKING）。
- 文字列関数 `lpad`／`rpad`／`split_part` を追加した（Issue #1904・SQL-65）。いずれも strict で、長さ・位置は文字単位。`lpad`／`rpad` は第 3 引数の省略時に半角空白で埋め、`split_part` は負の位置を末尾から数え、位置 0 は `22023`。結果長が上限（4 MiB）を超えると `54000`。
  挙動変更: 3 名は組み込みの予約名になり、同名の `CREATE FUNCTION` は `42723` で拒否される。
- 文字列関数 `md5(text)` を追加した（Issue #1905・SQL-65）。UTF-8 バイト列の MD5 を 32 文字の小文字 16 進で返す strict 関数（NULL は NULL）で、依存追加なしの自作実装。`md5(bytea)` は bytea が関数引数に使えない既存規則どおり `0A000`（PostgreSQL との既知の差）。
  挙動変更: `md5` が組み込み関数の予約名になり、同名の `CREATE FUNCTION` は `42723`。公開 enum `BuiltinFn` に variant `Md5` を追加した（BREAKING）。
- `substring(s FROM n [FOR m])`／`substring(s FOR m [FROM n])` とカンマ形 `substring(s, n[, m])` を受理する（Issue #1903・SQL-65）。意味は `substr` と同じ文字単位の窓計算で、`substring` は組み込み関数名として予約される。正規表現形（第 2 引数が文字列・`SIMILAR ... ESCAPE`）は SQL-55 の管轄のため `0A000`。`position(needle IN haystack)` は Issue #919 の実装を SQL-65 の回帰テストで固定した。公開 API の変更はない（非 BREAKING）。
- 派生表を JOIN／カンマ区切りの入力にでき、本文に派生表を入れ子にできるようにした（Issue #1867・SQL-62）。派生表と実表・派生表どうしの JOIN は合成 CTE を `WITH`＋JOIN 経路の slot として評価し、内側は参照者の可視行だけを読む。入れ子の深さはサブクエリ深さ上限（既定 4）を超えると `54000`。
  挙動変更: 従来 `0A000`／`42601` だった JOIN 入力・複数件・入れ子の派生表が実行される。別名なしの派生表の JOIN 入力・集計本文の JOIN 入力は `0A000`、`EXPLAIN` は `42601` のまま。公開 API の変更はない（非 BREAKING）。詳細は [cte.md](docs/design/cte.md) の「Issue #1867 追記」節。
- FROM 直後の派生表 `(SELECT ...) [[AS] 別名 [(列名, ...)]]` を実行できるようにした（Issue #1866・SQL-62）。合成 CTE として既存の単一表 `WITH` 経路でインライン展開または具体化して評価し、外側の `WHERE`・投影・`ORDER BY` が派生列を参照でき、内側は参照者の可視行だけを読む。
  挙動変更: 従来 `0A000` だった FROM 直後の単一の派生表が実行される。JOIN／カンマ区切りの入力・複数件は引き続き `0A000`、派生表を含む文の `$n` は `42601`。公開 API の変更はない（非 BREAKING）。詳細は [cte.md](docs/design/cte.md) の「Issue #1866 追記」節。
- 組み込み関数の引数個数を関数ごとの表で検査し、1 回の呼び出しを 100 個まで認める（Issue #1910・SQL-65）。可変長の `concat` は 100 個まで動く。100 個を超えると `54023`、未登録の関数名と個数不一致は `42883`。
  挙動変更: 33〜100 個の呼び出しは、従来の `54000` に代えて実行されるか、個数が合わなければ `42883` になる。`COALESCE`・`PASSING` は 32 個・`54000` のまま。公開 API は定数 `MAX_FUNCTION_CALL_ARGS` の追加のみ（非 BREAKING）。
- 再帰 CTE の `UNION`（重複除去）版を評価できるようにした（Issue #1872・SQL-35）。既出行を捨てるため循環グラフでも止まり、捨てた重複は累積行数の上限に数えない。`JSON` 列の `UNION` と `SEARCH` 句との併用は固定 `0A000`。
  挙動変更: 従来 `0A000` だった `UNION` の再帰が評価される。公開 API の変更はない（非 BREAKING）。詳細は [recursive-cte.md](docs/design/recursive-cte.md) の「Issue #1872 追記」節。
- CTE 本文の集計・`GROUP BY`・`SELECT DISTINCT`・ウィンドウ関数を受け付ける（Issue #1863・SQL-62）。インライン展開では外側の `WHERE` が集計・窓の前に掛かって誤結果になるため、常に具体化して評価し、集計値・窓の値は参照者の可視行だけから計算される。`LIMIT` なしの本文は暗黙上限で、可視行（グループ）が `--max-result-rows` を超えると `54000`。
  挙動変更: 従来 `42601` で拒否していた形が受理される。他の CTE が読む連鎖・集計 CTE の JOIN 入力・ビュー本文や cursor などインライン専用の文脈での参照は固定 `0A000`。公開 enum は変えない（非 BREAKING）。詳細は [cte.md](docs/design/cte.md) の「Issue #1863 追記」節。
- CTE 本文の `ORDER BY`・`LIMIT`・`OFFSET` を受け付ける（Issue #1862・SQL-62）。本文に `LIMIT` を持つ CTE はインライン展開では `LIMIT` が落ちるため、常に具体化して評価し（単一表の主クエリは評価後射影形、JOIN は入力 slot）、外側の `WHERE` は本文の `LIMIT` の後に適用される。`LIMIT` なしの本文は暗黙上限で、可視行が `--max-result-rows` を超えると `54000`。
  挙動変更: 従来 `42601` で拒否していた形が受理される。他の CTE が読む連鎖・ビュー本文や cursor などインライン専用の文脈での参照は固定 `0A000`。公開 enum は変えない（非 BREAKING）。詳細は [cte.md](docs/design/cte.md) の「Issue #1862 追記」節。
- データ変更 CTE の 1 文内の可視性と失敗時の動作を PostgreSQL に揃える（Issue #1877・SQL-63）。副文を 2 つ以上・
  主クエリから参照されない副文・`RETURNING` のない副文で実行でき、主クエリが実表・ビュー・SELECT 本文 CTE を読む形も実行できる。
  全副文と主クエリは文の開始時点の状態を読み、互いの変更は `RETURNING` を通したときだけ見える。同じ行を複数の副文が
  変更する場合は `WITH` の順に実行し、後の副文は先の副文が書いた行に触れない。副文または主クエリのどこかでエラーなら
  文全体が取り消され、行数上限は副文ごとに判定する。挙動変更: 従来 `0A000` だった複数副文・主クエリが実表を読む形・
  副文を読まない形が実行される。`ON CONFLICT` 付き INSERT 副文が他の副文と同じ表を対象にする形、副文が 2 つ以上で対象表が
  `FOREIGN KEY` の参照アクションの参照先になる形、JOIN の主クエリは引き続き `0A000`。あわせて、`--require-operation-id` で
  `WHERE` にサブクエリを持つ副文が `23502` になる不具合を直した。公開 API の変更はない（非 BREAKING）。
  詳細は [data-modifying-cte.md](docs/design/data-modifying-cte.md) の「Issue #1877」節。
- 再帰 CTE の反復回数・累積行数の上限を起動時設定にする（Issue #1871・SQL-35・SQL-46。段階 B）。
  wire-server に `--max-recursive-cte-iterations <1-1000>`・`--max-recursive-cte-rows <1-100000>` を追加し、
  `EngineCore::with_recursive_cte_limits` へ注入する。ハード上限は既定値（反復 1,000 回・累積 100,000 行）と
  同じで、下げる方向だけ設定できる。超過は `54000`。範囲外・非数値・値欠落・重複指定は起動エラー。
  累積行数は `--max-result-rows` との小さい方が実効上限。公開 API は追加のみ（`engine::recursive_cte_limits`）。
- `WITH RECURSIVE` の `CYCLE 列[, ...] SET 印列 [TO 値 DEFAULT 既定値] USING 経路列` 句を評価する（Issue #2214・SQL-35）。
  行ごとに経路（循環列の行値の `record[]`）を持ち、新しい行の行値が親の経路に含まれれば印を `TO` 値（省略時は `true`）にして出力し、その行からは再帰しない。
  `UNION ALL` でも循環グラフで止まる。印列・経路列は順序列（あれば）の後ろに付く。反復回数・累積行数・共有バイト予算の上限は従来どおりで、超過は部分結果なしの `54000`。
  挙動変更: 従来 `0A000` だった `CYCLE` 句が評価される。`USING` のない形・符号付きの `TO`／`DEFAULT` 定数は `42601`。公開 API の変更はない（非 BREAKING）。詳細は [recursive-cte.md](docs/design/recursive-cte.md) の「Issue #2214 追記」節。
- `WITH RECURSIVE` の `SEARCH DEPTH FIRST／BREADTH FIRST BY 列[, ...] SET 順序列` 句を評価する（Issue #2213・SQL-35。段階 C）。
  深さ優先は根から当該行までの BY 列の行値の配列（`record[]`）、幅優先は `(深さ, BY 列の値...)`（`record`）を順序列として結果列の末尾へ足し、
  主クエリの `ORDER BY 順序列 [DESC]` で PostgreSQL 17 と同じ順序になる。wire は OID 2249／2287 のテキスト形式（バイナリ結果形式の要求は `0A000`）、
  HTTP の SQL 応答は入れ子の JSON 配列。BY 列が列名に無い・SET 名の衝突・非再帰定義への指定は `42601`、BY 列の重複は `42701`、
  アンカー項が集合演算・`CYCLE` 句の併用は `0A000`。深さ優先の経路は確保前に共有バイト予算へ計上し、超過は部分結果なしの `54000`。
  挙動変更: `SEARCH` 句つきの再帰 CTE は従来 `0A000` だったが評価される。詳細は [recursive-cte.md](docs/design/recursive-cte.md)。
  BREAKING CHANGE: 公開 enum `sql::exec::Cell` に variant（`Record`／`RecordArray`）、`sql::exec::ColumnMeta` に variant（`Record`）を追加したため、
  網羅的な `match` は更新が要る。
- `WITH RECURSIVE` の反復評価器を追加する（Issue #1870・SQL-35。段階 B）。アンカー項の結果を最初の作業表とし、
  「前回の反復で増えた行だけ」を作業表として再帰項（単一関係、または基底表との JOIN）を再実行し、作業表が空に
  なったら終了する。出力順は生成順。階層走査と数列が評価できる。暫定の固定上限（反復 1,000 回・累積 100,000 行。
  超過は部分結果を返さず `54000`）を置く（設定化は #1871）。挙動変更: 構造検証を通過した `UNION ALL` の再帰形は
  従来 `0A000` だったが評価される。自己参照の無い `WITH RECURSIVE` は通常 CTE として実行される。`UNION`（重複除去）・
  複数定義・セッション最上位以外の文は `0A000` のまま。再帰項の整数型がアンカー型と異なる形は `42804`、作業表で評価できない型（`TIME`・`TIMESTAMPTZ`・`INTERVAL` 等）は `0A000`。詳細は [recursive-cte.md](docs/design/recursive-cte.md)。
  BREAKING CHANGE: 公開 enum `Statement` に variant（`RecursiveCte`）を追加したため、網羅的な `match` は更新が要る。
- CTE を JOIN の入力（リレーション）として受け付ける（Issue #1861・SQL-62）。セッションの最上位 SELECT で `WITH` の主クエリが JOIN の形のとき、
  FROM の CTE を評価済みの行の側入力にし、複数回参照しても共有する CTE の本文は文内で 1 回だけ評価する（指定なしは参照数 2 以上で共有）。
  従来 `42601` で拒否していた形が受理される挙動変更で、ICU 照合の列を読む CTE・重複列名・型なし列・導出できない層で先行 CTE を読む本文・CTE が公開した行 `id` への集計は `0A000`、
  本文の可視行が `--max-result-rows` を超えると `54000`。観測用に `EngineCore::materialized_cte_eval_stats`（`VectorCore` 外の固有 API）を追加。
  公開 enum は変えない（非 BREAKING）。詳細は [cte.md](docs/design/cte.md) の「Issue #1861 追記」節。
- 相関スカラーサブクエリを式の内側で使えるようにする（Issue #1848・SQL-61）。算術・比較・`COALESCE`・`CASE`・関数引数・`CAST` の
  被演算子として、投影の式項目・WHERE の式述語・スカラー `ORDER BY` の式キーに置ける（`(SELECT max(v) ...) + 1`・
  `COALESCE((SELECT ...), 0)`・`v > (SELECT ...) * 2`）。該当なしは NULL が式の中で伝播し（集計形の `count` は 0）、結果列の型は
  内側の結果列の型どおり。非相関の埋め込みは従来どおり `42601`、NUMERIC の結果の算術は `0A000`。
  挙動変更: `GROUP BY` のキー内のサブクエリを `42601` から `0A000` へ変えた（非相関にも効く）。
  BREAKING CHANGE: 公開 enum `sql::udf_call::BoundExpr` に variant `CorrelatedScalar` を追加したため、網羅的な `match` は更新が要る。
  詳細は [sql-subquery.md](docs/design/sql-subquery.md) の「Issue #1848 追記」節。
- `WITH RECURSIVE` の構文を受理し再帰構造を検証する（Issue #1869・SQL-35。段階 A）。アンカー項と再帰項を
  `UNION [ALL]` で結んだ形の自己参照の位置・回数を検証し、不正な再帰は `42P19`、未対応の形と構造検証を通過した
  文の実行（反復評価は #1870）は `0A000` で拒否する。従来 `42601` だった挙動変更。詳細は [recursive-cte.md](docs/design/recursive-cte.md)。
  BREAKING CHANGE: 公開 enum `ErrorClass` と `SqlSurfaceError` に variant（`InvalidRecursion`）を追加したため、
  網羅的な `match` は更新が要る。
  サブクエリ内部も構文検証してから構造判定へ進み（構文 `42601` → `42P19` → `0A000`）、引用符付きの `"join"` 列・別名を結合演算子と取り違えない。
- CTE の具体化経路を追加する（Issue #1860・SQL-62）。明示 `MATERIALIZED` の CTE を主クエリが直接参照すると、本文全体を評価した結果行集合を外側が読む。
  挙動変更: 本文の可視行数が `--max-result-rows` を超えると、外側の `LIMIT` に関わらず `54000` で拒否される。公開 API の破壊的変更なし。詳細は [cte.md](docs/design/cte.md)。
- 非集計形の相関スカラーサブクエリ（`(SELECT y FROM b WHERE b.k = a.k)`。`y` は単一の裸の列）を、WHERE 位置と投影位置で
  外側の行ごとの再評価により実行する（Issue #1847・SQL-61）。一致 0 件は NULL（WHERE では偽）、1 件はその値、
  2 件以上は `21000`。内側を 1 回だけ実体化し、テナント境界は外側と同じ `PolicyContext` に従う。
  従来 `42601` で拒否していた形が実行可能になる挙動変更。公開 enum は変えない（非 BREAKING）。
  wire-server に `--max-correlated-reevaluations <1-100000>`（再評価回数の上限を下げる opt-in。超過は `54000`）を追加し、
  `engine::correlated_limits`・`EngineCore::with_correlated_limits` を公開する。詳細は
  [sql-subquery.md](docs/design/sql-subquery.md) の「Issue #1847 追記」節。
- データ変更 CTE を書き込み経路で実行する（Issue #1876・SQL-63）。最上位の文で `WITH d AS (DELETE|UPDATE|INSERT ... RETURNING ...) SELECT ... FROM d`
  を 1 つの書き込みトランザクションで実行し、`RETURNING` 行を主クエリが読む。文末の `USING OPERATION_ID` は文全体を台帳 1 エントリで記録する。
  従来固定 `0A000` だった形が実行されるようになる挙動変更（複数のデータ変更 CTE・実表を読む主クエリ・一時表対象は引き続き `0A000`）。
  公開 enum `ParsedSql` に variant（`DataModifyingCte`）を追加（`#[non_exhaustive]`）。詳細は [data-modifying-cte.md](docs/design/data-modifying-cte.md)。
- CTE 本文のデータ変更文（`WITH x AS (DELETE ... RETURNING ...)` 等）の構文を受理し、本文の解析と `RETURNING` の公開列の確定までを行う（Issue #1875・SQL-63）。
  実行は未対応のため、検証を通過した文も `0A000` で拒否する（従来は `42601`）。書き込みは発生しない。詳細は [data-modifying-cte.md](docs/design/data-modifying-cte.md)。
- CTE の `MATERIALIZED`／`NOT MATERIALIZED` を受理する（Issue #1858・SQL-62 (3)）。評価方式の指定として読み捨て、結果は変わらない。
  従来 `42601` で拒否していた構文が受理される挙動変更。詳細は [cte.md](docs/design/cte.md)。
- CTE の列名リスト `WITH x(a, b) AS (...)` を受理する（Issue #1857・SQL-62 (2)）。出力列へ先頭から順に名前を付け、短いリストは残りを元の名前のまま受理する。
  出力列より長いリストだけ `42P10`（参照されない CTE も同様）。別名付きビューの CTE 内参照も受理する。詳細は [cte.md](docs/design/cte.md)。
  BREAKING CHANGE: 公開 enum `SqlSurfaceError` に variant（`CteColumnListTooLong`）を追加したため、網羅的な `match` は更新が要る。
- `GROUP BY` の `ROLLUP`・`CUBE`・`GROUPING SETS` を構文解析し、グルーピングセットの列へ展開する（Issue #1821・SQL-59）。
  展開前に上限（展開後 4,096 セット・`CUBE` 12 要素）を検査し、超過は `54001`・`54011` で拒否する。詳細は [grouping-sets.md](docs/design/grouping-sets.md)。
  BREAKING CHANGE: 公開 enum `ErrorClass` と `SqlSurfaceError` に variant（`StatementTooComplex`・`TooManyColumns`）を
  追加したため、網羅的な `match` は更新が要る。
- `GROUPING(<キー>, ...)` 関数を追加する（Issue #1823・SQL-59）。引数 i はそのキーが現在のセットに含まれないとき 1、
  最初の引数が最上位ビットの int4 を返す（通常の `GROUP BY` は常に 0）。引数は 31 個までで、超過は `54023`。
  BREAKING CHANGE: 公開 enum `AggregateFunc` に `Grouping`、`ErrorClass`・`SqlSurfaceError` に `TooManyArguments` を
  追加したため網羅的な `match` は更新が要る。`grouping` は集計関数名として予約され、同名の `CREATE FUNCTION` は拒否される。
- `ROLLUP`・`CUBE`・`GROUPING SETS` をセットごとに集約して結果を合成する（Issue #1822・SQL-59）。セットに含まれない
  キー列は NULL で出力し、空のセットは入力 0 行でも総計 1 行を返す。グループ数などの上限は全セット合計で検査する。
  従来 `0A000` で拒否していた構文が実行可能になる挙動変更。ビュー経由の外側集計は未対応のまま拒否する。
- 実行中の文の協調的中断を追加した（Issue #1798・SQL-34・WIRE-11）。公開 API は `engine::interrupt`
  （`InterruptScope`・`InterruptGuard`・`InterruptReason`）と `ErrorClass::QueryCanceled`（`57014`）。
  wire-server は実行中のクライアント切断を検出して走査を止める（切断済みの接続の資源占有を防ぐ）。
  CancelRequest の受け付けは含まない。HTTP への射影は 503。詳細は
  [statement-interrupt.md](docs/design/statement-interrupt.md)。
  BREAKING CHANGE: 公開 enum `ErrorClass` と `SqlSurfaceError` に variant（`QueryCanceled`）を追加したため、
  網羅的な `match` は更新が要る。
- `GROUPING SETS`・`ROLLUP`・`CUBE` と `FILTER`・集計 `DISTINCT`・`ORDER BY`・`LIMIT` 等の併用と上限境界（結果行数・グループ数・`COUNT(DISTINCT)` 予算の全セット合計）をテストで固定（Issue #1824・SQL-59。挙動変更なし・公開 API 変更なし）。
- `--max-result-rows` の受け入れ条件（既定 10,000 の境界・上げた側とハード上限 100,000 の境界・超過時に DataRow を送らない）をテストで固定し、README と設計記録を `LIMIT` 省略時の上限の現状に整合（Issue #2211・SQL-34。挙動変更なし）。
- jsonpath の `like_regex` を評価する（Issue #2677・SQL-55・TABLE-25）。`jsonb_path_*`・`@?`／`@@`・`JSON_EXISTS` 等が
  PG 17 と同じ結果を返す。フラグ `i`・`s`・`m`・`q` を受理し、`x`（`q` なし）は `0A000`、正規表現の構文誤りは `2201B`、
  上限超過は `54000`。1 つの jsonpath が持てる `like_regex` は 16 個まで（超過は `54000`）。
  `parse_jsonpath_with_regex_limits` と `regex_match::RegexSyntaxOptions` を追加。
  詳細は [regex-matcher.md](docs/design/regex-matcher.md)。
- `INSERT ... SELECT`・CTAS・MATERIALIZED VIEW の入力行数上限の算出を共有化した（Issue #2212・SQL-34）。設定が
  ハード上限（100,000）のとき、LIMIT を注入しない形は 99,999 行ではなく 100,000 行まで通る。matview の評価後射影形
  （`GROUP BY` 等）の本文は `--max-result-rows` を既定値より上げると上限も上がる。超過は従来どおり書き込み前に `54000`。
- `LIMIT` 省略・`LIMIT ALL` の結果行数上限超過（`54000`）を、`cap + 1` 件目の確定時点で走査・結合・集約を中断して返す（Issue #1797・SQL-34）。
  広域取得・ウィンドウ・HAVING なしの `GROUP BY`／`SELECT DISTINCT`・残余述語なしの JOIN が対象で、上限を超える行は保持しない。
  エラーコードと文言は変わらない。
- 行を返す SELECT で `LIMIT` の省略・`LIMIT ALL`・`OFFSET` 単独を受理する（Issue #1796・SQL-34）。広域取得・
  スカラー `ORDER BY`・ウィンドウ・JOIN・`GROUP BY`／`SELECT DISTINCT`・集合演算全体・ビュー参照・CTE の主クエリが対象。
  可視結果が結果行数上限（`--max-result-rows`・既定 10,000）を超えたら黙って切り詰めず `54000` で文全体を拒否する。
  従来これらの形を `42601` で拒否していたクライアントの挙動が変わる。距離 `ORDER BY`・`USING PLAN`・
  サブクエリ内側・ビュー／CTAS／matview 本文の省略は引き続き `42601`。
  詳細は [limit-omitted-result-cap.md](docs/design/limit-omitted-result-cap.md)。
- `WHERE <列または式> [NOT] SIMILAR TO '<pattern>' [ESCAPE '<c>']` を受理して評価する（Issue #1788・SQL-55）。
  SQL 正規表現を ARE へ変換し、`~` と同じマッチャで全体一致を判定する（PG 17 の実測表で検証）。
  `ESCAPE` は句なし（`\`）・指定文字・`''`（無効）、2 文字以上は `22025`。不正パターンは `2201B`、
  上限超過は `54000`。NULL は三値論理。索引は使わず常に残余述語。
  詳細は [regex-matcher.md](docs/design/regex-matcher.md)。
  BREAKING CHANGE: 公開 enum `Expr::RegexMatch` に必須フィールド `raw_pattern_len: Option<usize>` を追加したため、
  構築コードと網羅的な `match` は更新が要る。既存の `~` 系の構築では `raw_pattern_len: None` を指定する。
- `WHERE <列または式> ~ | ~* | !~ | !~* '<pattern>'`（正規表現マッチ演算子）を受理して評価する（Issue #1787・SQL-55）。
  パターンは文字列リテラルか `NULL`（拡張クエリでは `<列> ~ $n`。`$n` は常に text）。ASCII のみ大小無視（`~*`）、
  NULL は三値論理、不正パターンは `2201B`、非対応構文は `0A000`、上限超過は `54000`。索引は使わず常に残余述語。
  詳細は [regex-matcher.md](docs/design/regex-matcher.md)。
- `FETCH {FIRST|NEXT} [n] {ROW|ROWS} ONLY` と `OFFSET m {ROW|ROWS}` を受理する（Issue #1793・SQL-56）。トークン段で
  `LIMIT n`／`OFFSET m` へ正規化するため範囲・上限・エラー契約は `LIMIT` と同一。`FETCH ... WITH TIES` は
  単一表のスカラー `ORDER BY` 広域取得と `GROUP BY` 集計で受理し（同値行も結果行数の上限に数え、超過は `54000`）、
  それ以外の経路は `0A000`／`42601`。`LIMIT` との併記・`PERCENT` は `42601`。
  詳細は [order-by-having-expressions.md](docs/design/order-by-having-expressions.md)。
- `ORDER BY <key> [ASC|DESC] NULLS FIRST|LAST` を広域取得・ウィンドウ・`GROUP BY` 集計・`SELECT DISTINCT`・JOIN・
  ビューの各経路で受理する（Issue #1791・SQL-56）。指定なしは従来どおり（ASC は末尾・DESC は先頭）。
  不正な指定と kNN 距離順への併用は `42601`。詳細は [order-by-having-expressions.md](docs/design/order-by-having-expressions.md)。
- `WHERE <col> [NOT] LIKE|ILIKE '<pattern>' ESCAPE '<c>'` を受理する（Issue #1779・SQL-54）。構文層で既定の `\` 形へ
  正規化するため評価・索引・台帳の扱いは ESCAPE 無しと同じ。`ESCAPE ''` はエスケープ無効。
  詳細は [like-wildcard-patterns.md](docs/design/like-wildcard-patterns.md)。
- `WHERE <col> [NOT] ILIKE '<pattern>'` を受理して評価する（Issue #1778・SQL-54）。ASCII 英字のみを畳み込み、
  非 ASCII はバイト完全一致で比べる。ICU 照合の列は `0A000`。索引は使わない。
  詳細は [like-wildcard-patterns.md](docs/design/like-wildcard-patterns.md)。
- 複数文メッセージの暗黙トランザクション内の `COPY` を受理する（Issue #1773・WIRE-20）。COPY の文で CopyIn／CopyOut へ入り、
  CopyDone の後に続きの文へ進む（従来は `0A000`）。最後の文が COPY のときは応答の前に commit する。
  詳細は [wire-copy-protocol.md](docs/design/wire-copy-protocol.md)。
- 複数文メッセージ中の `COPY` の原子性とエラー伝播の検証を網羅した（Issue #1774・WIRE-20。挙動変更なし）。
  失敗要因と位置の組み合わせで先行文の変更が残らないこと、明示トランザクションの `Failed`／`25P02` の整合を固定。
- `COPY ... FROM STDIN` が `HEADER`（`MATCH` を含む）・`DELIMITER`・`NULL`・`QUOTE`・`ESCAPE` を適用する（Issue #1764・WIRE-22）。
  text 形式では `\<区切り文字>` を区切り文字そのものとして受理する（既定のタブ区切りでも `\<TAB>` がリテラルのタブになる）。
  詳細は [wire-copy-protocol.md](docs/design/wire-copy-protocol.md)。
- `COPY (...) TO STDOUT` が `HEADER`・`DELIMITER`・`NULL`・`QUOTE`・`ESCAPE` を適用する（Issue #1765・WIRE-22）。
  ヘッダ行は `COPY n` の n に含めない。非既定のオプションを `0A000` で拒否していたゲートは撤去した。
- テーブル形 `COPY <table> [(<col>, ...)] TO STDOUT`（Issue #1771・WIRE-22 (5)・SQL-34）: `validate_copy` が受理し、
  `--max-result-rows` 超過は行を送る前に `54000` で拒否する。ビューは `42809`・不在表は `42P01`・重複列は `42701`。
  詳細は [wire-copy-protocol.md](docs/design/wire-copy-protocol.md)。
- opt-in の `--require-where-for-dml`（Issue #2210・SQL-36）: `EngineCore::with_require_where_for_dml(bool)` を追加し、
  有効時は `WHERE` 省略の SQL `UPDATE`／`DELETE` を変更開始前に `42601` で拒否する（既定は無効で挙動不変）。
  wire-server に値なしスイッチ `--require-where-for-dml` を追加した。明示した述語・NoSQL 表層・`TRUNCATE` は対象外。
  詳細は [require-where-for-dml-cli.md](docs/design/require-where-for-dml-cli.md)。

- `greatest(v1, ..., vn)`／`least(v1, ..., vn)` を追加した（Issue #1909・SQL-65）。NULL 引数は無視し、全引数が NULL の行は NULL。
  引数の型は `CASE`／`COALESCE` と同じ規則で統一し（統一できなければ `42804`）、引数は 100 個まで（超過は `54023`）。
  数値・TEXT（バイト順）・DATE・TIMESTAMP・TIME・TIMESTAMPTZ を比較でき、それ以外の型は `0A000`（vector は `42883`）。
  挙動変更: 2 名が組み込みの予約名になり、同名の `CREATE FUNCTION` は `42723`。

### Changed

- 拡張クエリの Execute の `max_rows` 分割で、完了タグの件数を累計からその回の件数に変え、`max_rows` ちょうどで
  残りが尽きた回も `PortalSuspended` で終えるようにした（Issue #1798・WIRE-11。PostgreSQL 17 と同じ）。
  BREAKING CHANGE: 分割送出の最終 Execute の完了タグ（例: 5 行を `max_rows=2` で 3 回に分けた最後が `SELECT 5` から
  `SELECT 1`）と、行がちょうど尽きた回の応答（`CommandComplete` から `PortalSuspended`）が変わる。
  `FETCH` は utility 文のため対象外で、完了タグは分割しても FETCH 文全体の取得件数（`FETCH 5`）のまま。
- 単一表の具体化 CTE・評価後射影形ビューの外側で、`i64::MAX` を超える行 id を `22003` にせず評価するようにした
  （Issue #2744・SQL-62）。外側の `MIN`／`MAX`／`SUM`／`AVG(id)` と `GROUP BY id` の結果型は numeric になる。

### Breaking Changes

- `sql::udf_call::BuiltinFn`（Issue #2012・SQL-72）に variant `VectorDims`／`L2Normalize`／`Subvector` を追加した。
  BREAKING CHANGE: 網羅 `match` する外部コードは腕を足す。
- 明示トランザクションが writer を取る時点を `BEGIN` から最初の書き込み文へ移した（Issue #2396・#2400・#2405・#2408・TASK-333・TASK-335・SQL-31・SQL-19・ERR-7・WIRE-15・WIRE-16・WIRE-19）。
  BREAKING CHANGE: `BEGIN`／`START TRANSACTION` は writer を取らず、その時点の読み取りスナップショットだけを開く。書き込み文（DML・`COPY FROM`・`LOCK TABLE`）で初めて writer を取る。行ロック句の取得は #2230 で未完。
  読み取りだけの Tx は他セッションを待たせず自分も待たない。`55P03` は `BEGIN` ではなく最初の書き込み文で返り Tx は `Failed`（以降 `25P02`）になる。`--write-lock-wait-ms` の待機は最初の書き込み文から効く。
  持続時間と文数の上限は従来どおり `BEGIN` から数える。writer 取得前の読み取りは `BEGIN` 時点を見る。読んでから書く形で、読み取った表に後から可視の書き込み（DDL を含む）が commit されていれば、writer 取得時に `40001` を返し副作用は無い（以降 `25P02`、`ROLLBACK` だけ受理）。判定不能は `40001` に倒す。判定は自テナントから可視の書き込みに限り、`40001` の有無から他テナントの行の存在は観測できない。
  暗黙のトランザクション（複数文メッセージ）は従来どおり開始時に writer を取り（WIRE-16）、トランザクション内 DDL の `0A000`・`BEGIN READ ONLY` の扱い・ReadyForQuery の状態バイトの意味は変わらない。
  旧挙動（`BEGIN` で writer を取って直列化する）へ戻す互換スイッチ・設定は無い。`40001` を受けたクライアントは `ROLLBACK` して再試行する（同じ `operation_id` で再送できる。psql・psycopg・node `pg` で確認済み、#2412）。規則の詳細は [explicit-transaction.md](docs/design/explicit-transaction.md) の 1a 節。
- `storage::StorageError::CommitFootprintUnrecordable`・`catalog::CatalogError::CommitFootprintUnrecordable` を追加した（Issue #2404・TASK-333）。commit の足跡を記録できない書き込みは commit 前に `54000`（固定文言）で拒否する（fail-closed）。網羅 `match` する外部コードは腕を足す。
- `sql::udf_call::BuiltinFn`（Issue #1902・SQL-65）: variant `Left`／`Right`／`Reverse`／`Initcap` を追加した。網羅 `match` する外部コードは腕を足す。
- `sql::udf_call::BoundExpr`（Issue #1909・SQL-65）: variant `MinMax { op, args }` と公開型 `MinMaxOp` を追加した。
  網羅 `match` する外部コードは腕を足す。
- `ln`／`log` の定義域外を `2201E` で拒否する（Issue #1907・SQL-65）。公開型の変更として `SqlSurfaceError::InvalidArgumentForLogarithm`・
  `ErrorClass::InvalidArgumentForLogarithm`・`ArenaError::InvalidArgumentForLogarithm` を追加した（HTTP 射影は 400）。
- `sql::udf_call::BuiltinFn`（Issue #1904・SQL-65）: variant を追加した（`Lpad2`／`Lpad3`／`Rpad2`／`Rpad3`／`SplitPart`）。
  網羅 `match` する外部コードは腕を足す。
- `substring`／`substr` の負の長さを `22011`（substring_error）で拒否する（Issue #1903・SQL-65）。従来は `22000`。公開型の変更として
  `SqlSurfaceError::SubstringError`・`ErrorClass::SubstringError`・`ArenaError::SubstringError` を追加した（HTTP 射影は 400）。
- jsonpath の `like_regex` 配線（Issue #2677）に伴う公開型の変更。`PathNode::LikeRegex` に `matcher: LikeRegexMatcher` を追加、
  `JsonPathParseError` に `Regex(RegexError)`・`TooManyRegex`、`JsonPathEvalError` に `RegexInputTooLong` を追加し、
  `RegexNotSupported` は `x` フラグ専用になった。従来 `like_regex` を一律 `0A000` で拒否していた挙動が変わる。
- `sql::lexer::Token`・`sql::udf_call::Expr`・`sql::udf_call::BoundExpr`・`sql::allowlist::SqlSurfaceError`（Issue #1787・SQL-55）:
  variant を追加した（`Token::RegexMatch`／`RegexMatchCi`／`RegexNotMatch`／`RegexNotMatchCi`、`Expr::RegexMatch`、
  `BoundExpr::RegexMatch`、`SqlSurfaceError::Regex`）。網羅 `match` する外部コードは腕を足す
  （`wire_code()`／`classify()` 経由で扱うコードは変更不要）。
- `error_format::ErrorClass::InvalidEscapeSequence`（`22025`）・`sql::allowlist::SqlSurfaceError::InvalidEscapeSequence`
  （Issue #1779・SQL-54）: variant を追加した（網羅 `match` するコードは腕を足す。HTTP は 400）。
  あわせて `LIKE` パターン末尾の単独 `\` のエラーを `22000` から `22025` へ変えた（`ILIKE`・NoSQL `like` も同じ。HTTP は 400 のまま）。
- `sql::allowlist::SqlSurfaceError`（Issue #1792・SQL-56 (2)）: variant `OrderByPositionNotInSelectList { position: i64 }`
  （`42P10`。`ORDER BY` の序数が出力列の範囲外）を追加した。列挙型を網羅的に `match` する外部コードは
  コンパイルできなくなる。移行: 腕を追加する（`wire_code()`／`classify()` 経由で扱うコードは変更不要）。
- `sql::udf_call::BoundExpr`（Issue #1782・SQL-54）: variant `Like { lhs, pattern, negated }` を追加した
  （式左辺の `LIKE`／`ILIKE`。網羅 `match` するコードは腕を足す）。あわせて構文層が式左辺の
  `WherePredicate::Prefix` を生成するようになった（`lower(name) LIKE 'a%'` が受理される。左辺が文字列型でなければ `42883`）。
- `sql::allowlist::WherePredicate::Prefix`（Issue #1781・SQL-54）: フィールド `column: String` を `lhs: Expr`
  （左辺の式ノード）へ置き換えた。構文層が生成する左辺は引き続き裸の列だけで、挙動は変わらない。
  構築側は `lhs: Expr::Ident(col)`、分解側は `Expr::as_bare_column()` か `..` を使う。
  あわせて `Expr::as_bare_column()` を追加した。
- `sql::allowlist::WherePredicate::Prefix`（Issue #1778・SQL-54）: 必須フィールド `case_insensitive: bool` を追加した
  （`ILIKE` のとき真）。構築する外部コードと、全フィールドを列挙して分解するコードはコンパイルできなくなる。
  移行: 構築側は `case_insensitive: false` を足し、分解側は `..` を付ける。あわせて
  `declarative_filter::FilterOp` に `ILikeUnbound`、`LikePattern` に非公開フィールドを追加した
  （`FilterOp` を網羅 `match` するコードは腕を足す）。
- `sql::allowlist::ValidatedCopyTo`（Issue #1771・WIRE-22 (5)・SQL-34）: クレート内専用のフィールド `table_form`
  （`pub(crate)`）を追加した。構造体リテラルで生成する外部コードと、全フィールドを列挙して分解するコードは
  コンパイルできなくなる。移行: 構造体を自前で組み立てず、`validate_copy` 等の公開入口が返す検証済み値を使う。
  テーブル形かは `is_table_form()` で判定する。分解側は `..` を付ける。
- `core::CopyPlan::To`（Issue #1765・WIRE-22）: 第 3 要素に解決済みの `sql::copy_options::CopyOptions` を追加した
  （`To(format, result)` → `To(format, result, options)`）。2 要素でパターンマッチするコードはコンパイルできなくなる。
  移行: `To(f, r)` を `To(f, r, _)` に改め、出力にオプションを適用する側は第 3 要素を使う（`To(..)` は変更不要）。
- `COPY` の検証済みオプション（Issue #1764・WIRE-22）: `sql::allowlist::ValidatedCopyFrom`／`ValidatedCopyTo` に
  必須の公開フィールド `options: sql::copy_options::CopyOptions` を追加した。構造体リテラルで生成する外部コードと、
  全フィールドを列挙して分解（パターンマッチ）するコードはコンパイルできなくなる。移行: 構造体を自前で
  組み立てず、`validate_copy_*` 系の入口が返す検証済み値を使う（`options` は検証・既定値適用済みで、HEADER・DELIMITER・NULL・
  QUOTE・ESCAPE を `options` フィールドから参照できる）。分解側は `..` を付けるか `options` を束縛して使う。
- 述語形 `UPDATE`／`DELETE` の恒真述語（Issue #1744・SQL-36・SQL-41）: `WHERE TRUE`・`... OR TRUE`・`WHERE visible()` 単独を受理する。
  `sql::parser::bind_predicate_delete`／`bind_update_form` がこれらに `42601` を返さなくなり、`BoundOrGroup::is_trivially_true` を削除した。
  対象は自テナントの可視行で、影響行数上限は実行段が判定する。NoSQL 表層は不変。
- `WHERE` 省略の `UPDATE`／`DELETE`（Issue #1743・SQL-36）: `DELETE FROM t`・`UPDATE t SET ...` を受理する。
  `validate_delete_statement`／`validate_update_form` が `42601` を返さなくなり、`where_predicates()` が空を返しうる。
  単一行専用の入口（`validate_delete`・`validate_update`）・NoSQL 表層は不変（恒真述語は #1744 で変更）。
- 対象省略の `ON CONFLICT DO NOTHING`（Issue #1736・SQL-49）: `INSERT ... ON CONFLICT DO NOTHING` を受理し、行キー・
  PRIMARY KEY・UNIQUE 制約・UNIQUE 索引（式・部分を含む）のどれかに違反した行だけを飛ばす（`NOT NULL`・`CHECK`・`FOREIGN KEY`
  は従来どおりエラー）。公開 API の変更: `sql::allowlist::OnConflictClause::target` を `Vec<String>` から
  `OnConflictTarget`（`Columns(Vec<String>)`／`Omitted`）へ変更し、`sql::parser::BoundConflictTarget` に `AnyUnique` を追加した。
  対象省略の `DO UPDATE` は `42601`。詳細は [sql-upsert.md](docs/design/sql-upsert.md) の「Issue #1736 追記」。
- `current_schema()`・`current_schemas()`（Issue #1718・TABLE-27 (7)）: FROM なし SELECT で `current_schema()`・
  裸の `current_schema`・`current_schemas(bool)` が `search_path` に従った値（テナントで実在する SCHEMA のみ）を返す。
  互換性の変更: UDF 名 `current_schema`・`current_schemas` を予約名にした（`CREATE FUNCTION` は拒否される）。
  FROM あり SELECT・INSERT・DEFAULT・CHECK・索引・ビュー本文での使用は `0A000`。型は `text`／`text[]`。
  詳細は [schema-tenant-namespace.md](docs/design/schema-tenant-namespace.md) の §11。
- `search_path` の追加（Issue #1715・TABLE-27）: セッション変数 `search_path`（既定 `"$user", public`）の `SET`／`RESET`／`SHOW`
  を受理する。実効 path に `public` が含まれないセッションでは、一時表以外の未修飾のテーブル参照が `42P01`、作成系 DDL の
  作成先が `public` 以外になる文が `3F000`／`0A000` になる（既定の path の挙動は不変）。`"$user"` は handshake の username から
  展開し、自分の username と同名の SCHEMA を持つテナントの未修飾 `CREATE TABLE` は `0A000`（テナント SCHEMA への作成は後続 Issue）。
  公開 API は `Statement::SetSearchPath`・`ShowSearchPath`、`SqlOutcome::SetSearchPath`、`Token::QuotedDollarUser`、
  `SqlSurfaceError::NoSchemaSelected`、`ValidatedCreateTable.public_qualified`（pub フィールド追加）、`sql::search_path` の追加。
  BREAKING CHANGE: `Statement`・`SqlOutcome`・`Token`・`SqlSurfaceError` を網羅的に `match` するコードは variant の追従が必要。
- GIN 相当索引の読み取り（Issue #2208・INDEX-8）: 広域取得で jsonb 列への `@>`・`?`・`?|`・`?&`（`jsonb_ops`）と
  `@>`・`@?`・`@@`（`jsonb_path_ops`）が GIN 相当索引のポスティングで候補を絞るようになった（候補は全走査と同じ可視性判定と
  WHERE 全体の再評価を通るため、結果の行・順序・`LIMIT`／`OFFSET` の数え方は不変）。`EXPLAIN` はこの形のときだけ
  `scalar_plan: index_gin index=<索引名>`・`access_path: gin_index_candidates` を出す（従来は `plain_scan`／`full_scan`）。
  PK 点検索が成り立つ文は従来どおり PK が優先。`ORDER BY`・ウィンドウ・OR・NOT・空集合の問い合わせ・許可形でない jsonpath は不変。
  公開 API は `ScalarPlan::IndexGin` の追加（`#[non_exhaustive]`）。詳細は [gin-jsonb-index.md](docs/design/gin-jsonb-index.md) の §9。
- GIN 相当索引のキー抽出と DML 維持（Issue #2207・INDEX-8）: `CREATE INDEX ... USING gin` の宣言が物理テーブル
  `user_gin/{索引名}` のポスティングを持つようになり、INSERT・UPSERT・UPDATE・DELETE・COPY・TRUNCATE・分割実行 DML・
  FK 参照アクションと同じ write txn で維持する（`CREATE INDEX` は既存行から同期構築）。1 値あたり 65,535 エントリ・
  `jsonb_ops` の 1 エントリ 4,096 バイトを超える jsonb の書き込み・`CREATE INDEX` は `54000`（副作用なし）。
  結果集合は宣言の有無で変わらない（読み取り側の利用は #2208）。公開 API は `TenantWriteError::GinIndexEntryLimitExceeded`・
  `EngineCore::verify_gin_index_read_only`・`GinIndexAudit` の追加。
  BREAKING CHANGE: `TenantWriteError` に variant を追加したため外部の網羅的な `match` は更新が要る。GIN 索引付きの表への
  書き込みが上限超過で `54000` になりうる。
- GIN 相当索引の宣言（Issue #2206・INDEX-8）: `CREATE INDEX ... USING gin (<JSONB 列> [jsonb_ops | jsonb_path_ops])` を
  受理してカタログへ永続化する（従来は `0A000`）。JSONB 以外の列・複数列・式・`UNIQUE`・`WHERE`・`COLLATE` は `0A000`、
  未知の演算子クラスは `42704`。宣言の受理までで、索引の生成・利用は後続（宣言は結果集合に影響しない）。
  公開 API は `IndexKind::Gin(GinOpClass)` と `GinOpClass` の追加。索引カタログの形式は新版 `v8`（`v1`〜`v7` は不変）。
  BREAKING CHANGE: `IndexKind` に variant を追加したため外部の網羅的な `match` は更新が要る。`v8` を含むデータディレクトリは
  旧バイナリでは読めない（未知の版として拒否する）。
- NoSQL の単一行アドレスと insert・scan を PRIMARY KEY 基準へ移行（Issue #2201・TABLE-23・NOSQL-23）: SQL の `CREATE TABLE` で作った表（採番方式）に対して NoSQL の `scan`（`explain` を含む）・`insert`（`id` 不要）・`update`／`delete`（`where` に PRIMARY KEY の列を指定、複合可。PK なし表の単一行形は `42601`・述語形 `filter` は使える）が使える。疑似列 `id` を持つ表の `where: {"id": n}` は互換のまま。NoSQL の `aggregate`／`search` は採番方式の表に対して引き続き `0A000`。`update`／`delete` の `where` の型検査は表のスキーマ解決後（未知キーは従来どおり `42601`）。既存の要求は同じ応答を返すため、既存クライアントへの破壊的変更ではない。
- 既存表の `id` の移行（Issue #2200・TABLE-23）: 既存データディレクトリを開く時点で、従来方式の永続表のカタログを
  移行済みの印（v15 の `rowmode:migrated`。`RowIdentity::MigratedId`）へ一方向に書き換える（表ごとに原子的・再 open で収束。
  行・キー・索引・台帳は書き換えず、既存クエリの結果と wire の型 OID は不変）。壊れたカタログ項目は移行せず残す。
  運用手順（バックアップ）は README を参照。
  BREAKING CHANGE: 移行後のデータディレクトリは旧バイナリでは開けない（`rowmode:migrated` を不正値として拒否する）。
- 暗黙の `id` の廃止（Issue #2199・TABLE-23）: SQL 表層の `CREATE TABLE`・`CREATE TEMP TABLE` で新しく作る表は暗黙の
  `id` 疑似列を持たない（PG と同じ表定義）。`id` は予約名ではなくなり、`id` を通常の列として宣言でき（`tenant_id`・
  `visibility`・`check`・`constraint` は引き続き予約）、PRIMARY KEY を持たない表・`id` 列を持たない表を作れる。
  `INSERT` は `id` を要求せず、`SELECT *`・`RETURNING *` は宣言した列だけを返し、宣言の無い `id` は未定義列（`42703`）になる。
  `INSERT`（`ON CONFLICT`・`COPY` を含む）の行識別子は書き込み段が払い出す（応答・エラーに出ない）。`WHERE id = <n>` は
  新しい表では通常の述語。NoSQL 表層の `create_table`・Rust API の `create_table`・既存の全表は従来方式のまま
  （疑似列 `id` の挙動は不変）。新しい表に対する NoSQL の行 op・Rust API の行 API／検索 API は固定文言の `0A000` で拒否する
  （後続 Issue で対応）。新しい表の親を `id` 列で参照する FK は `0A000`、主キーの無い親への列省略 FK は `42830`。
  公開 API は `validate_create_table_tokens_with_implicit_id`・`ValidatedCreateTable.legacy_row_identity`（pub フィールド追加）・
  `TableLookup::table_is_allocated`（既定実装つきのメソッド追加）・`EngineCore::table_uses_allocated_row_identity` の追加。
  BREAKING CHANGE: SQL の `CREATE TABLE` で作った表の `INSERT ... (id, ...)` は `id` を宣言していなければ `42703` になる。
- 宣言 PRIMARY KEY の点検索（Issue #2198・TABLE-23）: 広域取得で PK の全構成列がリテラル等価のとき、永続一意索引の
  点検索で実行する。`EXPLAIN` はこの形のときだけ `scalar_plan: index_primary_key`・`access_path: primary_key_lookup`
  を出す（従来は `plain_scan`／`full_scan` 固定。PK 未宣言の表・部分等価・範囲比較・`ORDER BY` 付きは不変）。
  公開 API は `ScalarPlan::IndexPrimaryKey` の追加（`#[non_exhaustive]`）。結果は全走査と一致する。
- ビューの `WITH CHECK OPTION`（Issue #1673・TABLE-43 (2)）: `CREATE [OR REPLACE] VIEW ... WITH [CASCADED | LOCAL]
  CHECK OPTION` を受理して永続化し（従来は `42601`）、ビュー経由の `INSERT`／`UPDATE`（UPSERT を含む。`DELETE` は
  検査しない）が書いた行を検査対象の述語（NULL も違反）で検査して、違反を `44000`（固定文言。ビュー名・行の値を
  含めない）で文ごと拒否する。入れ子は PostgreSQL と同じ規則（LOCAL は自身の段、CASCADED は下位すべて、
  下位が自分で宣言していればその段も検査）。自動更新できないビューへの宣言は `0A000`。公開 API は
  `ViewDef.check_option`（pub フィールド追加）・`ViewCheckOption`・`Storage::create_view_with_check_option` の追加と、
  `TenantWriteError::WithCheckOptionViolation`・`SqlSurfaceError::WithCheckOptionViolation`・
  `ErrorClass::WithCheckOptionViolation`（`44000`・HTTP 400）の追加。宣言ありのビュー定義のカタログ形式は新版
  v3（宣言なしの v1／v2 のバイト列は不変。旧バイナリは v3 を読めない）。
- 部分 UNIQUE 索引（Issue #1657・INDEX-11 (4)）: 従来 `0A000` だった `CREATE UNIQUE INDEX ... WHERE <述語>` を受理し、
  述語が TRUE の行どうしの間でだけ一意性を `23505` で強制する（述語外の行どうし・述語外と述語内の重複は許可。
  テナントごと・NULLS DISTINCT）。作成時の既存行検査も述語 TRUE の行だけが対象。UNIQUE 制約へは展開しないため
  `ON CONFLICT` の推論対象にならない。述語付き一意索引のカタログ形式は新版 `v7`（`v1`〜`v6` のバイト列は不変。
  旧バイナリは `v7` を読めない）。永続一意索引（`user_uniq`）の `FORMAT_VERSION` を 3 から 4 へ上げたため、
  既存の全テナントは初回の書き込み時に一意索引を 1 回だけ再構築する（その回のみ O(n)）。`USING hnsw`・`COLLATE`・
  マテリアライズドビューとの組み合わせは引き続き `0A000`。
- 部分索引の格納と DML 維持（Issue #1654・INDEX-11）: 従来 `0A000` だった `CREATE INDEX ... WHERE <述語>` の
  決定的な述語を、書き込みトランザクション内で束縛して正規化テキストを永続化する（SQLSTATE が `0A000` から
  成功、または未知列 `42703`・セッション依存の述語 `42P17`・予約列と `visible()` `42601` 等へ変わる）。
  述語を満たす行だけが索引化され、`INSERT`／`UPDATE`／UPSERT／`COPY` は述語が TRUE の行でだけ式要素を評価する
  （NULL・FALSE の行は索引外。述語の評価エラーは文を拒否し、`CREATE INDEX` は既存行を全件検証する）。
  `UNIQUE`・`USING hnsw`・`COLLATE`・マテリアライズドビューとの組み合わせは引き続き `0A000`。参照列の
  `DROP COLUMN` は部分索引を連鎖削除し、`RENAME COLUMN` は述語を追随させ、述語・要素が参照する列の
  `ALTER COLUMN TYPE` は `0A000`。部分索引のプランナ選択と `EXPLAIN` への表示は #1656（下記）で結線した。
  公開 API は `IndexDef.predicate`（pub フィールド追加）・`IndexPredicateDef`・`IndexDef::with_predicate`・
  `IndexDef::has_predicate` の追加。述語付きの宣言のカタログ形式は新版 `v6`（`v1`〜`v5` のバイト列は不変。旧バイナリは
  `v6` を読めない）。公開の `Storage::create_index` は述語付きの `IndexDef` を `Invalid` で拒否する
  （SQL 表層のみが作成できる）。
- 部分索引のプランナ選択と EXPLAIN 表示（Issue #1656・INDEX-11・INDEX-7）: 起動時 opt-in 済みのエンジンで、
  通常の分類が全走査になる検索 SELECT のうち、`WHERE` が部分索引の述語を含意すると保守的に証明できるものは、
  部分索引の格納行で候補を絞る（残りの述語は必ず再評価する。信頼マスク経路には入れない）。証明できない・
  未構築・選択度超過・カタログ読み取り失敗はこれまでどおり全走査で、結果と RLS の契約は索引の有無で変わらない。
  `EXPLAIN` の `scalar_plan:` 行に新しい語彙 `index_partial` を追加し、含意された部分索引の名前を
  `index=<名前>[,<名前>...]`（昇順）で示す（クライアントから見える出力の語彙が増える）。公開 API は
  `ScalarPlan::IndexPartial` の追加（`#[non_exhaustive]`）。集計・`GROUP BY`・広域取得は部分索引を使わない。
- 式索引の UNIQUE と失効管理（Issue #1651・INDEX-9・INDEX-10）: 従来 `0A000` だった
  `CREATE UNIQUE INDEX ... ((<式>))`（列要素との複合を含む）を受理し、式の値の一意性を全書き込み経路で
  `23505` により強制する（NULL は重複しない・テナントごとに独立・不可視行とも衝突）。作成時に既存行へ
  重複があれば `23505` で拒否する（索引は残らない）。参照列の `DROP COLUMN` は一意の式索引も連鎖削除し、
  `RENAME COLUMN` は式テキストを追随させ、`ALTER COLUMN TYPE` は式を再束縛して既存行を再検証する
  （従来の `0A000` を撤去）。一意の式索引のカタログ形式は新版 `v5`（`v1`〜`v4` のバイト列は不変。旧バイナリは
  `v5` を読めない）。永続一意索引（`user_uniq`）の `FORMAT_VERSION` を 2 から 3 へ上げたため、既存の
  全テナントは初回の書き込み時に一意索引を 1 回だけ再構築する（その回のみ O(n)）。
- 式索引のプランナ選択（Issue #1650・INDEX-10・INDEX-7）: WHERE の `<式> op <リテラル>`（`op` は `=`／`<`／`<=`／
  `>`／`>=`）が宣言済みの式索引と構造一致したときだけ、式キー索引で候補を絞る。一致しない形・宣言なし・
  起動時 opt-in なしは従来どおりの全走査で、結果は変わらない。`EXPLAIN` の `scalar_plan:` 行（検索・集計・
  `USING PLAN`）に `index=<式索引名>` を出す（語彙は増やさない）。公開 API は `sql::explain::ExplainShape` が
  `Copy`・`Eq` でなくなる（式候補を保持するため。`from_filters` のシグネチャは不変）。
- 式索引の DML 維持（Issue #1649・INDEX-10）: 式索引を持つテーブルへの `INSERT`／`UPDATE`／UPSERT／`COPY`
  （参照アクションによる子表の更新を含む）が、式の評価エラー（0 除算 `22012` 等）・非有限値（`22003`）で
  失敗する（副作用ゼロ）。NULL を返す行は許容する。`CREATE INDEX ... ((<式>))` は保存前に既存行を全件検証し、
  失敗行があれば拒否する（応答は固定文言）。公開 API は `TenantWriteError::IndexExpressionEvaluationFailed`
  の追加（`#[non_exhaustive]` ではないため網羅的 `match` の下流は追随が必要）。
- 式索引の格納（Issue #1648・INDEX-10）: 従来 `0A000` だった `CREATE INDEX ... ((<式>))`／`(f(col))` のうち
  決定的な式を、書き込みトランザクション内で束縛して永続化する（未知列 `42703`・型不整合は束縛側の
  SQLSTATE・型で決まる非決定性 `42P17`・索引化できない結果型 `0A000`）。`UNIQUE`・`USING hnsw`・式への
  `COLLATE` との組み合わせは引き続き `0A000`。参照列の `DROP COLUMN` は式索引を連鎖削除し、
  `RENAME COLUMN`／`ALTER COLUMN TYPE` は `0A000`。公開 API は `IndexDef.expressions`（pub フィールド追加）・
  `IndexExpressionDef`・`IndexDef::with_expressions` の追加。式を含む宣言のカタログ形式は新版 `v4`
  （`v1`／`v2`／`v3` のバイト列は不変。旧バイナリは `v4` を読めない）。公開の `Storage::create_index` は
  式付きの `IndexDef` を `Invalid` で拒否する（SQL 表層のみが作成できる）。
- `REFRESH MATERIALIZED VIEW [CONCURRENTLY] <名前> [WITH [NO] DATA]`（Issue #1665・TABLE-42）:
  従来 `42601` だった構文を受理し、全文脈の実体を同じスナップショットから単一トランザクションで作り直す。
  失敗時は旧実体が残る。`WITH NO DATA` は実体を破棄して未実体化（`55000`）にする。タグは固定の
  `REFRESH MATERIALIZED VIEW`。`CONCURRENTLY` は #1666 で本実装済み。公開 API は
  `ParsedSql::RefreshMaterializedView`・`SqlOutcome::RefreshMaterializedView`・
  `ddl::RefreshMaterializedViewOutcome` を追加する。

- `REFRESH MATERIALIZED VIEW CONCURRENTLY`（Issue #1666・TABLE-42 (4)）: 従来の暫定 `0A000` をやめて受理する。
  未実体化は `0A000`、WHERE を持たない列の UNIQUE 索引が無ければ `55000`（固定文言）で、いずれも旧実体が残る。
  前提を満たせば非 CONCURRENTLY と同じ結果になる。`CONCURRENTLY` と `WITH NO DATA` の併用は `42601`。公開 API は
  `SqlSurfaceError::MaterializedViewNotRefreshableConcurrently` を追加する。

- `DROP MATERIALIZED VIEW [IF EXISTS] <名前>[, ...] [CASCADE | RESTRICT]` と matview への索引（Issue #1667・
  TABLE-42 (5)(6)・TABLE-37）: 従来 `42601` だった `DROP MATERIALIZED VIEW` を受理する（複数指定は単一 txn で原子的、
  表・ビュー・索引名の指定は `IF EXISTS` でも `42809`、依存する matview は RESTRICT で `2BP01`、CASCADE で依存する
  側から削除）。表・ビューの `DROP ... CASCADE` は依存 matview を推移的に削除する（従来は #1663 の暫定ガードで
  `2BP01`）。matview への `CREATE [UNIQUE] INDEX` は従来 `42809` だったが宣言を受理する（スカラーのみ。
  `USING hnsw` は `0A000`、暗黙の `id` 列は無く `42703`）。UNIQUE 索引は文脈（テナント）ごとに一意性を強制し、
  重複は `23505`（固定文言）。公開 API は `ParsedSql::DropMaterializedView`・`SqlOutcome::DropMaterializedView`・
  `CascadedObject::MaterializedView` の追加。
- `CREATE MATERIALIZED VIEW [IF NOT EXISTS] <名前> [(<別名>, ...)] AS <本文> [WITH [NO] DATA]`（Issue #1664・TABLE-42）:
  従来 `42601` だった構文を受理し、実体化対象の文脈ごとに本文を評価した結果を単一トランザクションで保存する。
  読み取りは読み手の文脈に一致する実体だけを返し、実体が無ければ新分類 `55000`（HTTP 射影は 409）。
  書き込みは `42809`。実体化対象の文脈は `EngineCore::with_materialization_contexts` で注入する（未設定なら
  作成セッションの文脈のみ）。公開 API は `Statement::MaterializedView`・`ParsedSql::CreateMaterializedView`・
  `SqlOutcome::CreateMaterializedView`・`SqlSurfaceError::MaterializedViewNotPopulated`・
  `ErrorClass::ObjectNotInPrerequisiteState` の追加と、`TableLookup::materialized_view_columns`（既定実装あり）の追加。
  matview が直接参照する表への `DROP COLUMN`（`2BP01`）・`ALTER COLUMN TYPE`／`RENAME COLUMN`（`0A000`）は
  列単位の追随（別 Issue で追跡）まで拒否する。
- `TRUNCATE ... [CASCADE | RESTRICT]`（Issue #1644・SQL-48 (2)）: 従来 `42601` だった `CASCADE`／`RESTRICT` を
  受理する（省略時は RESTRICT）。RESTRICT は指定していない表の FK が参照する表の `TRUNCATE` を、参照元の
  行の有無・他テナントの行に関係なくカタログ宣言だけで `0A000` で拒否する（従来は行を消した後の事後検査で
  自テナントの子の行が残れば `23503`。子が空なら成功していた）。CASCADE は FK の参照元の表を推移的に
  対象へ加え、同じトランザクションで自テナントの行を削除する（参照アクションは発火しない）。公開 API は
  `ValidatedTruncate::behavior` の追加、`TruncateOutcome` の `Copy` 削除と `cascaded()` の追加、
  `TenantWriteError::TruncateReferencedByForeignKey` の追加。
- IDENTITY 列（Issue #1695・TABLE-24）: `CREATE TABLE` の列制約 `GENERATED { ALWAYS | BY DEFAULT } AS IDENTITY
  [(<SEQUENCE オプション>)]` を受理する（従来は `42601`）。整数型・`NOT NULL`・列が所有する暗黙 SEQUENCE（型は列型で
  決まり、範囲外のオプションは `22023`）・`DEFAULT` の IDENTITY 表現へ展開し、表と同じ write txn で作る。`ALWAYS` 列への
  明示値・明示 NULL・UPDATE の SET は `428C9`（HTTP 400。型の束縛より前で、SEQUENCE を進めない）、`BY DEFAULT` は
  明示値を受け付ける。COPY は IDENTITY 列へ入力値をそのまま書く。`OVERRIDING`・ALTER の IDENTITY 操作・IDENTITY 列の
  型変更・一時表・生成列は `0A000`、`DEFAULT` との併記は `42601`。公開 API は `ColumnDefault::Identity`・`IdentityKind`・
  `ValidatedCreateTable::identity_columns`（pub フィールド追加）・`IdentityColumn`・`SequenceOptions`・
  `SqlSurfaceError::GeneratedAlways`・`ErrorClass::GeneratedAlways`（`428C9`）の追加。カタログの列 `default` に新タグ
  `a`／`b` を足す（旧バイナリは未知タグを `CorruptSchema` で拒否する）。
- `SERIAL` 系型（Issue #1694・TABLE-24）: `CREATE TABLE` の `SERIAL`／`BIGSERIAL`／`SMALLSERIAL`（別名 `SERIAL4`・
  `SERIAL8`・`SERIAL2`）を受理する（従来は ENUM 型名候補として `42704`）。基底の整数型・`NOT NULL`・暗黙 SEQUENCE
  （`<table>_<col>_seq`・列が所有・MAXVALUE は列型の上限）・`DEFAULT nextval` へ展開し、表と同じ write txn で作る。
  DROP TABLE・DROP COLUMN は所有 SEQUENCE も削除し、RENAME は所有者を追従させる。`DEFAULT` 併記は `42601`、
  `ADD COLUMN`・一時表・配列は `0A000`、列定義の外の型名は `42704`。SERIAL 系の 6 語は列型キーワードとなり、
  制約名・NoSQL の `enum_type` として使えなくなる。公開 API は `ValidatedCreateTable::serial_columns`（pub フィールド追加）・
  `SerialColumn`・`SqlColumnTypeName::Serial`・`SerialKind` の追加。
- `TRUNCATE ... RESTART IDENTITY`／`CONTINUE IDENTITY`（Issue #1645・SQL-48 (3)）: 従来 `42601` だった識別句を
  受理する（省略時は CONTINUE）。RESTART は対象表が所有する SEQUENCE の自テナントの採番を開始値へ戻す。
  所有関係は SEQUENCE 定義 blob の版 3 に格納する（所有者なしは従来の版 2 のまま。旧バイナリは版 3 を
  `CorruptSchema` で拒否する）。SQL から所有者を作る `OWNED BY`／SERIAL は後続 Issue（#1694）のため、それまで
  RESTART は採番に作用しない。明示トランザクション内は所有 SEQUENCE があれば `0A000`。公開 API は
  `ValidatedTruncate::restart_identity` の追加。
- `CREATE VIEW v (a, b) AS ...`（Issue #1659・TABLE-41 (1)）: 従来 `42601` だった列別名リストを受理する。
  別名は出力列に先頭から名前を付け、短いリストの残りは導出名のまま。出力列より長いリストは `42601`、
  リスト内または最終名の重複は `42701`。別名付きビューが読む表への `RENAME COLUMN` は `0A000`、
  `DROP COLUMN`／`ALTER TYPE` は依存ありとして拒否する（保守側）。公開 API は `ViewDef.column_aliases` の追加
  （格納形式 v2。別名なしは従来と同一のバイト列）と `Storage::create_view_with_column_aliases`・
  `ValidatedCreateView::column_aliases` の追加。
- `ALTER COLUMN TYPE` の依存オブジェクト再構築（Issue #1637・TABLE-40 (3)(4)・TASK-278）:
  一般変換が、依存する索引宣言・PK／UNIQUE・CHECK・FK・DEFAULT／補完値を新しい型で再構築・再検証する
  （従来は一律 `0A000`。重複 `23505`・CHECK 違反 `23514`・FK の型照合 `42804`／参照整合性 `23503`・
  DEFAULT の変換不能 `42804`）。再検証は全テナント・全可視性の行で、拒否時は表不変・エラー文言に値を含めない。
  ビューが参照する列（`SELECT *`・連鎖を含む）は PostgreSQL と同じ `0A000` のまま。公開 API の変更なし。
- DROP の CASCADE／RESTRICT（Issue #1641・TABLE-37）: `DROP TABLE|VIEW` が `CASCADE`／`RESTRICT` を受理し、`CASCADE` は依存する FK 制約とビューを連鎖削除する。`ValidatedDropTable` に `pub behavior: DropBehavior` を追加、`DropTablesReport` に `cascaded` を追加、`DropTableOutcome`／`DropViewOutcome` から `Copy` を外し（`cascaded()` を追加）、`Storage::drop_tables` に `DropBehavior` 引数を追加した。`Storage::drop_view_with_behavior` を追加。`DROP INDEX|TYPE ... CASCADE` は `42601` のまま。
- 表の改名でビュー・台帳を追随（Issue #1625・TABLE-38）: `ALTER TABLE ... RENAME TO` が単純形ビューの
  定義を新名へ付け替え、`operation_id` 台帳・`last_op`・分割実行ジョブ記録を新名へ移す（従来は
  ビュー依存の表の改名を `0A000` で拒否し、台帳は削除していた）。評価後射影形ビューが読む表の改名は
  引き続き `0A000`。公開 API の型変更なし。
- 式索引の parser と式の決定性検査（Issue #1647・INDEX-10）: `CREATE INDEX` の列リストで
  `((<式>))` と関数呼び出し形 `(f(col))` を構文上受理し、非決定式を `42P17`、集計を `42803`、
  ウィンドウを `42P20`、部分クエリ・SRF・組み込み以外の関数を `0A000` で拒否する（従来はいずれも
  一律 `0A000`）。決定的な式も後続 Issue（#1648〜#1651）までは `0A000`（式索引は作成できない）。
  `((col))` は通常の列索引として作成できる。公開 API は `SqlSurfaceError`（`InvalidObjectDefinition`・
  `GroupingError`・`WindowingError`）・`ErrorClass`（同名 3 分類）への variant 追加と
  `ValidatedCreateIndex::expression_keys` の追加。
- 部分索引の述語 parser と決定性検査（Issue #1653・INDEX-11）: `CREATE INDEX ... WHERE <述語>` の述語を
  解析し、非決定を `42P17`、集計を `42803`、ウィンドウを `42P20`、部分クエリ・SRF・組み込み以外の
  関数を `0A000`、`visible()` と構文誤りを `42601` で拒否する（従来は `WHERE` を一律 `0A000`）。
  決定的な述語も後続 Issue（#1654）までは `0A000`（部分索引は作成できない）。公開 API は
  `ValidatedCreateIndex::predicate` の追加。
- `DROP TABLE a, b`（Issue #1639・TABLE-37 (1)）: 従来 `42601` だった複数テーブル指定を受理する。
  文全体を 1 つの write txn で原子的に実行し（不在・種類違い・依存のどれか 1 つでもあれば何も削除しない）、
  同じ文に並べた名前どうしの依存は数えない。`CASCADE`／`RESTRICT` は従来どおり `42601`。公開 API は
  `ValidatedDropTable.table_name: String` の `table_names: Vec<String>` への置き換えと
  `Storage::drop_tables`・`DropTablesReport` の追加。
- `ALTER COLUMN TYPE` の全行書き換え（Issue #1636・TABLE-40 (1)(2)(5)・TASK-278）:
  `USING <式>` 付きの変換と、代入変換（SQL-47）のある組の `USING` 省略変換（BIGINT→INTEGER・
  NUMERIC の位取り変更・数値↔文字列等）を受理する。従来の `0A000`（USING 付き）・`42804`（縮小・異種）
  から変わる。全テナント・全可視性の行を 1 つの write txn で書き換え、1 行でも変換に失敗
  （`22P02`／`22003`／`22001`／`23502` 等）すれば表は不変で、エラー文言に値・テナント・行 id を含めない。
  PK／UNIQUE／FK／CHECK／索引宣言／ビューが参照する列と DEFAULT を持つ列への一般変換は、Issue #1637
  で再構築に置き換えた（下記。従来の受理経路は不変）。`USING <対象列>` は省略と同じ扱い。公開 API は
  `Storage::alter_table_alter_column_type_collated` の引数追加（crate 内部）で、外部公開面の変更なし。
- `ALTER TABLE ... ALTER COLUMN ... TYPE ... USING <式>` と `SET DATA TYPE`（Issue #1635・TABLE-40）:
  従来 `42601` だった構文を受理する。USING は旧スキーマで束縛・型検査し（未定義列 `42703`、
  代入変換不可 `42804`、組み込み以外の関数 `42601`）、通ったものは行の書き換え未実装のため
  `0A000` で拒否する。USING 省略で代入変換の無い組は `42804`。公開 API は
  `ValidatedAlterTableAlterColumnType.using` の追加。
- `ALTER TABLE ... ADD COLUMN IF NOT EXISTS` と複数アクション（Issue #1633・TABLE-36・TABLE-39 (5)）:
  従来 `42601` だった構文を受理する。同名の生存列があれば何もせず成功し、`,` 区切りの列単位アクション
  （ADD／DROP COLUMN・SET／DROP DEFAULT・SET／DROP NOT NULL）は 1 つの write txn で原子的に適用する
  （途中失敗で何も適用しない）。RENAME との混在は `42601`、制約・TYPE 変更との混在は `0A000`。
  公開 API は `ValidatedAlterTableAddColumn.if_not_exists`・`ValidatedAlterTable::Multiple`・
  `AlterTableAction::{AddColumnSkipped, Multiple}` の追加（既存の網羅的 `match` はアームの追加が必要）。
- `ALTER COLUMN DROP NOT NULL`（Issue #1632・TABLE-39 (4)）: 従来 `42601` だった構文を受理する。
  主キーの構成列は `42P16`、FK 参照先側の整合違反は `42830`。公開 enum `ValidatedAlterTable` に
  `AlterColumnDropNotNull`、`AlterTableAction` に同名の variant、`CatalogError`・`SqlSurfaceError` に
  `ColumnInPrimaryKey` を追加した（既存の網羅的 `match` はアームの追加が必要）。
- `ALTER COLUMN SET／DROP DEFAULT`（Issue #1628・TABLE-39）: 従来 `42601` だった構文を受理し、
  INSERT 既定値（`default_expr`）だけを変える（既存行の補完値 `fill_value` は変えない）。公開 enum
  `ValidatedAlterTable` に `AlterColumnSetDefault`・`AlterColumnDropDefault`、`AlterTableAction` に
  同名の variant を追加した（既存の網羅的 `match` はアームの追加が必要）。以後 `ColumnDef` の
  `fill_value` と `default_expr` は ALTER で食い違いうる（食い違うスキーマはカタログ v14 で書く）。
- 列定義の分離（Issue #1627・TABLE-39 の前提）: `engine::catalog::ColumnDef` の公開フィールド
  `default` を `default_expr`（`INSERT` 既定値）へ改名し、読み出し時補完値 `fill_value` を追加する。
  `ColumnDef::with_default` は両方を同じ値にする。カタログは補完値が食い違う列を持つ場合のみ
  新形式 v14 で書く（旧バイナリは v14 を拒否する）。

- `DROP TABLE|INDEX|VIEW|TYPE IF EXISTS`（Issue #1614・TABLE-36）: 従来 `42601` だった構文を受理し、
  対象不在は副作用ゼロの no-op で成功する。公開 API は `ValidatedDropTable.if_exists` の追加と
  `Drop{Table,View,Index,Type}Outcome::skipped()` の追加（構造体リテラルでの構築は不可に）。
- `CREATE TABLE`／名前付き `CREATE INDEX` の `IF NOT EXISTS`（Issue #1613・TABLE-36）: 従来 `42601` だった
  句を受理し、同名の表・ビュー・索引があれば何もせず成功する。公開構造体 `ValidatedCreateTable` に
  公開フィールド `if_not_exists` を追加した（構造体リテラルで作る外部コードは追従が必要）。
  `CREATE VIEW`／`CREATE TYPE`／名前なし `CREATE INDEX` の `IF NOT EXISTS` は `42601` のまま。
- 配列型 OID の公告（Issue #1606・TABLE-35）: 配列列と結果型が確定する配列式の `RowDescription` の
  型 OID が `text`（25）から要素型ごとの PostgreSQL 配列型 OID（`int4[]`=1007 など）に変わる。
  `ENUM[]` は 25 のまま。配列のバイナリ形式は従来どおり `0A000`。
- `EXTRACT`／`date_part`／`date_trunc` の INTERVAL 対応と `justify_*`（Issue #1582・TABLE-34）に伴う公開 API の変更:
  公開 enum `engine::sql::udf_call::BuiltinFn` に `IntervalPart`・`IntervalTrunc`・`JustifyHours`・
  `JustifyDays`・`JustifyInterval` を追加した（既存の網羅的 `match` はアームの追加が必要）。
  従来 `42804` だった `date_part(field, interval)` などが受理に変わる。`justify_hours`／
  `justify_days`／`justify_interval` は組み込み関数名として予約され、同名の UDF 定義は `42723` になる。
- 日付時刻と INTERVAL の加減算・乗除（Issue #1581・TABLE-34）に伴う公開 API の変更:
  公開 enum `engine::sql::udf_call::Expr` に `IntervalLiteral(Interval)`、`BoundExpr` に
  `Interval`・`IntervalColumnRef`、`ExprType`／`ExprValue` に `Interval` を追加した
  （既存の網羅的 `match` はアームの追加が必要）。従来 `42804` か「列を式で使えない」
  エラーだった `TIMESTAMP ± INTERVAL`・`DATE ± INTERVAL`・`INTERVAL * n`・
  `TIMESTAMP - TIMESTAMP` などの INTERVAL 算術と、INTERVAL 列の式内参照・型付きリテラル
  `INTERVAL '…'` が受理に変わる。INTERVAL が絡む未対応の演算子の組は `42883` で拒否する。
- `AT TIME ZONE`・TIMESTAMPTZ の変換と問い合わせ（Issue #1576・TABLE-33）に伴う公開 API の変更:
  公開 enum `engine::sql::udf_call::Expr` に `TimestampTzLiteral { micros, session_local }`、
  `BoundExpr` に `TimestampTz`・`TimestampTzColumnRef`、`ExprType`／`ExprValue` に `TimestampTz`、
  `BuiltinFn` に TZ 変換・`DatePartTz`・`DateTruncTz` 系の variant、
  `datetime_fn::DatePartField` に `Timezone`・`TimezoneHour`・`TimezoneMinute`、
  `declarative_filter::TypedLiteral` に `TimestampTz` を追加した（既存の網羅的 `match` は
  アームの追加が必要）。`timezone` を組み込み関数名として予約したため、同名の UDF は
  作れない（`42723`）。TIMESTAMPTZ の述語・集計・二次索引・集合演算は従来の `0A000`／`42883`
  拒否から受理へ変わる。
- セッション TimeZone（Issue #1575・TABLE-33）に伴う公開 API の変更: 公開 enum
  `engine::sql::allowlist::Statement` に `SetTimeZone { value: TimeZoneSetting }`・`ShowTimeZone`、
  公開 enum `engine::sql::SqlOutcome` に `SetTimeZone`・`Show(QueryResult)` を追加した
  （既存の網羅的 `match` はアームの追加が必要）。`engine::datetime::SessionTimeZone` は表示値を
  持つ構造体になり、`SessionState::time_zone`・`SessionTimeZone::parse_setting` を追加した。
  pg wire の起動時 ParameterStatus に `TimeZone`（既定 `UTC`）が増え、StartupMessage の
  `TimeZone` を受理する（不正値は認証後に FATAL `22023`）。
- crate 名を `fandhe-vector-db-engine` / `fandhe-vector-db-wire-server` から
  `fandhe-db-engine` / `fandhe-db-wire-server` へ変更した（プロジェクト名を
  vector-db から fandhe-db へ改めたため）。0.2.0 は新しい crate 名での初公開版となる。
  旧 crate 名の 0.1.0 は crates.io に残すが、以後は更新しない。移行は `Cargo.toml` の
  依存名を新しい crate 名へ置き換える（lib 名 `engine` / `wire_server` は不変のため
  `use` 文の変更は不要）。
- バッチ上限の環境変数を `VECTOR_DB_BATCH_MAX_FILES` / `VECTOR_DB_BATCH_MAX_TOTAL_BYTES` /
  `VECTOR_DB_BATCH_MAX_CHUNKS` から `FANDHE_DB_BATCH_MAX_FILES` /
  `FANDHE_DB_BATCH_MAX_TOTAL_BYTES` / `FANDHE_DB_BATCH_MAX_CHUNKS` へ改名した。旧名は
  読まれず（設定しても既定の上限が適用される）、設定されていれば起動時に stderr へ
  警告が出る。移行は環境変数名を新名へ置き換える。
- `engine::sql::allowlist::ValidatedInsert` の公開フィールド
  `pub values: Vec<InsertLiteral>` を `pub rows: Vec<Vec<InsertLiteral>>` へ
  変更した。単一行 INSERT は `rows.len() == 1` として同じ内容を保持するため、
  移行は `stmt.values` を `stmt.rows[0]`（単一行前提のコードの場合）へ
  読み替えるか、複数行を扱う場合は `rows` を反復する形へ書き換える。
- 書き込み文の現在時刻関数（Issue #2188・SQL-37）に伴う公開 API の変更: 公開 enum
  `engine::sql::allowlist::InsertLiteral` に `CurrentTime(TimeDefault)`、公開 enum
  `engine::catalog::TimeDefault` に `StatementTimestamp`・`ClockTimestamp`・`LocalTime(Option<u8>)`
  を追加した（網羅 `match` は更新が必要）。`engine::sql::parser::BoundInsert::volatile_default_columns`
  の型を `Vec<usize>` から `Vec<VolatileColumn>`（新しい公開 enum）へ変更した。移行は
  `VolatileColumn::Default(i)` を従来の位置 `i` として読み替える。
- `operation_id` 台帳に値フォーマット v3（ハッシュ＋評価に用いたトランザクション開始時刻）を追加した。
  時刻関数を評価した書き込みだけが v3 を書く。v3 を書いた DB を旧バイナリで開くと、該当キーの再送照合が
  `XX000`（fail-closed）になる（ダウングレード不可の既知の制約。移行処理は無い）。
- `engine::sql::parser::BoundInsertForm` に新しい variant `RowBatch(Vec<BoundInsert>)`
  を追加した。この enum を網羅的に `match` していた利用側コードは、新 variant
  への対応を追加しないとコンパイルできない。
- いずれも SQL 表層の複数行 `VALUES (...), (...)` 構文サポート（ビヘイビア ID:
  SQL-16、TASK-190）のための変更であり、単一行 `INSERT` の外部観測可能な挙動
  （wire プロトコル応答・`wire_code`）は不変。
