# 権限モデルの現状と検査経路一覧

- ステータス: 記録（現行実装の一覧。記録時点の origin/main `eed0319f`）
- 対応 Issue: #1973（親 #1970・Phase 6 #1929）。`execute_parsed_in_*` の現状の挙動の記録は #4273
- ビヘイビア ID ポインタ: RLS-12・SQL-40（`docs/spec/04-behavior/`。契約本文は spec を正とし、本書へは転記しない）。
  DDL 権限に関する SQL-23、`wire_code` の WIRE-2 も同様にポインタのみ
- 関連コード: `crates/engine/src/sql/ddl.rs`（`require_ddl_permission`）・`crates/engine/src/core.rs`
  （`execute_parsed_statement`・`execute_in_active_txn`・`execute_validated_with_dict`）・
  `crates/wire-server/src/{auth.rs,ddl_permission_opt.rs,handshake.rs,http/}`
- 関連 doc: [sql-create-table.md](sql-create-table.md)・[drop-table.md](drop-table.md)・
  [create-view.md](create-view.md)・[index-ddl-declaration.md](index-ddl-declaration.md)・
  [udf-catalog.md](udf-catalog.md)・[schema-tenant-namespace.md](schema-tenant-namespace.md)・
  [temp-table.md](temp-table.md)・[trigger-catalog.md](trigger-catalog.md)・
  [nosql-ddl-mapping.md](nosql-ddl-mapping.md)・
  [rls-generalized-read-paths.md](rls-generalized-read-paths.md)・
  [explicit-transaction.md](explicit-transaction.md)

## 目的と範囲

判定点がコードコメントと個別の設計文書に分散しているため、**現行実装の**権限検査を 1 か所へ固める。
Phase 6 の共通ゲートへ移行する前に結線漏れと README の再陳腐化を防ぐことが目的で、
ロール・GRANT・共通ゲートは未実装のため「移行先」（後述）として担当 Issue のポインタのみ示し、挙動は記述しない。
ロール・権限モデルの ADR は #1960（PR #2828 で提案中）が扱う。

## 権限モデルの現状（2 軸）

| 軸 | 内容 | 主な実装 |
| -- | ---- | -------- |
| 1. テナント境界（RLS 相当） | `--users`（`username:tenant_id:phc`）の照合結果からサーバー側でテナントを導出し `PolicyContext` に載せる。DML・検索の可視性はこの軸で決まる。`PolicyContext` は認証主体（ロール）を持たない | `engine::policy`・`engine::tenant` |
| 2. DDL 実行権限 | `--ddl-allowed-users` で列挙した username の接続だけが DDL を実行できる。判定点は `sql::privilege_gate::check` ただ 1 つ（`sql::ddl::require_ddl_permission` はそのファサード。カタログ照会なし・既定拒否 `42501`）。SQL 文から権限ビットを変える経路は無い | 下表「権限ビットの注入点」 |

ロールと権限のカタログ（#1961）と `GRANT`／`REVOKE` の SQL 文（#1965）は実装済みだが、現在ロールを束縛する認証層（#1971）と
権限検査ゲートは DDL（#1966）・読み取り系の文（#1967）・書き込み系の文（#1968）・COPY と HTTP の bound 書き込み入口（#1969）まで実装済み。wire の全セッションは現在ロールが未束縛で、
`GRANT`／`REVOKE` は対象・ロールの有無を問わず `42501` になる（後述）。所有者の概念は #2236 で追加済み（`object_owners`。運用者権限の所有者相当に加算）。
DDL 権限は全テナント共有のカタログを変更する操作の運用者権限であり、軸 1 とは独立に評価される。

Issue #2238 以降、オブジェクト権限の「所有者相当」は運用者権限に加えて、ブートストラップで作られた初期ロールの全権限
（`SessionState::owner_equivalent`。現在ロール＝セッションのロールのときだけ）で成立する。判定点は増やさず、DDL の可否は従来どおり運用者権限だけで決まる。
運用者権限も、`SET ROLE` で別のロールへ切り替えている間は外れる（`SessionState::operator_privilege_active`。Issue #4676。
[role-privilege-model.md](role-privilege-model.md)「`SET ROLE` の間の運用者権限」）。
HTTP の `SessionPrincipal::session_state()` も同名ロールがあれば現在ロールを束縛する（ADR §19）。

## 権限ビットの注入点（本番コード）

権限ビットは認証成功後に 1 回だけ `SessionState::allow_ddl()`（`crates/engine/src/sql/mode.rs`）で立てる。

| 経路 | 注入点 |
| ---- | ------ |
| SQL（pg wire） | `crates/wire-server/src/handshake.rs`: 認証成功後に `UserStore::is_ddl_allowed(&username)` が真なら `session.allow_ddl()` |
| HTTP（NoSQL） | `http/session/issue.rs` がセッション発行時に `is_ddl_allowed` を確定 → `http/session/store.rs` が保持 → `http/query/ddl.rs` が `principal.ddl_allowed()` が真のときだけ `allow_ddl()` |

`extended_query.rs` の `allow_ddl()` は `#[cfg(test)]` 内でありテスト専用。engine の `examples/` と `*_tests.rs` も本番経路ではない。
起動引数 `--ddl-allowed-users` は `ddl_permission_opt.rs` で検証し（未知ユーザー・空要素・重複・フラグ重複は起動エラー）、
`auth.rs` の `UserStore::with_ddl_allowed_users` へ渡る。

## 検査経路一覧

SQL 表層のディスパッチは `EngineCore::execute_parsed_statement`（自動コミット）と
`execute_in_active_txn`（明示トランザクション内）。DDL ゲートは「構文検証 → 権限 `42501` → カタログ判定」の順で、
権限ゲートは常にカタログ照会・実行本体より前に置く。

### ゲートあり（自動コミット）

| 文種 | `ParsedSql` variant | 判定点 | 備考 |
| ---- | ------------------- | ------ | ---- |
| `DROP TABLE`（永続表） | `DropTable` | `core.rs` の腕 | 一時表のみの指定は下記「対象外」。一時表と永続表の混在は `0A000` |
| `CREATE TABLE` | `CreateTable` | `core.rs` の腕 | |
| `CREATE TABLE AS` | `CreateTableAs` | `core.rs` の腕 | |
| `ALTER TABLE` | `AlterTable` | `core.rs` の腕 | |
| `CREATE VIEW` | `CreateView` | `core.rs` の腕 | |
| `CREATE MATERIALIZED VIEW` | `CreateMaterializedView` | `core.rs` の腕 | |
| `REFRESH MATERIALIZED VIEW` | `RefreshMaterializedView` | `core.rs` の腕と `core/matview_subject.rs`（write txn の中） | 腕は未束縛・DDL 権限なしだけを `42501` で落とす。所有者の記録がある matview は所有者・`MAINTAIN`・初期ロール、無ければ DDL 権限（Issue #4665。[role-privilege-model.md](role-privilege-model.md)「matview の REFRESH」） |
| `DROP VIEW` | `DropView` | `core.rs` の腕 | |
| `DROP MATERIALIZED VIEW` | `DropMaterializedView` | `core.rs` の腕 | |
| `CREATE INDEX` | `CreateIndex` | `core.rs` の腕 | 下記「`CREATE INDEX` の特例」 |
| `DROP INDEX` | `DropIndex` | `core.rs` の腕 | |
| `CREATE TYPE ... AS ENUM` | `CreateType` | `core.rs` の腕 | |
| `DROP TYPE` | `DropType` | `core.rs` の腕 | |
| `CREATE SEQUENCE` | `CreateSequence` | `core.rs` の腕 | |
| `DROP SEQUENCE` | `DropSequence` | `core.rs` の腕 | |
| `ALTER SEQUENCE` | `AlterSequence` | `core.rs` の腕 | |
| `CREATE TRIGGER` | `CreateTrigger` | `core.rs` の腕 | |
| `DROP TRIGGER` | `DropTrigger` | `core.rs` の腕 | |
| `CREATE POLICY` | `CreatePolicy` | `core.rs` の腕 | 表の所有者の判定はロール機構が入るまでこのゲートで代替（RLS-13・Issue #2274） |
| `ALTER POLICY` | `AlterPolicy` | `core.rs` の腕 | |
| `DROP POLICY` | `DropPolicy` | `core.rs` の腕 | `IF EXISTS` でも `42501` |
| `CREATE SCHEMA` | `CreateSchema` | `core.rs` の腕 | |
| `GRANT`／`REVOKE` | `GrantRevoke` | `core.rs` の腕（`sql::grant_ddl::require_grant_principal`） | DDL 権限ではなく現在ロールの束縛を判定する（未束縛は `42501`。カタログ照会・名前解決より前）。DDL 権限ゲートを通過した主体は所有者の機構（#2236）までの代替として所有者相当に扱う（SQL-40・Issue #1965。[role-privilege-model.md](role-privilege-model.md) §8）。構文エラー `42601`・範囲外の形 `0A000`・不正な付与 `0LP01` は状態に依存しないため判定点より前（構文段）に返る。`search_path` の参照ゲートは現在ロール未束縛のセッションでは飛ばす（`42501` を先にする） |
| `DROP SCHEMA` | `DropSchema` | `core.rs` の腕 | 運用者権限またはテナント内の所有者（書き込み txn 内で検査。未束縛は照会より前に `42501`。Issue #2236） |
| `ALTER SCHEMA` | `AlterSchema` | `core.rs` の腕 | `RENAME TO` は運用者権限または所有者（Issue #2236）。`OWNER TO` は下の `ALTER ... OWNER TO` |
| `ALTER {TABLE\|VIEW\|MATERIALIZED VIEW\|SCHEMA} ... OWNER TO` | `AlterOwner` | `core.rs` の腕（`sql::owner_ddl`） | 現在ロールの束縛（未束縛は `42501`）→ 運用者権限または所有者（新所有者へ SET 可能であること等）を書き込み txn 内で判定。明示 Tx 内は `0A000`（Issue #2236。[role-privilege-model.md](role-privilege-model.md) §14） |
| `CREATE [OR REPLACE] FUNCTION` | `Statement::CreateFunction` | `core.rs` の `execute_validated_with_dict` 内の腕 | |
| `DROP FUNCTION` | `DropFunction` | **実行本体** `sql::udf_ddl::execute_drop_function` の先頭 | `core.rs` の腕ではゲートを呼ばない非対称（下記） |

### 明示トランザクション内（`execute_in_active_txn`）

- `CREATE FUNCTION`・`DROP FUNCTION`・`CREATE POLICY`・`ALTER POLICY`・`DROP POLICY` の腕だけが
  `require_ddl_permission` → `0A000`（Tx 内では非対応）の順で評価する。
  権限の無いセッションは `42501`、有るセッションは `0A000`
- `GRANT`／`REVOKE`（Issue #1965）の腕は `require_grant_principal`（現在ロールの束縛。未束縛は `42501`）→ `0A000`
  の順で評価する（ACL の書き込みは独立した write txn で commit され ROLLBACK で取り消せないため）
- その他の DDL は末尾の包括腕で `0A000`（`transaction_feature_not_supported`）となり、権限ゲートは通らない。
  権限の有無に関わらず同じ拒否のため存在情報は出ない。Tx 内で DDL を受理する変更を入れる場合は、
  各 DDL の腕でゲートを先に呼ぶこと（チェックリスト参照）

### 個別の特例

- **`DropFunction` の非対称**: 自動コミットの腕は `execute_drop_function` 内部でゲートを呼び、`core.rs` の腕では呼ばない。
  明示 Tx 内の腕は `core.rs` で呼ぶ。いずれもカタログ・レジストリに触れる前に評価され `IF EXISTS` でも `42501`
- **`CREATE INDEX` の特例**: 組み込み以外の関数を含む索引式（`pending_user_function`）は、権限の無いセッションには
  カタログを引かず従来の `0A000` を返し、権限があればゲート後に自テナントの UDF カタログで判定する（`sql::index_udf`）

### 読み取り系の文（SELECT 権限。#1967）

現在ロールが束縛済みのセッションにだけ適用する（未束縛のセッションはトークン走査も ACL の照会もしない。運用者・初期ロールは、
参照する表・ビュー自身の ACL を引かず、ビューの本文だけを判定する）。
判定は `privilege_gate::check`（`PrivilegeTarget::Relation`）、収集と ACL 照会は `sql/privilege_gate/read.rs`。

| 経路 | 検査する時点 | 実装 |
| ---- | ------------ | ---- |
| 簡易クエリ（`execute_sql_in_session`・`execute_sql_in_txn`）・PL/pgSQL の埋め込み SQL | 名前解決の後、実行より前。解析が失敗した文も、元の誤りを返す前に判定する（「拡張クエリの Parse の権限の順番（Issue #4532）」の「簡易クエリと `COPY`」） | `core.rs` の `parse_tokens_gated` |
| `DECLARE` | DECLARE の時点（FETCH／CLOSE は再検査しない。[sql-cursor.md](sql-cursor.md) §1） | 同上（`ParsedSql::Cursor`） |
| 持ち越したカーソル（`WITH HOLD`）の再検査（未結線。#3340 が `FETCH`／`MOVE`／Describe へ繋ぐ） | 操作ごとに、入口で開いた 1 つの読み取り源で、定義・切替先ロール・権限・可視性を順に照合する（[sql-cursor-with-hold.md](sql-cursor-with-hold.md) D4） | `sql/cursor_recheck.rs`（権限の段は `read.rs` の `recheck_recorded_in_txn` から `evaluate_in_txn` へ渡す。Issue #3573） |
| `EXPLAIN` | 計画を作る前に、対象の文と同じ検査 | 同上（`Statement::Explain`） |
| 行ロック句つき SELECT | SELECT に加えて UPDATE | 同上（`ParsedSql::LockingSelect`） |
| 拡張クエリ Parse・Bind・Describe | Parse と Describe で拒否し、Bind は束縛済みのセッションで毎回再検査する。失敗した Parse の扱いは「拡張クエリの Parse の権限の順番（Issue #4532）」 | `core/temp_route.rs` の `require_prepared_read_privileges`、wire の `needs_session_revalidation`・Bind の再検証条件 |
| HTTP の bound 読み取り API | 入口で、束縛・計画・読み取りより前 | `EngineCore::require_table_select_privilege` |
| ビュー・matview | 利用者にはそれ自身の SELECT だけ。ビューの本文の表は、ビューの所有者の権限で判定する（下の「ビューの本文の権限」） | `sql/privilege_gate/view_body.rs` |

### 実行する構文木から集める対象

読み取りの検査の対象は、次の 3 つの和にする。1 つでも `SELECT` が足りなければ `42501` を返す。

| 出どころ | 集めるもの |
| -------- | ---------- |
| 文の構文解析 | 解決した表・ビューの名前（ビューの本文の中は含めない） |
| 後で解析する本体 | 部分クエリ・カーソルの問い合わせ・書き込み文の中の問い合わせを、実行と同じ構文解析に通して解決した名前（`sql/privilege_gate/deferred.rs` の `deferred_relation_names`） |
| 字句の走査 | `FROM`・`JOIN` などの後の名前（`sql/relation_name.rs`） |

部分クエリの本体は字句列のまま運ばれ、実行の段で `sql/subquery.rs` が解析する。解析の口は `DeferredBodies::parse` だけで、
表の有無を引く `TableLookup` を実装しない。検査を通らずに本体を解析する呼び出しは、コンパイルエラーになる。

**入口と実行の段の分担**

| 段 | 保証すること |
| -- | ------------ |
| 入口のゲート | 表と列の両方。対象が 1 つの表なら名指しした列、2 つ以上なら全列を要求する（下の「列単位の判定」） |
| 実行の段（`DeferredBodies`） | 本体が直接読む表の `SELECT`。列は本体の字句列から上位近似で求め、入口より厳しくしない。入口とは独立に確かめる。列の要求を決める場所ではない |

実行の段の判定は、文と同じ読み取り源の ACL を使う。判定済みの本体を覚え、同じ本体を外側の行ごとに判定し直さない。

収集の範囲は、括弧で囲まれた問い合わせと、`SELECT`・`WITH` 以外で始まる文の最上位の問い合わせで、名前解決済みの字句列から
取り出して解析する。`WITH` の名前は、その位置から見えるものだけを除く。数える入れ子は 32 段まで（構文解析が受け付ける深さより大きい）。
`COPY` の問い合わせ・拡張クエリの `SELECT`・マテリアライズドビューの本文は、部分クエリを含む形を受け付けない（`42601`）。

**誰の権限で読むか**は `ReadRights` を引数で渡す。スレッドや大域の状態には置かないので、エラーや早期の戻りの後に残らない。

| 値 | 使う所 |
| -- | ------ |
| `Caller` | 利用者の文。関数・トリガー・`DO` の本体も、呼び出した人の権限で判定する（`SECURITY DEFINER` は拒否） |
| `StoredDefinition` | ビューの本文（ビュー自身の `SELECT` と、本文の表への所有者の `SELECT` は判定済み）と、マテリアライズドビューの更新（所有者の `SELECT` は判定済み） |
| `SessionOwned` | 一時表だけを持つコアでの実行 |

束縛ロールがあるのにテナントが決まらない場合は `42501` で拒否する。ロールの束縛が無いセッションは、従来どおり ACL を照会しない
（「主体（`SessionState`）を持たない Rust API」の節）。

入口で本体を解析できないとき（構文・名前・型の誤り）は、そこでは拒否せず、実行の段が本来のエラーを返す。
収集のための解析は、文そのものの解析が残す印（DDL 済みの Tx でビューを展開した印・タイムゾーンを読んだ印）を変えない。

表の名前の `search_path` による解決と、上の字句の走査は、同じ位置判定（`relation_positions`）を使う。未修飾の名前は
`search_path` の順に解決する（PostgreSQL 17.11 と同じ）。

**比較演算子 `IS [NOT] DISTINCT FROM` の見分け方**: 字句解析は引用の有無を残さないので、`FROM` 句より前の選択リストで `IS` の左が
次のどれかのときは、比較とも、別名の後の `FROM` とも読める。このときは表参照の `FROM` として扱い、検査と解決の対象を増やす側に倒す。

- `SELECT` の直後の `ALL`・`DISTINCT`、`DISTINCT ON (...)`、`SIMILAR` の直後の `TO`、`COLLATE`・`ILIKE`・`LIKE`・`NOT`・`OR`

`FROM` 句が確定した後、`WHERE`・`ORDER BY`・`LIMIT` の後、括弧の中の式は、比較としか読まない。

- 試験で並べた形（文の種類 28 × 簡易・拡張の 2 経路 × 選択リスト・`CASE`・`FILTER`・`JOIN`・`WHERE`）では、受け付ける文の応答は
  普通の名前の列と同じで、選択リストの中の比較はどれも受け付けない（`comparisons_do_not_name_relations`）
- 語は、PostgreSQL 17.11 のキーワード 491 語を 30 通りの前置きに入れ、直後に列と `AS` の無い別名が続いて `FROM` へ至る文を
  書けるものを数え上げて選んだ。`WHEN`・`THEN`・`IN`・`ON` などの予約語にはそういう文が無いので、入れない。語ごとの理由は
  `sql/relation_name.rs` の単体テストの表にある
- `ESCAPE`・`OVER`・`ZONE` と `OPERATOR(...)` も同じ形の文を書けるが、引用なしの列名や括弧で囲んだ式との比較と区別できないので、
  入れない。いまは `AS` の無い別名を受け付けない（`42601`）ため、どれも実行まで届かない。この前提は試験で固定した。
  `AS` の無い別名を受け付けるときは、先にこの判定を見直す

**負荷**: 収集は範囲ごとに解析し直すので、手間は「字句の数 × 問い合わせの入れ子」に比例する。文の字句は 20,000 個
（`lexer::MAX_TOKEN_COUNT`）、数える入れ子は 32 段が上限なので、全体も有界になる。内側の本体を 1 回の解析で済ませる変更は、
外側の解析が内側の字句を必要とする形（派生表・`WITH`・相関する列）で表を集め損ねるおそれがあるため、行わない。

字句の数が上限に近い 56 KB の文で測った（試験用のプロファイル・15 回の中央値・ミリ秒。どれも拒否される文）。

| 部分クエリの入れ子 | 権限の無い表: PR #4695 の前 | 同: 後 | 権限のある表: 前 | 同: 後 |
| ------------------ | --------------------------- | ------ | ---------------- | ------ |
| 1 段 | 6.4 | 6.3 | 6.8 | 7.1 |
| 4 段 | 6.5 | 9.2 | 14.5 | 19.1 |
| 32 段 | 6.1 | 35.6 | 14.6 | 43.7 |
| `DELETE` の条件の中で 32 段 | 4.9 | 33.9 | 11.6 | 45.0 |

長い文字列定数を含む文（字句の数は同じで、1 MiB の `lexer::MAX_INPUT_LEN` に近いもの）は測っていない。

**PostgreSQL 17.11 との差**

| 形 | 本実装 | PostgreSQL | 理由 |
| -- | ------ | ---------- | ---- |
| 列単位の付与だけのロールで、部分クエリや文の別名が、許可の無い列と同じ名前 | `42501` | 受け付ける | 読む列を字句の名前から求める上位近似のため（別名を変えれば通る） |
| 列単位の付与だけのロールで、部分クエリの中と外で違う表を読む | `42501` | 受け付ける | 2 つ以上の表を読む文は、どの列がどの表のものかを字句から決めず、全列を要求するため |

どちらも拒否する側の差で、読める範囲は広がらない。

根拠テスト: `crates/engine/tests/table_rls/sql40_read_target_collection.rs`（文 × 経路・上の差の表・`AS` の無い別名）・
`crates/engine/tests/table_rls/sql40_read_target_resolution.rs`（`search_path` の順と、読んだ表）・
`crates/engine/src/core/deferred_privilege_tests.rs`（入口のゲートを通らない実行）・
`crates/wire-server/tests/wire_sql/wire_read_target_collection.rs`・
`crates/wire-server/tests/http_nosql/rls12_nosql_read_targets.rs`。

#### 直した問題（PR #4695）

PR #4695 より前は、上の表の「後で解析する本体」を集めず、部分クエリなどの中の表は字句の走査だけで見つけていた。走査の
位置判定に誤りがあり、文の書き方によっては読む表を見落とした。

| 項目 | 内容 |
| ---- | ---- |
| 起きたこと | `SELECT` 権限の無いロールが、部分クエリ・カーソル・`UPDATE`／`DELETE` の条件・関数や `DO` の本体などを通して、表の行を読めた。未修飾の名前が `search_path` の順に解決されず、別の SCHEMA の同じ名前の表を読むこともあった |
| 範囲 | 同じテナントの表だけ。テナントの境界と行ポリシー（RLS）は、実行の段で別に適用していて、効いていた |
| 影響する版 | crates.io で公開した 0.2.0 のクレートには含まれない（ロールの権限の検査と `search_path` の解決が入る前の版）。影響するのは、2026-11-02（#2864）から PR #4695 までの main のビルド。名前の解決の誤りは 2026-10-21（#2588）から |
| 直した版 | PR #4695 を含む main。次に公開する版に入る |
| 確かめ方 | `statements_check_tables_with_quoted_names`・`row_policies_apply_to_the_tables_inside_subqueries`（`sql40_read_target_collection.rs`）、`sql40_read_target_resolution.rs` |

0.2.0 に含まれないことは、crates.io の 2 つのクレート（コミット `dc888f6ea` から作成）の中身で確かめた。リポジトリに版のタグは無い。

2026-11-02（名前の解決の誤りは 2026-10-21）から PR #4695 までの main を自分でビルドし、ロールごとに `SELECT` を分けて運用している
場合は、直した版へ更新する。データや権限の設定の移行は要らない。

### COPY（INSERT／SELECT 権限。#1969）

現在ロールが束縛済みのセッションにだけ適用する。判定は `privilege_gate::check`、COPY の要求の組み立ては
`sql/privilege_gate/copy.rs`（`require_copy_privileges`）。`COPY ... FROM STDIN` は対象表の INSERT、
`COPY ... TO STDOUT` は読む relation の SELECT を要求する。

| 経路 | 検査する時点 | 実装 |
| ---- | ------------ | ---- |
| 簡易クエリ（`begin_copy`） | 構文検証・名前解決の後、CopyInResponse・走査より前 | `core.rs` の `begin_copy_unscrubbed` |
| 明示 Tx（`begin_copy_in_txn`） | 同上。読み取り専用 Tx の `25006`・文数登録・走査より前（権限 `42501` が先） | `core.rs` の `begin_copy_active_inner` |
| 拡張クエリ Parse・Bind・Describe | Parse と Describe で拒否する（列の型情報を返さない）。Execute は上の `begin_copy*` | `core/temp_route.rs` の `require_prepared_read_privileges` |
| CopyDone 後の commit | 占有の前に、最新の確定状態で SCHEMA の `USAGE` と `INSERT` を判定し（データの受信中の `REVOKE` を検出）、占有を取った直後にもう一度判定する。占有をすでに持つ明示 Tx では write txn から ACL を読む | `core.rs` の `copy_commit_requirement`・`acquire_copy_writer`・`commit_copy_in_with_target`（`CopyInBatch.privilege_recheck`） |
| 一時表の COPY | 対象外（セッションの所有物）。`begin_copy_temp` が先に分岐する | `core/temp_route.rs` |

占有を待つ間の `REVOKE` は、単発の DML と同じ仕組み（下の「占有の後の再判定」）で見る。判定と書き込みの間に窓は残らない。
`COPY FROM` の確定は 1 文につき 1 回で、途中で分けて commit しない。論理ダンプの復元（`restore_copy`）だけは 1 つの `COPY` を
複数のバッチに分けるが、バッチごとに `begin_copy` から始めるので、どのバッチも開始・占有の前後の判定をすべて通る。

### HTTP（NoSQL）表層の bound 書き込み入口（#1969）

HTTP の各 op ハンドラは `SessionPrincipal::session_state()`（`http/session/middleware.rs`）で `SessionState` を作り、
engine の bound API へ渡す。`SessionState::default()` を `http/query/` の本番コードで直接組み立てない。
認証済みユーザーに対応するカタログのロールがあれば、この関数がロールを束縛する（Issue #2238）。無ければ未束縛のまま。

| op・入口 | 必要ビット（SQL 表層の同等の文と同じ関数が決める） | 検査点 |
| -------- | -------------------------------------------------- | ------ |
| `insert`（`execute_bound_insert_in_session`） | INSERT | 名前解決・束縛の後、書き込みより前 |
| 単一行 `update`（`execute_bound_update_in_session`） | UPDATE + SELECT | 同上 |
| 単一行 `delete`（`execute_bound_delete_in_session`・`execute_bound_delete_checked_in_session`） | DELETE + SELECT | 同上（前者は束縛済みの主体のときだけ存在確認 `42P01` を先に行う） |
| `returning` 付きの各入口（`execute_bound_{insert,update,delete_checked,predicate_update,predicate_delete}_returning_in_session`。NOSQL-22・Issue #2091） | 件数版のビットに SELECT を加える（`insert` は INSERT + SELECT。述語形は `partitioned_*_bits` が `returning` で SELECT を足す。単一行 `update`／`delete` はもともと SELECT を含む） | 名前解決・束縛（`bind_returning` を含む）の後、書き込みより前 |
| 述語形 `update`／`delete`（`execute_bound_predicate_*_in_session`） | `write::partitioned_update_bits`／`partitioned_delete_bits` | 束縛・形検査の後、書き込みより前 |
| 分割実行（`execute_bound_partitioned_*_in_session`） | 同上 | 入口と、各チャンクの write txn 内の再判定（`RelationPrivilegeRecheck`） |
| `scan`・`search`・`aggregate`・`explain` | SELECT（#1967） | 入口 |
| `create_table` 等の DDL op | DDL 権限（`ddl_allowed`） | `execute_parsed_in_session` |
| `show_partitioned_dml`・`cancel_partitioned_dml` | 対象外 | ジョブ表だけに触れる（ロール単位のジョブ所有はスコープ外） |

テスト: 要る権限の組は `http_nosql/sql40_http_write_privileges.rs`。

分割実行以外の入口は、占有を取った直後にも同じ要求を判定し直す（下の「占有の後の再判定」節。Issue #4675）。

### 主体（`SessionState`）を持たない Rust API

次の engine の公開 API は主体を取らないため権限を検査しない。`crates/wire-server/src` からは呼ばれない
（テスト用の `parse_sql`・`execute_*_sql` を除く。再検証手順の grep で確認する）。組み込み利用者が直接呼ぶ入口であり、
SQL 表層・HTTP 表層の主体付き入口だけがゲートを通る。

| API | 備考 |
| --- | ---- |
| `insert_row`・`update_row`・`delete_row` | 行単位の生 API |
| `execute_insert_sql`・`execute_update_sql`・`execute_delete_sql`・`execute_truncate_sql` | セッションなしの SQL 入口 |
| `parse_sql` + `execute_parsed_*`（セッションなし） | 同上 |
| 主体なしの parse・bind（`parse_sql`／`parse_sql_prepared` + `bind_prepared`）の結果を、束縛済みの `SessionState` とともに `execute_parsed_in_session`／`execute_parsed_in_txn(_expecting)`／`execute_prepared_in_txn(_expecting)` へ渡す形 | 現状は表・列の ACL を検査しない（観測記録で契約ではない。将来変わりうる。効くのは次節の実行段の検査だけ。Issue #4273）。`execute_prepared_in_txn(_expecting)` だけは、文が占有を取る・持つときに判定する（Issue #4675） |
| `commit_copy_in`・`commit_copy_in_txn` | バッチが `privilege_recheck` を運ぶため、COPY を `begin_copy*` で開始した主体の権限は commit で再判定される |

### 実行入口（`execute_parsed_in_*`）の責務（Issue #4273）

束縛済みロールの `SessionState` を渡しても、`parse_sql_prepared` → `bind_prepared` → `execute_parsed_in_session`／
`execute_parsed_in_txn(_expecting)`／`execute_prepared_in_txn(_expecting)` の流れでは、単発の SELECT・INSERT・UPDATE・DELETE の
表・列の ACL は検査されない（同じ文を `execute_sql_in_session` へ渡すと `42501`）。現状の実装ではこの入口は ACL を再検査しない（観測の記録であり契約ではない。将来の SQL-40 との整合で変わりうるため、再検査しないことを当てにしない。利用者は検査つきの入口を使う）。
例外は `execute_prepared_in_txn(_expecting)` で、文が占有を取る・持つときは、渡した主体のロールで判定し直す
（「占有の後の再判定」。Issue #4675）。占有を取らない読み取りは判定しない。
検査は主体を受ける parse・bind の入口（`parse_sql_prepared_with_declared_in_session`・`bind_prepared_in_session`・
`bind_prepared_in_txn`・`bind_refreshed_in_txn`）が担う。

現状の実装の事情: 検査済みでない `ParsedSql` は拒否していない。背景は次のとおり。

1. 検査済みと未検査の結果は同じ型 `ParsedSql` で、出自を区別できない。`ParsedSql` は公開 enum でクレート外でも組み立てられ、
   刻印を載せるには不透明型の導入（公開 API の破壊的変更）が要る
2. 主体だけで一律に拒否すると、検査済みの正規の流れ（`bind_prepared_in_session` → `execute_parsed_in_session`。
   `rls12_column_privilege_paths`・`rls12_privilege_existence_oracle` の行列が使う）も壊れる
3. 実行段の再検査は入口の検査と同値にならない。読み取り・書き込みゲートはトークン列を入力にする（列単位の要求を含む）ため、
   `ParsedSql` からは全列近似しかできず、列単位の付与で通るロールが誤って `42501` になる。第 2 の判定器を作る方針にも反する
4. 「主体を持たない Rust API」の既存の記録の延長（主体なしの parse・bind の結果を主体付きの実行入口へ渡す組み合わせを明示した）
5. 本番経路は変わらない。wire の拡張クエリは束縛ロールなら Bind のたびに `bind_refreshed_in_txn` で再検査し、
   HTTP 表層は `validate_*_tokens` で構築した DDL の `ParsedSql` だけを、主体付きの parse・bind を経ずに
   `execute_parsed_in_session`（`http/query/ddl.rs`）へ渡す。権限が保たれるのは、渡すのが DDL variant のみで、
   実行段の DDL 権限ゲートが判定するため

SSOT との関係: SQL-40 との整合は spec 側の課題として別途追跡する（ポインタのみ。本書は挙動を固定しない）。

実行段で効く検査と、parse・bind の段だけにある検査の分担:

| 段 | 検査 |
| -- | ---- |
| 実行段（未検査の `ParsedSql` でも効く） | DDL 権限ゲート（`core.rs` の各腕）、GRANT／REVOKE の束縛判定、TRUNCATE（CASCADE の閉包が write txn 内で決まるため）、分割実行 DML（チャンクごとに別 txn で長時間に及び、途中の REVOKE を反映するため）、COPY の commit 時の再判定、SEQUENCE の ACL（`nextval` 等）、テナント境界・RLS |
| parse・bind の段だけ | 表・列の SELECT／INSERT／UPDATE／DELETE（行ロック句・EXPLAIN・DECLARE を含む）、SCHEMA 修飾の USAGE |

TRUNCATE・分割実行の再判定は TOCTOU と閉包のための多重防御であり、入口の検査の代わりに当てにしない。

観測した挙動（根拠テスト `crates/engine/tests/table_rls/rls12_unchecked_parsed_execute.rs`。ACL の成否は固定しない。テストが固定するのはテナント境界・TRUNCATE などの実行段の拒否・検査つき入口の拒否だけ）:

| 流れ（付与の無い束縛ロール） | テストでの扱い |
| ---------------------------- | -------------- |
| 主体なしの parse・bind → `execute_parsed_in_session`／`execute_parsed_in_txn` の単発 SELECT・INSERT・UPDATE・DELETE | 観測上は成功しうる（非契約）。成否は固定しない。他テナントの行は読めず変わらないことだけを固定 |
| 同じ流れの TRUNCATE・分割実行 UPDATE・`nextval` | `42501`（固定文言。表名・ロール名・テナントを含まない） |
| `execute_sql_in_session`・`parse_sql_prepared_with_declared_in_session`・`bind_prepared_in_session` | `42501` |

**決定（2026-12-31、オーナー。#4300 の判断 2）**: 検査済みを型で保証する API（不透明な検査済み型）を、段階に分けて入れる（#4300 の案 2-c）。
実装はまだで、それまでは上の観測のとおり。

| 順 | Issue | 内容 |
| -- | ----- | ---- |
| 1 | #4699 | 検査を経た文を表す型と、それだけを受け取る実行の入口を足す（非破壊） |
| 2 | #4700 | wire と HTTP を新しい入口へ移し、従来の入口を非推奨にする |
| 3 | #4701 | 非推奨にした版を公開した後に、従来の入口を外す（破壊的変更） |

- 型は検査した主体（テナントと現在のロール）を持ち、実行する主体と照合する。
- 主体の無い入口（上の「主体を持たない Rust API」）は、判定する主体が無いので、権限の検査の対象にしない。
- テナント境界は、どの入口でも変えない。
- 一度に切り替える案（2-b）は、移行の期間を置けないので採らない。実行段で一律に拒否・再検査する案（2-d）は、上の理由 1〜3 で採らない。
- 従来の入口を外すまでは、呼び方しだいで表・列の ACL が検査されない状態が残る。組み込む側は検査つきの入口を使う。

### 占有の前の判定（Issue #4675）

SQL-40・RLS-12・SQL-80 ポインタ。書き込みの占有（単一ライタ）はファイル全体で 1 つなので、拒否される文が占有を取ってから
拒否されると、明示 Tx を開いたままにするだけで別テナントの書き込みを止められる。応答も、書き込み中かどうかで `42501` と
`55P03` に分かれる。そのため、所有者・付与権限のように本体の中でしか決まらない拒否を、占有の前にも同じ関数で判定する。

- 入口は `core/writer_precheck.rs` の `precheck_before_writer`。自動コミット（`execute_parsed_statement_body`）と明示 Tx
  （`execute_in_active_txn_inner`）が、文の本体へ入る直前に呼ぶ。拡張クエリの DML は Sync 区間の暗黙 Tx が Execute の前に
  占有を取るので、`begin_sync_section_transaction` も呼ぶ。
- 文の種類ごとの扱いは `writer_use` の網羅 `match` で決める。`ParsedSql` に文を足すと、ここを決めるまでコンパイルできない。
- 判定は、占有を取ったときに見えるのと同じ最新の確定済みスナップショットを読む。カタログを書く本体は `Storage::run_catalog_stage`
  に載せ、最初の書き込みの直前で `CatalogStage::writer` を呼ぶ。事前判定ではそこで止まる。拒否のコード・文言・検査の順番は
  本体と同じになる。
- 判定を通ったことは許可の根拠にしない。本体は占有の後に同じ判定をもう一度行い、間に変わった権限・所有者・対象を拾う。
- 読み取り専用の Tx・セッション・レプリカの拒否（`25006`）は、事前判定より先に返る。
- 占有をすでに持つ Tx では呼ばない。同じ Tx の未確定の付与・作成を見る本体の判定だけを使う。
- 何も変えずに成功する文（対象の無い `IF EXISTS`・既に反映済みの `GRANT`／`REVOKE` など）も、占有を取らずに返す。権限と
  存在の判定は省かない。Tx 内の本体が付与の前に行う SCHEMA の生存と `USAGE` の再判定
  （`recheck_security_target_schemas`）も、事前判定で同じ関数を通す。

| 文 | 占有の前に決まること |
| ---- | ---- |
| `ALTER ... OWNER TO` | 対象の不在・種別違い、新しい所有者の不在、所有者・`SET` の経路・SCHEMA の `CREATE` |
| `DROP SCHEMA`・`ALTER SCHEMA ... RENAME` | 不在・所有者・中身の有無・改名先の衝突。`CASCADE` は配下の物の所有者まで（連鎖先の列挙は占有の後） |
| `DROP FUNCTION` | 不在・所有者・依存（`CASCADE` のトリガの削除は占有の後） |
| `GRANT`・`REVOKE`・`ALTER DEFAULT PRIVILEGES` | 対象・付与先の不在、付与権限・ADMIN・`SET` の経路、依存する付与 |
| `nextval`・`setval`（単独・PL/pgSQL の本体） | 不在・種別違い・権限・範囲。値は進めない |
| `INSERT ... VALUES`（ビューへの `INSERT` を含む） | `VALUES` と列の既定値の SEQUENCE の権限 |
| `TRUNCATE` | 連鎖しない参照の拒否、`CASCADE` の連鎖先の権限 |
| `REFRESH MATERIALIZED VIEW` | `precheck_refresh`（Issue #4665） |
| `LOCK TABLE` | SCHEMA の `USAGE`・不在・種別違い・モードごとの権限（下の「`LOCK TABLE` の権限」節） |

`TRUNCATE ... CASCADE` は連鎖先を占有の前と後の 2 回列挙する。1 回目の結果を使い回すと、その間に確定した FK の追加や
`REVOKE` を見落とすため、2 回目は省かない（1,500 表で中央値は 18.8 ms から 22.5 ms）。

`INSERT` の事前判定は、採番より先に別の理由で拒否されうる文（束縛の失敗・`BEFORE STATEMENT` トリガ・台帳にある
`operation_id` など）では何も判定しない。応答の順番を変えないためで、その表へ書ける主体なので占有を取ること自体は正当である。

ロールのメンバーシップの `GRANT`・`REVOKE` は、判定と書き込みがロールごとに交互に進む。事前判定では行を書かずに残りの
ロールの判定を続ける。先の書き込みが後の判定を変えうる形は、そこで止めて占有の後の判定に任せる。

- 実行ロールが継承するロール（自分自身を含む）への `GRANT`: 継承の範囲が増減し、後のロールの ADMIN の有無と付与者が
  変わりうる。`INHERIT` を足す・外す変更の両方が当たる。
- ADMIN を失う変更の依存の解決。

最初の書き込みの後も判定を続ける本体は、これだけである。表・列・SEQUENCE・SCHEMA・関数の `GRANT`・`REVOKE`、
`ALTER DEFAULT PRIVILEGES`、`OWNER TO`、`DROP FUNCTION`、`DROP SCHEMA ... CASCADE` は最初の書き込みの直前で止まるので、
事前判定は、先の対象の変更に左右される判定をしない。`TRUNCATE ... CASCADE` と `INSERT` は権限を読むだけで、対象の間の影響は無い。

既知の差: 別のセッションが `GRANT`・`CREATE ROLE` などを確定させる前に実行した文は、確定を待たずに拒否される（変更前は占有を
待ち、確定した付与を見て成功しえた）。`REFRESH`（Issue #4665）と同じ。

残っている形（受け皿は #4675）:

| 形 | 残っていること |
| ---- | ---- |
| `INSERT ... SELECT`・データ変更 CTE・`COPY` の中の `nextval` | 拒否が占有の後になる。直さない（理由はこの表の下） |
| `MERGE`・`EXPLAIN ANALYZE` の DML | `writer_use` では残る側に分類している。`MERGE` は文単位の暗黙 Tx が先に占有を取り、束縛の拒否（`42601`）が競合中は `55P03` になる |
| `ON CONFLICT` つきの `INSERT` の `VALUES` の `nextval` | 同上（未対応の `0A000` が占有の後になる） |
| 自動コミットの `DO`・ルーチンの呼び出し（`FROM` 句に書いた存在しない関数の `42883` を含む）・`FROM` つきの `nextval`・`currval` | 文単位の暗黙 Tx が先に占有を取り、文の終わりに手放す。ほかの書き込みの最中は `55P03` |
| 複数文の簡易クエリ | 最初の書きうる文が占有を取り、メッセージの終わりに手放す（[explicit-transaction.md](./explicit-transaction.md)「暗黙 Tx の占有の時点」） |
| 複数のロールの `GRANT`・`REVOKE` のうち、先のロールの変更が後のロールの判定を変えうる形 | 後のロールの拒否（`42501`・`0A000`・`2BP01`）が占有の後になる。先のロールの ADMIN を持つロールだけが届く |
| 占有の後の拒否と SAVEPOINT | SAVEPOINT のある明示 Tx では、本体の中の判定で占有の後に拒否された文の占有が Tx の終わりまで残る。届くのは、前の判定を通った後に権限を失ったロールと、書き込み先の権限を持ち、部分クエリの中に無い表・未対応の形を書いたロールだけ。下の「占有の後の再判定」で拒否された文は、redb の write txn を開く前に占有を返すので残らない |
| 明示 Tx の、占有の前に確定する内部の書き込み（`acquire_writer`） | OID の払い出しの先取りと、登録済みの一意キー索引の作り直し 1 歩は、文の占有より前に別の commit で確定する。続く判定で文が拒否されても戻らない。利用者の行には触れない |
| トリガの本体の中の拒否 | 本体は占有の後にしか動かない。書き込み先の権限を持つロールだけが届く |
| 行ポリシーの違反と SAVEPOINT | SAVEPOINT のある明示 Tx では、行ポリシーの違反（`42501`）で拒否された文の占有が Tx の終わりまで残る。ポリシーが文の前に確定していても同じ。書き込み先の権限を持つロールだけが届く |

`INSERT ... SELECT` などの中の `nextval` を直さない理由: 届くのは書き込み先の権限を持つロールだけで、占有を取ること自体は
正当である。元の行が 0 行なら PG も拒否しないので、前に判定すると今より厳しくなる。残る差は、ほかの書き込みの最中の応答が
`42501` でなく `55P03` になることだけである。

テスト: `table_rls/sql40_authorize_before_writer.rs`（文 × 経路の行列）、`core/writer_precheck_tests.rs`（2 つの判定の間の変化）、
wire の `wire_proto/sql40_authorize_before_writer.rs`（拡張クエリ・`Bind` の後の `REVOKE`）。

### ビューの本文の権限（Issue #4693）

SQL-40・RLS-12 ポインタ。利用者に求めるのはビュー自身の権限だけで、本文が読む表・ビューは、参照の時点のビューの所有者の権限で
判定する。判定は `sql/privilege_gate/view_body.rs` の 1 か所で、`LOCK TABLE` も同じ処理を使う。規則は `postgres:17.11` の
実測に合わせる。

| 文 | ビューの所有者に、本文の表・ビューで求める権限 |
| ---- | ---- |
| 読み取り（部分クエリ・カーソルの宣言・`EXPLAIN`・`COPY`・`INSERT ... SELECT`・`MERGE` の元を含む） | `SELECT` |
| 行ロック句（`FOR UPDATE`・`FOR SHARE` など） | `SELECT` と `UPDATE` |
| 単純なビューへの `INSERT`・`UPDATE`・`DELETE`・`MERGE` | 文がビューに求めるのと同じ権限（`WHERE`・`RETURNING` があれば `SELECT` も） |
| `INSTEAD OF` のトリガーで動く、ビューへの書き込み | `INSERT` は無し（`RETURNING`・衝突対象があれば `SELECT`）。`UPDATE`・`DELETE` は `SELECT` |
| `CREATE TABLE AS`・`CREATE MATERIALIZED VIEW`・`REFRESH MATERIALIZED VIEW` | `SELECT`（`WITH NO DATA` は無し） |
| `LOCK TABLE` | モードごとの権限のどれか 1 つ（下の節） |

- 文がトリガーで動くかは、文のコマンドで決まる（PG と同じ）。どのコマンドも、同じ名前のトリガーだけを見る。`MERGE` はトリガーでは
  動かない。実行の振り分けと権限の判定は、同じ関数（`sql/view_write_dispatch.rs`）を使う。表へ直接書くと決まった後の判定は、
  トリガーを見ずに全部の権限を求める。
- 入れ子のビューは、それを直接読むビューの所有者で 1 段ずつ判定する。外側のビューの所有者に、内側の本文の表の権限は要らない。
- 実行者が初期ロール・運用者・表の所有者・ビューの所有者本人でも、ビューの所有者の不足は `42501`。
- 所有者の権限は、直接の付与・継承するロールへの付与・`PUBLIC` への付与・表の所有・初期ロールの全権限を数える。取り消し・
  所有者の変更・ロールの付け外しが、いつから効くかは下の「判定する時点」に書く。
- 本文が読む表の SCHEMA への `USAGE` は、所有者にも利用者にも求めない。本文の中の関数は利用者の権限で実行する。
- 本文を読まない文（`CREATE VIEW`・`PREPARE`・開いてあるカーソルの `FETCH`（`WITH HOLD` を除く。下の表）・計算済みのマテリアライズドビューの `SELECT`）は判定しない。
- 拒否は固定文言の `42501`。本文の表・所有者の名前を出さず、ビュー自身の権限の不足と同じ応答にする。
- 解析が失敗した文は、どの権限を求める文かが決まらないので、所有者が本文の読む物のどれかに権限を 1 つも（列単位の付与を含めて）
  持たなければ `42501`、そうでなければ元の誤りを返す（`core/failed_parse_gate.rs`。利用者自身の権限と同じ基準・同じ時点）。
  応答の違いから、本文の表の列や型を分からせないため。所有者の権限を求めない文（`CREATE VIEW`・`INSERT` のトリガーで動く文など）も、
  解析が失敗すれば判定する。表の権限を自分で持つ初期ロール・運用者には、元の誤りを返す。
  判定する本文は、カタログの今の定義と、その解析・束縛が展開した定義の全部（明示 Tx の解析は、最新と `BEGIN` の時点の 2 つを
  展開することがある）。
- `SET ROLE` の後は、切り替え先のロールを実行者として、同じ状態（DDL を積んだ Tx なら、その Tx の中の所有者・権限）で判定する。
  切り替え先のロールが削除されていれば、所有者の権限によらず固定の `42501`（構文の誤りの `42601` を除く。Issue #4354）。

**判定する時点**: 文の入口の権限ゲートと、部分クエリを解析する実行の段（`DeferredBodies`）で、参照する表の権限と同じ読み取り源の
カタログを使う。所有者・権限・ビューの定義は、その読み取り源の状態で見る。

| 文 | 見る状態 |
| ---- | ---- |
| 自動コミットの文 | 文を始めた時点の、確定済みの最新 |
| 明示トランザクションの簡易・拡張クエリ | 最初の書き込みの文までは `BEGIN` の時点（行と定義はほかのセッションが `BEGIN` の後に確定した変更を見ない）に加えて、確定済みの最新。権限は両方で満たすときだけ通し、読み取りの文は定義の版も照合する（「判定の時点」）。拡張クエリは `Bind`・`Execute` のたびに判定する。実行しない `EXPLAIN` は、権限も検証の誤りも確定済みの最新で判定する |
| 書き込みの占有を取る文（ビューを読んで表へ書く文・行ロック句・採番する読み取りを含む） | 上の判定に加えて、占有を取った直後の、確定済みの最新（「占有の後の再判定」） |
| ビューへの `INSERT`・`UPDATE`・`DELETE`・`MERGE` | 上の判定に加えて、実際に書くトランザクションの中の状態（ほかのセッションが確定した変更と、自分のトランザクションの変更を含む） |
| 同じトランザクションの中で所有者・権限・定義を変えた後の文 | そのトランザクションの中の状態。所有者・権限を変えた後のビューへの書き込みは、この判定を通っても `0A000`（`core/txn_ddl.rs` の門。以前から） |

ビューへの書き込みは、表へ直接書くと決まった後に、文がビューに求める権限の全部を、書くトランザクションの中で判定し直す
（`core.rs` の `run_view_write`。`MERGE` は `core/merge_exec.rs`、`INSTEAD OF` のトリガーが置き換える文は `core/view_instead_of.rs`）。
文を受理したときの判定の結果には頼らない。自動コミットでは、表を読む前にも判定し、書くトランザクションを開いた占有の直後に同じ要求を
判定済みなら、冒頭の判定を省く（条件は下の「ビューへの書き込みの判定にかかる時間」）。

解析（拡張クエリの準備を含む）の後に別のセッションがビューを作り直していれば、解析が展開した本文と今の本文の両方を判定する。
拡張クエリの `Bind` は、解析し直して展開した本文が準備のときと違えば、その定義を文と一緒に持ち、`Bind`・`Execute` の判定で
それも見る。主体を取らない束縛（`bind_prepared`）の結果も、同じ定義を運ぶ。権限ゲートの対象外の `CREATE TABLE AS`・`CREATE MATERIALIZED VIEW`・
`REFRESH MATERIALIZED VIEW` は、行を読む前に同じ write txn で判定する。論理ダンプの復元は、マテリアライズドビューの所有者の
`SELECT` と同じく、ビューの本文も判定しない。

**実行する定義と判定する定義**: 占有を取る文は、実行するビューの本文を、占有を取った直後の所有者・権限で必ず判定する。定義が変わった文は
拒否する（下の「ビューの定義の照合」）。

**ビューへの書き込みの判定にかかる時間**: 1 段の単純なビューへの、主キーで 1 行を選ぶ `UPDATE`（手元の実測。3 つの版を交互に 5 回
計った中央値。#4711 を取り込む前の版で計った。ほかの負荷がある中の値で、合否の基準ではない）。「使い回しなし」は、下の判定の使い回しを入れる前の版。

| 実行者・形 | 本 Issue の前 | 使い回しなし | 後 |
| ---- | ---- | ---- | ---- |
| 一般のロール・明示トランザクションの中 | 151 µs | 256 µs | 263 µs |
| 一般のロール・自動コミット | 230 µs | 374 µs | 294 µs |
| 運用者・明示トランザクションの中 | 133 µs | 184 µs | 190 µs |
| 運用者・自動コミット | 186 µs | 274 µs | 243 µs |
| 一般のロール・表への直接の `UPDATE`（明示トランザクションの中。比較用） | 89 µs | 89 µs | 90 µs |
| 運用者・表への直接の `UPDATE`（明示トランザクションの中。比較用） | 74 µs | 83 µs | 81 µs |

運用者の文がビューを読まなくても数 µs〜10 µs 余計にかかるのは、参照する名前がビューかどうかを調べるため。一般のロールでは差が無い。

簡易クエリの 1 文は、次の判定をする。1 回の判定は、ビュー自身の権限（一般のロールだけ）・ビューの所有者・本文・所有者の本文の表の権限・
`INSTEAD OF` のトリガー（表へ直接書く文の、書き換えの前と書くトランザクションの中の判定は除く）を引く。時間は、この 2 つの判定でも
トリガーを引いていた版で計った。

| 判定 | 1 回の時間（一般のロール） | 何のためか |
| ---- | ---- | ---- |
| 文の入口（読み取りのスナップショット） | 約 30 µs | 権限の無い文を、書き込みの占有を取る前に拒否する（「占有の前の判定」） |
| 自動コミットの書き換えの前（読み取りのスナップショット） | 約 35 µs | 本文の表の状態に依る応答（書き込みのエラー・台帳の照合）を、判定の前に返さない |
| 占有を取った直後（読み取りのスナップショット） | 文の入口と同じ処理 | 占有を待つ間に確定した変更を反映する（「占有の後の再判定」）。自動コミットは、`INSTEAD OF` のトリガーの確認と書き込みで占有を 2 回取り、そのたびに判定する |
| 書くトランザクションの中 | 約 100 µs | 実際に書く時点の状態で判定する |

- **使い回す条件**: 自動コミットの「書くトランザクションの中」の判定は、そのトランザクションを開いた占有の直後に、同じ主体・テナント・
  ビューへの、求める権限を全部含む要求を判定済みで、その後に占有を手放していなければ省く（`writer_recheck.rs` の
  `judged_since_acquired`）。占有を持つ間はほかの変更が確定しないので、同じ状態を 2 回見ることになるため。1 つでも満たさなければ
  判定する。解析済みの文を受け取る入口（`JudgedByCaller`）・準備済みの文・明示トランザクション・`MERGE` は省かない。
- 書くトランザクションの中が遅いのは、カタログの表を 1 つ開いて引くのに 5〜6 µs かかり（読み取りのスナップショットは 1〜2 µs）、1 回の判定で
  十数回開くため。
- ほかの判定は別の時点の状態を見るので、結果を使い回さない。1 回の判定の中では、結果を変えない照会を省く（表単位の付与と所有で足りる
  ときの列の付与、所有者の権限の照会が確かめる表の存在）。
- ビューの所有者は、ビュー自身の権限の判定と本文の判定で 2 回引く。まとめても書くトランザクションの中で減るのは 5 µs ほどで、2 つの判定が
  結果を受け渡す形になるので、分けたままにする。
- PL/pgSQL の本体の書き込みは、解析と実行の両方が、書くトランザクションの状態で判定する。同じ結果になるが、書く直前の判定をどの経路でも
  同じ場所（`run_view_write`）に置くために残す。

**所有者の記録が無いビュー**: ロールに束縛しない主体が作ったビューと、ほかのテナントが作った共有のビューには、所有者の記録が無い。
この場合は、これまでどおりビュー自身の権限だけを判定し、本文が直接読む物は判定しない。**所有者を設定するまで、本文の表の権限は
判定されない。** 本文が所有者のあるビューを読むときは、そのビューから内側を、それぞれの所有者で判定する（`LOCK TABLE` も同じ）。本文が読む物を集め切れないビュー（`SELECT` も実行できない形）は、所有者の記録が無くても拒否する。判定を効かせるには、
運用者が `ALTER VIEW v OWNER TO r;` を実行し、`r` に本文の表の権限を付ける（表の所有者を指定すれば付与は要らない）。

所有者の記録が無いマテリアライズドビューの、ジョブでの実体化も、従来どおり判定しない。

PostgreSQL 17 との差:

| 形 | PostgreSQL 17 | エンジン |
| ---- | ---- | ---- |
| 所有者を持たないビュー | ビューには必ず所有者がいる | 本文が直接読む物を判定しない（上） |
| 本文の表の行ポリシー（RLS） | ビューの所有者に適用するポリシーで行を絞る | 文の実行者に適用するポリシーで行を絞る（表・列の権限だけを所有者で判定する） |
| ビューの所有者の権限の根拠が `--ddl-allowed-users` だけ | 相当する仕組みは無い | 所有者本人の文だけが通る。ほかのロールは `42501`（所有者への `GRANT` で通る） |
| 所有者が列だけの付与を持ち、本文が 2 つ以上の表を読む | 列ごとに判定する | 全列の権限が無ければ `42501` |
| 所有者が列だけの付与を持つビューへの `INSERT`・`UPDATE` | 書き込む列だけを判定する | 全列の権限が無ければ `42501` |
| `INSTEAD OF` のトリガーを持つビューへの `MERGE` | 全部の操作にトリガーがあれば動き、一部だけなら `0A000` | 対応する操作のトリガーが 1 つでもあれば `0A000`。権限は、表へ直接書く文として求める |
| `INSERT` のトリガーを持つビューへの、`ON CONFLICT`・`RETURNING` つきの `INSERT` | 衝突対象があれば `42P10`、ほかはトリガーが動く | `0A000` |
| 書き込む単純なビューの本文が、`INSTEAD OF` のトリガーを持つビューを読む | 内側のトリガーが動く | 内側のトリガーは動かず表へ書くので、表への書き込みの権限を求める |
| 持ち越したカーソル（`WITH HOLD`）の、所有者が権限を失った後の `FETCH` | 成功 | `42501` でカーソルを閉じる（利用者の権限を失ったときと同じ。[sql-cursor-with-hold.md](sql-cursor-with-hold.md) D4） |
| `COPY (SELECT ... FROM ビュー) TO` | 利用者に表の権限を求めない | 単純なビューでは、利用者にも本文の表の `SELECT` を求める（以前から） |
| 所有者自身の権限を `REVOKE` した表 | 所有者のビューも `42501` | 成功（所有者は暗黙に全権限を持つ） |
| 解析が失敗した文 | 権限によらず元の誤り | 所有者が本文の読む物に権限を 1 つも持たなければ `42501` |
| 拒否の文言 | 本文の表の名前を出す | 名前を出さない |

テスト: `table_rls/sql40_view_owner_privileges.rs`（文 × 経路 × 実行者の行列と、所有者が権限を失う経路）、
`table_rls/sql40_view_owner_failed_parse.rs`（解析が失敗する文・判定の時点・本文の表の SCHEMA の `USAGE`）、
`table_rls/sql40_view_owner_write_time.rs`（判定する時点・ビューを対象にできる書き込みの形・ロールの切り替え）、クレート内の
`core/writer_precheck_tests/view_owners.rs`（占有を待つ間の変更）、`table_rls/sql40_view_owner_triggers.rs`（トリガーの組 × 文 ×
所有者の権限）、wire の
`wire_sql/wire_read_target_collection.rs`。HTTP の読み取り・書き込みはビューを対象にできない（`42P01`。
`http_nosql/rls12_nosql_read_targets.rs` で固定）。

### 占有の後の再判定（Issue #4675）

SQL-40・RLS-12 ポインタ。表・列・SCHEMA の権限と関数の `EXECUTE` は、占有の前に判定する。占有を待つ間に確定した `REVOKE` を
反映するため、解析時の要求（主体・relation・権限・列・SCHEMA）を文の実行の間だけ保持し、占有を取った直後に同じ関数で判定し直す。
どの文が占有を取るかは、文の種類で決めない。読み取りの文も要求を置き、占有を取らなければ何も読まない。

- 実装は `sql/privilege_gate/writer_recheck.rs`。文の書き込みが占有を取る `Storage` の入口（`begin_write_txn_for`・
  `begin_explicit_write_txn_nowait_for`。一覧は下の「占有を取る入口の一覧」）が、permit を取った後・redb の write txn を開く前に呼ぶ。文の種類ごとの呼び出しは無い。
- 区間は、張るときに現在ロール（`StatementRole`。セッションの主体から作る）を必ず受け取る。渡し忘れはコンパイルエラーになる。
  ロールに束縛したセッションなら、占有の後に ID の実在を確かめる（区間の決定に依らない。削除されていれば他の判定より先に
  `42501`。Issue #4354・#4713）。入口ごとの扱いは下の「占有を取る入口の一覧」の末尾の表。
- 要求は、読み取り・書き込み・`COPY` のゲートが実際に評価したものを、そのまま文の区間（`WriterRecheckScope`）に置く。
  判定し直さない文は、理由を `NotNeeded` の値で置く。
- SCHEMA の `USAGE` は、表・ビューのほかに、解決済みのトークン列に現れる名前（`SEQUENCE`・関数・型）の SCHEMA も見る。表を持たない
  文（採番だけの文）には、SCHEMA だけの要求を置く。引数が定数でない `nextval`・`setval` は受理しない。`Bind` で決まる名前と
  関数の本体の中の名前は、文の要求に載らないので、採番の本体が占有を取った直後にもう一度解決し、そこで `USAGE` を見る。
  占有の前と違う `SEQUENCE` に解決されたら `40001` で拒否する。
- 関数の `EXECUTE` は、拒否する関数の集合を文の始めに 1 回引いて使う（`FunctionAclScope`）。占有を取った直後に集合を引き直し、すでに
  通した関数が拒否に変わっていれば `42501` にする。分割実行のチャンクと `COPY` の確定でも同じことをする。HTTP の書き込み入口は
  集合を張らない。HTTP のセッションは利用者の関数を読み込まないので、関数の呼び出しに届かない。
- 何も置かないまま占有を取った文と、区間を張らずに束縛済みのロールで占有を取った処理は、占有を返して `XX000`
  （固定文言。表・ロール・テナントの名前を含まない）で拒否する。デバッグビルドでは、束縛の無い主体の文でも同じ検査をして、
  区間の無い入口を試験で見つける。HTTP の書き込み入口は現在のロールを張らないので、リリースビルドでは区間が無いことに気付けない。
  先頭の `begin_bound_write` が「未決定」の区間を張り、決めずに占有を取れば同じ `XX000` にする。張り忘れは一覧の試験が見つける。
- ビューの本文は、同じ時点で、そのビューの所有者の権限で判定し直す（「ビューの本文の権限」と同じ `view_body.rs`。Issue #4693）。
  占有を待つ間に確定した、所有者の変更・所有者への付与の取り消し・内側のビューの所有者への付与の取り消しを反映する。運用者・初期ロールの
  文も要求を置く（ビュー自身の ACL と SCHEMA の `USAGE` は、入口と同じく判定しない）。要求は、解析（準備と束縛）が展開したビューの
  定義を持つ。要求を作った後に展開して実行に使う定義は、`note_executed_views` で文の区間に控え、要求の定義と一緒に判定する。
- 占有の前に展開したビューの定義は、権限の判定の後で照合し、変わっていれば `40001` にする（下の「ビューの定義の照合」）。
- 準備済みの文は、要求の組み立てを占有を取るときまで遅らせ、トークン列を共有する（占有を取らない `SELECT` に負荷を足さない）。
- 要求の表は、入口のゲートと同じ 3 つの和（上の「実行する構文木から集める対象」）から作る。部分クエリ・書き込み文の中の
  問い合わせだけが読む表も含む。
- 判定の時点は、占有を取った後の確定状態。新しく占有を取る時点で、同じ Tx の未確定の変更は無い。占有をすでに持つ Tx の文は、
  解析の後に他者の変更が確定しないので判定し直さない。準備済みの書き込みと行ロック句つきの `SELECT` だけは、主体が `Bind` の
  ときと違いうるので、実行の入口が、portal の Execute のゲートと同じ関数で、同じ Tx の未確定の変更も見て判定する。ほかの
  読み取りは、占有を持つ Tx でも持たない Tx でも、portal のゲートが判定する（実行の入口は判定しない）。
- 拒否したときは占有をすぐに返す。何も書かず、SEQUENCE の値も進まない。応答は解析時の拒否と同じコード・文言になる。
- 準備済みの文は、Execute の時点の現在のロールで判定する（`Bind` の後の `SET ROLE` を反映する）。
- 再判定の読み取りは Tx の読み取り集合に入れない（`40001` を増やさない）。占有を取った後の確定状態を読み、redb の write txn を
  開くまで占有を手放さないので、読んだ権限が文の実行の前に古くなることは無い。利用者の文の読み取りは集合に入る。
- 応答のコード・文言・判定の順は、同じ変更が文の前に確定していたときと同じ（違う形は下の表）。待つ間に何が変わったかは伝えない。
- 行ポリシーは、占有の中で行を読む文では占有の後に読むので、待つ間の `CREATE POLICY`・`ENABLE ROW LEVEL SECURITY` などが
  反映される。占有の前の確定状態から行を選んで書く文（自動コミットの `INSERT ... SELECT`）では、読んだ表ごとに、行レベル
  セキュリティの状態・ポリシーの版・現在のロールに効くポリシーを控え（`sql/policy_reads.rs`）、占有を取った直後に照合する。
  変わっていれば `40001` で拒否する（占有を持ったまま読み直さない。文を再実行すれば、新しいポリシーで読む）。
  - 見るのは読み取りに効くポリシー（`FOR SELECT`・`FOR ALL`）だけで、`FOR INSERT`・`FOR UPDATE`・`FOR DELETE` の増減では拒否しない。
    ポリシーの版は表ごとに 1 つなので、ほかのロール向けの `FOR SELECT`・`FOR ALL` の変更でも `40001` になる（厳しい側。再実行で通る）。
  - 控える場所は、行を読むためにポリシーを引く入口（`row_policy` の `policies_apply`・`resolve_row_policy`）で、控えは文の区間に置く。
    文の形では選ばないので、占有の前に読んで書く文を足しても同じ照合を受ける。行を書かない読み取りと、write txn から読む文は控えない。
    分割実行は、チャンクの write txn の中でポリシーを引き直すので、控えを持たない（占有の前に引くのは計算の版だけ）。

| 対象 | 扱い |
| ---- | ---- |
| `INSERT`（`RETURNING`・`ON CONFLICT`・`INSERT ... SELECT` の読み側を含む）・`UPDATE`・`DELETE`（`FROM`／`USING`・副問い合わせを含む）・`MERGE`・データ変更 CTE・`TRUNCATE`・これらの `EXPLAIN ANALYZE` | 判定し直す |
| 行ロック句つきの `SELECT`（`FOR UPDATE`・`FOR SHARE` など。`NOWAIT`・`SKIP LOCKED` を含む） | 判定し直す（全列の `SELECT` と、どれかの列の `UPDATE`） |
| そのほかの読み取り（`EXPLAIN ANALYZE`・`COPY ... TO` を含む） | 占有を取るときだけ判定し直す（読み取りのゲートの要求）。`SEQUENCE` の権限は、採番の本体が占有の後に判定する |
| 開いているカーソルの `FETCH` | 対象外（権限は `DECLARE` が判定する） |
| PL/pgSQL の本体の文 | 判定し直す。自動コミットの `DO` は本体の解析の前に占有を取るので、間に変更が入らない |
| 拡張クエリの自動コミット（`Sync` の区間の暗黙 Tx） | 区間が占有を取った後に、Execute のゲートが最新の確定状態で SCHEMA の `USAGE`・表・列の権限を判定する。区間に載らない文は判定し直す |
| `COPY FROM` の確定 | 判定し直す（列リストの列への `INSERT`。省略は全列）。占有をすでに持つ明示 Tx では、write txn の中で自前の再判定（`RelationPrivilegeRecheck`）を行う |
| 分割実行 | 自前の再判定（`RelationPrivilegeRecheck`）。チャンクごとに、write txn の中で表・列の権限と SCHEMA の `USAGE` を見る |
| HTTP の bound 書き込み入口（`execute_bound_*_in_session`） | 判定し直す。`begin_bound_write` が返す区間に、書き込みの結果を通す（要求は表の全列）。`upsert` を含む。表名は修飾の無い識別子だけなので、SCHEMA の `USAGE` は関わらない |
| 主体なしの Rust API・主体なしで解析した `ParsedSql` | 対象外（上の「主体（`SessionState`）を持たない Rust API」と同じ） |
| トリガの本体の文 | 占有を持つ Tx の中で動く。本体の文は、解析時のゲートが発火元のロールで、占有の後の状態を見て判定する |
| 参照アクション | 対象外（所有者の実行。呼び出し元の権限を見ない） |
| 保守・裏のジョブ・索引の作り直し・OID の先取り | 対象外（文の権限で動かない） |

`postgres:17.11` との比較（実測。文がロックを待つ間に、別のセッションが右の変更を確定させた場合）:

| 待っているもの | 待つ間の変更 | PG 17.11 | 本実装 |
| ---- | ---- | ---- | ---- |
| 表のロック | 表・列・読み側の表・ビューの権限の `REVOKE`、SCHEMA の `USAGE` の `REVOKE`、同名の表の作り直し（書き込みと行ロック句つきの `SELECT` の全部） | `42501` | `42501` |
| 表のロック | 占有を取る読み取りの、表の `SELECT`・`SEQUENCE` の権限の `REVOKE`（自動コミットと、明示 Tx の `READ COMMITTED`・`REPEATABLE READ`・`SERIALIZABLE`） | `42501` | `42501` |
| 表のロック | 変更なし、または同じ権限を保つ変更 | 成功 | 成功 |
| 表のロック | `COPY FROM` の `INSERT` の `REVOKE`・列リストの列の一部だけを残す `REVOKE`・SCHEMA の `USAGE` の `REVOKE`・作り直し／`DROP` | `42501`／`42P01` | 同じ（列リストの列の権限が残れば成功するのも同じ） |
| 行のロック・一意キー | `UPDATE`・`DELETE`・`INSERT`・`FOR UPDATE`・`FOR SHARE` の権限の `REVOKE` | 成功 | `42501`（行の待ちと表の待ちを分けない。厳しい側） |
| 表のロック | 対象の表の `DROP`・SCHEMA ごとの `DROP` | `42P01`（`TRUNCATE` は、SCHEMA ごとなら `3F000`） | `42P01`。`TRUNCATE` だけは `42501`（占有の前の判定が、消えた表を権限の無い表と同じに扱う） |
| 表のロック | SCHEMA の `USAGE` の `REVOKE` と、その中の表の `DROP` の両方 | `42501` | 明示 Tx と `FOR UPDATE` は `42501`。自動コミットの `INSERT`・`UPDATE`・`DELETE` は `42P01`（本体が占有の前に表を読み直す）。`USAGE` を失ったロールに、直前まで使えた表が消えたことが分かる |
| 表のロック | 参照する表の 1 つの権限の `REVOKE`（全部）と、別の表の `DROP` の両方 | 測っていない | `42501`（変更が文の前に確定していたときと同じ。Issue #4532）。占有を待つ間に表が消えた文の一部は、今までどおり `42P01` |
| 表のロック | `SKIP LOCKED` の権限の `REVOKE` | 待った後に `42501` | 占有を取れなければ待たずに 0 行。取れれば `42501` |
| 表のロック | 文が呼ぶ関数（入れ子の本体の中を含む）の `EXECUTE` の `REVOKE` | `42501` | `42501`。`CHECK`・列の既定値・生成列・`VALUES`・`SET` の中の利用者の関数は受理しない。トリガの本体からは呼べない（セッションの関数を本体へ持ち込まない。`42883`） |
| 表のロック | トリガ関数そのものの `EXECUTE` の `REVOKE` | 成功（発火では見ない） | 同じ |
| 表のロック | 採番する `SEQUENCE` の SCHEMA の `USAGE` の `REVOKE` | `42501` | `42501` |
| `SEQUENCE` 自身のロック（採番だけの文） | 同上 | 成功（名前の解決の後に待つ） | `42501`（占有を取る前に名前を解決した文は、すべて判定し直す） |
| 表のロック | 採番する `SEQUENCE` の SCHEMA ごとの `DROP` | `42P01` | `42P01`。複数文を 1 つの要求で送る形は `3F000`（占有を取った後に SCHEMA の名前から解決する） |
| 表のロック | 列の既定値が採番する `SEQUENCE` の SCHEMA の `USAGE` の `REVOKE` | 成功（既定値の中の名前は見ない） | 同じ |
| 書き込み先の表のロック（`INSERT ... SELECT`） | 読む表の `ENABLE ROW LEVEL SECURITY`・ポリシーの変更 | 新しいポリシーで読む | 明示 Tx は新しいポリシーで読む。自動コミットは `40001`（意図した差。占有を持ったまま読み直さず、呼び出し元の再実行に任せる） |
| 書き込み先の表のロック（`INSERT ... SELECT`） | 読む表の、書き込みだけに効くポリシー（`FOR INSERT`・`FOR UPDATE`・`FOR DELETE`）の作成 | 成功 | 同じ |
| 表のロック（`DO`） | 本体の中ですでに終わった関数の呼び出しの `EXECUTE` の `REVOKE` | 成功（その関数はもう呼ばない） | `42501`（文の中で通した関数を、すべて判定し直す。厳しい側） |

追加の時間（競合なし・自動コミット・release ビルド・束縛ロール。同じプロセスで判定の有無を 1 文ごとに交互に実行し、各 1,500 文の
中央値を 4 回比べた）: 1 行の `INSERT` は 4〜5 µs（`public`）・6〜8 µs（SCHEMA の中の表）、`FOR UPDATE` は約 5 µs。同期の
書き込みを待たない tmpfs では `INSERT` の 5〜7 %・`FOR UPDATE` の約 18 %、ext4 のディスクでは `INSERT` の約 1 %（-1.0〜+2.1 %）。
束縛の無い主体は差が無い（±0.3 %）。HTTP の 1 行の `insert`（要求の送信から応答まで）は、tmpfs で 2.4〜5.3 µs（1.0〜2.3 %）、
ext4 のディスクでは揺れの範囲。占有を取らない `SELECT` は、1 つのバイナリの中で追加の処理の有無を切り替えると、
準備済みの短い文で 0.15〜0.36 µs（1.3〜3.1 %）、長い文では揺れの範囲（-1.2〜+1.8 %）。再判定の無いバイナリと比べると（6 回の中央値）、
準備済みの短い文は付与ロールで 0.38 µs（5.5 %）・所有者で 0.32 µs（4.6 %）・束縛の無い主体で 0.14 µs（2.0 %）、短い簡易クエリは
-1.8〜+0.7 %。切り替えで外れるのは追加の処理の一部なので、2 つの値は一致しない。
`SELECT` の追加は 1 文あたり 1 µs 未満で、占有を取るときの再判定に必要な処理（文の区間・主体・要求の用意）なので受け入れる。
減らす候補は、1 文の中で繰り返す文の分類（`read::classify`）と、区間へのテナント名の複製である。

判定の順: ロールの実在確認 → 権限 → 関数の `EXECUTE` → ビューの定義（`40001`）→ 行ポリシー（`40001`）。権限と定義の両方が変わった文は、`42501` か `40001` の
どちらかになる。再判定は直列化の衝突（`40001`）の判定より先に動く。明示 Tx の `MERGE`・`UPDATE ... FROM`・`DELETE ... USING` と、占有を取る
読み取りも、待つ間の `REVOKE` には `42501` を返す。
Tx の時間の上限（Issue #4661。[explicit-transaction.md](explicit-transaction.md)）は、この 2 つの後に見る（`54000`）。再判定の
読み取りは途中で止めないので、その間に上限を過ぎても拒否を見落とさない。占有を待つうちに残り時間が尽きた文は、再判定に届かず
`55P03`（DDL・権限・ロールの文は `54000`）になる。待つ間の `REVOKE` は見せない。

#### ビューの定義の照合

SQL-31・SQL-40・TABLE-18 ポインタ。使ったビューの定義が変わっていれば `40001` を返す。
文（明示 Tx の中なら Tx）を再実行すれば、変わった後の定義で動く。

- 展開した定義（入れ子の内側を含む）を文の区間に控え、占有を取った直後に、確定状態の定義と照合する
  （`sql/privilege_gate/view_definitions.rs`）。控えは権限の要求とは別に置くので、ロールに束縛しないセッションにも効く。
- 比べるのは、展開に使う内容（読む関係・本文・列の別名）だけ。同じ内容での作り直し、所有者・権限・`CHECK OPTION` の変更、読まない
  ビューの変更では拒否しない。同じ名前が表など別の種類の関係になっていれば `40001`、その名前の関係が無ければ `42P01`。ロールに
  束縛したセッションでは、別の種類の関係になったビューの本文を、先に動く権限の判定が拒否する。
- 文の種類ごとの扱いは、`runs_parsed_views` の網羅 `match` で決める。
- 照合で拒否された準備済みの文は、束縛し直せば新しい定義で動く。束縛と実行は、同じ分類を共有する。束縛し直すと結果の列が変わる
  文は `0A000`（`cached plan must not change result type`。準備し直す）。
- 文の権限の要求を置く関数（`core.rs` の `decide_after_writer`・`run_after_writer`）は、控える定義を必須の引数（`StatementViews`）で
  受け取る。控えるものが無いことも値で渡し、渡していない区間は占有を拒否する。
- 束縛済みのロールの拡張クエリでは、作り直されたビューを読む文を、Bind と Execute のゲートが先に `0A000` で拒否することがある
  （同じ定義での作り直しを含む）。
- `40001` はエンジンの中でやり直さない（行ポリシーの `40001` と同じ）。
- 拒否された明示 Tx は、直列化の衝突と同じく `ROLLBACK` まで失敗の状態になる（続く文と `ROLLBACK TO` は `25P02`）。

`postgres:17.11` との比較（実測。書き込み先のロックを待つ間に、別のセッションがビューを置き換えた場合）: PG は新しい定義で動き、本実装は
`40001`（意図した差。占有を持ったまま解析し直さず、呼び出し元の再実行に任せる）。

#### 権限の情報ごとの扱い

文が占有の前に読み、占有の後でも使う権限の情報と、待つ間の変更の扱い。新しい種類の権限・属性を足したら、この表に行を足す。

| 情報 | 占有の後の扱い |
| ---- | ---- |
| 表・ビュー・列の権限 | 引き直す（控えた要求を同じ関数で判定する） |
| ビューの所有者と、本文の表・内側のビューへの所有者の権限 | 引き直す（同じ要求から、本文の判定まで行う。`CREATE TABLE AS`・マテリアライズドビューの作成と `REFRESH`・`LOCK TABLE` は、本体が write txn の中で判定する） |
| ビューの定義 | 占有の前に展開したときの控えと照合する（変わっていれば `40001`） |
| ロールの所属（`INHERIT` の閉包） | 引き直す（表・列の判定が、同じ読み取りの上で閉包を求める） |
| `SET ROLE` で切り替えたロールへの所属 | 引き直さない。`SET ROLE` のときだけ見る。切り替えた後に所属を取り消しても、切り替え先のロールの権限で動き続ける（PG も同じ） |
| SCHEMA の `USAGE` | 引き直す（文が名前を書いた表・ビュー・`SEQUENCE`・関数・型の SCHEMA。表を持たない文も SCHEMA だけの要求を置く） |
| SCHEMA の `CREATE` | 引き直さない。作成系の DDL を通るのは運用者だけで、運用者は SCHEMA の権限を照会しない。明示 Tx は write txn の上で判定し直す |
| `SEQUENCE` の権限 | 引き直す（採番の本体が write txn の中で判定する） |
| 関数の `EXECUTE` | 引き直す（拒否する関数の集合を取り直し、すでに通した関数も判定し直す）。トリガの本体と HTTP の書き込みは、利用者の関数を呼べない |
| 型 | 型そのものの権限は無い。SCHEMA の `USAGE` だけを見る |
| 所有者 | 引き直す（所有者の判定は `*_gated_in` が write txn の中で行う） |
| 行ポリシーと対象ロール・行レベルセキュリティの有効・無効 | 占有の後に初めて読むか、占有の前に読んだときの控えと照合する（自動コミットの `INSERT ... SELECT` の読む側。変わっていれば `40001`） |
| 既定の権限 | 占有の後に初めて読む（作成の write txn の中で適用する） |
| `INHERIT` の属性 | 引き直す（所属の閉包に反映する） |
| `GRANT <ロール>` の `ADMIN OPTION` | 引き直す（所属の変更の write txn の中で判定する） |
| `CREATEROLE`・`CREATEDB` の属性 | 記録するだけで、権限の判定に使わない |
| `LOGIN`・`VALID UNTIL`・接続数の上限 | 引き直さない。認証のときだけ使う（PG も、つながっているセッションには効かせない） |
| ユーザー一覧のファイルにあるユーザー・テナント | 引き直さない。起動時に読み、認証のときだけ使う。動いているサーバーで消す操作は無い |
| `BYPASSRLS` | 未実装（常に無し） |
| 運用者権限・初期ロールの全権限 | 引き直さない。認証のときにセッションへ束縛し、SQL では変えられない |
| 現在のロールの削除 | ロールに束縛したセッションは、文の入口と占有の直後で ID の実在を確かめて `42501`（Issue #4354・#4713） |
| 新しく作る物の所有者（`AUTHORIZATION` で指定したロール） | 引き直さない。待つ間に消えたロールの ID が残りうるが、ID は再利用しないので、ほかのロールの権限にはならない（現在のロールは上の行のとおり占有の直後に確かめる） |

テスト: `core/writer_recheck_tests.rs`（区間・SAVEPOINT・SEQUENCE・SCHEMA）、`core/writer_precheck_tests.rs`（文・`COPY`・HTTP の
入口 × 待つ間の変更、同じ Tx の付与）、`core/writer_precheck_tests/objects.rs`（関数・`SEQUENCE` の SCHEMA・行ポリシー × 経路）、
`core/writer_precheck_tests/view_definitions.rs`（ビューの定義 × 文・経路・時点）、`table_rls/sql40_authorize_before_writer.rs`（文 × 経路の行列で、
未決定の拒否に当たらないこと）、wire の `wire_proto/sql40_authorize_before_writer.rs`（待っている文への `REVOKE`）。

#### 占有を取る入口の一覧

`Storage` の占有の入口は、目的（`storage/writer_use.rs` の `WriterUse`）を必須の引数で受け取る。渡し忘れはコンパイルエラーになる。
下の 3 つの表は、`sql/privilege_gate/writer_inventory_tests.rs` がソースと突き合わせる。関数ごとの件数も比べる（2 件以上は
`×件数` を書く）。入口・理由を足したら、占有の後に何で判定されるかを確かめてから表を直す。

占有の後に判定し直さない理由（上の段は文の決定 `NotNeeded`、下の段は文の権限で動かない処理 `InternalUse`）:

| 理由 | 意味 |
| ---- | ---- |
| `NoAclSubject` | 主体がロールに束縛されていないか、所有者相当（運用者・初期ロール）で、文が表・ビューを参照しない |
| `NoRelation` | 文が権限の要る表・列と、名前を書いた SCHEMA を持たない。`SEQUENCE` の権限は採番の本体が占有の後に判定する |
| `JudgedInBody` | 所有者・付与権限・モードごとの権限などを、本体が占有の後に自分で判定する |
| `JudgedPerChunk` | 分割実行の `UPDATE`・`DELETE`。チャンクごとに、その write txn の中で判定する |
| `JobRecord` | 分割実行のジョブの記録だけに触れる（`CANCEL PARTITIONED DML`）。利用者の行に触れないので、入口でも権限を見ない |
| `JudgedPerStatement` | 中の文を 1 つずつ判定する（`DO`、Sync 区間と複数文の暗黙 Tx の開始） |
| `OpenCursor` | 開いているカーソルの操作。権限は `DECLARE` が判定する |
| `WriterHeld` | 占有をすでに持つ Tx の中で判定済み（`COPY` の確定） |
| `JudgedByCaller` | 解析済みの文を受け取る公開の入口。権限は、渡す側の解析・束縛の入口が判定する |
| `TempOnly` | 一時表だけに触れる |
| `OidHeadroom` | OID の払い出しの先取り。文の書き込みは、この後に自分の占有で判定される |
| `OpenMigration` | DB を開くときの、保存形式の移行と欠けた付帯情報の補充 |
| `FileAdmin` | 変更ログ・復元・昇格・OID の下限についての、DB ファイルを操作する運用者の処理 |
| `RoleSync` | 起動時の、users ファイルとロールの対応の反映 |
| `TempStore` | 一時表専用の DB |

占有を取る関数。`Statement` は、文の区間が決めたとおりに判定し直す（文の中でなければ何も判定しない）。`begin_` で始まる値は
専用の入口で、文の権限では判定しない（保守・裏のジョブ・レプリカの適用・分割実行のチャンク・索引の作り直し）。`permit` は
占有そのものを取る呼び出し、`redb` は redb の書き込みを直に始める呼び出しで、どちらも上の入口の中だけに置く（`storage/change_log/`
の 2 つは、まだ公開していない写しの DB に書く）:

| 占有を取るファイル | 値 | 関数 |
| ---- | ---- | ---- |
| `catalog.rs` | `Statement` | `create_table`・`drop_tables`・`alter_table_add_column_with_limit`・`alter_table_in_single_txn`・`alter_table_drop_column_with_behavior`・`alter_table_rename_column`・`alter_table_rename`・`alter_table_set_schema`・`alter_table_add_named_unique_constraint`・`alter_table_add_named_primary_key`・`alter_table_set_not_null`・`alter_table_drop_not_null`・`alter_table_drop_expression`・`alter_table_set_default_expr`・`alter_table_add_check_constraint`・`alter_table_add_foreign_key`・`alter_table_drop_constraint`・`alter_column_type_with`・`create_enum_type_with_object_limits`・`alter_enum_type_add_value`・`drop_enum_type`・`create_view_with_object_limits`・`drop_view_with_behavior`・`create_index_bound_with_arith`・`drop_index`・`create_or_replace_view_checked` |
| `storage.rs` | `permit` | `begin_write_txn_for`・`begin_maintenance_txn` ×2・`begin_background_job_txn`・`begin_replica_apply_txn`・`begin_partitioned_chunk_txn`・`begin_rebuild_txn` ×2・`acquire_writer_permit`・`begin_explicit_write_txn_nowait_for` |
| `storage.rs` | `redb` | `begin_write_txn_for`・`begin_maintenance_txn`・`begin_background_job_txn`・`begin_replica_apply_txn`・`begin_partitioned_chunk_txn`・`begin_rebuild_txn`・`begin_write_txn_raw`・`begin_explicit_write_txn_nowait_for` |
| `storage.rs` | `Statement` | `sync_before_writer`・`put`・`put_batch` |
| `storage.rs` | `FileAdmin` | `enable_change_log_inner`・`apply_unarchived_limit` |
| `tenant.rs` | `Statement` | `autocommit_txn` |
| `txn.rs` | `Statement` | `begin_write`・`begin_batch_write` |
| `catalog/function.rs` | `Statement` | `replace_function_with_limit`・`create_function_with_deps` |
| `catalog/legacy_id_migration.rs` | `OpenMigration` | `migrate_marks_with`・`assign_missing_identities` |
| `catalog/materialized.rs` | `Statement` | `create_materialized_view`・`replace_materialized_view_entities`・`drop_materialized_views` |
| `catalog/namespace.rs` | `Statement` | `create_schema_with_limit`・`drop_schema_gated`・`drop_schema_cascade_gated`・`rename_schema_gated` |
| `catalog/oid_alloc.rs` | `OidHeadroom` | `ensure_oid_headroom_with` ×2 |
| `catalog/oid_backfill.rs` | `OpenMigration` | `run_batch` |
| `catalog/oid_floor.rs` | `FileAdmin` | `publish_floor` |
| `catalog/role.rs` | `RoleSync` | `sync_login_names` |
| `catalog/sequence.rs` | `Statement` | `set_sequence_owner`・`create_sequence_with_object_limits`・`create_table_with_implicit_sequences`・`drop_sequence`・`alter_sequence`・`rename_sequence`・`set_sequence_value`・`next_sequence_value` |
| `catalog/txn_target.rs` | `Statement` | `run_catalog_write` |
| `catalog/ddl_export/restore_apply.rs` | `FileAdmin` | `apply_restore_directive` |
| `catalog/materialized/migration.rs` | `OpenMigration` | `migrate_matview_generations_with` |
| `catalog/role/bootstrap.rs` | `RoleSync` | `bootstrap_users_file` |
| `catalog/sequence/migrated_identity.rs` | `OpenMigration` | `assign_migrated_id_identity` |
| `constraint/rebuild.rs` | `begin_rebuild_txn` | `begin` ×4 |
| `core/ctas_exec.rs` | `Statement` | `begin_ctas_write_txn` |
| `core/matview_cleanup.rs` | `begin_partitioned_chunk_txn` | `matview_cleanup_cycle_inner` |
| `core/matview_exec.rs` | `Statement` | `execute_create_materialized_view`・`execute_refresh_materialized_view` |
| `core/matview_executor.rs` | `begin_background_job_txn` | `mark_failed_in_new_txn` |
| `core/matview_job.rs` | `begin_background_job_txn` | `run_materialization_job_inner` |
| `core/matview_resume.rs` | `begin_background_job_txn` | `resume_scan_page_inner` |
| `core/matview_startup_sweep.rs` | `begin_background_job_txn` | `startup_sweep_step_inner` |
| `core/schema_elements.rs` | `Statement` | `execute_create_schema_with_elements` |
| `core/view_instead_of.rs` | `Statement` | `autocommit_view_has_instead_of`・`execute_view_instead_of` |
| `sql/partitioned.rs` | `Statement` | `execute_cancel` |
| `sql/temp_rows.rs` | `TempStore` | `begin_write` |
| `sql/transaction.rs` | `Statement` | `begin_with_origin` ×2・`acquire_writer` ×2 |
| `storage/oid_floor_admin.rs` | `FileAdmin` | `set_floor_in_txn` |
| `storage/restore_generation.rs` | `FileAdmin` | `advance_in_txn` |
| `storage/change_log/archive.rs` | `begin_maintenance_txn` | `maintenance_commit` |
| `storage/change_log/disable.rs` | `FileAdmin` | `disable_in_txn` |
| `storage/change_log/incremental.rs` | `redb` | `replay_segments` ×2 |
| `storage/change_log/oracle.rs` | `redb` | `verify_log_replay_from` |
| `storage/change_log/promote.rs` | `FileAdmin` | `promote_in_txn` |
| `storage/change_log/replica_apply.rs` | `begin_replica_apply_txn` | `apply_replicated_records` |
| `tenant/partitioned_dml.rs` | `Statement` | `finalize_cancel` |
| `tenant/partitioned_dml.rs` | `begin_partitioned_chunk_txn` | `chunk_loop` |

文の区間に決定を置く関数。`Check` は区間を張る関数で、ゲートが評価した要求を置く:

| 決定を置くファイル | 値 | 関数 |
| ---- | ---- | ---- |
| `core.rs` | `JudgedPerStatement` | `begin_implicit_transaction`・`begin_sync_section_transaction`・`begin_implicit_transaction_for` |
| `core.rs` | `Check` | `begin_bound_write`・`run_after_writer`・`execute_prepared_in_txn_unscrubbed`・`execute_sql_in_session`・`execute_sql_in_txn` ×2・`acquire_copy_writer`・`commit_copy_in_with_target` |
| `core.rs` | `NoAclSubject` | `require_table_write_privilege`・`parse_tokens_gated`・`begin_copy_autocommit`・`begin_copy_active_inner`・`copy_commit_requirement` |
| `core.rs` | `JudgedPerChunk` | `require_partitioned_write_privilege` |
| `core.rs` | `JudgedByCaller` | `execute_parsed_in_session`・`execute_parsed_in_txn_expecting` |
| `core.rs` | `WriterHeld` | `commit_copy_in_with_target` |
| `core/matview_subject.rs` | `Check` | `restore_refresh_materialized_view_unscrubbed` |
| `core/plpgsql_host.rs` | `Check` | `run_tokens` |
| `core/restore_definition.rs` | `Check` | `restore_definition_unscrubbed` |
| `sql/privilege_gate/write.rs` | `NoRelation` | `after_writer`・`prepared_after_writer`・`not_needed` ×2 |
| `sql/privilege_gate/write.rs` | `NoAclSubject` | `prepared_after_writer`・`not_needed` |
| `sql/privilege_gate/write.rs` | `JudgedPerChunk` | `not_needed` |
| `sql/privilege_gate/write.rs` | `TempOnly` | `not_needed` ×2 |
| `sql/privilege_gate/write.rs` | `JobRecord` | `not_needed` |
| `sql/privilege_gate/write.rs` | `JudgedPerStatement` | `not_needed` |
| `sql/privilege_gate/write.rs` | `OpenCursor` | `not_needed` |
| `sql/privilege_gate/write.rs` | `JudgedInBody` | `not_needed` |

決定を置くときは、照合するビューの定義も値で渡す。定義が無いと渡して置く箇所の数（試験がファイルごとに突き合わせる）:

| 控えが無い区間のファイル | 件数 |
| ---- | ---- |
| `core.rs` | 11 |

占有の直後の、束縛ロールの実在確認（Issue #4354・#4713）。`storage.rs` で占有か redb の書き込みを直に始める関数の
全部を並べ、試験がソースと突き合わせる。「確かめる」は、本体の直下（条件の外）の呼び出しで、それより前に `return` が無いことまで見る:

| 占有の入口 | 束縛ロール | 確かめ方、または確かめない理由 |
| ---- | ---- | ---- |
| `begin_write_txn_for` | 確かめる | 目的が `Statement` のとき、権限の要求より先に確かめる。`Internal` と一時表専用の DB は文の権限で動かないため対象外 |
| `begin_explicit_write_txn_nowait_for` | 確かめる | 同上 |
| `begin_partitioned_chunk_txn` | 確かめる | 文のチャンクは引数で受け取った現在ロールの実在をチャンクごとに確かめる（権限は本体が判定する）。削除されていれば権限の剥奪と同じ止まり方。裏の処理のチャンク（`ChunkRole::Internal`）は文の主体を持たないため対象外 |
| `begin_maintenance_txn` | 確かめない | 保守の処理。利用者の文の行を書かない |
| `begin_background_job_txn` | 確かめない | 裏の処理。ロールに束縛したセッションの主体を持たない |
| `begin_replica_apply_txn` | 確かめない | レプリカの適用。利用者の文が無い |
| `begin_rebuild_txn` | 確かめない | 一意キー索引の作り直しと GIN 索引の分割。利用者の行を変えない。この後の文の占有で確かめる。成功した後の GIN の段は、直前の文が判定済みで、利用者の行を変えず返さない |
| `acquire_writer_permit` | 確かめない | permit を取るだけで、上の入口の中からだけ呼ぶ |
| `begin_write_txn_raw` | 確かめない | redb の write txn を開くだけで、上の入口の中からだけ呼ぶ |

複数文の暗黙 Tx と `Sync` 区間の開始（`begin_implicit_transaction`・`begin_implicit_transaction_for`・
`begin_sync_section_transaction`）は、区間へ現在ロールを渡さない。中の文は 1 つずつ入口で確かめ直し（Tx がロールの定義を
変えた後は write txn、それ以外は最新の確定済み）、先頭の `RESET ROLE` で戻れるようにする。
占有の前にも束縛ロールの実在を確かめるのは `Sync` 区間の開始だけで（Issue #4713）、複数文の暗黙 Tx は、中の文の入口で確かめる。
書き込みの前の暗黙 Tx は、読み取りの権限を文の時点だけで判定する（Issue #4675）。

### `LOCK TABLE` の権限（Issue #4675）

SQL-38・SQL-40 ポインタ。判定は `sql/privilege_gate/lock.rs` の `check_lock_target` で、`core/lock_exec.rs` が占有の前後に
呼ぶ。規則は `postgres:17.11` の実測に合わせる。

| モード | どれか 1 つを表単位で持てばよい権限 |
| ---- | ---- |
| `ACCESS SHARE` | `SELECT`・`INSERT`・`UPDATE`・`DELETE`・`TRUNCATE`・`MAINTAIN` |
| `ROW SHARE`・`ROW EXCLUSIVE` | `INSERT`・`UPDATE`・`DELETE`・`TRUNCATE`・`MAINTAIN` |
| `SHARE UPDATE EXCLUSIVE`・`SHARE`・`SHARE ROW EXCLUSIVE`・`EXCLUSIVE`・`ACCESS EXCLUSIVE`（既定） | `UPDATE`・`DELETE`・`TRUNCATE`・`MAINTAIN` |

- 所有者・所有者の権限を継承するロール・初期ロール・運用者は、どのモードも取れる（初期ロールと運用者は、`SET ROLE` の間は
  切り替え先のロールで判定する。Issue #4676）。列だけの付与・`REFERENCES`・`TRIGGER` は
  数えない。束縛の無い主体は、ほかの文と同じく判定しない。
- 対象は書かれた順に 1 つずつ、SCHEMA の `USAGE` → 存在 → 種別 → 権限の順で判定し、最初の拒否で止まる。matview・索引は
  権限に関係なく `42809`。SCHEMA の名前だけは、文の全部を解析時に先に解決する（下の差の表）。
- SCHEMA の `USAGE` は実行者に課す。
- ビューも対象にできる（以前は `42809`）。ビュー自身を実行者の権限で、本文が読む表・ビューをそのビューの所有者の権限で、
  同じモードの表に当てる。本文の判定はほかの文と同じ（上の「ビューの本文の権限」）で、副問い合わせ・JOIN・`LATERAL`・CTE・
  集合演算の対象を含む。確かめられない物が本文にあれば拒否する。
- ビューの本文の表は、構文解析の結果から集める（`sql/allowlist.rs` の `stored_view_body_relations`）。
- ビューの所有者が初期ロールなら、所有者へ `SET ROLE` で切り替えた主体が実行しても、本文は初期ロールの権限で判定する（matview の
  `REFRESH` と同じ）。切り替えた主体が直接書いた対象は、切り替え先のロールの付与だけで判定する。

PostgreSQL 17 との差:

| 形 | PostgreSQL 17 | エンジン |
| ---- | ---- | ---- |
| `READ ONLY` の Tx の `LOCK TABLE` | 弱いモードは成功。権限不足・不在は `42501`・`42P01` | すべて `25006`（先に返る） |
| 一時表への `LOCK TABLE` | 所有者は成功 | `0A000` |
| 同じ Tx で DDL（`GRANT`・`OWNER TO` を含む）を積んだ後の `LOCK TABLE` | 未確定の状態で判定する | `0A000`（以前から） |
| SEQUENCE への `LOCK TABLE` | `42809` | `42P01`（`TRUNCATE` などと同じ。権限には依らない） |
| matview を読むビュー | 本文の matview は判定しない | そのビューを作れない（`42P01`。以前から） |
| 権限の無い表の後ろに、無い SCHEMA の名前を書いた `LOCK TABLE` | 先頭の表の `42501` | `3F000`（SCHEMA の解決が権限の判定より先） |
| 占有を待つ間に対象の SCHEMA が `DROP` された `LOCK TABLE` | `3F000` | `42P01` |
| 占有を待つ間に対象の SCHEMA が `RENAME` された `LOCK TABLE` | `3F000` | 成功（解決済みの同じ表を指す） |
| 占有を待つ間に、`search_path` で解決した表の SCHEMA の `USAGE` が取り消された `LOCK TABLE` | `42P01` | `42501` |
| 所有者自身の権限を `REVOKE` した表 | 所有者の `LOCK` も `42501` | 成功（[role-privilege-model.md](role-privilege-model.md) の P11。所有者は暗黙に全権限を持つ） |
| 本文が読む表を集め切れないビュー（`SELECT` が `42601` か `42P01` で失敗するものだけ） | 所有者が全部の表の権限を持てば成功 | 所有者が全部の権限を持っていても `42501` |
| 複数文の簡易クエリの `LOCK TABLE`（`BEGIN` なし） | 受理する | `25P01` |
| 拡張クエリで、`INSERT` などと同じ `Sync` の区間に入れた `LOCK TABLE`（`BEGIN` なし） | `25P01` | 受理する（区間の暗黙 Tx の中で実行する） |

テスト: `table_rls/sql40_lock_table_privileges.rs`。2 つの判定の間の変化は `core/writer_precheck_tests.rs`、wire は
`wire_proto/sql40_authorize_before_writer.rs`・`wire_users_file_bootstrap.rs`・`wire_scram_catalog_role.rs`（初期ロールが所有するビュー）。

### 拡張クエリの Parse の権限の順番（Issue #4532）

SQL-40・RLS-12 ポインタ。参照する表に権限を持たないロールへの応答は、列の型や有無によらない。そのために、成功した文だけでなく
失敗した解析にも権限の判定を掛ける（`core/failed_parse_gate.rs`）。

判定の順番は次のとおりで、最初の拒否を返す。

1. 字句の誤りと、SCHEMA の名前の解決の誤り（不在の SCHEMA と他テナントの SCHEMA は、どちらも `3F000`）
2. `search_path` の参照ゲート（`public` が見えない path の未修飾名は `42P01`。表を引く前に見つかった構文の誤りだけは `42601` のまま）
3. SCHEMA の USAGE（`42501`）。成功する Parse にも掛ける
4. 参照する relation のどれかに、権限を 1 つも（列単位の付与・所有者・PUBLIC・INHERIT の閉包を含めて）持たない（`42501`）
5. 元の誤り（`42601`・`42883`・`42703`・`0A000`・`42P01` など、種類を問わない）。成功する Parse は、文が要求する権限の検査

- **4 で文の種類ごとの権限を見ない理由**: 失敗した文は、どの権限をどの列に要求するかを決められない。権限を 1 つでも持つロールの
  応答は変えない。ビューは、利用者にはビュー自身の権限を、ビューの所有者には本文が読む物の権限を、同じ基準で求める
  （「ビューの本文の権限」）。
- **判定の時点**: 失敗した解析と、準備した文の解決し直し・Describe・Bind の判定の時点は、次のとおり選ぶ。この選び方は `core/acl_points.rs` の
  `AclPoints` に置き、複数の時点で判定する文は、すべての時点で権限を満たすときだけ元の誤りを返す。成功した文の時点は次の
  「占有を取る前の明示 Tx の読み取り」のとおりで、書き込みは占有の後の再判定も判定する。
  - DDL を積んだ明示 Tx: その Tx の書き込みだけ（未 commit の `GRANT`・`REVOKE` を反映する）。
  - Parse と自動コミットの文: 最新の状態だけ。
  - 占有を取る前の明示 Tx の Describe・Bind と、その中の解決し直し: `BEGIN` の時点と最新の両方。最新のカタログで実行する文（静的な
    `EXPLAIN`・`USING PLAN`）は最新だけ。
  - 占有を取る前の明示 Tx の簡易クエリ: 読み取りの文・書き込みの文・行ロック句を持つ文とも `BEGIN` の時点と最新の両方（書き込みの文の成功した分は、占有の後の
    再判定が最新を見る）、静的な `EXPLAIN` は最新だけ。解析に失敗した文は字句で静的な `EXPLAIN` を見分け、ほかは両方で判定する
    （`plan`・`share` などの語を名前に使う静的な `EXPLAIN` は両方になる。拒否が増える側）。SCHEMA の USAGE は、成功した文と同じく名前の解決の判定を使う。
  - 占有を取る前の明示 Tx の `MERGE` の束縛の失敗は、占有を取った直後と同じ要求を最新でも判定し、満たさなければ `42501`。判定の内容と順も占有の後と同じで、
    権限を満たし、控えた定義が変わっていれば束縛の誤りでなく `40001`（束縛の誤りは、拒否することになる定義から出ているため返さない）。
  - 占有を取る前の明示 Tx の `COPY ... FROM STDIN` の開始は、表・列の権限を `BEGIN` の時点と最新の両方で判定する（SCHEMA の USAGE は最新だけ）。
  - 準備した文の Execute の直前は、権限、参照先の同一性の順に判定する。権限は、今の定義と、束縛のときに展開した本文の両方で判定する。権限を満たさなければ権限の判定の応答を返し、満たして参照先が
    Bind の時点と変わっていれば `0A000`（`BEGIN` の後の定義の変化は、次の「占有を取る前の明示 Tx の読み取り」の `40001`）。
  - 占有を取る前の明示 Tx の、実行する `EXPLAIN` の読み取りの文は、素の `SELECT` と同じく `BEGIN` の時点の定義で検証・計画・実行する
    （`USING PLAN` と、採番する走査を含むデータを書く文は含まない）。
  - 占有を取る前の明示 Tx で、実行しない `EXPLAIN` が `BEGIN` の時点と最新の両方で検証に失敗するときは、権限を判定する時点（最新）の誤りを返す。
- **占有を取る前の明示 Tx の読み取り**（Issue #4726。SQL-39・SQL-40・RLS-12 ポインタ）: 行は `BEGIN` の時点から返すが、権限は `BEGIN` の時点と
  文の開始時点の確定済みの状態の両方で満たすときだけ通す。静的な `EXPLAIN` は最新だけ。開始の時点を読む読み取り専用の暗黙 Tx
  （開始の時点のスナップショットを保つ形）も同じ扱いにする。占有を最初の書き込みまで遅らせる暗黙 Tx（読み取り専用を含む。
  Issue #4675）は、表の権限の判定と行の読み取りを文の開始時点のスナップショットで行うので対象にしない。静的な `EXPLAIN`・
  修飾名の SCHEMA の解決と `USAGE`・関数の `EXECUTE`・`current_schema` 系は、明示 Tx と同じく別に最新の確定済み状態を読む
  （`SessionTransaction::read_source` の `StatementSnapshot` の 1 か所で分ける）。
  - 順番: ロールの存在（`42501`）→ 両方の時点の権限（`42501`。最新で無い表は `42P01`）→ 文が名前を書いた関数の `EXECUTE`（`42501`）→ 参照する relation（ビューの参照先を含む）の定義の版
    （変わっていれば `40001`）→ SEQUENCE の現在値（未定義は `55000`）。権限の無い主体には、定義の変化を知らせない。
    例外: 文の中で呼ぶ SEQUENCE の関数（`currval` など）の権限は実行のときに判定するので、表の定義の版（`40001`）が先に返ることがある（どちらも拒否で、行は返らない）。
    占有の後のビューの定義の照合（下の「ビューの定義の照合」。Issue #4675）も権限の後で、同じ `40001` になる。
  - 判定は `sql/privilege_gate/read.rs` の `require_at_statement_start`、版の照合は同じファイルの `require_unchanged_definitions` の 1 か所。
    準備した文（`COPY TO` を含む）は、時点ごとに SCHEMA の `USAGE` → 表の権限を判定し、両方の時点を通した後に版を照合する
    （`core/temp_route.rs` の `check_prepared_acl_by_point`）。
    カーソルの `FETCH` は判定し直さない。行ポリシーの時点は Issue #4733 で扱う。
  - 同じ Tx の未 commit の変更があるとき（書き込みの占有を持つ・DDL を積んだ Tx）は、その Tx の状態だけで判定する。権限を強制しないセッションには掛けない。
  - ACL を引かない主体（運用者・初期ロール）は権限が `BEGIN` の後に変わらないので、削除・定義の変更の応答はこれまでと同じ
    （簡易クエリは版を照合しない。拡張クエリは、以前からの同一性の照合の `0A000` のまま）。ビューの本文の権限は参照する側が誰でも要るので、`BEGIN` の時点に在ったビューが残る文は最新でも判定する。
  - 版が進む操作: 列の追加・削除・改名・型と既定値と `NOT NULL` の変更、`CHECK`・一意・主キー・外部キーの制約の追加と削除、一意索引の作成と削除、
    表の改名と SCHEMA の移動、ビューの作成と置き換え、`DROP` して作り直す操作。進まない操作: 行の書き込み（最初の書き込みと `COPY FROM` を含む）、
    `TRUNCATE`、`GRANT`・`REVOKE`、所有者の変更、一意でない索引の作成と削除、ポリシーと RLS の指定、`REFRESH MATERIALIZED VIEW`。
  - **制限**: 行の見え方に関係しない定義の変更（既定値・制約・一意索引など）でも、その後の同じ Tx の読み取りは `40001` になる。表の定義に作成を
    区別する情報が無いので、列の定義だけの比較では、同じ形で作り直した表と列を見分けられない。
  - SEQUENCE は版を持たない。名前の権限を両方の時点で判定する（読む値はセッションの値で、`BEGIN` の時点の行ではない）。
    ただし単独形の `SELECT lastval()` は、対象がセッションの値から決まるので、最新の権限だけで判定し、`BEGIN` の後の付与も効く。
  - 後から付与した権限: 表・列の権限（メンバーシップ経由を含む）の後の `GRANT` は、開いている Tx の後の文には効かない（`BEGIN` の時点にも
    要るため）。PostgreSQL 17 との差。関数の `EXECUTE` は最新だけで判定するので後の付与が効く。SCHEMA の `USAGE` の後の付与は、簡易クエリの
    表の読み取りでは効き（名前の解決の時点で判定する）、拡張クエリでは `BEGIN` の時点でも要るので効かない。
  - 準備した文: Tx の外で解析した文も、Tx の中の Bind は両方の時点で判定する。組み込みの利用の実行入口が負う前提は変えていない
    （上の「実行入口（`execute_parsed_in_*`）の責務」）。
  - ビューの定義の照合の合計バイト数の上限（256 KiB。超えると `54000`）は、この照合にも掛かる。権限の判定には合計の上限が無いので、
    参照するビューの定義の合計が上限を超える文は、明示 Tx の中の読み取りでは権限を持っていても `54000` になる（拡張クエリは以前から同じ）。
  - PostgreSQL 17.11 との比較（`READ COMMITTED`・`REPEATABLE READ`・`SERIALIZABLE` で同じ結果。`BEGIN` の後に別の接続が確定した変更に
    対する、次の文の応答）:

    | `BEGIN` の後の変更 | PostgreSQL 17 | 本 DB（権限を判定するロール） |
    | --- | --- | --- |
    | 表・列の権限、メンバーシップの取り消し | `42501` | `42501` |
    | 表・列の権限、メンバーシップの付与 | 通る | `42501`（差） |
    | SCHEMA の `USAGE` の取り消し | `42501` | `42501` |
    | 関数の `EXECUTE` の取り消し | `42501` | `42501` |
    | 表の削除・改名 | `42P01` | `42P01` |
    | 列の追加などの定義の変更 | 通る（新しい定義） | `40001`（差） |
    | 表の作り直しと再付与 | 通る（新しい表。0 行） | `40001`（差） |

    宣言済みカーソルの `FETCH` は判定し直さない。中断した portal の続きの Execute は、本 DB では取り消しの後に `42501` になる
    （PostgreSQL 17 は続きを返す。差）。
  - 1 文あたりの追加時間（release ビルド。1 行の表とそのビュー、`SELECT` の権限を持つロール、1 回の `BEGIN` の中で繰り返す文の中央値。
    1 回の `BEGIN` で 200 文を 40 回繰り返す。共有の計測機で負荷あり。変更前後を交互に 3 回ずつ。運用者の文の追加時間は
    測っていない）: 簡易クエリは表が約 20 µs から 26 µs（+6 µs）、ビューが約 32 µs から 49 µs
    （+17 µs）。拡張クエリと、ロールに束縛しないセッションは差が測れなかった。
- **対象の表の集め方**: 成功した Parse と同じ関数（`sql/privilege_gate/read.rs` の `gate_targets`。上の「実行する構文木から集める対象」の
  3 つの和）を使う。失敗した解析は途中で止まるので、それまでに解決した名前に、`$n` を仮の値に替えて解析し直した記録と、
  `$n` の型の推論が列の型を引いた表を足す（推論は構造検証より前に列の型で失敗しうるため、型を引いた表は必ず対象にする）。
- **再解析**: Bind・Describe(S) の中の再解析・束縛の失敗にも同じ判定を掛ける（取り消しの後に型の変化を返さない）。再解析に成功し、
  `$n` の型か結果列が準備した時点と合わない文（`SET search_path` で別の表へ移った場合など）は、準備した時点の表と新しい表の両方の権限を
  判定してから誤りを返す。新しい表の権限で決まった `42501` は、準備した時点の表で判定し直さずに返す。DDL を積んだ Tx で、準備した時点の型のまま計画し直す場合の誤りも同じ。
- **簡易クエリと `COPY`**: 簡易クエリ（自動コミット・明示 Tx・PL/pgSQL の本体の文）の解析の失敗と、`COPY` の検証の失敗も、同じ判定を
  同じ順番で通す（`parse_tokens_gated`・`validate_copy_gated`）。判定するのは失敗した文だけで、成功する文の処理は増えない。
- **一時表を持つセッション**: 一時表の名前を含む文も同じ判定を通し、対象から一時表だけを除く。永続の表と一時表を混ぜた文の拒否
  （`0A000`）も、権限の判定の後に返す。一時表だけを読み書きする文の誤りは変わらない。
- **本体のデータ変更 CTE**: `DO`・関数・トリガの本体の検証は、データ変更 CTE を含む文だけをカタログ付きで解析する。実行する主体が
  参照先の権限を持たない文は、検証の結果を見せずに分類を実行の時点へ延ばし、実行するときにその時点の権限で判定と検証をやり直す
  （`plpgsql/embedded.rs` の `classify_deferred`）。権限がまだ無ければ `42501`、得ていれば最初から権限を持つロールと同じ結果に
  なる。実行しない文は誤りにならず、`EXCEPTION` 節はほかの権限の誤りと同じく捕まえられる。権限を持つロールの検証の誤りと、それが
  出る時点は変わらない。検証は `search_path` を見ずに未修飾名を `public` の表として引くので、延ばすかどうかは `public` の表で決める。
  実行の時点の判定と分類は、実行が使う表（`search_path` で解決した表）で行う。その表の権限があれば、`public` の同名の表に権限が
  無くても成功し、応答は `public` の表の列の有無・型によらない。参照先が一時表なら、本体の外のデータ変更 CTE と同じ `0A000`。
- **消えた表と権限の順番**: 参照する表が消えた文も、SCHEMA の USAGE と残っている表の権限を先に見る。どちらも満たすときだけ
  `42P01` を返す（Bind・Describe(S)・占有の後の再判定を含む。`privilege_gate/read.rs` の `evaluate_in_txn`）。
- **カタログを引いたかの記録**: 元の誤りをそのまま返してよいのは、解析がカタログを 1 度も引いていない場合だけ。永続のカタログの
  照会口は、取り出すと必ず記録が付く型で包む（`sql/temp_catalog.rs` の `RecordedCatalog`）。
- **占有の後の再判定との関係**: 失敗した文は占有を取らないので、文の区間に要求を置かず、外側の区間の要求も変えない。占有を待つ間に
  参照する表が消えたときも、残っている表のどれかに権限を 1 つも持たなければ、`42P01` でなく `42501` を返す（変更が文の前に確定して
  いたときと同じ応答にする）。成功した文が
  置く要求は、入口の判定が `gate_targets` と同じ集め方で集めた表から作る（「占有の後の再判定」）。
- **`BEGIN` の後に消えた表**: 明示 Tx の簡易クエリの書き込みは、最新のカタログで解析し、`BEGIN` の時点の権限を先に判定する（失敗した文は最新の権限も見る。上の「判定の時点」）。その間に別の
  接続が消した表は、権限の無いロールには `42501`、権限のあるロールには `42P01` になる。
- **DDL を積んだ Tx のビュー**: ビューを読む文だけが受ける形の拒否（`0A000`）も、権限の判定の後に返す。
- **同じ Tx で作った表**: 権限の読み取り元にまだ無い表は、成功する文の判定と同じ `42P01` になる。権限を判定される主体では、型の誤りの
  ある文も `42P01` になる（「権限を 1 つでも持つロールの応答は変えない」の例外）。
- **中断と資源の上限**: 判定の途中の文の取り消しと期限（`57014`）・Tx の時間の上限（`54000`。#4711）・読み取りの失敗は、判定を続けずに
  そのまま返す。Tx の時間の上限は、実行中の文（本体の文・`COPY`）の判定にだけ効く（#4711）。対象の表を集める途中でほかの資源の上限（`54xxx`）に達した文は、集めた表の権限を判定した後に上限の誤りを返す。
- **対象外の主体**: ロールに束縛しないセッションは判定しない。運用者と初期ロールも、権限が効いている間は同じ。

| ロール | PG 17.11 の Parse | 本実装の Parse |
| ------ | --------------------- | -------------- |
| SCHEMA の USAGE なし・表の権限あり | `42501`（型の合否・列の有無によらない） | `42501` |
| USAGE あり・表の権限なし | 型の誤りは `42883`、無い列は `42703`。合う文は成功し、後の段が `42501`（下の表） | `42501` |
| 権限を 1 つでも持つ | 同上（列単位の権限で足りる文は Execute まで成功） | 型の合わない文は `42601`。無い列との比較は成功し、Describe(S) が `42703` |

PG は表の権限を Parse で見ないため、表の権限の無いロールにも型の誤りを返す。本実装は Parse で表の権限を見るので
（role-privilege-model.md の「拡張クエリは Parse でも検査する」）、失敗する文も同じ `42501` にする（意図的な差）。

- **構文の誤り**: 名前の解決の後に見つかる構文の誤り（`42601`）も、4 までの拒否が先になる。例外は、解析も `$n` の型の推論も表を引かないまま
  構文だけで失敗し、字句の走査が表の名前を認識しない文で、`42601` のまま。カタログを引いていないので、応答は表・列の有無や型によらない。
- **`public` の無い `search_path`**: 参照ゲートを先に返すため、束縛ロールの解析の誤りは `42P01` になる（権限のあるロールも同じ）。
  PG 17.11 も、型の合わない文は表の権限の有無によらず Parse が `42P01`。表を引く前に見つかる構文の誤り（`SELECT id, FROM t` など）は、PG と
  同じく `42601` のまま返す。本実装が受理しない位置の `$n`（`LIKE $1` など）も表を引く前に分かるので `42601` になる（PG は受理する形なので `42P01`）。表を引いた後に見つかる構文の誤りは `42P01` になり、PG の `42601` と違う。表を引いた後の誤りは、
  種類によらず参照ゲートを優先する。

PG 17.11 の段ごとの応答（2026-12-31 に `postgres:17.11` で実測。拡張プロトコルのメッセージを 1 通ずつ送り、Flush で応答を
分けた。取り消しは別接続で確定。197 件中 92 件が一致し、PG が `42501` で拒否して本実装が通すものは 0 件。文は `SELECT`・`INSERT`・`UPDATE`・`DELETE`・`TRUNCATE`・`EXPLAIN`・`DECLARE`。`COPY` は
次の段落）と、本実装の差。本実装も同じ手順で wire-server の応答を実測した。本実装の主体は、`--users` の行から作る
初期ロール（全権限を持つ）ではなく、`SET ROLE` で切り替えた権限の無いロール。

| 状況 | PG 17.11 | 本実装 |
| ---- | -------- | ------ |
| USAGE なし（表・列の有無、型の合否によらない） | Parse が `42501` | 同じ |
| USAGE なしの `TRUNCATE` | Parse〜Describe(P) は成功し、Execute が `42501` | Parse が `42501` |
| 無い SCHEMA | Parse が `42P01`（`TRUNCATE` は Execute が `3F000`） | Parse が `3F000`（既存の差） |
| USAGE あり・表の権限なしの `SELECT` | Parse・Describe(S) は成功し（列も返る）、Bind が `42501` | Parse が `42501` |
| 同じく書き込み・`EXPLAIN`・`DECLARE` | Describe(P) まで成功し、Execute が `42501` | Parse が `42501` |
| Parse の後に USAGE を取り消し: Describe(S) | 結果列を持つ文は `ParameterDescription` の後に `42501`。持たない文は成功 | どちらも `42501` だけ |
| 同: Bind | `42501`（`TRUNCATE` は Execute） | `42501` |
| Parse の後に表の権限を取り消し: Describe(S) | 成功（列も返る） | `42501` |
| 同: Bind・Execute | `SELECT` は Bind、ほかは Execute が `42501` | Bind が `42501` |
| Bind の後に USAGE か表の権限を取り消し: Execute | 成功。`TRUNCATE` はどちらも、`DECLARE` は表の権限のときに `42501` | `42501` |
| 失敗した Tx の Describe(S)（取り消しの有無・時点によらない） | 結果列を持つ文は `25P02`、持たない文は `ParameterDescription`＋`NoData` | 同じ。Parse の時点で Describe できない主体の、`$n` を持つ文などだけは `25P02` |

簡易クエリ（`COPY` を含む）・Parse の後の `SET search_path` で別の表へ移った文・`public` の無い path も、同じ日に 343 件を比べた。174 件が
一致し、PG が `42501` で拒否して本実装が通すものは 0 件。PG は表の権限の無いロールにも型・列・構文の誤りを返し、本実装は `42501` を返す。

差はどれも本実装が早い段で拒否する側で、権限の無い主体に列の情報を返さない・取り消しを Execute の直前まで反映するための
意図的なもの（無い SCHEMA の SQLSTATE の差を除く）。表に無い差は、権限によらない型・列の誤りの SQLSTATE と返す段、列単位の
付与だけのロールの `EXPLAIN`・`DECLARE`（PG は受理または後の段の誤り、本実装は Parse が `42501`）で、この Issue では変えていない。

- テスト: `sql_t40_up/sql4532_parse_privilege.rs`（時点ごとの比較は `failed_steps_after_begin_use_the_same_points_as_successful_ones` と
  `failed_simple_statements_in_a_transaction_use_the_same_points_as_successful_ones`）。成功と失敗で集める表が一致することは `core/failed_parse_gate.rs`。失敗した文が文の区間を
  変えないことは `core/writer_recheck_tests.rs`。Parse の後の取り消しは `core/schema_acl_tests.rs`・
  `sql_t40_up/sql4040_*`・`wire_sql/wire_schema_usage_extended.rs`・
  `wire_proto/wire11_failed_txn_describe_statement.rs`。

## ゲート対象外・特例の経路

| 経路 | 扱い | 根拠・理由 |
| ---- | ---- | ---------- |
| 一時表 | `CreateTempTable`（`sql::ddl::execute_create_temp_table`）はゲート対象外。`DROP TABLE` の一時表のみ分岐もゲートを通らない。`SessionRouted`（一時表だけを参照する文を一時コアへ回す `core/temp_route.rs`）も同様 | セッション内で閉じ、共有カタログを変更しないため（[temp-table.md](temp-table.md)） |
| `SET`／`SHOW`（search_mode・TimeZone・search_path） | DDL ゲートなし。セッション状態のみを変える | 作用がセッションに閉じる |
| `setval`／`lastval` | `SequenceFunction`。DDL ゲートなし。ACL で判定すべき主体（束縛済みかつ所有者相当でない）には SEQUENCE の ACL を判定する（`setval`=UPDATE、`lastval`=USAGE か SELECT。Issue #2235） | 作用が呼び出し元テナントに閉じる（コード中の設計記録参照）。判定は `sql/object_privilege.rs` |
| `nextval`／`currval`（INSERT の VALUES・DEFAULT） | `tenant::assign_sequence_values` が採番の前に SEQUENCE の ACL を判定する（`nextval`=USAGE か UPDATE、`currval`=USAGE か SELECT）。SERIAL・IDENTITY・`OWNED BY` 済みの列 DEFAULT の暗黙の採番は免除（SQL-40 (6)(a)）。採番文脈（`SequenceScope`）が主体を運び、セッションの無い経路は検査しない | Issue #2235（設計記録 `role-privilege-model.md` §14） |
| UDF・`LANGUAGE sql\|plpgsql` 関数の呼び出し | 文の実行区間の頭で `core.rs::function_acl_scope` が EXECUTE を持たないカタログ由来の関数キーの集合を張り、解決点（`udf_call::bind_call` の宣言的 UDF 展開・`routine_fold` のルーチン呼び出し・`function_scan::plan`）で `42501` にする。新規の関数は PUBLIC が EXECUTE を持つ（既定） | Issue #2235（§14 S5・S7）。wire-server が core の外で行う INSERT 値・UPDATE／DELETE 述語の束縛は未結線（既知の差） |
| COPY の一時表 | ゲート対象外 | セッションの所有物。永続表の COPY は上の「COPY」節 |
| `SHOW`／`CANCEL PARTITIONED DML` | 書き込みゲートの対象外 | ジョブ表だけを読み書きし利用者の行に触れない（ロール単位のジョブ所有はスコープ外） |
| トリガ起点の内部書き込み・FK の参照アクション | 呼び出し元の権限を検査しない | 所有者実行の意味（PostgreSQL と同じ）。文の入口で対象表を判定済み |
| `LOCK TABLE` | 解析の段の書き込みゲートの対象外。実行時に `sql/privilege_gate/lock.rs` が判定する | 上の「`LOCK TABLE` の権限」節（Issue #4675） |
| UDF の呼び出し | DDL 権限の無いセッションでも呼べる（ACL の EXECUTE は別軸で、束縛ロールにだけ課す。次の行）。本体は呼び出し元の権限・可視性で実行し `SECURITY DEFINER` は拒否 | 根拠テスト `crates/engine/tests/sql_t40_up/sql67_function_privileges.rs` |
| `search_path` の参照ゲート | `sql/search_path.rs` の `is_ddl_head`（先頭が CREATE／DROP／ALTER／REFRESH）かつ権限なしのときは参照走査を飛ばし、存在判定より前に `42501` を返す契約を保つ。所有者の経路がある `ALTER ... OWNER TO` と `REFRESH MATERIALIZED VIEW` は、束縛ロールなら走査する。`REFRESH` は、DDL 権限の無い主体の名前解決の失敗を `42501` に揃える（`core.rs` の `mask_refresh_name_error`。Issue #4665） | 存在オラクル防止 |
| NoSQL（HTTP `POST /v1/query`） | `create_table`／`alter_table`／`drop_table` の op だけがトークン列として SQL 表層と同じ実行器へ到達する（`http/query/ddl.rs`。第 2 の判定は無い）。それ以外の DDL 相当の op は `classify_op` の許可リストで `0A000` | `http/query/gate.rs`・`op.rs` |
| engine の Rust API | `Storage::create_table`／`delete_table` 等の `PolicyContext` を取らない生 DDL はゲートを持たない。SQL 表層からはゲート通過後にだけ到達する | `catalog.rs` の doc コメント。移行先で扱う |

## 権限ゲート以外の `42501` 発生源

`42501` は DDL 権限だけの SQLSTATE ではない。次はテナント境界・依存制約由来で、権限ビットとは独立に発生する。

| 発生源 | 内容 |
| ------ | ---- |
| `error_format.rs` の `ForbiddenTenantMismatch` / `tenant.rs` | テナント帰属不一致の書き込み拒否 |
| `TenantWriteError::ConflictTargetNotVisible`（`tenant.rs`・`sql/upsert_where.rs`） | UPSERT の衝突先が不可視な行 |
| `sql/schema_dependency.rs`（`SchemaDependencyForbidden`） | public と非 public の間をまたぐ依存の拒否 |
| `sql/exec.rs` ほか | 不可視行に関する `42501` の維持 |

## 存在オラクルへの配慮（現状）

権限ゲートがカタログ照会より前に評価されるため、権限の無い主体には対象の有無を問わず `42501` のみが返る。
他テナントの SCHEMA・FUNCTION 等はテナント単位のキーで構造上引けない。根拠テスト:
`crates/wire-server/tests/wire_cli/wire_ddl_permission_cli.rs`・`sql67_function_privileges.rs`・
`crates/wire-server/tests/http_nosql/nosql13_ddl.rs` 等。3 ケース（存在する・しない・他テナント所有）の網羅試験は Issue #1972 で追加した
（RLS-12・SQL-40 ポインタ）。守る不変条件は、束縛ロールの応答が「他テナントだけに在る名前」と「どこにも無い名前」で
完全一致すること（双子 DB のバイト一致）と、ゲート前置の経路（GRANT／REVOKE／SET ROLE／ロール DDL）で 3 ケースが
`42501` に揃うこと。自テナントに在る名前との差（束縛ロールの `42501` 対 `42P01`／`3F000`、SCHEMA 修飾の表 DDL と
拡張クエリの Parse 段）はテナント内の区別として許容する。根拠テスト:
`crates/engine/tests/table_rls/rls12_privilege_existence_oracle.rs`（応答）・
`crates/engine/tests/rls12_privilege_oracle_latency.rs`（応答時間の粗い確認。統計的ゲートではない）・
`crates/wire-server/tests/wire_sql/wire_privilege_oracle.rs`（ErrorResponse のフィールド集合）。

## DDL 文種と必要権限の表

実体は `DdlStatementKind::required_privilege`（網羅 `match`）。`ServerDdl` は `--ddl-allowed-users` による運用者権限。

| `DdlStatementKind` | 現在の必要権限 | 移行先（ポインタ） |
| ------------------ | -------------- | ------------------ |
| `CreateTable`・`CreateTableAs`・`CreateView`・`CreateMaterializedView`・`CreateIndex`・`CreateType`・`CreateSequence`・`CreateTrigger`・`CreateFunction` | `ServerDdl` | SCHEMA の CREATE（#2234） |
| `DropTable`・`AlterTable`・`RefreshMaterializedView`・`DropView`・`DropMaterializedView`・`DropIndex`・`DropType`・`DropSequence`・`AlterSequence`・`DropTrigger`・`CreatePolicy`・`AlterPolicy`・`DropPolicy` | `ServerDdl` | `ServerDdl` のまま（共有定義の変更は運用者権限。所有者は ACL 管理と `OWNER TO` だけ。§14 O2） |
| `CreateRole`・`DropRole` | `ServerDdl` | CREATEROLE（#1971） |
| `CreateSchema` | `ServerDdl` | データベース権限（#2234 以降） |
| `DropSchema`・`AlterSchema`・`DropFunction`・`AlterOwner` | `ServerDdlOrOwner`（運用者権限、または所有者を実行本体が write txn 内で検査） | 所有者のメンバーシップ継承（#2232） |

ゲート対象外または別判定: 一時表、`SET`／`SHOW`、`setval`、GRANT／REVOKE（`privilege_gate::bound_principal` による現在ロール束縛の判定）。

## 新規文種追加時の権限検査チェックリスト

- [ ] DDL に当たる文は、自動コミットの腕と明示トランザクション内の腕の**両方**で、カタログ照会・実行本体・`0A000`
  判定より前にゲートを呼ぶ（`DdlStatementKind` へ文種を足し、`required_privilege` の表と本書の「DDL 文種と必要権限の表」を更新したうえで `privilege_gate::require_ddl` を呼ぶ）。呼ぶ場所を `core.rs` の腕か実行本体かで揃え、
  `DropFunction` のような非対称を新たに作らない
- [ ] 構文検証（`validate_*_tokens`）はカタログ照会をしない契約を守る
- [ ] 新しい先頭キーワード（将来の GRANT／REVOKE／COMMENT 等）を持つ DDL は `sql/search_path.rs` の `is_ddl_head`
  へ追加するか、追加不要な理由を記録する（未追加だと権限なしで `42P01` が先に返り得る）
- [ ] 一時表のように意図的にゲート対象外とする場合は、理由を doc コメントと本書の「対象外」表へ記載する
- [ ] NoSQL へ写像する場合は SQL テキストを組み立てずトークン列で同じ実行器へ渡し、第 2 の判定を作らない
- [ ] 権限なしで対象の有無（存在する・しない・他テナント所有）を問わず同じ `42501` になるテストを、既存の根拠テストの型に
  倣って追加する（ビヘイビア ID はポインタで紐付ける）
- [ ] 権限ビットを SQL 文から変える経路を作らない。テナント境界（`PolicyContext`）を緩めない
- [ ] 読み取り系の文種（`ParsedSql`・`Statement` の新しい variant）は `privilege_gate::read::classify` の網羅 `match` に分類を足し、
  読み取りなら SELECT を要求する側へ、そうでなければ対象外の理由をコメントへ記録する
- [ ] 字句列のまま運んで後で解析する本体を足すときは、`DeferredBodies::parse` で解析し、`deferred_relation_names` の収集の範囲と
  「実行する構文木から集める対象」の試験へ足す
- [ ] 書き込み系の文種（`ParsedSql` の新しい variant）は `privilege_gate::write::classify_write` の網羅 `match` に分類を足し、
  書き込み先と必要ビットを返すか、対象外の理由をコメントへ記録する。CASCADE のように文の外へ及ぶ書き込みは write txn 内で再判定する
- [ ] 本体の中でしか決まらない拒否を持つ文は、`core/writer_precheck.rs` の `writer_use` で `Check` にし、占有の前に本体と同じ
  関数で判定する。「占有の前の判定」の表と、文 × 経路の行列のテストへ足す
- [ ] 文の実行の入口を新設するときは `WriterRecheckScope` の区間を張り、ゲートが返した要求か、判定し直さない理由を置く。書き込みの
  占有を取る処理を足すときは `WriterUse` を選ぶ。どちらも「占有を取る入口の一覧」の表へ足す
- [ ] HTTP の op は `principal.session_state()` で `SessionState` を作り、engine の bound API へ渡す（`SessionState::default()` を
  本番コードで直接組み立てない）。bound 書き込み API は SQL 表層と同じビット関数から必要ビットを決める
- [ ] `ParsedSql` を受ける公開の実行入口を新設するときは、表・列の ACL を再検査しないことと、検査を担う入口を doc コメントに書く（検査を経た文の型〔#4699〕を受ける入口は対象外。その入口は主体を照合する）
- [ ] 本書の検査経路一覧・README の `--ddl-allowed-users` 節・`implementation-status.md` を更新する

## 移行先（未実装・ポインタのみ）

| 項目 | 担当 Issue |
| ---- | ---------- |
| ロール・権限モデルの ADR（共通ゲートへ `require_ddl_permission` を寄せる方針を含む） | #1960（PR #2828 で提案中） |
| 権限検査の共通ゲート導入と DDL 経路への結線 | #1966（実装済み。`sql/privilege_gate.rs`） |
| ロールのカタログ・`CREATE ROLE` 等 | #1959 配下（#1961〜#1963・#2232・#2233） |
| GRANT／REVOKE・DML／検索／COPY 経路への結線 | #1964 配下（#1965〜#1969・#2234〜#2237）。SELECT・カーソル・検索は #1967 で実装済み（`sql/privilege_gate/read.rs`）、DML は #1968、COPY は #1969。`ALTER DEFAULT PRIVILEGES` は #2237 で実装済み（権限ゲートは置かず、現在ロールの束縛と `FOR ROLE` の SET 経路で認可。判定は `catalog/privilege/default_acl.rs`） |
| 認証済みユーザーとロールの紐付け・users ファイルのブートストラップ化 | #1971・#2238 |
| 存在オラクルの網羅試験 | #1972（実装済み。上記「存在オラクルへの配慮」の根拠テスト） |

共通ゲート導入時は、本書の一覧を移行の突き合わせ表として使い、各行がゲートへ結線されたことを確認する。

## 再検証手順

記録時点（`eed0319f`）の件数。差が出たら本書の表を更新する。

| コマンド | 記録時点の結果 |
| -------- | -------------- |
| `git grep -n 'privilege_gate::require_ddl(' -- crates/engine/src` | `core.rs` の DDL 腕（`CreateIndex` の特例で 1 腕あたり 2 呼び出し。`CreateFunction` は自動コミットの腕のみ、`DropFunction` の自動コミット側は `sql/udf_ddl.rs`）。束ねた Tx 内の腕は `require_server_ddl` |
| `git grep -n 'privilege_gate::read::' -- crates/engine/src` | `core.rs`（`parse_tokens_gated`・bound 読み取り API の入口）と `core/temp_route.rs`（拡張クエリ）。#1967 の記録時点 |
| `git grep -n 'privilege_gate::write::' -- crates/engine/src` | `core.rs`（`parse_tokens_gated`・分割実行・TRUNCATE）、`core/temp_route.rs`（拡張クエリ・TRUNCATE）、`sql/exec.rs`・`tenant.rs`（再判定の受け渡し）。#1968 の記録時点 |
| `git grep -n 'privilege_gate::copy::' -- crates/engine/src` | `core.rs`（`begin_copy_unscrubbed`・`begin_copy_active_inner`）と `core/temp_route.rs`（拡張クエリ）。#1969 の記録時点 |
| `git grep -n 'SessionState::default()' -- crates/wire-server/src/http` | `http/query/` の本番コードには無い（`session/middleware.rs` の `session_state()` のみ。残りは `#[cfg(test)]`）。#1969 の記録時点 |
| `git grep -n 'operator_privilege_active()' -- crates/engine/src` | `sql/privilege_gate.rs`（`Principal::from_session`）、`sql/mode.rs`（定義・`owner_equivalent`）、`sql/grant_ddl.rs`・`sql/role_ddl.rs`（メンバーシップの root 判定）、`sql/default_privileges_ddl.rs`、`core/matview_subject.rs`・`core/txn_matview_ddl.rs`・`core.rs`（REFRESH）、テストのみ。#4676 の記録時点。付与だけを見る読み取り（旧 `ddl_allowed()`）は無い |
| `git grep -n 'owner_equivalent()' -- crates/engine/src` | `sql/privilege_gate.rs`（`Principal::from_session`・`is_owner_equivalent`）と `sql/schema_privilege.rs`。初期ロールの全権限（#2238）はここだけに作用し、DDL の判定（`operator_privilege_active`）には混ぜない |
| `git grep -n 'allow_ddl()' -- crates/wire-server/src` | 本番注入点は `handshake.rs` と `http/query/ddl.rs`。`extended_query.rs` は `#[cfg(test)]` |
| `git grep -n -e 'pub fn execute_parsed_in_' -e 'pub fn execute_prepared_in_' -- crates/engine/src` | `core.rs` の 7 入口（`execute_parsed_in_session`・`execute_parsed_in_txn`・`execute_parsed_in_txn_expecting`・`execute_prepared_in_txn`・`execute_prepared_in_txn_expecting`・`execute_prepared_in_txn_expecting_at`・`execute_prepared_in_txn_with_identity_at`）。wire-server からの呼び出しは `extended_query.rs`（`execute_prepared_in_txn_with_identity_at`・`execute_parsed_in_txn_expecting`）と `http/query/ddl.rs`（`execute_parsed_in_session`）だけ。#4661 の記録時点 |
| `git grep -n '42501' -- crates/engine/src crates/wire-server/src` | 権限ゲート以外の発生源は上表のとおり |

## セキュリティ観点（OWASP Top 10）

| 観点 | 本書での扱い |
| ---- | ------------ |
| アクセス制御の不備 | 文書のみで挙動を変えない。一覧とチェックリストでゲート結線漏れ・`is_ddl_head` の追随漏れを検出しやすくする |
| 情報漏えい（存在オラクル） | ゲートがカタログ照会より前である契約を記録し、新規文種にも要求する |
| 認証の不備 | 権限ビットは認証成功後に 1 回だけ立てる。SQL 文から変える経路を作らない |
| 不安全な設計 | 既定拒否（fail-closed）を明記し、ゲート対象外は理由付きで列挙する |
| インジェクション | NoSQL の DDL はトークン列で渡す現行設計をチェックリストに含める |
| 秘密情報 | 実ユーザー名・資格情報・PHC 文字列の例を載せない。spec 本文を転記しない |

## EXPLAIN INSERT（Issue #2051）

`ParsedSql::ExplainInsert` は書き込みゲート（`privilege_gate::write::classify_write`）が通常の `INSERT`／
`INSERT ... SELECT` と同じビットで判定する（実行しなくても権限の無い主体に計画を見せない）。読み取りゲートは
`NotApplicable`（元表の `SELECT` は書き込みゲートの参照走査が課す）。

## 列単位の判定（Issue #2083）

上の各入口は、判定点（`privilege_gate::check`）と ACL の照会点（`privilege_gate::read::evaluate_in_txn`）を変えずに、
要求へ「どの列に」を載せた（`privilege_gate::columns`）。表単位のビットで満たせる要求は列を見ない。

| 入口 | 列の要求 |
| ---- | -------- |
| 通常 SQL・明示 Tx・拡張クエリ（読み取り） | 単一 relation の `SELECT`／集約／広域取得は名指しした列（上位近似）。それ以外は全列。ビューは表単位。行ロック句の `UPDATE` は「いずれかの列」 |
| 通常 SQL・拡張クエリ（書き込み） | `INSERT` は列リスト（省略は全列）、`UPDATE` は `SET` 対象、読む列は `SELECT`。`DELETE`・`TRUNCATE` は表単位。精密化しない形は全列 |
| COPY | `FROM` は列リスト、`TO` のテーブル形は列リスト（省略は全列）、問い合わせ形は単一 relation なら名指しした列 |
| HTTP の bound 読み取り・書き込み | 束縛前の入口なので、列で満たせるビットは全列 |
| 分割実行 DML のチャンク再判定 | 全列（入口も全列にして揃える） |

従来方式の表の疑似列 `id` とビューは列単位の付与を持てないので、参照は表単位でしか満たせない。拒否は固定文言の `42501`
（列名・列数・表名を含まない）。判断の記録は [column-level-privilege.md](column-level-privilege.md) §8。
名指しした列の上位近似は別名も列と数える（PostgreSQL との差は「実行する構文木から集める対象」の表）。
