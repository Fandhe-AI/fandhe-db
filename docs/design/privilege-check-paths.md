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

現在ロールが束縛済みのセッションにだけ適用する（未束縛・運用者権限のセッションはトークン走査も ACL の照会もしない）。
判定は `privilege_gate::check`（`PrivilegeTarget::Relation`）、収集と ACL 照会は `sql/privilege_gate/read.rs`。

| 経路 | 検査する時点 | 実装 |
| ---- | ------------ | ---- |
| 簡易クエリ（`execute_sql_in_session`・`execute_sql_in_txn`）・PL/pgSQL の埋め込み SQL | 構文解析・名前解決の成功直後、実行より前 | `core.rs` の `parse_tokens_gated` |
| `DECLARE` | DECLARE の時点（FETCH／CLOSE は再検査しない。[sql-cursor.md](sql-cursor.md) §1） | 同上（`ParsedSql::Cursor`） |
| 持ち越したカーソル（`WITH HOLD`）の再検査（未結線。#3340 が `FETCH`／`MOVE`／Describe へ繋ぐ） | 操作ごとに、入口で開いた 1 つの読み取り源で、定義・切替先ロール・権限・可視性を順に照合する（[sql-cursor-with-hold.md](sql-cursor-with-hold.md) D4） | `sql/cursor_recheck.rs`（権限の段は `read.rs` の `recheck_recorded_in_txn` から `evaluate_in_txn` へ渡す。Issue #3573） |
| `EXPLAIN` | 計画を作る前に、対象の文と同じ検査 | 同上（`Statement::Explain`） |
| 行ロック句つき SELECT | SELECT に加えて UPDATE | 同上（`ParsedSql::LockingSelect`） |
| 拡張クエリ Parse・Bind・Describe | Parse と Describe で拒否し、Bind は束縛済みのセッションで毎回再検査する | `core/temp_route.rs` の `require_prepared_read_privileges`、wire の `needs_session_revalidation`・Bind の再検証条件 |
| HTTP の bound 読み取り API | 入口で、束縛・計画・読み取りより前 | `EngineCore::require_table_select_privilege` |
| ビュー・matview | それ自身の SELECT だけ（基底表は検査しない） | 収集の対象はトークン上の名前のみ |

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
| `StoredDefinition` | ビューの本文（ビュー自身の `SELECT` は判定済み）と、マテリアライズドビューの更新（所有者の `SELECT` は判定済み） |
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
| CopyDone 後の commit | 書き込みの直前に INSERT を再判定する（begin から commit までの REVOKE を検出）。明示 Tx では write txn から ACL を読む | `core.rs` の `commit_copy_in_with_target`（`CopyInBatch.privilege_recheck`） |
| 一時表の COPY | 対象外（セッションの所有物）。`begin_copy_temp` が先に分岐する | `core/temp_route.rs` |

Autocommit の commit 時の再判定は別 txn で ACL を読むため、判定と書き込みの間の REVOKE の窓が残る
（単発 DML と同じ。分割実行のようなチャンク単位の write txn 内判定ではない）。

### HTTP（NoSQL）表層の bound 書き込み入口（#1969）

HTTP の各 op ハンドラは `SessionPrincipal::session_state()`（`http/session/middleware.rs`）で `SessionState` を作り、
engine の bound API へ渡す。`SessionState::default()` を `http/query/` の本番コードで直接組み立てない。
HTTP の現在ロールの束縛は #2238 がこの関数へ足す拡張点で、現状は未束縛（本番の挙動は不変）。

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

### 主体（`SessionState`）を持たない Rust API

次の engine の公開 API は主体を取らないため権限を検査しない。`crates/wire-server/src` からは呼ばれない
（テスト用の `parse_sql`・`execute_*_sql` を除く。再検証手順の grep で確認する）。組み込み利用者が直接呼ぶ入口であり、
SQL 表層・HTTP 表層の主体付き入口だけがゲートを通る。

| API | 備考 |
| --- | ---- |
| `insert_row`・`update_row`・`delete_row` | 行単位の生 API |
| `execute_insert_sql`・`execute_update_sql`・`execute_delete_sql`・`execute_truncate_sql` | セッションなしの SQL 入口 |
| `parse_sql` + `execute_parsed_*`（セッションなし） | 同上 |
| 主体なしの parse・bind（`parse_sql`／`parse_sql_prepared` + `bind_prepared`）の結果を、束縛済みの `SessionState` とともに `execute_parsed_in_session`／`execute_parsed_in_txn(_expecting)`／`execute_prepared_in_txn(_expecting)` へ渡す形 | 現状は表・列の ACL を検査しない（観測記録で契約ではない。将来変わりうる。効くのは次節の実行段の検査だけ。Issue #4273） |
| `commit_copy_in`・`commit_copy_in_txn` | バッチが `privilege_recheck` を運ぶため、COPY を `begin_copy*` で開始した主体の権限は commit で再判定される |

### 実行入口（`execute_parsed_in_*`）の責務（Issue #4273）

束縛済みロールの `SessionState` を渡しても、`parse_sql_prepared` → `bind_prepared` → `execute_parsed_in_session`／
`execute_parsed_in_txn(_expecting)`／`execute_prepared_in_txn(_expecting)` の流れでは、単発の SELECT・INSERT・UPDATE・DELETE の
表・列の ACL は検査されない（同じ文を `execute_sql_in_session` へ渡すと `42501`）。現状の実装ではこの入口は ACL を再検査しない（観測の記録であり契約ではない。将来の SQL-40 との整合で変わりうるため、再検査しないことを当てにしない。利用者は検査つきの入口を使う）。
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
| `INSERT ... SELECT`・データ変更 CTE・`COPY` の中の `nextval` | 書き込み先の権限を持つロールだけが届く。拒否が占有の後になる |
| `MERGE`・`EXPLAIN ANALYZE` の DML | `writer_use` では残る側に分類している。`MERGE` は文単位の暗黙 Tx が先に占有を取り、束縛の拒否（`42601`）が競合中は `55P03` になる |
| `ON CONFLICT` つきの `INSERT` の `VALUES` の `nextval` | 同上（未対応の `0A000` が占有の後になる） |
| 自動コミットの `DO`・ルーチンの呼び出し（`FROM` 句に書いた存在しない関数の `42883` を含む）・`FROM` つきの `nextval`・`currval` | 文単位の暗黙 Tx が先に占有を取り、文の終わりに手放す。ほかの書き込みの最中は `55P03` |
| 複数文の簡易クエリ | 同上（メッセージの終わりに手放す） |
| 複数のロールの `GRANT`・`REVOKE` のうち、先のロールの変更が後のロールの判定を変えうる形 | 後のロールの拒否（`42501`・`0A000`・`2BP01`）が占有の後になる。先のロールの ADMIN を持つロールだけが届く |
| `INSERT`・`UPDATE`・`DELETE` の表・列の権限 | 簡易クエリの自動コミットと明示 Tx では、解析時にだけ判定し、占有の後に判定し直さない。解析の後、占有を待つ間に確定した `REVOKE` を見落として成功する（Issue #4675 より前からの形）。拡張クエリの自動コミットは、区間の Tx が占有を取った後に Execute のゲートが判定し直し、`42501` になる。`TRUNCATE`・分割実行・`COPY` は表の権限だけを判定し直す（SCHEMA の `USAGE` は次の行） |
| `INSERT`・`UPDATE`・`DELETE`・`TRUNCATE` の対象の SCHEMA の `USAGE` | 解析時にだけ判定する。占有を待つ間に確定した `REVOKE USAGE` を見落として成功する（`postgres:17.11` は `42501`。以前からの形）。`LOCK TABLE` は判定し直す |
| 占有の後の拒否と SAVEPOINT | SAVEPOINT のある明示 Tx では、占有の後に拒否された文の占有が Tx の終わりまで残る（全部の文に共通の以前からの形）。前の判定を通った後に権限を失ったロールだけが届く |
| トリガの本体の中の拒否 | 本体は占有の後にしか動かない。書き込み先の権限を持つロールだけが届く |

テスト: `table_rls/sql40_authorize_before_writer.rs`（文 × 経路の行列）、`core/writer_precheck_tests.rs`（2 つの判定の間の変化）、
wire の `wire_proto/sql40_authorize_before_writer.rs`（拡張クエリ・`Bind` の後の `REVOKE`）。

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
- SCHEMA の `USAGE` は実行者に課す。ビューの本文が読む表の SCHEMA への `USAGE` は、ビューの所有者にも課さない（PG と同じ）。
- ビューも対象にできる（以前は `42809`）。ビュー自身を実行者の権限で、本文が読む表・ビューをそのビューの所有者の権限で、
  同じモードの表に当てる。入れ子も同じで、副問い合わせ・JOIN・`LATERAL`・CTE・集合演算の対象を含む。実行者が全権限を持っていても、
  所有者の不足は `42501`。確かめられない物が本文にあれば拒否する。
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
| 所有者の記録が無いビュー（束縛の無い主体・ほかのテナントが作った共有のビュー） | この状態は無い | ビュー自身だけを判定する。ビューの `UPDATE` などが基底の表の権限を見ないのと同じ規則 |
| 権限の無い表の後ろに、無い SCHEMA の名前を書いた `LOCK TABLE` | 先頭の表の `42501` | `3F000`（SCHEMA の解決が権限の判定より先） |
| 占有を待つ間に対象の SCHEMA が `DROP` された `LOCK TABLE` | `3F000` | `42P01` |
| 占有を待つ間に対象の SCHEMA が `RENAME` された `LOCK TABLE` | `3F000` | 成功（解決済みの同じ表を指す） |
| 占有を待つ間に、`search_path` で解決した表の SCHEMA の `USAGE` が取り消された `LOCK TABLE` | `42P01` | `42501` |
| 所有者自身の権限を `REVOKE` した表 | 所有者の `LOCK` も `42501` | 成功（[role-privilege-model.md](role-privilege-model.md) の P11。所有者は暗黙に全権限を持つ） |
| 本文が読む表を集め切れないビュー（`SELECT` が `42601` か `42P01` で失敗するものだけ） | 所有者が全部の表の権限を持てば成功 | 所有者が全部の権限を持っていても `42501` |
| 複数文の簡易クエリの `LOCK TABLE`（`BEGIN` なし） | 受理する | `25P01` |
| 拡張クエリで、`INSERT` などと同じ `Sync` の区間に入れた `LOCK TABLE`（`BEGIN` なし） | `25P01` | 受理する（区間の暗黙 Tx の中で実行する） |
| ビューの所有者の権限の根拠が `--ddl-allowed-users` だけ | 相当する仕組みは無い | 所有者本人の `LOCK` だけが通る。ほかのロールは `42501` |

テスト: `table_rls/sql40_lock_table_privileges.rs`。2 つの判定の間の変化は `core/writer_precheck_tests.rs`、wire は
`wire_proto/sql40_authorize_before_writer.rs`・`wire_users_file_bootstrap.rs`・`wire_scram_catalog_role.rs`（初期ロールが所有するビュー）。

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
