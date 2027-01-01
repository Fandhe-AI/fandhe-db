# ADR: システムカタログのテナント境界での見え方と提供範囲（Issue #3342）

- ステータス: 承認待ち（判断事項 O1〜O10 はオーナーが 2026-11-21 に決定済み。§7）。security-auditor の監査指摘は反映済み。
  本書を追加する PR のマージをもって承認（Accepted）とする。本書で確定するのは §4 の確定範囲だけで、確定範囲の外の事項は
  本書に載せず、§9 の未決として #3562 で比較・決定する（オーナー判断、2026-11-21、#3342 のコメント）。
  #3562 の U1・U3・U4・U5・U8・U9 は 2026-12-13 にオーナーが決定した（[判断材料](https://github.com/Fandhe-AI/fandhe-db/issues/3562#issuecomment-7676062855)・[採用](https://github.com/Fandhe-AI/fandhe-db/issues/3562#issuecomment-7676299204)。記録先は §9）。
  実装 Issue（§5）の起票はオーナーの判断を待つ。起票済みのツリー #3343 との対応付けは U8 の決定（§5）
- 対応 Issue: #3342（親 #3306）
- 関連ポインタ: `docs/spec/04-behavior/data-model.md`（TABLE-51・TABLE-27・TABLE-44）・
  `docs/spec/04-behavior/wire-protocol.md`（WIRE-13・WIRE-14）・`docs/spec/04-behavior/sql-surface.md`
  （SQL-34・SQL-40・SQL-80）・`docs/spec/04-behavior/rls.md`（RLS-12）・`docs/spec/05-tasks.md`（TASK-350・TASK-351）。
  spec 本文は転記しない。契約は spec を正とし、本書では再掲しない
  （[spec-confidentiality](../../.claude/rules/spec-confidentiality.md)）
- 関連 doc: [schema-tenant-namespace.md](schema-tenant-namespace.md)（D2・D4・D5・D9）・
  [wire-type-oid-mapping.md](wire-type-oid-mapping.md)・[role-privilege-model.md](role-privilege-model.md)（D1・D5・D6・D10）・
  [fixed-tenant-boundary.md](fixed-tenant-boundary.md)・[temp-table.md](temp-table.md)・
  [limit-omitted-result-cap.md](limit-omitted-result-cap.md)・[explicit-transaction.md](explicit-transaction.md)
- 検証コード: なし（本 Issue は設計記録のみ。コードは変更しない）

## 1. 背景・目的

`information_schema.*`・`pg_catalog.*` の表への参照は、現状すべて固定文言の `0A000` で拒否される。
ドライバ・ORM・マイグレーションの道具・psql のメタコマンドはこれらを引くため、そのままでは接続直後や
最初の reflection で失敗する。一方でカタログは全テナント共有の平らなキーで保持しており、PostgreSQL の
カタログをそのまま写すと、テナント間で表の存在・OID・件数が漏れる。

本書は次の 4 点を決め、実装 Issue の範囲を確定する入力にする（§4）。

1. カタログの可視性（テナントの文脈に限った行の出し方。fail-closed）
2. 既定の拒否（読み取り専用の強制と、永続的な定義・書き込みを含む文からの参照の拒否）
3. 提供する `information_schema`・`pg_catalog` の表・ビューと列の部分集合（道具の問い合わせの棚卸しから、必須度順に 4 段に分ける）と、受け入れ条件の骨格
4. OID の 4 つの範囲の割り当て

OID の別名の型・ロール権限による絞り込みなどは本書では決めず、§9 の未決として受け皿の Issue（#3562）で決める。
なお、#3562 で決めた事項（払い出し方式 U4・復元後の扱い U3・共有の `public` U1・未修飾の名前の解決 U5・ツリーとの対応 U8・P 群の前後関係 U9）は
D3・D4・§5・§7 に記録した。

本書の決定は、公開 Issue の記述・PostgreSQL 17 の公開挙動（出典を付ける）・公開コードの現状だけで構成する。
spec との対応は ID のポインタに留める。

## 2. 公開コードの現状（main 7617fafaa 時点）

Issue #3342 本文の file:line は main 3ef68d68 時点のため、ここで再特定した。

| 事実 | 所在 |
| ---- | ---- |
| 修飾名の修飾子が組み込み SCHEMA（`pg_catalog`・`information_schema`）か `pg_temp` なら `0A000`（`relations in this schema are not supported`） | `crates/engine/src/sql/relation_name.rs:1114`〜`:1118`（`resolve`） |
| 組み込み SCHEMA 名の定数（`public`・`pg_catalog`・`information_schema`） | `crates/engine/src/catalog/namespace.rs:61`（`BUILTIN_SCHEMA_NAMES`）・`:77`（`is_builtin_schema_name`） |
| `search_path` 要素の正規化で組み込み名を小文字へ畳む | `crates/engine/src/sql/search_path.rs:117`〜`:118`（`normalize_name`） |
| `current_schemas(true)` が `pg_catalog` を暗黙に前置する（明示リストに無いときだけ） | `crates/engine/src/sql/search_path.rs:1105`〜`:1120`（`SchemaFnValues::schemas`） |
| `pg_catalog`・`information_schema` は `current_schemas` 上は常に実在扱い | `crates/engine/src/sql/search_path.rs:1140` |
| 未修飾の relation 名の解決は組み込み SCHEMA を飛ばす（暗黙の `pg_catalog` はまだ relation を持たない） | `crates/engine/src/sql/search_path.rs:727`〜`:749`（`resolve_path_refs` とその doc） |
| 作成系 DDL の作成先が組み込み SCHEMA なら `0A000` | `crates/engine/src/sql/search_path.rs:921`〜`:942`（`creation_target`。拒否は `:932`〜`:936`） |
| `pg_catalog` 修飾の型名（`'a'::pg_catalog.int4`）は `0A000`。`pg_catalog.f(x)` は書き換えずに後段へ流れる | `crates/engine/src/sql/relation_name.rs` の単体テスト（`:1589`・`:1919`） |
| システムカタログは対象外として `0A000` を維持する、という過去の決定 | [schema-tenant-namespace.md](schema-tenant-namespace.md) D9（`:186`）・D4 の手順 3（`:115`） |
| 型 OID の写像は wire-server の `WireType` が単一情報源。ENUM・VECTOR 系は `text`（25）、`id` は `numeric`（1700） | `crates/wire-server/src/result_encoder.rs`・[wire-type-oid-mapping.md](wire-type-oid-mapping.md) |
| RowDescription の table OID と attnum は常に 0 | `crates/wire-server/src/result_encoder.rs:1232`〜`:1233` |
| 起動時の ParameterStatus は `server_version=14.0` | `crates/wire-server/src/handshake.rs:2049` |

### 2.1 カタログのキー構造

| カタログ | キー | テナントとの関係 |
| -------- | ---- | ---------------- |
| 表（`catalog`）・ビュー（`views`）・索引（`index_catalog`）・matview・ENUM 型（`enum_types`） | 名前（`&str`）。`public` は裸の名前、テナントの SCHEMA 配下は内部キー `#<schema_id>.<name>` | `public` の定義は全テナントで共有。SCHEMA 配下はテナントに属する（ADR D2） |
| SEQUENCE 定義（`sequences`）／状態（`sequence_state`） | `(schema, name)`／`(tenant_id, sequence_id)` | 定義は `public` なら共有、状態はテナント別 |
| SCHEMA（`schemas`） | `(tenant_id, schema_name)` | テナント別 |
| ロール（`roles`・`role_memberships`） | `(tenant_id, ...)`。ログイン名対応表だけサーバー全体 | テナント別（role ADR D1） |
| UDF（`functions`） | `(scope=tenant_id, function_key, arg_signature)` | テナント別 |
| トリガ（`triggers`）・利用者ポリシー（`policies`） | `(table_key, scope=tenant_id, name)` | 共有の表にもテナント別に付く |
| ACL（`acl`） | `(tenant_id, object_kind, object_key, column, grantee_id, grantor_id)`（テナントが先頭） | 共有の表にもテナント別に持つ（role ADR D5） |
| 所有者（`object_owners`） | `(object_kind, object_key, tenant_id)`（テナントが**末尾**。`crates/engine/src/catalog/privilege/owner.rs:34`） | 共有の表にもテナント別に持つ（role ADR D6）。テナント単位の列挙 `list_owners_for_tenant_in_txn`（同 `:133`〜`:150`）は全行走査 |
| 行ストア（`user_rows/{内部キー}`） | `(tenant_id, rowid)` | `public` の表は全テナントの行が同じ物理表に混在する |

- SCHEMA・ロール・UDF・トリガ・ポリシー・SEQUENCE の内部 ID は、いずれも**全テナント共有の単調カウンタ**から払い出す。
- 表・ビュー・索引は名前がキーで、改名しても変わらない内部 ID を持たない（改名は redb の `rename_table` で付け替える。
  [alter-table-rename-table.md](alter-table-rename-table.md)）。
- 列挙のコスト（D1 の導出の前提）。
  - `public` の relation は裸の名前の範囲、SCHEMA 配下は自テナントの各 `#<id>.` 接頭辞の範囲、UDF・ロール・ACL は `tenant_id`
    先頭の範囲で引ける。走査量は自テナントから見える件数で決まる
  - トリガ・ポリシーはキーの先頭が表なので、可視な表ごとに `(table_key, tenant_id)` の接頭辞で走査する。列挙のコストは
    可視な表の数（と自テナントのトリガ・ポリシーの数）に比例し、他テナントの件数には依らない
  - 所有者はテナントがキーの末尾なので、テナント単位の範囲走査では引けない。カタログの経路では、可視な relation・SCHEMA・
    関数ごとに `(種別, 対象, 自テナント)` を点引きする。テナント単位の全行走査（`list_owners_for_tenant_in_txn`。論理ダンプ専用）は使わない

### 2.2 テナント・ロール・RLS の境界（要約）

- テナントはサーバーが認証時に導出し、SQL から変えられない。管理者バイパスは無い（[fixed-tenant-boundary.md](fixed-tenant-boundary.md)）。
- SCHEMA はテナントの内側の名前空間で、他テナントの SCHEMA は不在と同じ応答にする（schema ADR D4）。
- 名前解決は「テナント内の解決 → 権限検査」の順で、他テナントのオブジェクトに権限検査の分岐が走らない（role ADR D10）。
- 一時表はセッションの `SessionState` が持ち、他セッションから構造上見えない（[temp-table.md](temp-table.md)）。

## 3. 問い合わせの棚卸し

### 3.1 調査の方法と信頼性

- 2026-11-21 に各プロジェクトのソースを WebFetch で読んだ。読んだのはブランチの先端（`REL_17_STABLE`・`main`・`master`。
  リリース前の開発版）かタグ（pgjdbc `REL42.7.8`）で、URL は下の各表に記す。
- ブランチのリンクはコミットに固定した。固定したコミットは、調査の後に GitHub の履歴から、各ファイルを調査の時刻より前に
  最後に変更したコミットとして特定した（調査の時点で記録した値ではなく、履歴から再構成した値）。実装 Issue で原文を確かめる
  ときに別の版を読んだ場合は、この固定のリンクと比べる。
- WebFetch は取得したページを小型モデルで要約して返すため、表・列・関数の名前は要約を経ている。WHERE の細部と列の並びは
  実装 Issue で原文と突き合わせる（各段の Issue の受け入れ条件に含める）。読めなかった箇所は「未確認」と書く。
- 棚卸し表の出典の列の末尾に、行ごとの確認の度合いを付けた（〔要約経由〕は WebFetch の要約だけに基づく行、〔原文確認〕は
  該当行を直接確かめた部分）。
- 次の 5 点は原文の該当行を直接確認した（段の境界を決めるため）。
  - psql の `\d` は、引数が無いとき `listTables("tvmsE", ...)`、あるときに `describeTableDetails` を呼ぶ（`command.c` の `exec_command_d`）
  - psql のパターン句は `<列> OPERATOR(pg_catalog.~) '^(...)$' COLLATE pg_catalog.default` で、SCHEMA を指定しないと
    `pg_catalog.pg_table_is_visible(<oid>)` を足す（`fe_utils/string_utils.c` の `processSQLNamePattern`。`COLLATE` はサーバー版 12 以上のとき）
  - libpq の `target_session_attrs` の判定（Issue #3578。2026-12-12 に §3.2 の固定コミットの原文を直接読んだ）。`fe-connect.c` の `PQconnectPoll`（`CONNECTION_CHECK_TARGET`）は、`read-write`・`read-only` を `default_transaction_read_only` と `in_hot_standby` の ParameterStatus（どちらも報告されていれば OR）で判定し、どちらかが未報告なら `SHOW transaction_read_only` を送る。`primary`・`standby` は `in_hot_standby` で判定し、未報告なら `SELECT pg_catalog.pg_is_in_recovery()` を送る（`sversion < 90000` は非リカバリー扱い）。応答は 1 行だけを受け付け、失敗・行数違いはその接続先を拒否する（`CONNECTION_CHECK_WRITABLE`・`CONNECTION_CHECK_STANDBY`）
  - Rails の `load_additional_types` の呼び出し元は `get_oid_type` だけで、型マップに無い OID を初めて見たときに遅延で `pg_type` を引く
  - Rails の `db:schema:dump` は、`relkind IN ('r','p')` の表（通常の表を含む）ごとに `pg_get_partkeydef` を呼ぶ。main は `read_schema_metadata` が全表へ `table_options` を呼び、`fetch_table_options` の 1 文が `pg_catalog.pg_get_partkeydef(t.oid)` を引く。v8.0.0 は継承の親が無く `supports_native_partitioning?`（サーバー版 10 以上）のとき、`table_options` が `table_partition_definition` を呼ぶ。v7.2.0 は呼ばない。公告する版（14.0）では通常の表ごとに呼ばれるため、この関数は段 3 に置く（D3）

### 3.2 棚卸し表

必須度の区分:

- **接続**: 物理接続の確立（ドライバ・dialect の初期化を含む。物理接続ごと、またはデータソース・Engine ごとに 1 回）に必須。応答しないと接続できない。マイグレーションの道具が行う初期化は含まない
- **通常**: アプリの通常動作（モデルのスキーマ読み込み・未知 OID の解決）またはマイグレーションの実行に必須。マイグレーションの道具が接続の直後に行う初期化（SCHEMA・履歴表の存在確認、ロックの取得、版数の照会）を含む
- **反映**: reflection・introspection・メタデータ API の呼び出し時だけ
- **psql**: psql のメタコマンドの実行時だけ

| 道具 | 発行タイミング | 引く表・ビュー／列／関数（主なもの） | OID 別名の型 | 必須度 | 出典 |
| ---- | -------------- | ------------------------------------ | ------------ | ------ | ---- |
| psql 17 | 接続直後 | 発行しない。版数は ParameterStatus の `server_version` から得る | — | — | [startup.c](https://raw.githubusercontent.com/postgres/postgres/46fa1f6f373865fae7553043790cd17944893ac3/src/bin/psql/startup.c)・[command.c](https://raw.githubusercontent.com/postgres/postgres/4c5485aedfa0f4c88b4d951018b85d0302bff5f0/src/bin/psql/command.c) 〔要約経由〕 |
| psql 17 `\d`（引数なし）・`\dt` | メタコマンド時 | `pg_class`・`pg_namespace`・`pg_am`（12 以上）。`pg_get_userbyid(relowner)`。`+` で `pg_table_size`・`pg_size_pretty`・`obj_description`。`relkind IN (...)`、既定で `pg_catalog`・`information_schema`・`pg_toast` を除外、パターン時は `pg_table_is_visible` | — | psql | [describe.c](https://raw.githubusercontent.com/postgres/postgres/41949c6f32789301d37f065c403ce694ec3ba959/src/bin/psql/describe.c)（`listTables`） 〔`\d` の振り分けは原文確認。表・列・条件は要約経由〕 |
| psql 17 `\d <名前>` | メタコマンド時 | 1 回目: `pg_class`・`pg_namespace`（`c.oid`・`nspname`・`relname`）。2 回目以降（OID を文字列で埋め込む）: `pg_attribute`・`pg_attrdef`・`pg_collation`・`pg_type`・`pg_index`・`pg_constraint`・`pg_inherits`・`pg_policy`・`pg_roles`・`pg_statistic_ext`・`pg_rewrite`・`pg_trigger`・`pg_publication` 系・`pg_depend`・`pg_sequence`・`pg_am`。関数 `format_type`・`pg_get_expr`・`pg_get_indexdef`・`pg_get_constraintdef`・`pg_get_triggerdef`・`pg_get_viewdef`・`pg_get_ruledef`・`pg_get_partkeydef`・`pg_get_partition_constraintdef`・`pg_partition_ancestors`・`col_description`・`pg_relation_is_publishable`・`array_to_string`・`quote_ident` | `'<oid>'::pg_catalog.oid`・`::regclass`（`conrelid`・`inhparent` ほか）・`::regnamespace`・`reloftype::regtype`・`'pg_catalog.pg_class'::regclass` | psql | 同上（`describeTableDetails`・`describeOneTableDetails`）。行番号は未確認 〔要約経由。パターン句の形は原文確認〕 |
| psql 17 `\dn` | メタコマンド時 | `pg_namespace`・`pg_get_userbyid(nspowner)`。`+` で `nspacl`・`obj_description`。既定で `^pg_` と `information_schema` を除外 | — | psql | 同上（`listSchemas`） 〔要約経由〕 |
| psql 17 `\df` | メタコマンド時 | `pg_proc`・`pg_namespace`・`pg_type`・`pg_language`（`+`）。`pg_get_function_result`・`pg_get_function_arguments`・`pg_function_is_visible`・`pg_type_is_visible`。`prokind` で絞る | `'pg_catalog.trigger'::regtype` | psql | 同上（`describeFunctions`） 〔要約経由〕 |
| psql 17 `\l` | メタコマンド時（`psql -l` は起動直後） | `pg_database`（`datname`・`datdba`・`encoding`・`datcollate`・`datctype`・版数で `datlocprovider` など）・`pg_encoding_to_char`・`pg_get_userbyid`。`+` で `pg_database_size`・`has_database_privilege`・`pg_tablespace` | — | psql | 同上（`listAllDbs`） 〔要約経由〕 |
| psql 17 `\du` | メタコマンド時 | `pg_roles`（`rolname`・`rolsuper`・`rolinherit`・`rolcreaterole`・`rolcreatedb`・`rolcanlogin`・`rolconnlimit`・`rolvaliduntil`・`rolreplication`・`rolbypassrls`）。既定で `^pg_` を除外 | — | psql | 同上（`describeRoles`） 〔要約経由〕 |
| libpq 17 | 接続時 | 発行しない。`target_session_attrs` 指定時だけ判定の問い合わせを送る。`read-only`・`read-write` は ParameterStatus の `default_transaction_read_only`・`in_hot_standby` が両方報告されていればそれで判定し、どちらか未報告なら `SHOW transaction_read_only`。`primary`・`standby`（`prefer-standby` を含む）は `in_hot_standby` が報告されていればそれで判定し、未報告なら `SELECT pg_catalog.pg_is_in_recovery()`。応答は 1 行だけを受け付け、失敗したらその接続先を拒否する | — | 接続（指定時のみ） | [fe-connect.c](https://raw.githubusercontent.com/postgres/postgres/df9e6d7c7be5b178bf2c04f74d2f5dd1f7ec77d0/src/interfaces/libpq/fe-connect.c)・[fe-exec.c](https://raw.githubusercontent.com/postgres/postgres/d88c7be156bbde61ccff337152bf640387b2c629/src/interfaces/libpq/fe-exec.c)（`PQconnectPoll` の `CONNECTION_CHECK_TARGET`・`CONNECTION_CHECK_WRITABLE`・`CONNECTION_CHECK_STANDBY`、`pqSaveParameterStatus`） 〔`target_session_attrs` の判定は原文確認。他は要約経由〕 |
| pgjdbc 42.7.8 | 接続時 | カタログは引かない。サーバー版 12 未満で `SET extra_float_digits`、条件付きで `SET application_name`、`targetServerType` 指定時に `show transaction_read_only` | — | 接続（条件付き） | [ConnectionFactoryImpl.java](https://raw.githubusercontent.com/pgjdbc/pgjdbc/REL42.7.8/pgjdbc/src/main/java/org/postgresql/core/v3/ConnectionFactoryImpl.java) 〔要約経由〕 |
| pgjdbc `TypeInfoCache` | 未知 OID・型名の初回解決時（遅延） | `pg_type`（`oid`・`typname`・`typnamespace`・`typtype`・`typinput`・`typelem`・`typarray`・`typdelim`）・`pg_namespace`・`current_schemas(true/false)`・`generate_series`・`array_upper` | `'pg_catalog.array_in'::regproc` | 通常 | [TypeInfoCache.java](https://raw.githubusercontent.com/pgjdbc/pgjdbc/REL42.7.8/pgjdbc/src/main/java/org/postgresql/jdbc/TypeInfoCache.java) 〔要約経由〕 |
| pgjdbc `ResultSetMetaData` | `isNullable` 等の初回呼び出し時 | `pg_class`・`pg_namespace`・`pg_attribute`・`pg_type`・`pg_attrdef`・`pg_get_expr`。RowDescription の table OID と attnum で引く | — | 反映 | [PgResultSetMetaData.java](https://raw.githubusercontent.com/pgjdbc/pgjdbc/REL42.7.8/pgjdbc/src/main/java/org/postgresql/jdbc/PgResultSetMetaData.java) 〔要約経由〕 |
| pgjdbc `getTables`・`getColumns`・`getPrimaryKeys`・`getSchemas` | メタデータ API 呼び出し時 | `pg_namespace`・`pg_class`・`pg_description`・`pg_attribute`・`pg_type`・`pg_attrdef`・`pg_index`・`current_database()`・`pg_get_expr`・`row_number() OVER`・`information_schema._pg_expandarray(indkey)`・設定次第で `has_table_privilege`・`has_schema_privilege`。`pg_database`（`getCatalogs`） | `'pg_class'::regclass` | 反映 | [PgDatabaseMetaData.java](https://raw.githubusercontent.com/pgjdbc/pgjdbc/REL42.7.8/pgjdbc/src/main/java/org/postgresql/jdbc/PgDatabaseMetaData.java)（`getIndexInfo` 以降は未確認） 〔要約経由〕 |
| Npgsql（main） | データソースごとに最初の物理接続の Open 時に 1 回（結果をキャッシュ） | `version()`。型ロード: `pg_type`（`oid`・`typname`・`typtype`・`typnotnull`・`typelem`・`typbasetype`・`typcategory`・`typrelid`・`typreceive`）・`pg_namespace`・`pg_class`（`relkind`）・`pg_proc`（`proname='array_recv'` で配列を判定）・`pg_range`（`rngtypid`・`rngsubtype`・`rngmultitypid`）・`pg_attribute`（複合型の列）・`pg_enum`（`enumlabel`・`enumsortorder`） | — | 接続 | [PostgresDatabaseInfo.cs](https://raw.githubusercontent.com/npgsql/npgsql/e87d421b47321bf57b6c49bdfd768d06ebafe4ec/src/Npgsql/PostgresDatabaseInfo.cs)・[NpgsqlDataSource.cs](https://raw.githubusercontent.com/npgsql/npgsql/0cca86f48aa1cf60f8962c1d52417d150c1f6095/src/Npgsql/NpgsqlDataSource.cs) 〔要約経由〕 |
| Npgsql | Open 時（条件は未確認） | `pg_is_in_recovery()`・`SHOW default_transaction_read_only` | — | 未確認 | [NpgsqlConnector.cs](https://raw.githubusercontent.com/npgsql/npgsql/f8547d13713aeea6ea6ed87980fa9ee989c35c19/src/Npgsql/Internal/NpgsqlConnector.cs) 〔要約経由〕 |
| psycopg 3 | 接続時 | 発行しない（`connection.py`。`_connect_gen` の確認は未了） | — | — | [connection.py](https://raw.githubusercontent.com/psycopg/psycopg/4b2ad752b55e636a379bf81499943d85f16d89cc/psycopg/psycopg/connection.py) 〔要約経由〕 |
| psycopg 3 `TypeInfo.fetch`・`register_composite`・`register_enum` | 利用者が明示的に呼んだとき | `pg_type`（`typname`・`oid`・`typarray`・`typdelim`）・`pg_attribute`・`pg_enum`・`pg_range` | `to_regtype(%s)` または `%s::regtype`、`oid::regtype::text` | 反映 | [_typeinfo.py](https://raw.githubusercontent.com/psycopg/psycopg/279e0a60e382885ee6c7023b5ec9b29679022c6f/psycopg/psycopg/_typeinfo.py)・[composite.py](https://raw.githubusercontent.com/psycopg/psycopg/c730669572ca9eb6e77084b9c89eaa58dbc429fe/psycopg/psycopg/types/composite.py)・[enum.py](https://raw.githubusercontent.com/psycopg/psycopg/7f2f1d159df881260e3086fd61ea71343ca98e58/psycopg/psycopg/types/enum.py) 〔要約経由〕 |
| psycopg2 `register_composite` 等 | 明示呼び出し時 | `pg_type`・`pg_namespace`・`pg_attribute`・`pg_range`。0 行のときだけ `%s::regtype` で再検索 | `%s::regtype` | 反映 | [extras.py](https://raw.githubusercontent.com/psycopg/psycopg2/9535462ce9b4a8f9fe7b680e5f82add59cb51161/lib/extras.py)（接続時の挙動は未確認） 〔要約経由〕 |
| node-postgres | 接続時 | 発行しない。型 OID は `pg-types` が静的に持つ | — | — | [client.js](https://raw.githubusercontent.com/brianc/node-postgres/0cef6afdf781e4cbe7eb5ac943df3c14b49c33de/packages/pg/lib/client.js)・[builtins.js](https://raw.githubusercontent.com/brianc/node-pg-types/9686fdb490c7c8e637e5898ed284f7fa2ee23c57/lib/builtins.js) 〔要約経由〕 |
| pgx（参考） | 接続時は発行しない。`LoadType` の明示呼び出し時 | `pg_type`（`typtype`・`typbasetype`・`typelem`・`typdelim`・`typrelid`）・`pg_attribute`・`pg_range` | `$1::text::regtype::oid` | 反映 | [conn.go](https://raw.githubusercontent.com/jackc/pgx/fa2327dde4ca94ab956f3f7025d92543012f5d0b/conn.go) 〔要約経由〕 |
| SQLAlchemy 2.x | 接続時（dialect の初期化） | `pg_catalog.version()`・`current_schema()`・`show standard_conforming_strings` | — | 接続 | [base.py](https://raw.githubusercontent.com/sqlalchemy/sqlalchemy/4b13b4a246f3c53b8ed717648194f8893e70ff30/lib/sqlalchemy/dialects/postgresql/base.py) 〔要約経由〕 |
| SQLAlchemy 2.x | reflection（`has_table`・`get_columns`・`get_pk_constraint`・`get_foreign_keys`・`get_indexes`・`get_check_constraints`・`get_enums` ほか） | `pg_class`（`relpersistence`・`relkind`）・`pg_namespace`・`pg_attribute`（`attgenerated`・`attidentity`）・`pg_attrdef`・`pg_description`・`pg_collation`・`pg_type`・`pg_enum`・`pg_sequence`・`pg_constraint`・`pg_index`（`indkey`・`indclass`・`indoption`・`indnkeyatts`・`indnullsnotdistinct`）・`pg_am`・`pg_opclass`・`pg_inherits`・`pg_tablespace`。関数 `pg_table_is_visible`・`pg_type_is_visible`・`format_type`・`pg_get_expr`・`pg_get_constraintdef`・`pg_get_indexdef`・`pg_get_viewdef`・`pg_get_serial_sequence`・`unnest`・`generate_subscripts` | `attrelid::regclass::text`・`'pg_catalog.pg_class'::regclass` | 反映（`has_table` は Alembic 経由で通常） | 同上・[pg_catalog.py](https://raw.githubusercontent.com/sqlalchemy/sqlalchemy/b435816d5463eeb30e869a0d70a385eb2e4f5930/lib/sqlalchemy/dialects/postgresql/pg_catalog.py) 〔要約経由〕 |
| Alembic | migrate 時・autogenerate 時 | `alembic_version` の存在確認は SQLAlchemy の `has_table`。autogenerate の serial 判定で `pg_class`・`pg_depend`・`pg_attribute` | `'pg_class'::regclass`・`cast(:seqname as regclass)` | 通常（履歴表の初期化の存在確認）・反映 | [ddl/postgresql.py](https://raw.githubusercontent.com/sqlalchemy/alembic/66ba1a0d2b1547ecc676f6314996cf7a6b576406/alembic/ddl/postgresql.py)・[runtime/migration.py](https://raw.githubusercontent.com/sqlalchemy/alembic/d4f380b7244f82d51df55d89ad33aa87d52a593c/alembic/runtime/migration.py) 〔要約経由〕 |
| Prisma（prisma-engines） | migrate の初期化（schema engine が接続した直後。物理接続の確立ではない） | `pg_namespace` の存在確認・`version()`・`current_setting('server_version_num')`・`pg_advisory_lock(...)`。`_prisma_migrations` の存在は `pg_class`・`pg_namespace`（`relkind='r'`・`nspname = ANY($1)`） | — | 通常 | [flavour/postgres.rs](https://raw.githubusercontent.com/prisma/prisma-engines/0edf323efd1d98336f3f0a68684b56f689b900d3/schema-engine/connectors/sql-schema-connector/src/flavour/postgres.rs) 〔要約経由〕 |
| Prisma | `db pull`・`migrate dev` の差分計算 | `pg_class`（`relispartition`・`relhassubclass`・`relrowsecurity`・`reloptions`・`reltype > 0`）・`pg_namespace`・`pg_constraint`・`pg_views`・`pg_type`・`pg_enum`・`information_schema.columns`（`data_type`・`udt_name`・`numeric_precision` ほか）・`pg_attribute`・`pg_attrdef`・`pg_index`・`pg_am`・`pg_opclass`・`pg_proc`・`pg_language`・`pg_extension`・`information_schema.sequences`。関数 `obj_description`・`col_description`・`format_type`・`pg_get_expr`・`pg_get_constraintdef`・`pg_get_functiondef` | `typinput::regproc::text` | 反映 | [postgres.rs](https://raw.githubusercontent.com/prisma/prisma-engines/2997580c8cb38878f73e100453e7b27119e8faeb/schema-engine/sql-schema-describer/src/postgres.rs)（`load_migrations_table` の SQL は未確認） 〔要約経由〕 |
| Rails（ActiveRecord main） | 接続確立直後 | `SET SESSION`（`standard_conforming_strings`・`intervalstyle`・`client_min_messages`・`timezone`。値が ParameterStatus と違うときだけ）・`SET search_path`。型マップは既知 OID の固定表で、問い合わせしない | — | 接続 | [postgresql_adapter.rb](https://raw.githubusercontent.com/rails/rails/408e6a3e29d6a7ebc212c352eeac094c053598d6/activerecord/lib/active_record/connection_adapters/postgresql_adapter.rb) 〔要約経由〕 |
| Rails | 型マップに無い OID を初めて見たとき | `pg_type`（`oid`・`typname`・`typelem`・`typdelim`・`typinput`・`typtype`・`typbasetype`）LEFT JOIN `pg_range`（`rngsubtype`）。初回は `typtype IN ('r','e','d')` の一括も | 旧版のみ `'pg_catalog'::regnamespace` | 通常 | 同上 〔呼び出し元は原文確認。SQL の列は要約経由〕 |
| Rails | モデルのスキーマ読み込み・`table_exists?`・マイグレーション | `pg_class`・`pg_namespace`（`relkind IN ('r','v','m','p','f')`・`ANY (current_schemas(false))`）・`pg_attribute`・`pg_attrdef`・`pg_type`・`pg_collation`・`format_type`・`pg_get_expr`・`col_description`・`pg_constraint`（PK）・`pg_depend`・`pg_get_serial_sequence` | `<表名>::regclass`・`'pg_class'::regclass`・`oid::regclass::text` | 通常 | 同上・[schema_statements.rb](https://raw.githubusercontent.com/rails/rails/350cf02795c538718683e42853c820e6bbdcfeae/activerecord/lib/active_record/connection_adapters/postgresql/schema_statements.rb) 〔要約経由〕 |
| Rails | `db:schema:dump`・reflection | `pg_index`・`pg_am`・`pg_constraint`（`f`・`c`・`u`・`x`）・`pg_get_indexdef`・`pg_get_constraintdef`・`obj_description`・`pg_inherits`・`pg_get_partkeydef`（`relkind IN ('r','p')` の表ごと。8.0 以降）・`pg_depend`（拡張のメンバー） | `c.confrelid::regclass::text`・`'pg_extension'::regclass` ほか | 反映 | 同上。`pg_get_partkeydef` の呼び出し条件の出典は表の直下の注 〔`pg_get_partkeydef` の呼び出し条件は原文確認。他は要約経由〕 |
| Django（main） | 接続時 | `set_config('TimeZone', ...)`（ずれているときだけ）。版数は `server_version`（問い合わせなし） | — | 接続 | [base.py](https://raw.githubusercontent.com/django/django/816ea69cb8d24df97611935384d380a752c14e0f/django/db/backends/postgresql/base.py)・[operations.py](https://raw.githubusercontent.com/django/django/da19b3897dc7c2e99b120d40322b36b4f1a09fe8/django/db/backends/postgresql/operations.py) 〔要約経由〕 |
| Django | `migrate`（`django_migrations` の存在確認は `get_table_list`） | `pg_class`・`pg_namespace`（`relkind IN ('f','m','p','r','v')`・`relispartition`・`pg_table_is_visible`）・`obj_description` | — | 通常 | [introspection.py](https://raw.githubusercontent.com/django/django/6cff02078799b7c683a0d39630d49ab4fe532e7c/django/db/backends/postgresql/introspection.py)・[recorder.py](https://raw.githubusercontent.com/django/django/9ea5f4facca9931519109ae5d3646d3077da3e5f/django/db/migrations/recorder.py) 〔要約経由〕 |
| Django | `inspectdb`・`get_constraints` ほか | `pg_attribute`・`pg_attrdef`・`pg_collation`・`pg_type`・`pg_constraint`・`pg_index`・`pg_am`・`pg_depend`・`pg_get_expr`・`pg_get_indexdef`・`col_description`・`unnest ... WITH ORDINALITY` | `'pg_class'::regclass` | 反映 | 同上 〔要約経由〕 |

Rails の `pg_get_partkeydef` の呼び出し条件の出典（いずれも `https://raw.githubusercontent.com/rails/rails/<コミット>/activerecord/lib/active_record/` 以下）。

- main `350cf02795c538718683e42853c820e6bbdcfeae`: `schema_dumper.rb`（`read_schema_metadata`）・`connection_adapters/abstract/schema_statements.rb`（`table_options`）・`connection_adapters/postgresql/schema_statements.rb`（`fetch_table_options`）
- v8.0.0 `dd8f7185faeca6ee968a6e9367f6d8601a83b8db`: `connection_adapters/postgresql/schema_statements.rb`（`table_options`・`table_partition_definition`）・`connection_adapters/postgresql_adapter.rb`（`supports_native_partitioning?`）
- v7.2.0 `fb6c4305939da06efdf2893d99130e7829c53e8b`: `table_options` はコメントだけを読み、呼ばない

### 3.3 棚卸しから読み取れること

- **物理接続の確立でカタログを引くのは Npgsql だけ**だった（型ロード。D3 の段 1）。psql・libpq・pgjdbc・psycopg・
  node-postgres・pgx は接続時にカタログを引かない。
- **物理接続の確立・ドライバ／dialect の初期化でカタログ以外の文を送る**のは SQLAlchemy（`version()`・`current_schema()`・
  `SHOW`）・Rails（`SET`）・Django（`set_config`）で、条件付きで libpq・pgjdbc も送る。これらはカタログの段ではなく
  §3.4 の P4・P5（ほか）で満たす。
- **マイグレーションの初期化（接続の直後。区分は「通常」）**で引く道具がある。Prisma の migrate は SCHEMA の存在確認に
  `pg_namespace`、履歴表の存在確認に `pg_class`・`pg_namespace` を引き、あわせて `version()`・`current_setting`・
  `pg_advisory_lock` を送る。Alembic・Django・Rails も履歴表の存在確認でカタログを引く。
  - Prisma の `pg_namespace` 参照は、物理接続の確立ではなくマイグレーションの初期化の条件に当たる。表そのものは段 1 で
    提供される（Npgsql の型ロードのため）が、Prisma の初期化全体が通るのは段 2（`pg_class` の全列）と P4・P7 がそろった
    ときで、検証は §5 の I4 の (g) に当たる。段 1 の受け入れ（I3 の接続の検証）に Prisma は含めない。
  - `pg_namespace` の行は D1 の可視集合（組み込み＋自テナントの SCHEMA）に限られるため、存在確認の応答は他テナントの
    SCHEMA の存在を映さない。
  - Prisma の物理接続の確立（実行時のクライアント）の問い合わせは棚卸ししていない（未確認）。出典は schema engine の
    migrate 経路だけである。
- **通常動作で必須**なのは、未知 OID の型照会（pgjdbc・Rails）と、アプリの表の存在確認・列定義の読み込み（Rails・Django・
  Alembic・Prisma のマイグレーション本体）。本サーバーが公告する型 OID はすべて組み込み型（WIRE-13 のポインタ）なので、
  未知 OID の照会は現状では起きにくい。
- 権限関数（`has_table_privilege` 等）で絞るのは pgjdbc の設定時と psql `\l+` だけで、他は `pg_table_is_visible` と
  名前の除外（`pg_catalog`・`pg_toast`・`information_schema`）で絞る。
- `information_schema` を使うのは Prisma（`columns`・`sequences`）と pgjdbc の `_pg_expandarray` だけだった。
- psql の問い合わせの形はサーバー版数で分岐する。本サーバーは `server_version=14.0` を公告しているため、psql 17 は
  PostgreSQL 14 向けの形を送る（§7 の O3）。

### 3.4 カタログ以外の前提（カタログを提供しても解消しない差分）

次の構文・関数は現状の engine に無いか、FROM の無い SELECT に限られる（コード検索で確認）。カタログの段の前提として
別 Issue で扱う必要がある（起票はオーナー承認の後。分け方は §5 の P 群と §7 の O7）。各段が前提にする P は §5 の前提の列で決まる。段との前後関係（O7 との関係と U9 の決定）は §5 の「P 群と段の前後関係」に従う。

| ID | 前提 | 使う道具 | 現状 |
| -- | ---- | -------- | ---- |
| P1 | `pg_catalog.` で修飾した関数名・型名（`pg_catalog.format_type(...)`・`::pg_catalog.regclass`） | psql・SQLAlchemy | #4526 で式の位置の関数名とキャストの型名を実装済み（下の「P1 の実装（#4526）」）。関係名・列型などは未対応 |
| P2 | `OPERATOR(pg_catalog.~)` 構文・`COLLATE pg_catalog.default` | psql | 実装済み（#4527。受理の範囲と PG17 との差は `regex-matcher.md`「OPERATOR() の構文」・`icu-collator-adoption.md`「明示の default 照合」） |
| P3 | `oid`・`name`・`"char"`・OID 別名の型（D3 の各段）、段 2 の `pg_node_tree`、段 3 以降の `int2vector`・`oidvector`、段 4 の `aclitem`、それらの text／binary 入出力 | 全般 | 型として無い。`oid` の text 入出力と int2・int4・int8・text・varchar とのキャスト・比較は #4385 で実装済み（式・結果列専用。binary・列型・並べ替えなどの消費者は未対応で #3562 に残す） |
| P4 | `version()`・`current_database()`・`current_setting(...)`・`set_config(...)` | SQLAlchemy・Prisma・Npgsql・Django・pgjdbc | #4528 で FROM の無い SELECT に実装済み（下の「P4 の実装（#4528）」）。`set_config('fandhe_db.tenant', ...)` は `42601` のまま。`current_database()` と `pg_database.datname`（段 4）は同じ値を返す。値は接続時に一度だけ確定してセッションに持ち、両方がそれを読む（値の決め方は #3562 の U7）。確定の処理は P4 で作り、段 4 はそれを再利用する。`current_setting` の契約は §5 の P 群の行 |
| P5 | `SHOW` の一般の GUC（`standard_conforming_strings`・`transaction_read_only`・`default_transaction_read_only`）・`SET SESSION <GUC>`（`intervalstyle`・`client_min_messages`・`extra_float_digits`・`application_name`） | SQLAlchemy・Rails・libpq・pgjdbc・Npgsql | #4529 で実装済み（下の「P5・P8 の実装（#4529）」） |
| P6 | `current_schemas(...)`・`current_schema()` を FROM のある文の中で使う（`nspname = ANY(current_schemas(false))`） | pgjdbc・Rails | #4530 で表を読む `SELECT`（JOIN の選択リストを含む）とその内側の読み取り・書き込み文、系列・JOIN を本文に持つ派生表の中に実装済み（下の「P6 の実装（#4530）」）。残りの形は #4530 |
| P7 | `pg_advisory_lock`（ロックの名前空間は認証済みテナントとキーの組。同じテナントの別セッション間では競合し、別テナント間では同じキーでも競合しない）。テナントをまたいで直列化しないため、Prisma の `migrate deploy` の検証はテナント固有の SCHEMA に限る（§5 の I4 の (g)） | Prisma | #4531 で FROM の無い SELECT の単独の呼び出しに実装済み（下の「P7 の実装（#4531）」） |
| P8 | `pg_is_in_recovery()` | libpq・pgx・Npgsql（条件付き） | #4529 で FROM の無い SELECT に実装済み |
| P9 | `generate_series`（FROM 句の集合返却関数）・`array_upper` | pgjdbc（`TypeInfoCache`） | #4532 で `array_upper` と派生表・LATERAL の系列の形を実装済み（下の「P9 の実装（#4532）」）。原文の残りは #4532 |
| P10 | `unnest`（`WITH ORDINALITY` を含む）・`generate_subscripts`・`row_number() OVER`（棚卸しの各行が使う呼び出し形） | SQLAlchemy（reflection）・Django（introspection）・pgjdbc（メタデータ API） | #4533 で確かめ、不足していた形（`generate_subscripts`、選択リストの集合返却関数、`LATERAL` を付けない `FROM unnest`、複数引数、JOIN の上の順位付け窓関数）を足した。残る形と受け皿は下の「P10 の実装（#4533）」。§5 では I5 の前提 |

#### P1 の実装（#4526）

- 解決は字句解析の出口の 1 か所（`sql::pg_catalog_name`）。静的な表だけで決まり、カタログもテナントも読まない。
  - 実装済みの組み込み関数の呼び出しと、綴りを持つ組み込み型の `::`・`CAST` は、未修飾と同じに解決する。
  - それ以外の名前は、同名の UDF・ENUM があっても解決しない。型は `42704`。関数は式の束縛器まで届く位置で
    `42883`、それより前に拒否する位置では下の表の応答になる。
  - 保存される定義（ビュー・CHECK・索引式・生成列・DEFAULT・ポリシー・宣言的 UDF）は解決後の裸の名前で描画される。
    許可表の全名は組み込みの予約名で、裸の呼び出しは組み込みとして解決する（SCHEMA 配下の同名の関数は修飾して
    呼んだときだけ当たり、`search_path` では選ばれない）。このため再読込後も同じ組み込みに当たる。保存形式の変更は無い。
- PostgreSQL 17.11 との差（`scripts/pg17_compare/pg_catalog_names/`。受け皿は #3562）。

| 形 | PG17 | 本実装 |
| -- | ---- | ------ |
| 列型の `pg_catalog.int4` | 受理 | `0A000` |
| `::pg_catalog.bpchar`・`_int4`、長さなしの `::pg_catalog.bit` | 受理 | `0A000` |
| `::pg_catalog.char`（内部の `"char"` 型）・`name` | 受理 | `42704` |
| `pg_catalog.int4 '1'`・`pg_catalog.int4(1)` | 受理 | `42601` |
| `pg_catalog.position('a', 'b')` など関数形が無いもの | 受理 | `42883` |
| `pg_catalog.row_number()`（`OVER` なし） | `42809` | `42883` |
| 修飾子の引用・関数名の引用・`.` の前後の空白 | 受理 | `42601` |
| `::pg_catalog.timetz`・`varbit` | 受理 | `42704` |
| `timestamp with time zone`・`interval day` を `pg_catalog.` で修飾 | `42601` | `0A000` |
| `double precision`・`character varying` を `pg_catalog.` で修飾 | `42601` | `42704` |
| 関数の列名の大小（未修飾でも同じ） | 小文字 | 入力の綴り |
| `current_schema()` の型 OID（未修飾でも同じ） | 19（`name`） | 25（`text`） |

- 組み込みに無い修飾した関数名の応答は位置で違う。PostgreSQL 17 はどの位置でも `42883`。同名の UDF があっても
  当たらない。
  `FROM` 句以外は、未修飾の非組み込み名でも同じ SQLSTATE（拒否する段は本 Issue で変えていない）。

| 位置 | 本実装 |
| ---- | ------ |
| 選択リスト・`WHERE`・`ORDER BY`・`GROUP BY`・`HAVING`、`UPDATE`／`DELETE` の `WHERE`、CTAS、ポリシー、`CREATE FUNCTION f(x) AS ..` の本体 | `42883` |
| `INSERT` の `VALUES`・`UPDATE SET`・`DEFAULT`・`CHECK`・ビュー本文・実体化ビュー本文・`OVER ()`・`nosuch(*)`・`nosuch(DISTINCT n)` | `42601` |
| 生成列の式 | `42P17` |
| 索引式 | `0A000` |
| `FROM` 句の関数（未修飾は `42883`） | `0A000` |
| `LANGUAGE sql` の本体 | 定義は成功し、呼び出し時に `42883` |

- `$n::型` と関数の引数の `$n` は未修飾でも未対応で、修飾形も同じ。
- 棚卸しの再確認（§3.2 の固定コミットの `describe.c`・`base.py` の原文を 2026-12-22 に直接取得）。
  - psql が修飾して呼ぶ名前のうち実装済みは `array_length`・`array_to_string`・`lower`・`string_agg`、型は
    `oid`・`int2`・`text`・`regproc`・`regtype`・`regnamespace`。
  - 未実装は `format_type`・`pg_get_*`・`*_is_visible`・`obj_description`・`quote_ident`・`quote_literal`・`format`・
    `btrim`・`concat_ws` などで、`42883` になる（`array_upper` は #4532 で実装）（#3346。`current_setting`・`version` は #4528 で実装）。型は
    `regclass`・`regprocedure`（#4387・#4388）、`regoperator`・`regdictionary`・`char`（#3562）。
  - FROM 句の `pg_catalog.generate_series` は #4532。`pg_catalog.unnest` の修飾形は #4533。`OPERATOR(...)`・`COLLATE pg_catalog.default` は #4527 で実装済み（§3.4 の P2）。
  - SQLAlchemy の `base.py` が修飾して呼ぶ SQL の文字列には、版数の取得 `select pg_catalog.version()` がある
    （#4528 で原文を再確認）。reflection のクエリは Python の式で組み立てるため、送る形は未検証。

#### P10 の実装（#4533）

§3.2 の棚卸しの呼び出し形を、カタログ relation を同じ型の列を持つ利用者の表へ置き換えた SQL で確かめた（2026-12-27。
カタログの提供は本節の範囲外）。出典は SQLAlchemy `base.py`（4b13b4a の `_constraint_query`・`_index_query`）、
Django `introspection.py`（6cff020）、pgjdbc `PgDatabaseMetaData.java`（REL42.7.8 の索引情報）。

| 形 | 出典 | 置き換えた SQL | 従来の応答 | 現在 |
| -- | ---- | -------------- | ---------- | ---- |
| A1 | SQLAlchemy 制約 | JOIN を本文に持つ `SELECT ..., unnest(arr) AS v, generate_subscripts(arr, 1) AS o` を派生表にして外側で結合する | 42601 | 受理 |
| A2 | SQLAlchemy 索引 | 単一表の本文で関数を展開し、派生表として外側で `LEFT JOIN` する | 42601 | 受理 |
| B | Django の索引の内省（`get_constraints`） | `FROM s, unnest(s.arr, s.tags) WITH ORDINALITY k(key, option, arridx)` | 42601 | 受理（派生表の本文に置く原文の包み方も受理） |
| C | pgjdbc | `row_number() OVER (PARTITION BY ... ORDER BY ...)` を JOIN の上で使い、派生表を `SELECT * ... WHERE ... ORDER BY` で包む | 42601 | 受理。`getColumns` が本文の選択リストに併せる式は下の「JOIN の窓の本文の式」（`pg_get_expr` とカタログの表を除く） |
| D | Django の制約の内省（相関の `ARRAY`） | `array(SELECT ... FROM unnest(s.arr) WITH ORDINALITY ... ORDER BY ...)` | 0A000 | 受理（下の「相関の `ARRAY`」） |

上表の受理は利用者の表へ置き換えた最小の形の結果で、原文の文全体は次の要素が残るため通らない
（2026-12-28 に engine で確認。いずれもカタログ relation の提供は別）。

| 原文が併せ持つ要素 | 関係する形 | 本実装 |
| ------------------ | ---------- | ------ |
| `$n`（派生表を含む文。下の「派生表を含む文の `$n`」の受理位置を除く） | A1・A2 | 42601（#4532） |
| 派生表を入力にする JOIN を、さらに派生表にする | A1・A2 | 列参照と `WHERE` だけの形は受理（#4532）。それ以外は `0A000` か既存の SQLSTATE |
| 外側の `array_agg(... ORDER BY ...)` | A1・A2 | 単独の派生表の外側は受理（本文の形ごとの範囲は下記）。JOIN の外側は 0A000（#4533） |
| 集計を本文に持つ派生表を、さらに JOIN の入力にする | A2（`_index_query`） | 本文の `FROM` が派生表のとき 42601（#4533） |
| 本文の選択リストの式 | C（`getColumns`） | 下の「JOIN の窓の本文の式」の 3 形は受理。`pg_get_expr` は未提供 |
| 本文の JOIN の `WHERE` の `a.attnum > 0`・`NOT a.attisdropped` | C（`getColumns`） | 42601（窓の有無によらない。#4533。2026-12-30 確認） |
| 本文の `LEFT JOIN` の `ON` の定数条件（`dc.relname = 'pg_class'` など） | C（`getColumns`） | 42601（窓の有無によらない。#4533。2026-12-30 確認） |
| 本文・外側の `LIKE ?` | C（`getColumns`） | 受理（#4532） |

本文の `WHERE true` は `42703`（定数を読むのは単一の `SELECT` の JOIN だけ。下の「JOIN の `WHERE` の定数の項」。#4532）。

2026-12-29 に固定した版の原文を読み直して残りを確かめた。pgjdbc `getColumns` は 2 つの relation にまたがる条件・`nullif`・
`current_database()`・`pg_get_expr` を窓の本文に併せる（`pg_get_expr` 以外は下の「JOIN の窓の本文の式」で受理）。Django の制約の相関の `array(SELECT ...)` は下で受理した。

**JOIN の窓の本文の式**: pgjdbc `getColumns`（REL42.7.8。コミット 9a5492d。REL42.7.14 の本文の SQL も同じ）が
`row_number()` と併せる式のうち、次の 3 形を字面のとおりに受ける。順位付け窓関数を持つ JOIN の本文（派生表の本文を含む）に限る。

- `<列> OR (<列> = '<文字列>' AND <列>)`（`boolean`・`text`・`boolean` の列）。SQL の 3 値論理で、結果は `boolean`、
  別名が無ければ `?column?`
- `nullif(<列>, '<文字列>')`（`text` の列）。別名が無ければ `nullif`
- `current_database()`（`pg_catalog.current_database()` も同じに受理する）。別名が無ければ `current_database`

どれも行内で決まり実行時に失敗しないので、窓の計算の後に評価しても値は変わらない。失敗しうる演算・型変換は
この理由でも受けない。読む列は本文の結果列にするので、権限・RLS・行ポリシー・行数の上限はほかの列と同じに掛かる。
式の項目を指す `ORDER BY`（別名・序数）は受けない（読む列の値で並べ替えないため）。原文の `pg_get_expr`、古いサーバー
向けの `null as <名前>`、原文に無い式（`CASE`・算術・ほかの関数）は受けない。照合は `window_join_expr.scn`
（PostgreSQL 17.11。3 値論理の 27 通りを含む）。`current_database()` を含む文の記録は、列の型とデータベース名が違うので
一致にならない。

受理する形は次のとおり。

- `FROM` の後続位置の `unnest(<列>[, ...])`（`LATERAL` の有無を問わず、カンマ・`INNER`・`CROSS`・`LEFT`）。引数は先行する
  1 つの relation の配列列に限る。複数引数は短い側を NULL で補う
- 選択リストの `unnest(<列>)`・`generate_subscripts(<列>, <整数定数か NULL>)`（単一表の走査と JOIN。`WHERE`・`ORDER BY`・
  `LIMIT`・`OFFSET` を併用できる）。展開は `WHERE` の後で行い、行数は結果行の上限、大きさは arena の上限で先に検査する
- JOIN の選択リストの `row_number()`・`rank()`・`dense_rank()` `OVER (PARTITION BY <列> ORDER BY <列>)`
- 上の 2 つを本文に持つ派生表。本文は最上位の文と同じ組み立てで具体化し、外側の `WHERE`・`ORDER BY`・集計・列名リストを
  併用できる。集合返却関数の本文は、`ORDER BY`・`LIMIT`・`OFFSET` が無く、単一表か実表どうしの JOIN を読むときに限り
  JOIN の入力にもできる（内側の走査・結合と展開後の行は文全体の共有予算に計上する）。DDL を積んだ Tx でも読める
- 本文の `FROM` が `WITH` の CTE と同じ名前を指す形は 0A000（名前を実表へ解決し直さない）
- 評価後射影形の本文（`ORDER BY`・`LIMIT`・`OFFSET`・集計・窓・JOIN・集合返却関数など）を持つ派生表の外側の
  `array_agg(<列>)`・`array_agg(CAST(<列> AS text))`（内側 `ORDER BY` は列参照だけ）と `bool_and`・`bool_or`・`every`
  （列引数）。状態の上限は表の走査の集計と同じ（超過は 54000）。素の `SELECT` を本文に持つ派生表はインライン展開し、
  外側の集計にはビュー越しの規則を適用する
- JOIN を本文に持つ派生表の直下の、`LATERAL` 語の無い `unnest`（複数引数・`WITH ORDINALITY` を含む）。本文の
  `SELECT *` は、表の列と `unnest` の公開名を並べる（列名の重複、表と `unnest` 以外の relation を含む形は 0A000）。
  本文の `unnest` は派生表 1 件・入れ子 1 段に数える（件数・サブクエリ深さの上限超過は 54000）

並べ替え・窓のキーにできる型は素の走査と同じで、拒否の SQLSTATE と文言も利用者の列名で素の走査と同じにする
（本文の列を受ける内部名は応答に出さない）。`WHERE` の `$n` は拡張クエリの `Describe(Statement)` でも素の走査と同じに扱う。

選択リストの別名は `AS` を要る。同じ列参照を 2 回選んだ出力名は `ORDER BY` で曖昧にしない。

PostgreSQL 17.11（`scripts/pg17_compare/srf_call_forms/`。派生表の形は `derived.scn` が全件一致）との差は次のとおり。下表の形は、拒否か列の型の違いのほか、引用付きの語を引用の無い語と同じに読んで受理する形を含む。そのうち利用者の同名の関数がある場合は、エラーなしで PostgreSQL と違う値を返す（2026-12-30 に 17.11 で確認。受け皿 #4620）。

| 形 | PostgreSQL | 本実装 |
| -- | ---------- | ------ |
| CTE を読む本文を持つ、集合返却関数か JOIN の窓の派生表 | 受理 | 0A000 |
| 本文の `FROM` に入れ子の派生表を置く、集合返却関数か JOIN の窓の派生表 | 受理 | 42601 |
| `LATERAL` の派生表の本文に置いた集合返却関数か JOIN の窓 | 受理 | 42601 |
| 集合返却関数か JOIN の窓の派生表を、`UNION`・`EXISTS` の中に置く | 受理 | 42601 |
| 集合返却関数か JOIN の窓の派生表を、`FROM` の `unnest` の左側にする・外側の派生表でさらに包む | 受理 | 0A000 |
| `ORDER BY`・`LIMIT` を持つ集合返却関数の本文、または JOIN の窓の本文を持つ派生表を JOIN の入力にする | 受理 | 0A000 |
| 派生表の本文に置いた `LATERAL` 語つきの `unnest`・系列 | 受理 | 0A000 |
| 派生表の本文の `SELECT *` で列名が重複する形 | 受理 | 0A000 |
| `unnest` を持つ派生表の本文の `SELECT *` に、入れ子の派生表・CTE を含む形と、ビューを `unnest` の引数にする形 | 受理 | 0A000 |
| 派生表の本文の `unnest` で、派生表の件数か入れ子の段数が上限を超える形 | 受理 | 54000 |
| 評価後射影形の本文を持つ派生表の外側の、`array_agg` の `DISTINCT`・`FILTER`・式の引数やキー、`string_agg`・`json_agg`・`jsonb_agg`・分散 | 受理 | 42601 |
| 評価後射影形の本文を持つ派生表の外側の `array_agg` で、本文の配列列を引数か内側 `ORDER BY` にする（`VECTOR` 列も同じ 42703。PG17 本体に型は無い） | 受理 | 42703 |
| 評価後射影形の本文を持つビュー・`WITH`、データ変更 CTE の外側の `array_agg`・bool 系の集計 | 受理 | 42601 |
| 本文が結合の派生表を外側が読む文（外側の集計を含む）を、DDL を積んだ Tx で実行する | 受理 | 0A000 |
| JOIN の窓の本文の選択リストの、上の 3 形でない式・`ORDER BY` が式の項目を指す形 | 受理 | 42601 |
| JOIN の窓の本文の式の、`text` でも `boolean` でもない列（`varchar`・`character(n)` の `nullif` を含む） | 受理するもの・型の誤りになるものがある | 0A000 |
| JOIN の窓の本文の `current_database()` の列の型 | `name` | `text`（P4 と同じ） |
| JOIN の窓の本文を、cursor・`EXPLAIN`・ビュー・matview・CTAS・`INSERT ... SELECT` に置く | 受理 | 42601 |
| JOIN の窓の本文の `"nullif"(...)`・`"NULLIF"(...)`。`search_path` の先に利用者の `s1.nullif(text, text)` がある | 利用者の関数の値 | 組み込みの `nullif` の値（#4620） |
| JOIN の窓の本文の `"nullif"(...)`・`"NULLIF"(...)`・`"CURRENT_DATABASE"()`。同名の関数が無い | 42883 | 受理（#4620） |
| JOIN の窓の本文の `x "OR" (...)`・`... "AS" r` | 42601 | 受理（#4620） |
| 単一表の `"nullif"(...)`、`WHERE` の `"OR"`、窓の `"OVER"`・`"PARTITION" BY`（従来からの読み方） | 42883・42601 | 受理（#4620） |
| JOIN の窓の本文の式の値の合計が arena の上限を超える | 受理 | 54000 |
| 式の中の関数・`*` との併用・`DISTINCT`・`GROUP BY`・定数配列の引数 | 受理 | 42883・42601・22000 |
| `pg_catalog.unnest(<列>)`（選択リスト） | 受理 | 42883 |
| 上の形でない `ARRAY(SELECT ...)`（`LIMIT`・降順・`DISTINCT`・集計・内側の追加の条件・逆順の `ON`／`WHERE`・非修飾の外側参照） | 受理 | 0A000 |
| 相関の `ARRAY` を持つ文の `LIMIT`・`OFFSET`・`$n`・配列を指す `ORDER BY`、派生表・CTE・集合演算・ビュー・`EXPLAIN`・cursor の中 | 受理 | 0A000・42601 |
| 相関の `ARRAY` を持つ文を、DDL を積んだ Tx で実行する | 受理 | 0A000 |
| 相関の `ARRAY` の、整数系でないキーでの結合・上の一覧に無い結果の要素型 | 受理 | 0A000 |
| 相関の `ARRAY` の内側の、予約語と同じ綴りの列（修飾した参照と、`"true"`・`"false"`・`"null"` 以外の引用付き参照） | 受理 | 0A000 |
| 相関の `ARRAY` の内側で、内側の表に無い非修飾の列（PostgreSQL は外側の列に解決する） | 受理 | 42703 |
| 別々の relation の列を引数にする複数引数 | 受理 | 0A000 |
| 既定の列名が重なる複数引数 | 受理 | 0A000 |
| 選択リストの集合返却関数と `FROM` の `unnest` の併用 | 受理 | 42601 |
| `LIMIT` を持つビューに対する選択リストの集合返却関数 | 受理 | 42601 |
| `WHERE` にサブクエリを持つ選択リストの集合返却関数 | 受理 | 42883 |
| JOIN の順位付け窓関数と `*` の併用 | 受理 | 42601 |
| JOIN の窓の定義の、列と向き指定以外（フレーム句・式・`COLLATE`） | 受理 | 42601 |
| 配列・`bytea`・`bit` の列（展開した `bytea` 要素を含む）を選択リストの集合返却関数の `ORDER BY` キーにする（素の走査と同じ制約） | 受理 | 22000 |
| ENUM・`interval`・`character(n)`・`bit`・配列・`bytea`・`jsonb` の列を JOIN の窓のキーにする（素の走査の窓と同じ制約） | 受理 | 22000 |
| 窓つきの文の `ORDER BY <jsonb の列>`（素の走査の窓と同じ制約） | 受理 | 42601 |
| `json` の列を並べ替え・窓のキーにする（素の走査と同じ） | 42883 | 22000 |
| `WHERE` の中の `unnest` | 0A000 | 42883 |
| `FROM` で後ろの relation の列を参照 | 42P01 | 0A000 |
| JOIN の `ON`・`WHERE` の数値リテラルとの比較（本 Issue 以前からの JOIN の制約。`WHERE` の整数列の等値は「P9 の実装（#4532）」で受理） | 受理 | 42601 |
| 窓の別名・序数での `ORDER BY`（JOIN の上） | 受理 | 42601 |
| 集合返却関数と同じ名前のユーザー定義関数があるセッションの選択リスト | 組み込みを選ぶ | 0A000 |
| 列単位の `SELECT` だけを持つロール | 受理 | 42501（表の `SELECT` を要る） |
| `AS` の無い選択リストの別名・後置の `isnull`／`notnull`（通常の走査と同じ） | 受理 | 42601 |
| JOIN の参照されないウィンドウ定義に修飾した列を書く | 列があれば受理、relation が無ければ 42P01 | 42601 |
| 非バイト列順の照合（ICU）の列を持つ表を読む、`ORDER BY` つきの選択リストの集合返却関数（キーがその列でなくても） | 受理 | 0A000 |
| 同じ表を読む JOIN の順位付け窓関数、同じ表の配列列を引数にする `FROM` の `unnest` | 受理 | 0A000 |
| 同じ列を違う書き方で 2 回選んで `ORDER BY`（`id, s.id`）・同じ関数を同じ別名で 2 回選んで `ORDER BY` | 受理 | 42702 |

展開した `jsonb` 要素の値と順序は一致し、文字列表現の空白だけが異なる（本 Issue 以前からの出力形の差）。

定義の文脈（ビュー・matview の本文・CTAS）・`EXPLAIN`・`INSERT ... SELECT` の選択リストの集合返却関数と、それを本文に持つ
派生表は未対応。
本節で拒否する形の受け皿は #4533（open のまま残す）。
他の集合返却関数・`ROWS FROM` は #3160、`_pg_expandarray`・`int2vector` は #3345・#3346。

##### 相関の `ARRAY`（Django の制約の内省）

Django `introspection.py`（6cff020）の `get_constraints` は、2 表の JOIN の選択リストで次を使う。

```sql
array(SELECT attname FROM unnest(c.conkey) WITH ORDINALITY cols(colid, arridx)
      JOIN pg_attribute AS ca ON cols.colid = ca.attnum
      WHERE ca.attrelid = c.conrelid ORDER BY cols.arridx)
```

受理する形は次に限る（`sql/allowlist/array_subquery.rs`）。それ以外は従来の応答のまま。

- 外側: 最上位の `SELECT`。単一表か JOIN で、項目は列参照と `ARRAY`（8 件まで）だけ（`AS` 別名は可）。
  `WHERE` と、本文の列を指す `ORDER BY` を併用できる
- 内側: 上の形。`JOIN ... WHERE` は両方を書くか、両方を省く（省くときは要素そのものを並べる）。`ON` と `WHERE` の左右は
  原文の順。`unnest` の引数と `WHERE` の右辺は修飾した外側の列。`ORDER BY` は序数の昇順だけ
- 内側の列名の位置では、PostgreSQL 17 の予約語（型名・関数名にだけ使える語を含む）を列として読まず `0A000`
  にする（修飾の有無とも）。引用付きの `"true"`・`"false"`・`"null"` は列名のまま受ける。ほかの予約語と同じ
  綴りの列は、引用付きでも受けない（字句の段で引用の有無が残らないため）
- 型: 結合するときの要素・相関列・内側の 2 列は整数系（外側は `id` も可）。結果の要素は `text`・`varchar`・
  `smallint`・`integer`・`bigint`。`oid` の列は利用者の表に作れないので型に含めない（原文の `attrelid`・`conrelid` は
  `oid` で、カタログを提供するときに要る）

内側の表は参照者自身の権限・RLS で項目ごとに 1 回走査し、その行は結果行数の上限に従う（超過は 54000）。配列 1 件の
要素数・可変長の本文と、文全体で作る配列の量は `array_agg` と同じ上限（超過は 54000）。同じ要素に複数の行が当たる
順は、PostgreSQL では不定で、本実装は内側の走査の順にする。

原文の文全体は、2 つ目の相関スカラー副問い合わせ（JOIN の選択リスト）、`c.confkey[1]`、`$n`、`pg_table_is_visible`、
`c.contype != 'n'`（6cff020 の外側の `WHERE`）、カタログ relation と `oid` 型が残るので通らない（#4533）。

#### P4 の実装（#4528）

- 受理するのは FROM の無い SELECT だけ（実行と Describe。ルーチン本体・`DO` の中の同じ形と式を含む）。
  読み取り 3 関数は、`INSERT ... SELECT`・CTAS・`MERGE` の元・`UNION`・FROM のある文・トリガ本体が `0A000`、
  派生表・CTE・`DECLARE`・`EXPLAIN` が `42601`。4 名は組み込みの予約名で、同名の関数は作れない（保存済みの同名の関数は読み込まない）。
- 値: `version()` は `PostgreSQL 14.0 (fandhe-db)`、`server_version` は `14.0`、`server_version_num` は
  `140000`、`client_encoding` は `UTF8`。ParameterStatus と同じ定数を使う。
- `current_database()` は起動パラメータ `database` を認証成功後に 1 回だけ束縛する。識別子の規則（TABLE-6）に
  合わない値・無指定は固定値 `fandhe_db`。表示専用で、テナントの決定には使わない。重複指定は拒否する。
  段 4 の `pg_database.datname` は `SessionState::current_database()` を読む。これは #3562 の U7 の推奨を
  既定にしたもの。
- `current_setting` が公開するキー（名前は ASCII の大小無視）: `server_version`・`server_version_num`・
  `client_encoding`・`TimeZone`・`search_path`・`statement_timeout`・`row_security`・`hnsw.ef_search`・
  `hnsw.iterative_scan`・`hnsw.max_scan_tuples`。`SHOW` のあるキーは同じ値の生成経路を使う。
- `set_config` は、投影が 3 引数の呼び出し 1 項目だけで他の句が無い形を、対応する `SET` 文として実行する。
  変更できるキーは `TimeZone` と #4529 で足した 5 キー（下の節）。`search_path` を `set_config` で変える経路は
  設けていない（残件は #3562）。
  値の `NULL` は既定へ戻す。`$n` は値の引数だけ受理する。ルーチン本体・`DO`・トリガ本体の中では実行しない。

| 形 | PG17 | 本実装 |
| -- | ---- | ------ |
| `version()` の値 | 版・ビルド情報 | 固定値 |
| `current_database()` の型 OID | 19（`name`） | 25（`text`） |
| 一覧に無いキー・禁止キーの `current_setting` | `42704`（キー名を載せる） | `42704`（固定文言。区別しない） |
| `current_setting(k, missing_ok)`・引数が定数でない形 | 受理 | `0A000`（引数が `$n` の場合は `42601`。引用付きの語は下の表） |
| `set_config` の `server_version` | `55P02` | `42601` |
| `set_config` の `role`・`session_authorization`（存在しないロール） | `22023` | `42601` |
| `set_config` の `fandhe_db.tenant`・`row_security`・`search_path` | 受理 | `42601` |
| `set_config` の未知キー | `42704` | `42601` |
| `set_config(NULL, ...)` | `22004` | `42601` |
| `set_config` の 2 引数 | `42883` | `42601` |
| `set_config` の不正な `is_local` | `22P02` | `42601` |
| `set_config` と他の項目の併記 | 受理 | `42601` |
| `set_config(..., true)` | 文（Tx）の間だけ適用 | `0A000` |
| CHECK・DEFAULT・ビュー本文の 4 関数 | 受理 | 拒否（`42601`。`DEFAULT set_config(...)` は `0A000`） |
| 同名の関数の作成 | 受理 | `42723` |

- 一致した形（`postgres:17.11`、`scripts/pg17_compare/session_info_fns/`）: 4 関数の列名と `version`・
  `current_setting`・`set_config` の型 OID、不正な TimeZone の `22023`、引数の個数違いの `42883`、
  `ROLLBACK`・`ROLLBACK TO` で戻り `COMMIT` で残ること、READ ONLY の受理、失敗した Tx の `25P02`、
  索引式・生成列の `42P17`。
- 既定の `TimeZone` の表記の差（`Etc/UTC` と `UTC`）は本 Issue より前からのもの。
- `set_config` の SQLSTATE を PG17 に寄せるかは未決（#3562）。

引数の引用付きの `"null"`・`"true"`・`"false"`（大小無視）は列参照として拒否する（Issue #4597）。定数として読まない。
基準は、同じ位置に普通の列名を書いたときの既存の拒否に揃えること。

| 形 | PG17 | 本実装 | 理由 |
| -- | ---- | ------ | ---- |
| `set_config` の第 1〜3 引数 | `42703` | `42601`（`set_config is not supported`） | 定数でない引数と同じ。キーによる拒否の違いを応答に出さない（RLS-6） |
| FROM の無い SELECT で始まる文の `current_setting` | `42703` | `42703` | PG17 と一致（`current_setting(foo)` と同じ） |
| それ以外の文の `current_setting`（FROM のある文など） | 列があれば受理 | `0A000` | 列が実在しうるので、列が無いとは答えない |

- 拒否は構文段で行う（`Parser::parse_call_expr`）。適用の前なので設定は変わらない。裸の語と `$n` は変えない。
- 引用の印は字句段の `quoted_keyword_positions` が付ける。範囲は `SELECT` から同じ深さの `FROM` までの呼び出し。
  `FROM` より後ろに広げないので、2 関数と同じ名前の表・別名の列の並びは影響を受けない。
- FROM の無い SELECT でも、深さ 0 の `IS [NOT] DISTINCT FROM` より前に書いた `current_setting("null")` は、
  この `FROM` を数えて `0A000`（同じ位置の普通の列名・文字列定数は `42601`）。どちらも拒否なので許容する。
- `UNION` で始まる定数の枝は `42703`（`current_setting(foo)` は集合演算の拒否 `0A000`）。CTE の本体は `42601`。
- 定義・書き込みの文脈の `current_setting("null")` は `0A000` で、定数の引数の応答（索引式の `42P17` など）とは
  異なる。`set_config` の引数の `"null"` はそれらの文脈でも `42601`。どれも拒否。
- ルーチン本体・`DO` の `current_setting("null")` は、実行した時点で `42703`（`CREATE FUNCTION` は通る）。
- ルーチン本体の `set_config` の引数の `"null"` は、`CREATE FUNCTION`（`LANGUAGE sql` の `AS`・`RETURN`、
  plpgsql）の時点で `42601`。`DO` も `42601`。

#### P5・P8 の実装（#4529）

- `SHOW`・`SET`・`RESET`・`current_setting`・`set_config` は、1 つの許可リスト（`sql::session_settings` の
  `SETTINGS`）を共有する。`SHOW <名前>` は一覧の全キーを受理し、正規の綴りを列名にした text 1 行を返す。
  専用形を持つキー（`TimeZone`・`search_path`・`hnsw.*` 等）の応答は変えていない。
- 足したキーは次のとおり。「変更」が可のキーだけを汎用の `SET`・`RESET`・`set_config` が受理する。認証・テナント・
  ロール・RLS の設定は汎用の経路に入れない。

| キー | 変更 | 受理する値（既定） | `0A000`（PG17 では有効） | `22023` |
| ---- | ---- | ------------------ | ------------------------ | ------- |
| `IntervalStyle` | 可 | `postgres`（既定） | `postgres_verbose`・`sql_standard`・`iso_8601` | その他 |
| `client_min_messages` | 可 | `notice`（既定）・`warning`・`error` | `debug`・`debug1`〜`debug5`・`log`・`info` | その他 |
| `extra_float_digits` | 可 | 1〜3 の整数（既定 1。出力はどれも最短往復表記） | -15〜0 | その他 |
| `application_name` | 可 | 任意（既定は空） | なし | なし |
| `standard_conforming_strings` | 可 | 真を表す語（`on`） | 偽を表す語 | その他 |
| `transaction_read_only` | 不可 | `session_settings::transaction_read_only` の値（#4627） | — | — |
| `default_transaction_read_only` | 不可 | `SET SESSION CHARACTERISTICS` の既定が READ ONLY なら `on` | — | — |

- `application_name` は PG17 と同じ順（63 バイトで文字境界に切り詰め、印字可能 ASCII 以外のバイトを `\xNN`）で
  正規化して保存する。どの判定にも使わない。
- 起動パラメータ `application_name`（キー名の大小は区別しない。重複は後勝ち）は、認証成功後に同じ正規化を通して
  そのセッションの初期値にする。`SHOW`・`current_setting` が返し、`SET ... TO DEFAULT`・`RESET`・`RESET ALL`・
  `DISCARD ALL` の戻り先になる（PG17.11 の実測と同じ）。長い値・非 ASCII で接続を拒否しない。表示専用で、認証・
  テナント・ロール・権限の判定とログには使わず、他の接続からは見えない。
- 二重引用符の値（`"default"`・`"null"` を含む）はキーワードではなく値として扱う（PG17 と同じ）。
- 起動パラメータの扱いは `postgres:17.11` の psql（`PGAPPNAME`）で照合した。起動時に `boot`・80 文字・`é` 40 個・
  タブと改行を含む値を渡して `SHOW application_name` を見て、`SET application_name='b'` の後の `RESET application_name`・
  `SET application_name TO DEFAULT`・`RESET ALL`・`DISCARD ALL` が起動時の値へ戻ることを確かめた。
- 上の表の「対応できない値」は、受理して黙って無視する形を作らないために拒否する。二重引用符の値の制限は字句解析が
  引用識別子を識別子とハイフン区切りの語に限るためで、空白などを含む値は単一引用符で指定できる。
- `client_min_messages` は通知の下限として作用する（`INFO` は常に送る。エラー応答は対象外）。
- `transaction_read_only` は実際に書き込みを拒否する状態だけを `on` と返す。値の求め方は
  [explicit-transaction.md](explicit-transaction.md)「既定 READ ONLY の自動コミット・暗黙のトランザクション」。
  #4627 の後も `target_session_attrs` の判定は変わらない（`scripts/target_session_attrs_compare.sh` で確認）。
- 一覧に無い名前の `SHOW <名前>` は、禁止名と区別せず `42704`（固定文言）。`SHOW ALL` とその他の形は `42601`。
  未知の名前の `SET` は `42601` のままで、文言から名前を外した。
- `pg_is_in_recovery()` は P4 の関数と同じ位置（FROM の無い SELECT）で受理し、レプリカで `true`。予約名にした。
- `default_transaction_read_only`・`in_hot_standby` は ParameterStatus で報告しない。問い合わせの経路だけで libpq の
  判定が完結し、報告すると `SET SESSION CHARACTERISTICS`・`RESET ALL`・`ROLLBACK` の後の再通知が要るため。
- 読み取り専用に設定したプライマリを作る手段は設けていない（未決。受け皿は #3562）。案は起動オプション・ロールや
  テナントの既定・起動パラメータで、どれも接続の最初の問い合わせより前に有効であることが条件になる。
- 起動パラメータの解釈は `application_name` だけを足した（`extra_float_digits` 等は読み捨てる）。起動パケットの
  受理の範囲は変えていない。
- Rails の PostgreSQL アダプタは接続時に `intervalstyle` を `iso_8601` にする既定を持つ（未検証。Rails は実行して
  いない）。本サーバーは拒否するため、その場合は接続設定で `intervalstyle: false` が要る。`iso_8601` の出力対応は
  #3562。

PG17.11 との差（`scripts/pg17_compare/general_settings/`。受け皿は #3562）。

| 形 | PG17 | 本実装 |
| -- | ---- | ------ |
| `server_version_num` 等のサーバー固定値 | 実際の版 | 固定値 |
| `SHOW role` | `none` | `42704` |
| 未知の名前の `SET`・`RESET`、`set_config` | `42704` | `42601` |
| `SET server_version` | `55P02` | `42601` |
| `SET transaction_read_only`・`SET default_transaction_read_only` | 受理 | `42601` |
| `SET LOCAL <上の可の 5 キー>` | 受理 | `0A000` |
| `SET application_name = a, b` | `22023` | `42601` |
| 二重引用符の値が識別子でもハイフン区切りの語でもない（`TO "my app"` 等） | 受理 | `42601` |
| 上の表の `0A000` の値 | 受理 | `0A000` |
| `extra_float_digits` の小数・指数・16 進 | 受理（丸める） | `22023` |
| 引用しない語の値の大小（`TO Foo`） | 小文字化 | そのまま |
| `application_name` の切り詰めの `NOTICE`（`42622`） | 送る | 送らない |
| `application_name` の ParameterStatus（起動時・`SET` の後） | 送る（`GUC_REPORT`） | 送らない |
| 起動パラメータ `options` の `-c application_name=...` | 反映する | 読み捨てる |

libpq の実測（`scripts/target_session_attrs_compare.sh`。`postgres:17.11` の psql）。

| 接続先 | `read-write` | `read-only` | `primary` | `standby` | PG17 との照合 |
| ------ | ------------ | ----------- | --------- | --------- | ------------- |
| プライマリ | 受理 | 拒否 | 受理 | 拒否 | 一致 |
| 読み取りレプリカ／ホットスタンバイ | 拒否 | 受理 | 拒否 | 受理 | 一致 |
| 読み取り専用に設定したプライマリ | 拒否 | 受理 | 受理 | 拒否 | 本サーバー側は未検証（手段が無い。PG17 は実測） |

#### P6 の実装（#4530）

`current_schema()`・`current_schemas()` を、利用者の表を読む `SELECT`、書き込み文の式、行ロック句つき `SELECT` で受理した（TABLE-27 ポインタ）。

- 受理する形: 単一表の走査と検索・集計・JOIN・集合演算・CTE とビュー読みの `SELECT` の外側の条件・射影（CTE の本体と単一の表を読む派生表の中は含まない。autocommit・明示 Tx・一時表・セッションを持たない入口・ルーチン本体の文・データ変更 CTE の主クエリ）と、その Describe
- 内側の読み取りでも受理する: `EXPLAIN`（`FORMAT JSON`・`VERBOSE`・`ANALYZE` を含む）の対象の `SELECT`、`COPY (SELECT ...) TO STDOUT`、`DECLARE ... CURSOR` の問い合わせ、`INSERT ... SELECT`（`EXPLAIN [ANALYZE]` を含む）と `CREATE TABLE ... AS` の内側、採番項目の式
- JOIN の条件（`ON`・`WHERE`）は専用の葉で、`<列> {= < <= > >=} current_schema()`／`(current_schemas(b))[n]`／`ANY|SOME (current_schemas(b))` と、前 2 つの値を左に書いた形（演算子を反転して同じ葉にする）だけを受理する。`b` は定数に限り、左辺の裸の `true`・`false`・`null` は列名として読まない。添字の `n` は数値リテラルに限る（葉は左辺の表へ押し下げるため、列名を含む式を通すと別の表の列や曖昧な列を黙って解決する）。`ALL` は空配列で NULL でも真になり、外部結合の簡約の前提（葉は NULL で偽）を壊すため受理しない
- 結合 DML の `WHERE` と `MERGE` の `ON`・`WHEN ... AND` は JOIN の条件と同じ葉を受理する。結合 DML の `WHERE` はさらに `<>`／`!=`（`ANY` を除く）と `NOT` を受理し、比較演算子の反転（`=` は `<` と `>` の OR）で表すため、NULL の行と NULL になる値は対象にならない。`ANY`／`SOME` の否定は `ALL` が要るため受理しない。結合 DML の `FROM` の中の `JOIN ... ON` は受理しない
- JOIN の選択リストは `current_schema()`・`current_schemas(<定数>)`・`(current_schemas(<定数>))[<数値>]`（`AS` 別名可）を、列参照と集計に混ぜて受理する。項目を抜いた JOIN を本文、定数を戻す射影を外側にした評価後射影へ書き換え（`sql/allowlist/join_schema_fn.rs`）、外側は本文の列を型によらずそのまま運ぶ（`VECTOR`・配列の列を含む）。書き換えの結果、`GROUP BY`・`ORDER BY`・`LIMIT`・`OFFSET` と行数の上限は定数項目の無い同じ JOIN と同じになる。この形は値を本文の実行の前に解決し、JOIN は 1 回だけ実行する。定数項目を指す `ORDER BY`・`GROUP BY`（名前・序数）、`*`・`DISTINCT`・窓関数・集合演算との併用、定数項目しか無い `GROUP BY`／`HAVING` は受理しない。最上位の文だけで受理し、`EXPLAIN`・`COPY`・`DECLARE`・`INSERT ... SELECT`・CTAS などの内側では受理しない
- `current_schemas` の引数は真偽の定数（裸の `true`・`false`・`NULL` と `boolean` を付けた定数）だけ。列名や式は、名前が `t`・`f` でも、引用付きの `"true"`・`"false"`・`"null"` でも定数として読まず拒否する（FROM のある文は `0A000`。JOIN の条件の裸の列名は `42601`。FROM の無い形の裸の列名は `42703`。引用付きの語を定数として読まないよう、字句段がこの引数の引用の印を残す。制限: CTE 並びの `,` の後ろや `AS` の無い別名として `current_schemas (\"true\")` と書いた列の並びは、呼び出しと区別できず受理しないことがある）
- 開く位置は、最上位の読み取り文、書き込み文の式、行ロック句つき `SELECT`、上の内側の読み取りの区間（`core/schema_fn_scope.rs`）。`INSERT ... SELECT` の内側とデータ変更 CTE の主クエリが開かない形なら、外側の値を隠し、Describe も Execute と同じく閉じる。定義の文脈・`INSERT ... VALUES` の要素・再帰 CTE・`FROM` の関数呼び出し・分割実行（`PARTITIONED`）の文は閉じたまま（固定文言の `0A000` か既存の SQLSTATE）
- やり直すのは内側の読み取りだけで、台帳の照合・記録、カーソルの登録、`WITH HOLD` の前提の記録、行の書き込みは包まない。採番項目の式は、やり直さず採番の前に値を解決する
- 値は SCHEMA を持つ永続側のコアで解決する（一時表の走査と書き込み・`EXPLAIN (FORMAT JSON)` も同じ）
- 書き込み文（`UPDATE`・`DELETE` の `SET`・`WHERE`・`RETURNING`、`INSERT` の `RETURNING` と `ON CONFLICT DO UPDATE`、結合 DML と `MERGE` の代入式・挿入値・`RETURNING`、データ変更 CTE の副文、ビュー経由、`EXPLAIN [ANALYZE]` の DML）はやり直せないため、構文上 2 関数を含む文（述語のサブクエリはトークン列で判定）だけが束縛の前に 1 回解決する。含まない文は照会しない。台帳の文ハッシュは構文から作り、値を材料にしない
- 行ロック句つき `SELECT` は writer の取得を済ませてから読み取りだけを解決で包む。`SKIP LOCKED` で読み飛ばす場合の列の導出も同じ
- トリガ関数の本体と `WHEN` へは、発火元の文の値を渡さない。本体の DML の 2 関数は従来どおり拒否する
- 読み取りの側で開かない形（`FROM` の関数呼び出し・再帰 CTE）は、書き込み文の内側でも閉じたまま
- `MERGE` の元の問い合わせは、文全体の値の区間で評価する
- `DECLARE` は宣言時に行を確定するため、値も宣言時のもの
- CTAS の配列の列（`current_schemas(..)` の射影）は、CTAS が配列の列を未対応のため `0A000`（`WITH NO DATA` は受理）
- SCHEMA の DDL を積んだ Tx の CTAS は、内側に 2 関数があれば FROM の有無によらず固定文言の `0A000`
- ビュー・matview の本文は、本文のトークンに 2 関数の呼び出しがあれば定義の形によらず作成時に `0A000` にする。以前に作成できた形（`ORDER BY current_schema()` を持つビュー）の保存済みの本文は拒否せず、参照した文の `search_path` の値で評価する（読む経路で拒否すると、無関係な表の DDL とそのビューの `DROP VIEW` が失敗するため）
- 値の解決: 束縛が 2 関数に当たった文だけが `search_path` を解決し、同じ文を 1 回だけやり直す（使わない文には照会が増えない）。`USING PLAN` は LLM 呼び出しを二重にしないため、文のトークンに 2 関数の呼び出しがある文だけが束縛の前に解決する（含まない文は照会しない）。2 関数を使う文は、束縛より前に評価する部分クエリを 2 回評価しうる
- 自動コミットで認可の判定用に固定したスナップショットは、やり直しの区間だけ取り出さずに共有し（`RetainPinScope`）、2 回目も同じ時点を読む
- 値は FROM の無い形と同じ解決（自テナントのキーの点照会と USAGE 判定）で、明示 Tx は文の読み取り元が共有 write txn ならそこから引く。準備済み文は値を持たず Execute のたびに解決する
- 派生表の中（`SELECT` のセッション最上位の文。ビュー・依存列挙は値を解決せず、この形の派生表の `EXPLAIN` は対象外の拒否のまま）:
  - 組み込みの `generate_series` を本文に持つ派生表は、項目・引数・`WHERE` の比較と `ANY`・式の並べ替えキーで呼び出せる。`WHERE` で呼び出す本文は、列を引数にする集計・列の `DISTINCT`・`ORDER BY`・`LIMIT` と併用できる。系列の本文の文法に無い形（`WHERE` の左辺の添字、式の `DISTINCT`・`GROUP BY`、`count(current_schema())`、`GROUP BY` の無い `HAVING`）は、定数を書いた場合と同じ `42601`。JOIN の入力では、引数か添字の配列に `current_schemas(<リテラル>)` を書ける（量は「P9 の実装（#4532）」の静的な上界で数える）
  - JOIN を本文に持つ派生表は、`ON`・`WHERE` の JOIN の条件の葉で呼び出せる。選択リストでは受理しない
  - `(` を伴わない名前（列・別名を含む）と、列別名リストを伴う系列の別名は固定の `0A000`
  - JOIN を本文に持つ派生表は、本文（入れ子の中を含む）に 2 関数の名前があると、その本文の構文の `42601` をすべて固定の `0A000` にする（呼び出しを受理する `WHERE` を持つ本文の、無関係な構文誤りも含む。入れ子の派生表の中の誤りは、その階層の応答が先に返る）
  - JOIN の入力の系列で受理しない項目の形は、名前の拒否ではなく JOIN の入力の固定の `0A000` になる
  - 値は構文段で畳まず、Execute のたびに文全体の値の区間で解決する。SCHEMA の DDL を積んだ Tx の単独の派生表は従来の `0A000`（#3533）
- 裸の `current_schema` は FROM のある文では列参照のまま
- PG17 との差（`postgres:17.11`。`scripts/pg17_compare/schema_fn_from/`）:

| 形 | PG17 | 本実装 |
| -- | ---- | ------ |
| 結果列の型 | `name`・`name[]` | `text`・`text[]` |
| FROM のある文の裸の `current_schema` | 値関数 | `42703` |
| JOIN の条件の `ALL`、JOIN の選択リストの 2 関数以外の式・2 関数を含む式 | 受理 | `42601` |
| JOIN の選択リストの 2 関数と `*`・`DISTINCT`・窓関数の併用、定数項目を指す `ORDER BY`・`GROUP BY` | 受理 | `42601` |
| 結合 DML の `WHERE` の `ANY` の否定 | 受理 | `42601` |
| JOIN の選択リストの 2 関数を内側の読み取り（`EXPLAIN`・`COPY`・`DECLARE`・`INSERT ... SELECT`・CTAS）で使う | 受理 | `42601`・`0A000` |
| 一時表どうしの JOIN の選択リストの 2 関数 | 受理 | `0A000` |
| JOIN の選択リストの 2 関数と行ロック句（`FOR UPDATE` など）の併用 | 受理 | `0A000` |
| `FROM` が派生表・`LATERAL` の JOIN の選択リストの 2 関数 | 受理 | `42601` |
| `MERGE` の条件の `<>`・`NOT`、結合 DML の `FROM` の中の `JOIN ... ON` の葉 | 受理 | `42601` |
| ビュー・matview の本文での使用 | 受理 | `0A000` |
| `DECLARE` の後に `search_path` を変えて `FETCH` した値 | `FETCH` 時点の値 | 宣言時点の値 |
| CTE の本体・単一の表を読む派生表の中での使用 | 受理 | `42601` |
| 系列を本文に持つ派生表の `WHERE` の左辺の添字、式の `DISTINCT`・`GROUP BY`、`count(current_schema())`、`GROUP BY` の無い `HAVING` | 受理 | `42601` |
| JOIN を本文に持つ派生表の選択リストの 2 関数 | 受理 | `0A000` |
| 最上位の `FROM` の関数呼び出しの引数の 2 関数 | 受理 | `0A000` |
| JOIN の条件の添字が数値リテラル以外（定数式・キャスト・列参照） | 受理（曖昧な列名は `42702`） | `42601` |
| カタログの relation との結合 | 受理 | `0A000` |
| `INSERT ... VALUES` の要素での使用 | 受理 | `42601` |
| `text` の列への `current_schemas(..)` の代入 | 配列の文字列表現を代入 | `0A000`（`ARRAY[..]` の代入と同じ） |
| データ変更 CTE の FROM の無い主クエリ | 受理 | `42601` |
| `current_schemas` の引数が列参照・式 | 行ごとに評価（無い列は `42703`） | `0A000` |
| `current_schemas('t')`（型を付けない文字列） | 受理 | `42883` |
| `current_schemas($1)` | 受理 | `42601` |
| JOIN の条件の `COLLATE pg_catalog.default` | 受理 | `42601` |
| JOIN の条件の左辺が裸の `true`・`false`・`null` | キーワード | `42601` |
| `OPERATOR(pg_catalog.=) ANY (...)` | 受理 | `0A000`（`OPERATOR()` は正規表現の演算子だけ。#4527） |

照合は `accept.scn`・`extended.scn`・`reject.scn`・`txn.scn`・`derived.scn`（`postgres:17.11`）。`derived.scn` の受理する形の行は一致し、差は結果列の型（系列の派生表の添字の列を含む）と末尾の本 DB だけが拒否する 7 文だった。`EXPLAIN`（`FORMAT JSON`・`VERBOSE`・`ANALYZE`・`EXPLAIN [ANALYZE] INSERT ... SELECT`）は計画の文面が元から違うため、`accept.scn` の `Q!` でタグと SQLSTATE の一致（`ANALYZE` の書き込みは書いた行も）を見る。

`COPY ... TO` は照合ハーネスが扱わないため、`psql`（18.7）で手動照合した（サーバーは `postgres:17.11`。PG17 と wire-server に同じ SQL を流し、出力が一致）。

```sql
CREATE TABLE n4530 (id integer primary key, ns text);
INSERT INTO n4530 VALUES (1, 'public'), (2, 's4530'), (3, NULL), (4, 'other');
CREATE SCHEMA s4530;
SET search_path = s4530, public;
COPY (SELECT current_schema() FROM n4530 WHERE id = 1) TO STDOUT;
COPY (SELECT current_schema(), current_schemas(false) FROM n4530 WHERE id = 1) TO STDOUT;
COPY (SELECT id FROM n4530 WHERE ns = current_schema()) TO STDOUT;
COPY (SELECT count(*) FROM n4530 WHERE ns = current_schema()) TO STDOUT;
COPY (SELECT id FROM n4530 WHERE ns = ANY (current_schemas(false)) ORDER BY id) TO STDOUT;
```

JOIN の選択リスト（`accept.scn`）と結合 DML・`MERGE` の葉（`write.scn`）の受理する形は、型 OID と順序の定まらない `RETURNING` の行順を除いて一致した。

書き込み文と行ロック句は `write.scn`・`txn.scn`（`postgres:17.11`）で照合した。受理する形の行・件数は一致し、差は結果列の型と上の表の受理しない形（とその後続の行の内容）だけだった。

残す理由:

| 形 | 理由 |
| -- | ---- |
| `INSERT ... VALUES` の要素 | 解析時に定数へ畳むため、公開 enum の variant 追加と、構文から台帳ハッシュを作る設計が要る |
| 結合 DML の `WHERE` の `ANY` の否定 | `ALL` が要り、葉の「NULL で偽」の前提と合わない |
| `MERGE` の条件の `<>`・`NOT`、結合 DML の `JOIN ... ON` | 周囲の条件の文法が否定や 2 関数の葉を持たない |
| `PARTITIONED` の文 | チャンクをまたいで値を固定する保証が無い |
| トリガ本体の DML | 本体の実行は発火元の文と別の経路で、値の解決を持たない |
| JOIN の選択リストの式 | 選択リストは列参照と集計だけを受け付ける。行に依存しない 2 関数の項目だけを外側へ移している |
| JOIN の選択リストの 2 関数の内側の読み取り | 書き換えはセッション最上位の入口だけが行う（評価後射影形を内側の実行経路へ運ばない） |
| 一時表の JOIN の選択リストの 2 関数 | 評価後射影形を一時側のコアへ振り分けない |
| JOIN の選択リストの 2 関数と行ロック句 | 行ロックは評価後射影形を対象にできない |
| CTE の本体・単一の表を読む派生表の中 | 本体の文法が式の射影と式述語を受け付けない |
| JOIN を本文に持つ派生表の選択リスト | 本文の選択リストは列参照だけを受け付ける |
| データ変更 CTE の FROM の無い主クエリ | FROM の無い主クエリ自体が未対応 |
| JOIN の条件の `ALL` | 空配列では NULL でも真になり、外部結合の簡約の前提を壊す |
| JOIN の条件の数値リテラル以外の添字・`COLLATE` | 葉を片側の表へ押し下げるため、列名を含む式は別の表の列に化ける |
| FROM のある文の裸の `current_schema` | 同名の列を裸の語で条件に使う `UPDATE`・`DELETE` の対象行が変わる破壊的変更になるため、分けて扱う（引用の有無は `sql/session_word.rs` の方式で区別できる） |
| `current_schemas` の引数の列参照・式・型なし文字列・`$n` | 値を束縛時の定数にする設計と合わない |
| `OPERATOR(pg_catalog.=) ANY (...)` | `OPERATOR()` が正規表現の演算子だけに対応している |

上の表の受理しない形は、定義の文脈（ビュー・matview の本文など。本 Issue の範囲外として拒否を保つ）、カタログの relation との結合（#3346）、型名の差を除き、未対応として #3534 の F29 で扱う。

#### P7 の実装（#4531）

`pg_advisory_lock`・`pg_try_advisory_lock`・`pg_advisory_unlock`・`pg_advisory_unlock_all` を実装した。受理する形・上限・待ち・PostgreSQL 17 との差は [advisory-lock.md](advisory-lock.md)。`pg_locks` などの一覧は提供しない（#3346）。

#### P9 の実装（#4532）

pgjdbc の `TypeInfoCache`（REL42.7.8、`TypeInfoCache.java` の L253-266・L415-426）は、SCHEMA の並びを
`generate_series(1, array_upper(<配列>, 1))` で行へ展開して JOIN する。

- **`array_upper(配列, 次元)`**: 配列の下限は常に 1（下限つきリテラルは `22P02`）なので、値は `array_length` と
  同じで束縛も共有する。予約名になり、同名の関数は作れない。次元は int4 の引数で、`bigint`・浮動小数点・
  `numeric` は PG17 と同じ `42883`（`array_length` の次元は従来どおり添字と同じ型検査）。
- **系列の派生表**: 組み込みの整数 `generate_series` 1 件を FROM に持つ本文は、単独でも JOIN の入力でも受理する。
  本文は FROM の関数呼び出しと同じ文へ組んで具体化する（記憶域・カタログ・テナントを読まない）。
  常に組み込みとして扱い、同名の関数があるセッションは `0A000`。
- **JOIN の入力で受理する形**: 量が行を作る前に決まる形だけ（`sql/series_join.rs`）。それ以外は固定の `0A000`。
  - 項目: 系列の列・序数列（`*` を含む）と `(<配列>)[<列または整数定数>]`
  - 引数: 整数リテラルと `array_upper(<配列>, <整数リテラル>)`
  - 配列: 定数の配列か `current_schemas(<リテラル>)`。後者は `search_path` の中身によらず、要素数は path の要素の上限＋2、
    1 要素は識別子の上限（63 バイト）で数える（配列の量は path によらない。系列の行数は実際の長さで数える）
  - 定数の配列: 文字列・整数・`NULL` のリテラルの `ARRAY[...]`。`text[]`・`varchar[]`・整数の配列への型変換を 1 つ付けてよい
  - `WHERE`・`DISTINCT`・`GROUP BY`・集計・ウィンドウ・`ORDER BY`・`LIMIT`・ほかの式は書けない（JOIN の外側では書ける）
- **形を絞る理由**: JOIN の入力は文全体の共有バイト予算の内側で動くが、後処理の実行器は確保ごとに予算を照らさない。
  量が事前に決まる形だけを受理し、行数 × 1 行の最大量（固定長＋射影する配列の最長要素。中間行と出力行、定数配列の
  写しを含む）の上界を、行を作る前に残量と照らして `54000` にする。引数の配列は引数を評価する前に照らす。
  単独の派生表と LATERAL の系列は、この制限を受けず、既存の行数上限と結果の上限に従う。
  単独の派生表の外側の射影（ビュー・CTE の外側と共通）は、出力行の大きさの合計が 1 GiB を超えれば `54000`。
- **系列の引数**: 副作用の無い組み込みだけ。UDF（宣言的・WASM・`LANGUAGE sql`／`plpgsql`）と採番は起動せず拒否する。
  行数上限は評価後の引数に `54000`。
- **LATERAL**: `generate_series(整数, array_upper(<左側の配列列>, 整数) [, 整数])` だけを受理し、別名を必須にする。
  件数は確保の前に総和で判定する。
- **JOIN を本文に持つ派生表**: 集合返却関数も順位付け窓関数も持たない本文は、列参照と `WHERE` だけ（`JOIN`・カンマ結合・入れ子の JOIN 本文・系列の派生表を
  入力にする形を含む）。`*`・`DISTINCT`・集計・`GROUP BY`・`ORDER BY`・`LIMIT`・`OFFSET`・CTE の読み取り・照合順序つきの列・
  `EXPLAIN` は固定の `0A000`。読み取り権限・RLS は各入力の表に通常どおり掛かり、評価は文全体の JOIN の予算を共有する。
  - 形を狭める理由: 後処理を持たない形は JOIN の既存の予算と行数上限の内側で閉じる。
  - 集合返却関数・順位付け窓関数を持つ本文は、この形の判定より先に「P10 の実装（#4533）」の組み立てで受理する。
    その派生表は、JOIN を本文に持つ派生表の入力にもできる（P10 が JOIN の入力にできる形に限る）。
- **JOIN の `WHERE` の整数の等値**: `SELECT` の JOIN の `WHERE` は、実表の整数列の `<列> = <整数>` を最上位の `AND` で受理する。
  整数列は `SMALLINT`・`INTEGER`・`BIGINT` と `id` で、ほかの型の列は `42601`。`OR` の下は `42601`、派生表・非再帰の CTE の列との
  比較は `0A000`。再帰 CTE の再帰項の JOIN では、作業表の列は実表の列と同じ扱いになる（整数の列は受理し、ほかの型は `42601`）。
- **JOIN の選択リストの等値**（`sql/allowlist/join_select_expr.rs`）: 最上位の `SELECT` の JOIN（派生表を含んでよい）で、
  列参照 `[AS 別名]` と `<列参照> = <定数> [AS 別名]` だけの選択リストを受理する。
  - 定数: 文字列・符号付き整数のリテラル。型変換は `text`・`varchar`・`smallint`・`integer`・`bigint` を 1 つまで
    （符号付きの整数には付けられない。PostgreSQL は `::` を符号より先に結合する）
  - 比べる列の型: `text`・`varchar`・`character(n)`・`smallint`・`integer`・`bigint`。ほかの型と、`character(n)` と
    `varchar` の定数の組は固定の `0A000`
  - 結果: 型は `boolean`、別名が無い列名は `?column?`、NULL の行は NULL
  - 併用できない形（従来の応答のまま）: ほかの演算子・式・関数・`$n`、`*`・`DISTINCT`・集計・`GROUP BY`・`HAVING`・
    窓関数・集合演算・`LATERAL`、式の項目を指す `ORDER BY`（別名・序数）。`EXPLAIN`・ビュー・CTAS・`DECLARE`・
    `INSERT ... SELECT`・`WITH` の主クエリ・派生表の本文にも書けない
  - 一時表を読む JOIN は固定の `0A000`
  - 読み取り権限・RLS は本文の JOIN が読む表すべてに掛かる。非バイト列順の照合の列を持つ表を読む文は固定の `0A000`
  - 形を狭める理由: 結果が 1 行あたり固定長の真偽値になり、式の評価中の行ごとの可変長の確保が共有予算の外に出ない
  - pgjdbc の版の境界（2026-12-29 確認）: 系列を使う `TypeInfoCache` の形は REL42.7.14 まで。42.7.15 は
    `pg_type_is_visible` と `OPERATOR(pg_catalog.=)` を使う形に変わった
- **PG17.11 との差**（`scripts/pg17_compare/array_upper_series/` で照合）:

| 形 | PG17 | 本 DB |
| -- | ---- | ----- |
| 多次元の配列定数 | 次元ごとの長さ | `0A000`（多次元の定数が無い） |
| 下限つきリテラル | 受理 | `22P02` |
| 系列の引数の `LANGUAGE sql` 関数・`nextval` | 受理 | `0A000` |
| JOIN の入力の系列の派生表の `WHERE`・集計・ウィンドウ・`ORDER BY`・`LIMIT`・ほかの式や引数の形 | 受理 | `0A000` |
| 同名の関数（`generate_series`）を持つセッションの系列の派生表・LATERAL の系列 | 受理（組み込みが先） | `0A000` |
| 系列の派生表の入れ子（単独・JOIN の入力） | 受理 | `0A000` |
| 系列の派生表の配列列を引数にする `LATERAL unnest` | 受理 | `0A000` |
| FROM の無い LATERAL 副問い合わせから系列の派生表の列を参照 | 受理 | `42601` |
| LATERAL の系列の他の引数の形・別名なし | 受理 | `0A000` |
| LATERAL 語の無い相関 `generate_series` | 受理 | `42601` |
| JOIN を本文に持つ派生表の、列参照と `WHERE` 以外の形（上の一覧） | 受理 | `0A000`（一部の形は既存の SQLSTATE） |
| JOIN の `WHERE` の文字列・真偽値の列と整数リテラルの等値（再帰項の作業表の列を含む） | `42883` | `42601` |
| JOIN の `WHERE` の浮動小数・`NUMERIC` の列と整数リテラルの等値 | 受理 | `42601` |
| JOIN の `WHERE` の派生表・非再帰の CTE の列との整数の等値 | 受理 | `0A000` |
| JOIN の `WHERE` の `OR` の下の整数の比較 | 受理 | `42601` |
| 派生表と実表を JOIN する文の `$n` の比較相手の列が、文字列系でも整数でもない実表の列（`BOOLEAN` など。1 つの実表だけが持つ列） | 受理 | `42601` |
| 派生表と実表を JOIN する文の `$n` の比較相手の列名が曖昧 | Parse で `42702` | Parse は成功し、Describe・Execute で `42702` |
| JOIN の `WHERE` の定数 `false`・`NULL`、`<列> < NULL`、`true = true`、`NULL = <列>` | 受理 | `42703` |
| 定数を読まない位置の裸の `true`・`false`・`null`（`OR` の下・`ON`・`null = <列>`。同名の列がある表） | 定数 | 列 |
| JOIN の計画に 3 語の名前の列・表の別名がある文、引用付き・`AS` の直後の 3 語がある文の、JOIN の `WHERE` の `true`・`<列> = NULL` | 受理 | `42703` |
| 単一の `SELECT` の JOIN でない文（派生表の本文・CTE・再帰項・副問い合わせ・`INSERT ... SELECT`・CTAS・`MERGE` の source・`DECLARE`・`EXPLAIN`・関数の本体・`DO`）の JOIN の `WHERE` の `true`・`<列> = NULL` | 受理 | `42703`（先に構文の拒否がある形はその SQLSTATE） |
| 列 `"null"` のある表で `WHERE s = null` を書いた単一表の `SELECT`・`DELETE`・`UPDATE`・ビューの本文・利用者関数の本体 | 0 行 | 列 `"null"` と比べる（#4651） |
| JOIN の `WHERE` の `OR` の下の `true`・`<列> = NULL` | 受理 | `42703`（整数の等値を併せ持つと `42601`） |
| `ON`・結合 DML（`UPDATE ... FROM`・`DELETE ... USING`）・`MERGE` の条件の `true`・`<列> = NULL` | 受理 | `42703`・`42601` |
| JOIN の `WHERE` の `timestamptz`・`time`・`interval`・`character(n)`・`jsonb`・配列の実表の列の `= NULL` | 該当なし | `42601` |
| 派生表を含む文の、下の受理位置以外の `$n`（`NOT LIKE $n`・`ILIKE $n`・`LIKE $n ESCAPE`・`IN ($n)`・`$n::型`・派生表の列との等値・単一表を本文に持つ派生表） | 受理 | `42601` |
| 受理位置の `<列> LIKE $n` の列が `character(n)` | 受理 | `22000`（定数を書いた文と同じ） |
| 同じく整数・日付・真偽値の列、無い列 | Parse で `42883`・`42703` | Parse は成功し、Describe で `22000`・`42703` |
| 同じく末尾が `\` のパターン | パターンと値によって `22025` か該当なし | Bind で `22025`（定数を書いた文と同じ） |
| `LIKE $n` を持つ文・窓関数を持つ本文の文の受理位置へ、`bpchar` を宣言した `$n` | 受理（値の末尾の空白を落とす。`varchar` の列との等値は列の末尾の空白も無視する） | `42601` |
| `LIKE $n` のある文の述語が上限（256）ちょうどで、`NULL` を束縛 | 該当なし | `54000`（値を束縛した文は成功） |
| 派生表を JOIN する文の外側の `WHERE` の、派生表の未修飾の列への `$n` のパラメータ型（`integer`・`character(n)`・`jsonb` の列） | 列の型 | `text` |
| 同じ位置の `timestamptz` の列・配列の列の `$n` の Describe | 受理 | `22007`・`22P02`（配列の列は値の束縛の実行も `42703`） |
| 同じ位置の `timestamptz`・`character(n)`・`jsonb`・配列の列への `NULL` の束縛 | 該当なし | `42601` |
| 同じ `$1` を整数の列と文字列の列の両方と比べる文（本文・外側とも） | Parse で `42883` | 受理（型は `text`） |
| 受理位置の `$n` を持つ文で、比較相手が文字列系でも整数でもない列 | 受理 | `42601` |
| `integer` の列の `$n` へ範囲外の整数を束縛（単一表の `$n` も同じ） | `22003` | 該当なし |
| 照合順序つきの列の `= NULL`（定数と、派生表を含む文の受理位置への束縛） | 該当なし | `0A000` |
| 系列の派生表の `EXPLAIN` | 受理 | 単独は `42601`、JOIN の入力は `0A000` |
| 系列の派生表を持つ `CREATE VIEW` | 受理 | `42601` |
| JOIN の選択リストの `<整数の列> = '<関数>'::regproc` | 受理（`oid` への暗黙変換） | `42601` |
| JOIN の選択リストの 2^53 を超える `BIGINT` の列・定数の比較 | 受理 | `22003` |
| JOIN の選択リストの `BOOLEAN` などの列との比較、`character(n) = <定数>::varchar` | 受理 | `0A000` |
| JOIN の選択リストの `<>`・逆順・列どうし・小数の定数・`$n`・式の項目を指す `ORDER BY` | 受理 | `42601` |
| JOIN でない `SELECT` の選択リストの比較 | 受理 | `42601` |
| 一時表を読む JOIN の選択リストの比較 | 受理 | `0A000` |
| JOIN の選択リストで比較と `*`・`<別名>.*` を併用 | 受理 | `42601` |
| JOIN の選択リストの `-<整数>::<型>`（`-5::integer` など、PostgreSQL が値を返す組） | 受理 | `42601` |

- **JOIN の `WHERE` の定数の項**（束縛段の `resolve_constant_words`）: クライアントが送った単一の `SELECT` が
  1 つの JOIN の計画になる文に限り、`WHERE` の最上位の `AND` の要素の裸の `true` と `<列> = null` を定数の語として
  読む。`true` は条件を足さない（外部結合の NULL 埋めの行も残る）。`= null` は束縛した `NULL` と同じ、どの行にも
  成立しない条件で、左辺の列の解決・権限・RLS は通常どおり掛かる。
  - 引用付きの `"true"`・`"false"`・`"null"` はつねに列参照（列が無ければ `42703`）。
  - 印は、クライアントの文を受ける入口が解析の結果に付ける（`sql/constant_words.rs`）。構文段の初期値は
    「読まない」で、入口を通らない経路（保存した本体・他の文の内側）は `42703` になる。付ける条件は次のすべて。
    - 解析の結果が、CTE を入力に持たない JOIN の文そのもの（書き込み・カーソル・`EXPLAIN` などの包みが無い）。
    - 文に `SELECT` の語がちょうど 1 つで、`WITH` と集合演算の語が無い。
    - 文のどこにも引用付きの 3 語と `AS` の直後の 3 語が無い。
  - 3 語の名前の列と別名の有無は、束縛段（`sql/join/plan.rs`）が計画の全 relation の定義で 1 か所で判定する。
    定義は行を読むのと同じ源のものなので、解析の後に列が足された場合も実行時の定義に揃う。
  - 単一の `SELECT` でも、JOIN を本文にした射影へ組み直す形（選択リストの `current_schema()`・定数との比較・窓関数）と
    行ロック句の付く形は読まずに `42703` にする（#4532）。
  - 範囲をこの形に絞るのは、JOIN の外側の条件・選択リストが同じ語を列として読む文で、PostgreSQL と違う行を
    返す（`MERGE` では行を消す）ことを、relation を事前に集める予測なしに防ぐため。
  - 判定は権限の検査の後に効く。権限の無いロールの応答は列の有無で変わらない。
  - `false`・裸の `NULL` は、列を持たない不成立の条件を結合の計画が表せないため受理しない。
  - `OR` の下、`ON`、結合 DML・`MERGE` の条件は変えない。
- **派生表を含む文の `$n`**: 受理位置は、派生表と実表を JOIN する文の外側の `WHERE` の `<実表の列> = $n`・`<列> LIKE $n` と、
  JOIN を本文に持つ派生表 1 つだけの `FROM` の、本文の `WHERE` の同じ 2 つの形・外側の `WHERE` の `<列> LIKE $n`（本文の
  選択リストは順位付け窓関数を含んでよい。詳細は
  [wire-extended-query-param-binding.md](wire-extended-query-param-binding.md)「Issue #4532 追記」）。どれも
  `NULL` の束縛は該当なし。
  - 版の確認（2026-12-30）: pgjdbc REL42.7.14 の `TypeInfoCache` は外側の位置、`getIndexInfo` は本文の位置に
    `?` を置く。`getColumns` は本文と外側に `LIKE ?` を置く（2 つとも受理する）。SQLAlchemy 2.0.36・2.1.10 の派生表を含む照会は、
    asyncpg・psycopg では `$n` に型変換（`::VARCHAR` など）が付き、`IN` を使う（psycopg2 は `$n` を送らない）。
    受理した位置も、原文そのものは残る形のためまだ通らない（`getIndexInfo` は本文の式の項目、
    `getPrimaryKeys` は本文の式・外側の括弧、どちらもカタログの表）。
  - 照合: `scripts/pg17_compare/array_upper_series/` の `params.scn`・`derived_body_params.scn`・`derived_like_params.scn`・
    `join_constants.scn`。
- **名前による拒否**: 系列の派生表の本文と JOIN の本文は、`(` を伴わない `current_schema`・`current_schemas` という
  識別子があれば `0A000` にする。同じ名前の別名・列参照も拒否する（系列の別名は `(` が続いても拒否する。受け入れる限界）。呼び出しの可否は束縛と
  「P6 の実装（#4530）」の範囲が決める。値を解決しない文脈では呼び出しを含めすべて拒否する。
- **残る形と受け皿**: pgjdbc の原文は、カタログの表（#3346）に加え、`typinput` を比べる `::regproc`（FROM のある文。#4532）が
  未対応で通らない（派生表の中の `current_schemas` は「P6 の実装（#4530）」で受理した）。派生表を含む文の残りの `$n` の位置（`IN`・型変換）と JOIN の `WHERE` の定数の残り（`false`・`NULL`・`OR` の下・括弧の中、単一の `SELECT` の JOIN の外の文。pgjdbc の `getPrimaryKeys`・`getIndexInfo` の形はこれに当たり、カタログの表（#3346）も要る。`getFunctions` の原文も、選択リストの式とカタログの表が未対応で通らない）は #4532、本文の順位付けウィンドウ関数は「P10 の実装（#4533）」で受理した（JOIN の入力にする形は受理しない）。
  JOIN の `WHERE` の整数の等値の残り（`OR` の下、派生表・非再帰の CTE の列、浮動小数・`NUMERIC` の列）は #4532。
  LATERAL 語の無い相関、系列の派生表の `EXPLAIN`・ビュー・入れ子・LATERAL からの
  参照は #3534。JOIN の入力で絞った形の拡張は #4532。
  Tx 内の DDL の後の単独の派生表は、最上位の `generate_series` と同じ拒否（#3533）。

## 4. 決定

確定範囲（オーナー判断、2026-11-21。#3342 のコメント）: 本書で確定するのは次だけとする。

- D1: カタログの可視性（TABLE-51 (1) に従う）と、行・定義の出し方の fail-closed の規則
- D2: 既定は拒否（カタログへの書き込み・DDL は `42501`、永続的な定義からの参照は `0A000`、書き込みを含む文からの参照は `0A000`）。この確定範囲の記述は元のままとし、下の「未決の決定」の整理は含めない
- D3: 4 段の段階分けと各段の提供範囲（組み込み SCHEMA で修飾した未提供の参照は `0A000`）。受け入れ条件の骨格は §5
- D4 の「要件」と「範囲の分割」: OID の 4 つの範囲の割り当て

未決の決定（確定範囲に含めない。オーナーの承認を未取得）: D2 の整理（Issue #3577）。規則 W（提供済み一覧との照合による `42501`）と D3 の `0A000` を両立させるため、確定範囲の D2 の応答を次のとおり変える。承認はマージ前にオーナーが判断し、結果を #3577 に記録する。承認されるまで本書の D2 の規則 W・C は提案であり、確定ではない。

- 未提供のカタログへの書き込み・DDL: `42501` から `0A000`（D3）へ分ける
- 組み込み SCHEMA を作成先にする作成系 DDL: `42501` に揃える（現状は `0A000`）
- 外部契約の変更（`wire_code` の振り分け）なので、spec 側の対応が要る。対応する TASK-nn・ビヘイビア ID は現時点で見つかっておらず、関連する既存のポインタは TABLE-51 だけである。fandhe-db-spec 側での対応（TABLE-51 への追記。§9 参照）が必要で、本書は spec 本文を転記しない

確定範囲の外の残りの未決事項は §9 に挙げ、#3562 で扱う。決まるまでは既定の拒否（O1・D2）のままにする。

### 追加の決定（オーナー判断、2026-12-13。#3562）

Issue #3562 の U1・U3・U4（D4）、U5（D3）、U8・U9（§5・§7）をオーナーが決めた。判断材料は [#3562 のコメント](https://github.com/Fandhe-AI/fandhe-db/issues/3562#issuecomment-7676062855)、採用は [オーナーのコメント](https://github.com/Fandhe-AI/fandhe-db/issues/3562#issuecomment-7676299204) にある。決定の中身は上の記録先に書く。U2・U6・U7・U10 は未決のままで、推奨を既定とし着手時に確認する（§9。U6 と、U7 のうち型 OID の整合は 2026-12-22 に決定した）。決まるまで・前提がそろうまでカタログは既定の拒否（O1・D2）のままにし、テナント境界（RLS 相当）は緩めない。

### D1. 見える行の規則（fail-closed）

- 可視集合（どのオブジェクトの行を返すか）は TABLE-51 (1) に従う。本書はその実装上の追加判断だけを決める。
- 組み込みの固定行（D4 の組み込み範囲。`pg_catalog`・`information_schema`・`public`・組み込み型・アクセス方式など）を加える。
  固定行はテナントに依存しない。
- 導出は、自テナントのスコープを先頭にした範囲走査と、可視な relation ごとの点引き・接頭辞走査だけで行う（§2.1）。
  他テナントの行を読んでから捨てる実装をしない。全行走査で列挙する既存の関数（所有者表の `list_owners_for_tenant_in_txn` 等）は
  カタログの経路で使わない。走査量・応答時間を他テナントのオブジェクト数に依存させないため。
- 定義・式・本文を返すすべての経路（以下「定義を返す経路」）には、OID の列と同じ可視性の検査を適用する。対象は種類で決め、
  列を直接読む場合・`text` へのキャストで読む場合・関数で読む場合を区別しない（関数で伏せた定義を生の列から読めないようにする）。
  例: `pg_views.definition`、`pg_attrdef.adbin`、`pg_index.indexprs`・`indpred`、`pg_proc.prosrc`、`pg_policy.polqual`・
  `polwithcheck`、`pg_get_expr`、`pg_get_*def`、`information_schema` の定義の列。列挙に無い定義の列・関数を足すときも
  同じ扱いにする。定義の中の参照は、閲覧者の
  テナントの可視集合と `search_path` のもとで表示名に変換し、内部の鍵（`#<schema_id>.<name>` の形）やテナント ID を出さない。
  参照先の一部でも閲覧者に見えない、または表示名へ安全に変換できない定義は、部分的に伏せた文字列を返さず、値を NULL にする。
  受け入れ条件は I4（段 2 の `adbin`・`pg_get_expr`）、I5（段 3 の `pg_views`・`indexprs`・`indpred`・`prosrc`・`pg_get_*def`）、
  I6（段 4 の `polqual`・`polwithcheck`・`pg_get_triggerdef`・`pg_get_ruledef`）に置き、列の直接の読み出しと関数の両方を確かめる。
- 行を返すのに必要な情報が欠ける場合（OID が未割り当て等）はその行を返さない。参照先が見えない列は、PostgreSQL が「該当なし」に
  使う値（OID 0・NULL）にし、他テナントの値を出さない。
- `public` の表に付く「テナントごとの情報」（所有者・ACL・トリガ・ポリシー・行セキュリティの有効化）は、自テナントの分だけで
  計算する。例: `relhastriggers` は自テナントのトリガの有無、`relowner` は自テナントの所有者行（無ければ O6 の共有定義の
  仮想所有者）。
- 並び順: `ORDER BY` の無い問い合わせの行順は、可視の内容だけから決まる順（SCHEMA 名・オブジェクト名・列番号などの辞書順）とし、
  OID の大小に依らせない。共有の `public` の OID の払い出し方（D4・O1）によっては、OID の大小が他テナントの DDL の前後関係を
  映しうるため（security-auditor の監査指摘）。PostgreSQL も `ORDER BY` の無い行順を保証しないので、互換性は損なわない。
- 本書はテナントをまたいで共有する名前空間を新しく作らない。組み込みの固定行（共有定義の仮想所有者を含む）の名前は全テナントで
  同じ予約名とし、その名前のロール等の作成は、他テナントの状態に依らない固定の応答で拒否する（O6）。
- エラー: カタログの照会では他テナントの名前・内部キーを解決しないので、エラー文に出る名前は利用者が書いたものだけになる。
  内部キー `#<id>.` は表示しない（schema ADR D2）。
- SQL-80 (2) と TABLE-51 (4) に従う。カタログは文と同じ読み取り元から導く。
- 結果の行数は他の SELECT と同じ上限に従う（[limit-omitted-result-cap.md](limit-omitted-result-cap.md)）。上限に当たる
  かどうかは自テナントの可視集合の大きさだけで決まる。

### D2. 読み取り専用の強制

- 書き込み・既存のカタログを対象にする DDL（規則 W）。対象の文は `INSERT`・`UPDATE`・`DELETE`・`TRUNCATE`・`COPY ... FROM`・`MERGE`・`LOCK`、
  および `ALTER`・`DROP`・`CREATE INDEX`・`CREATE TRIGGER`・`CREATE POLICY`・`GRANT`・`REVOKE`・`COMMENT`
  （`CREATE INDEX`・`TRIGGER`・`POLICY` は既存のカタログの relation を対象にする DDL なのでここに含める）。判定は束縛段で 3 段に行う。
  1. 対象の名前が組み込み SCHEMA（`pg_catalog`・`information_schema`）に解決するかを見る。
  2. 解決したら、提供済み一覧と SCHEMA 名・relation 名の組で照合する。
  3. 一覧にあれば `42501`（`permission denied for table <名前>`。PostgreSQL 17 で一般の利用者がカタログへ書いたときの応答に合わせる。SQLSTATE と文言の
     実機での確認は実装 Issue I2 で行う）。一覧に無ければ、D3「提供しないもの」と同じ固定文言の `0A000`。結果はこの 2 値だけで、
     組み込み SCHEMA への解決だけでは `42501` にしない。
- 提供済み一覧: 生成元は D3 の段 1〜4 の提供範囲の記述だけとする（一覧を別に手で持たない。D3 の「提供しないもの」からも本項を参照する）。サーバーのビルドごとに固定し、テナント・ロール・`search_path`・可視集合・セッションの状態に依らない。
  中身は D3 の段 1〜4 のうち、そのビルドが実際に提供している表・ビューの名前で、段を実装するたびに増える。
  このため同じビルドの中で、名前ごとの書き込みの応答と読み取りの応答は食い違わない（読み取りで `0A000` になる名前は書き込みでも `0A000`）。
  例えば U7 の規則が決まるまで提供しない `information_schema` のビュー（D3 の段 3 の行）は、書き込みでも `0A000` の側に入る。
- 組み込み SCHEMA を作成先にする作成系 DDL（規則 C）。対象は組み込み SCHEMA の中に新しいオブジェクトを作る DDL
  （`CREATE TABLE`・`VIEW`・`MATERIALIZED VIEW`・`SEQUENCE`・`TYPE`・`FUNCTION`・CTAS 等。作成先が修飾名でも `search_path` から選ばれた場合でも同じ）と、
  利用者のオブジェクトを組み込み SCHEMA へ移す `ALTER ... SET SCHEMA`（移動先として扱う）。判定は作成先（移動先）の SCHEMA だけで行い、
  作成名は一覧と照合しない（作成名が提供済みか未提供か、同名のオブジェクトがあるかを見ない）。一律に `42501` とする
  （PostgreSQL 17 の応答の実機確認は I2。食い違えば I2 で確かめて本書を改める）。現状の `0A000` から変わる。
  拒否の固定テストは [rejection-pin-annotation.md](rejection-pin-annotation.md) の手順で付け替える。
  `pg_temp` は本規則の対象外で、一時表の ADR のままとする。
- 組み込み SCHEMA 自体を対象にする DDL は規則 W・C の対象外で、現状の応答を維持する（本書では変えない）。現状の応答と固定している箇所: `CREATE SCHEMA pg_catalog`（`pg_` 接頭辞の予約名）は `42939`、`CREATE SCHEMA information_schema` は `42P06`、`DROP SCHEMA pg_catalog`・`DROP SCHEMA information_schema` は `42501`（拒否の実装は engine の SCHEMA DDL の実行経路。固定テストは `crates/engine/tests/table_rls/table27_schema_ddl.rs` の `reserved_and_builtin_names`）、`GRANT ... ON SCHEMA pg_catalog` は `0A000`（固定テストは `crates/engine/tests/table_rls/sql40_schema_grant.rs`）。`ALTER SCHEMA` の応答は I2 で実機に当てて確かめ、本表に足す。
- 規則 W・C とも束縛段で判定し、副作用はゼロ。利用者のオブジェクトの存否も他テナントの状態も見ない固定の応答になる。
  未修飾の名前がどこまで組み込み SCHEMA に解決するかは #3562 の U5 に委ね（U5 の決定は D3）、解決の結果が組み込み SCHEMA になった場合に規則 W を適用する。
- 優先順位: 1 つの文が規則 W・C の対象（書き込み先・作成先）と、後続の項の読み側の `0A000`（CTAS・`INSERT ... SELECT` の元など）の両方に当たる場合は、
  対象の判定を先に行う。例えば提供済みのカタログへの `INSERT ... SELECT` は、元もカタログを読む場合でも `42501`。組み込み SCHEMA への CTAS は `42501`。
  どちらも名前と文の形だけで決まる固定の応答である。
- **永続して保存される式・本文のすべて**からカタログを参照することは `0A000` で拒否する。少なくとも次を含む。
  - ビュー・matview の本文
  - CHECK・DEFAULT・生成列の式、式索引の式、部分索引の `WHERE`
  - 利用者ポリシーの `USING`・`WITH CHECK`、トリガの `WHEN`
  - UDF・トリガ関数・`DO` ブロックの本文のうち、定義として保存されるもの
  - 上の列挙に無い永続定義も既定で拒否する（default-deny。新しい永続定義の種類を足すときは、カタログを参照できないことを
    その Issue で確認し、許可する場合は本書を改める）
  - カタログの表だけでなく、セッションの可視集合を読む関数・キャストも同じ扱いにする。OID 別名の型の入力・出力
    （`'t'::regclass`・`oid::regclass::text` 等）、`to_regclass` などの `to_reg*`、`pg_get_*`、`has_*_privilege`、`*_is_visible`、
    `format_type`、`obj_description`・`col_description`、`pg_get_userbyid` など、D3 で提供する関数のうち可視集合・ACL を読むもの。
    判定は束縛段で、関数・キャストの解決時に行う。この扱いは下の 1 回限りの禁止された文の読み側にも適用する
  - 理由: 共有の `public` の定義がカタログを読むと、定義者と評価時のテナントが食い違い、可視性の基準があいまいになる
    （fail-closed。必要になったら別 ADR で再検討する）
- 1 回限りの文のうち、カタログを読めるのは通常の SELECT（CTE・副問い合わせ・利用者の表との結合を含む）・`EXPLAIN`・拡張クエリの
  準備済み文だけとする。次は初期は `0A000` とする（§7 の O8。カタログの内容が書き込みの対象・値を左右する文をまとめて扱うため）。
  - `CREATE TABLE ... AS SELECT`・`INSERT ... SELECT`・`COPY (SELECT ...) TO` の元
  - `UPDATE`・`DELETE`・`MERGE` の読み側（`FROM`・`USING` 句、`WHERE` の副問い合わせ）
  - 書き込みの文の中のすべての式と副問い合わせ（`INSERT ... VALUES` の値、`UPDATE ... SET` の式、`ON CONFLICT` の式、
    `RETURNING`）。カタログの表への参照も、可視集合を読む関数・キャストも含む
- ここでの「通常の SELECT」は、文の全体（すべての CTE・副問い合わせ・入れ子を含む）に書き込みを 1 つも含まないものに限る。
  書き込みには、書き込みの文と書き込みを含む CTE（`WITH x AS (INSERT ... RETURNING ...)` 等）に加え、SELECT の形でも状態を
  変える関数の呼び出し（`nextval`・`setval`・`set_config`・アドバイザリロックの取得・解放、書き込みを行いうる UDF 等）を含める。
  副作用の無いことが分かっている関数（組み込みの読み取り専用の関数と、D3 で提供するカタログの関数）以外の呼び出しは、
  副作用があるものとして扱う（fail-closed）。文のどこかに書き込みがあれば、その文は上の禁止の
  対象で、兄弟の CTE・副問い合わせ・外側の SELECT を含めて文の全体のどこからも、カタログの表と可視集合を読む関数・キャストを
  参照できない（`0A000`）。各部分の文の種別ごとに判定して、読むだけの CTE を許すことはしない。判定は束縛段で行い、
  拒否する文は状態を一切変えない（`setval` 等の更新の前に `0A000` になる）
- 判定は外側の文やプロトコルではなく、実行の対象になる文の全体で行う。`EXPLAIN` は対象の文が通常の SELECT の場合だけ許し、
  `EXPLAIN ANALYZE` で DML を実行する場合や `EXPLAIN` で書き込みの文を説明する場合も、対象の文に上の規則を適用する。拡張
  クエリ（Parse）・`PREPARE` で準備する文も、準備の時点で同じ規則で判定する
- NoSQL（HTTP）表層: TABLE-51 (4) に従い、NoSQL へは加えない（`0A000` のまま）。HTTP 表層には修飾名の `pg_catalog` に
  相当する概念が無く、ドライバ互換の需要も無い。

### D3. 提供範囲と段階

棚卸し（§3）の必須度の順に 4 段に分ける。各段は前の段に依存する。表・ビュー・列の名前・型・意味は PostgreSQL 17 の定義に合わせる。

#### 列の扱いの原則

- 提供する表は、PostgreSQL 17 の列のうち次の 2 種類を持つ。
  - **実値列**: 棚卸しで参照されている列。カタログから実際の値を導く
  - **固定値列**: 棚卸しでは参照されないが、型が提供済みで値を固定できる列（`relisshared = false`・`attinhcount = 0` 等）。
    `SELECT *` の形を PostgreSQL に近づけるため
- `xid`・`aclitem`・`pg_lsn` など未提供の型の列（`relfrozenxid`・`relminmxid`・`datfrozenxid` 等）は持たない（参照は `42703`）。
  PostgreSQL との既知の差として記録する。ACL の列（`relacl`・`nspacl`）は `aclitem[]` を提供する段（段 4）までは持たない。
- 棚卸しの外で含める表・ビュー（段 3 の `information_schema.schemata`・`tables`・`views`）は、棚卸しではなく PostgreSQL 17 のビュー定義を基準にし、その全列を持つ。
  定義が行ごとに値を導く列は実値列、定義が定数（NULL など）を返す列は固定値列とする。
  この 3 つに件数・統計の列は無い。他テナントの状態を映す列を含めない原則は、この 3 つにも掛かる
- 件数・ページ数など、`public` の物理表を通じて他テナントの行を映す列は、他テナントに依らない固定値にする（値は #3562 の U7）。
  統計・サイズ・他セッションの状態を映す表・関数は提供しない（下の「提供しないもの」）。

#### 段 1: 接続・型照会（Npgsql の型ロード、pgjdbc・Rails・psycopg・pgx の型照会）

| 表・関数 | 実値列（主なもの） | 備考 |
| -------- | ------------------ | ---- |
| `pg_namespace` | `oid`・`nspname`・`nspowner` | 組み込み（`pg_catalog`・`information_schema`・`public`）＋自テナントの SCHEMA＋（一時表があれば）一時スキーマ |
| `pg_type` | `oid`・`typname`・`typnamespace`・`typowner`・`typlen`・`typbyval`・`typtype`・`typcategory`・`typispreferred`・`typisdefined`・`typdelim`・`typrelid`・`typelem`・`typarray`・`typinput`・`typoutput`・`typreceive`・`typsend`・`typbasetype`・`typtypmod`・`typnotnull`・`typcollation`・`typndims` | 組み込み型（WIRE-13 の公告にある型と、その配列型）＋見える ENUM 型とその配列型＋見える relation の行型（`typtype='c'`。Prisma が `reltype > 0` で絞るため。一時表の行型は出さない。一時表の OID はセッション限定で、セッションをまたいで型情報をキャッシュするクライアントが取り違えるため） |
| `pg_class`（型ロードに要る範囲） | `oid`・`relname`・`relnamespace`・`reltype`・`relkind` | 行型の `typrelid` の結合先として。全列は段 2 |
| `pg_attribute`（複合型の列） | `attrelid`・`attname`・`atttypid`・`attnum`・`attisdropped` | 全列は段 2 |
| `pg_enum` | `oid`・`enumtypid`・`enumsortorder`・`enumlabel` | 見える ENUM 型だけ |
| `pg_range` | `rngtypid`・`rngsubtype`・`rngmultitypid` ほか | 範囲型が無いため常に 0 行 |
| `pg_proc`（組み込みの入出力関数） | `oid`・`proname`・`pronamespace` | `pg_type.typinput` 等が指す組み込み関数の固定行（Npgsql は `typreceive` を `pg_proc` へ結合する） |
| 関数 | `to_regtype`・`format_type`（型名の表示に限る） | |
| OID 別名の型 | `oid`・`regtype`・`regproc`（出力と、組み込みの固定行の関数名の入力。pgjdbc の `'pg_catalog.array_in'::regproc` 用）・`regnamespace` | 入出力・名前解決の規則は #3562 の U6 |

#### 段 2: 存在確認・列定義（マイグレーションとアプリの通常動作）

| 表・関数 | 実値列（主なもの） | 備考 |
| -------- | ------------------ | ---- |
| `pg_class` | `oid`・`relname`・`relnamespace`・`reltype`・`reloftype`・`relowner`・`relam`・`relpersistence`・`relkind`・`relnatts`・`relchecks`・`relhasindex`・`relhastriggers`・`relrowsecurity`・`relforcerowsecurity`・`relispopulated`・`relispartition`・`relhassubclass`・`reloptions`・`relpartbound`。固定: `relpages`・`reltuples`・`relallvisible`（列の扱いの原則） | 表（`r`）・ビュー（`v`）・matview（`m`）・索引（`i`）・SEQUENCE（`S`）。組み込みカタログ自身の行（`pg_catalog` 配下）も固定行で持つ |
| `pg_attribute` | `attrelid`・`attname`・`atttypid`・`attlen`・`attnum`・`atttypmod`・`attndims`・`attnotnull`・`atthasdef`・`attidentity`・`attgenerated`・`attisdropped`・`attcollation`・`attislocal` | `attnum > 0` の列だけ（システム列は持たない）。`atttypid` は RowDescription で公告する型 OID と一致させる（WIRE-13 のポインタ。細部は #3562 の U7） |
| `pg_attrdef` | `oid`・`adrelid`・`adnum`・`adbin` | `adbin` は `pg_node_tree` 型（P3。段 2 で提供）。契約: 値は本サーバー独自の表現で、PostgreSQL の内部表現（`nodeToString` の形）とは一致しない。使える操作は `pg_get_expr(adbin, adrelid)`（既定値の式を正規化した SQL テキストで返す）と `text` へのキャスト（独自の表現のまま）だけで、binary 形式は `0A000`。`pg_index.indexprs`・`indpred`（段 3）も同じ契約 |
| `pg_constraint` | `oid`・`conname`・`connamespace`・`contype`・`condeferrable`・`condeferred`・`convalidated`・`conrelid`・`contypid`・`conindid`・`confrelid`・`confupdtype`・`confdeltype`・`confmatchtype`・`conkey`・`confkey` | PK・UNIQUE・FK・CHECK |
| `pg_depend` | `classid`・`objid`・`objsubid`・`refclassid`・`refobjid`・`refobjsubid`・`deptype` | `OWNED BY` の SEQUENCE → 列（`a`）と、制約 → 索引（`i`）だけ |
| `pg_collation` | `oid`・`collname`・`collnamespace`・`collprovider` ほか | 組み込みの固定行（`default`・`C`・`POSIX` と提供済みの照合） |
| `pg_description` | 全列 | `COMMENT` が無いため常に 0 行 |
| 関数 | `pg_table_is_visible`・`pg_type_is_visible`・`format_type`・`pg_get_expr`・`pg_get_serial_sequence`・`obj_description`・`col_description`・`current_schemas`（FROM のある文）・`to_regclass` | 前提 P1〜P6 |
| OID 別名の型 | `regclass`（入出力・キャスト） | 規則は #3562 の U6 |

#### 段 3: reflection・introspection・メタデータ API

| 表・関数 | 実値列（主なもの） | 備考 |
| -------- | ------------------ | ---- |
| `pg_index` | `indexrelid`・`indrelid`・`indnatts`・`indnkeyatts`・`indisunique`・`indnullsnotdistinct`・`indisprimary`・`indisexclusion`・`indimmediate`・`indisvalid`・`indkey`・`indcollation`・`indclass`・`indoption`・`indexprs`・`indpred` | `int2vector`・`oidvector`・`pg_node_tree` の型（前提 P3） |
| `pg_am`・`pg_opclass` | `oid`・`amname`・`amtype`／`oid`・`opcmethod`・`opcname`・`opcnamespace`・`opcintype`・`opcdefault` | 組み込みの固定行（`heap`・`btree`・`hnsw`・`gin` など提供済みのもの） |
| `pg_sequence` | `seqrelid`・`seqtypid`・`seqstart`・`seqincrement`・`seqmax`・`seqmin`・`seqcache`・`seqcycle` | 定義だけ。採番状態（テナント別）は出さない |
| `pg_views` | `schemaname`・`viewname`・`viewowner`・`definition` | |
| `pg_proc`（UDF） | `oid`・`proname`・`pronamespace`・`proowner`・`prolang`・`prokind`・`proretset`・`prorettype`・`pronargs`・`proargtypes`・`proargnames`・`prosrc` | 自テナントの UDF だけ。`prosrc` は D1 の定義を返す経路に当たる |
| `pg_language` | `oid`・`lanname` | 固定行（提供済みの言語） |
| `pg_roles` | `oid`・`rolname`・`rolsuper`・`rolinherit`・`rolcreaterole`・`rolcreatedb`・`rolcanlogin`・`rolreplication`・`rolconnlimit`・`rolvaliduntil`・`rolbypassrls`・`rolpassword`（常に `********`） | 自テナントのロール＋共有定義の仮想所有者（D4）。ログイン識別子（テナント修飾子つき）は出さない |
| `pg_inherits`・`pg_extension` | 全列 | 継承・拡張が無いため常に 0 行 |
| `pg_tablespace` | `oid`・`spcname`・`spcowner` | `pg_default` の固定行（SQLAlchemy の reflection の表オプションと psql の `\d`・`\l+` が引く） |
| `information_schema.schemata`・`tables`・`columns`・`views`・`sequences` | `columns`・`sequences`: PostgreSQL 17 の列のうち棚卸しで参照されるもの（`columns` は `data_type`・`udt_schema`・`udt_name`・`is_nullable`・`column_default`・`character_maximum_length`・`numeric_precision`・`numeric_precision_radix`・`numeric_scale`・`datetime_precision`・`is_identity`・`is_generated` ほか）。`schemata`・`tables`・`views`: PostgreSQL 17 の全列（列の扱いの原則）。型は PostgreSQL 17 の定義の domain（`sql_identifier`・`character_data`・`yes_or_no`）に合わせる。`schemata` の実値は `catalog_name`・`schema_name`・`schema_owner`、固定（NULL）は `default_character_set_catalog`・`default_character_set_schema`・`default_character_set_name`・`sql_path`。`tables` の実値は `table_catalog`・`table_schema`・`table_name`・`table_type`・`user_defined_type_catalog`・`user_defined_type_schema`・`user_defined_type_name`・`is_insertable_into`・`is_typed`、固定（NULL）は `self_referencing_column_name`・`reference_generation`・`commit_action`。`views` の実値は `table_catalog`・`table_schema`・`table_name`・`view_definition`・`check_option`・`is_updatable`・`is_insertable_into`・`is_trigger_updatable`・`is_trigger_deletable`・`is_trigger_insertable_into`（固定値列は無い） | `schemata`・`tables`・`views` は棚卸しの外だが利用が多いため含める。`*_catalog` の値は P4 の `current_database()`（決め方は #3562 の U7）。`schema_owner` は `pg_roles` と同じ規則（自テナントのロールか O6 の共有定義の仮想所有者の名前。ログイン識別子は出さない）。`table_type` は `BASE TABLE`・`VIEW`・`LOCAL TEMPORARY` の 3 値（matview・索引・SEQUENCE は行に出ない。一時表は自セッションの分だけ）。`user_defined_type_*`・`is_typed` は `pg_class.reloftype` と同じ源。`view_definition` は D1 の定義を返す経路に当たり、所有ロールの USAGE を持たなければ NULL（PostgreSQL 17 の `pg_has_role(relowner, 'USAGE')` と同じ。O6 の仮想所有者のビューも NULL）、見えない参照を含めば NULL。`check_option` は `pg_class.reloptions` と同じ源。`is_updatable`・`is_insertable_into`・`is_trigger_*` は自テナントのトリガだけで計算する（D1 の `relhastriggers` と同じ）。domain 型の提供と RowDescription で公告する型 OID は #3562 の U7（型 OID と WIRE-13 の整合）で決める（`columns`・`sequences` にも掛かる）。行は D1 の可視集合に限ったうえで、ロール権限でさらに絞る（絞るだけで広げない）。権限の規則は #3562 の U7 で決める。U7 のこの規則が決まるまで、これらのビューは提供しない（組み込み SCHEMA で修飾した参照は、既定の拒否（O1・D2）のまま `0A000` を返す） |
| 関数 | `pg_get_constraintdef`・`pg_get_indexdef`・`pg_get_viewdef`・`pg_get_functiondef`・`pg_get_userbyid`・`pg_get_partkeydef`（常に NULL。Rails の `db:schema:dump` が通常の表ごとに呼ぶ）・`has_table_privilege`・`has_schema_privilege`・`information_schema._pg_expandarray`（`current_database()` は P4 で提供する） | |
| OID 別名の型 | `regrole`・`regprocedure` | 規則は #3562 の U6 |
| wire | RowDescription の table OID と attnum を D4 の OID と列番号で埋める。例外: 一時表の列は table OID・attnum とも 0 のままにする（一時表の OID はセッション限定で、別セッションでは別の一時表を指しうるため） | pgjdbc `ResultSetMetaData` 用。現状の 0 は「不明」として扱われる |

`information_schema` の 3 つのビューの列の出典: `https://raw.githubusercontent.com/postgres/postgres/df9e6d7c7be5b178bf2c04f74d2f5dd1f7ec77d0/src/backend/catalog/information_schema.sql`（`REL_17_STABLE` 系譜のコミット）の `schemata`・`tables`・`views` の `CREATE VIEW` を、2026-12-12 に原文で直接確認した（計 29 列。7・12・10）。

#### 段 4: psql のメタコマンド

段 3 に依存する。psql の `\d` が使う `pg_get_partkeydef` は段 3 の提供分を使う。

| 表・関数 | 備考 |
| -------- | ---- |
| `pg_database`（`oid`・`datname`・`datdba`・`encoding`・`datcollate`・`datctype`・`datlocprovider`・`datallowconn`） | 1 行だけ（`datname` の値は #3562 の U7） |
| `pg_trigger`（`oid`・`tgrelid`・`tgname`・`tgfoid`・`tgtype`・`tgenabled`・`tgisinternal`）・`pg_policy`（`oid`・`polname`・`polrelid`・`polcmd`・`polpermissive`・`polroles`・`polqual`・`polwithcheck`） | 自テナントの分だけ。`polqual`・`polwithcheck` は D1 の定義を返す経路に当たる |
| `pg_rewrite`（ビューの `_RETURN`） | 見えるビューだけ |
| `pg_statistic_ext`・`pg_publication`・`pg_publication_rel`・`pg_publication_namespace` | 常に 0 行 |
| 関数 | `pg_get_triggerdef`・`pg_get_ruledef`・`pg_get_function_result`・`pg_get_function_arguments`・`pg_function_is_visible`・`pg_encoding_to_char`・`pg_relation_is_publishable`（常に false）・`pg_partition_ancestors`・`pg_get_partition_constraintdef`（常に NULL）・`quote_ident`・`array_to_string` |
| ACL の列（`relacl`・`nspacl`・`datacl`）と `aclitem` 型 | ACL（role ADR D5）から自テナントの付与だけを出す。PUBLIC は「同じテナントのロール全体」 |

#### 提供しないもの

他テナントの行・他セッションの状態を映すため出さないもの（`pg_stat_*`・`pg_statio_*`・`pg_stat_activity`・`pg_locks`・`pg_prepared_xacts`・
サイズ系関数・`pg_authid`・`pg_shadow`・`pg_statistic`・`pg_settings`）と、上の表に無いカタログの表・ビュー・関数は、組み込み
SCHEMA で修飾して参照したとき `0A000`（固定文言。現状と同じ）とする。書き込み・DDL の対象にした場合も同じ `0A000` になる（D2 の規則 W。提供済み一覧の生成元は本節 D3 の提供範囲だけ）。未修飾の名前の扱いは U5 の決定（オーナー判断 2026-12-13。案 (ii)）に従う。

- PostgreSQL 17 の `pg_catalog` のカタログ名（表・ビュー）をすべて予約する
- 未修飾の名前は、暗黙の `pg_catalog` の探索で解決を打ち切る。PostgreSQL と同じく `search_path` に `pg_catalog` が明示されていなければ、一時表の次・`search_path` の要素より前に探索する
- 予約名のうち未提供の名前は、利用者の表へフォールスルーせず `0A000`（固定文言。修飾した場合と同じ）にする。応答は利用者のオブジェクトの存否にも他テナントの状態にも依らない
- 段を足しても、未修飾の名前の意味は一度しか変わらない
- 既存 DB の互換性（O10）: 予約名と同名の利用者の表は、修飾しないと引けなくなる。起動時の検出・警告と CHANGELOG（破壊的変更）への記載は I2 の成果物とする
- 予約名の一覧の生成元と、提供済み一覧との関係の細部は I2 で決める
未提供の名前を `42P01` にしない理由: 実在する PostgreSQL のカタログについて「無い」と答えると
道具が誤った分岐をとるため、「未対応」と区別して返す。

### D4. OID の範囲の割り当て

#### 要件

- (R1) 見える OID の値・空き・順序が、他テナントの操作（作成・削除・ロールバック）で変わらない
- (R2) テナント A と B のオブジェクトの OID が同じ値でも、どちらのテナントからも観測できない（OID は呼び出し元の可視集合の中で
  だけ解釈する）
- (R3) 1 つのテナントの可視集合の中で一意（`pg_class.oid` 等で結合できる）。0 と組み込みの範囲を使わない
- (R4) 安定: 同じオブジェクトの OID は、再起動・接続・改名をまたいで変わらない。削除したオブジェクトの OID を同じ範囲で
  再利用しない（Npgsql はデータソース単位、pgjdbc・Rails は接続単位で OID を鍵に型情報をキャッシュする）
- (R5) 逆引き（OID → オブジェクト）のコストが自テナントの可視集合だけで決まる（psql `\d` は OID を文字列で次の問い合わせへ渡す）
- (R6) 読み取りだけの文（`SELECT`・読み取り専用トランザクション・レプリカ）で書き込みを起こさない

#### 範囲の分割

| 範囲 | 用途 | 払い出し |
| ---- | ---- | -------- |
| 1〜16383 | 組み込み（`pg_catalog`=11・`public`=2200・組み込み型・組み込みカタログの relation・入出力関数・アクセス方式・照合・言語・共有定義の仮想所有者） | PostgreSQL 17 の固定値に合わせる（`pg_catalog`=11・`public`=2200 は [pg_namespace.dat](https://raw.githubusercontent.com/postgres/postgres/29275b1d177096597675b5c6e7e7c9db2df8f4df/src/include/catalog/pg_namespace.dat)。`information_schema` は PostgreSQL では initdb ごとに変わるため、16384 未満の未使用値を 1 つ固定で選ぶ） |
| 16384〜2^30−1 | 共有の `public` のオブジェクトとその従属物に予約する（使うかどうかは払い出し方式による） | 採れる方式が無いため現状は使わない。`public` のオブジェクトは OID を持たない（U1 の「実装記録（#4384）」） |
| 2^30〜2^31−2^24−1 | テナントのオブジェクト（SCHEMA・その配下・UDF・ロール・トリガ・ポリシー）とその従属物。共有の範囲を使わない方式では、そのテナントから見た `public` のオブジェクトも含む | テナントのスコープごとに独立に払い出す（方式は U4 の決定。下） |
| 2^31−2^24〜2^31−1 | 当該セッションの一時表とその従属物 | セッションごとに独立に払い出す（永続化しない） |

- 2^31 以上を使わない。OID を符号付き 32 bit で扱うクライアントで負の値にならないようにする。
- 範囲から公開範囲かテナント範囲かが分かるが、これは `relnamespace` から既に分かる情報で、他テナントの情報を含まない。
- 範囲を使い切ったら、その範囲を進める DDL を固定文言の `54000` で拒否する。判定はそのスコープ（自テナント・自セッション）の状態
  だけで決まる。共有の範囲は現状使わないため枯渇しない（U1 の「実装記録（#4384）」）。
- 共有の `public` のオブジェクトの OID は、共有のカウンタ 1 本で払い出すと他テナントの `public` の DDL の有無・回数・従属物の
  数が欠番と進み幅から観測できるため、既定で塞ぐ（O1）。払い出し方式の決定は下の各小節（U4・U3・U1）に従う。案 a・d の採否は U1 の「実装記録（#4384）」に記録した（現状はどちらも採らない）。

#### テナント・セッションの範囲の払い出し方式（U4 の決定。オーナー判断 2026-12-13）

案 B を採る。要約（検討材料の全文は [#3562 の最初のコメント](https://github.com/Fandhe-AI/fandhe-db/issues/3562#issuecomment-7068360472) の「検討材料: スコープ別の単調カウンタと OID 台帳」）。

- 正引き `(スコープ, 種別, オブジェクトの鍵)` → OID と、逆引き `(スコープ, OID)` → `(種別, 鍵)` の 2 表を持つ。スコープ（テナント）をキーの先頭に置き、他テナントの行を構造上引かない
- カウンタはスコープごとに 1 行で、値を再利用しない。追随は DDL と同じ write txn で行い、改名・`SET SCHEMA` では正引きと逆引きを同じ txn で書き換える
- 払い出しは非トランザクションで、ロールバックでもカウンタを戻さない（txn の中で未 commit の OID を読めることは SQL-80 のポインタ）。払い出してよいのは、永続化済みの先取りの上限より下の値だけで、上限は利用者の txn と独立に永続化する
- 一時表はセッション内の OID を使い、台帳を使わず、行型を作らない（実装は #4381。`temp-table.md`）
- 既存 DB にはプライマリの起動時に冪等に付与する。付与順は自スコープだけで決める。レプリカと読み取りの文では書かない（R6）
- バックアップ・PITR・レプリケーションの各経路の扱いは、`SHAPES` への登録として #4374 の受け入れ条件にする
- 先取りの媒体と幅 B は #4375 の計測で決めた（下の「実装記録（#4375）」）。依存（Cargo.toml）は追加しない

退けた代替案（理由は [同コメント](https://github.com/Fandhe-AI/fandhe-db/issues/3562#issuecomment-7068360472) の「比較で退けた代替案」の要約）:

| 案 | 内容 | 退けた理由（違反する要件） |
| -- | ---- | -------------------------- |
| A | 内部 ID をそのまま OID にする | R1（内部 ID は全テナント共有のカウンタで、値と空きから他テナントの作成回数が分かる） |
| A' | 全体で 1 本のカウンタ | R1（他テナントの DDL で空きができる） |
| C | テナント鍵つきの写像（HMAC） | R4（改名で OID が変わり、同名で作り直すと同じ OID が戻る。範囲内の衝突も無視できない） |
| D | 問い合わせ時の順位を OID にする | R4（作成・削除のたびに他の OID が変わる） |
| E | セッション単位の仮想 OID | R4（同じテナントの別接続で OID が食い違う） |
| F | 照会時の遅延書き込み | R6（読み取りの文が書き込みになる） |

**実装記録（#4459）**（自動運転下の判断を含む。オーナーの確認待ち）:

- 対象の経路: `run_server` の全分岐（open の 4 分岐・`--change-log`・`--replica-primary`）と `replica` サブコマンド。印を付ける・解く単発サブコマンド（restore・replica-promote・oid-floor など）は常駐しない運用操作なので対象にしない
- 判定: `EngineCore::oid_allocation_suspended`（保存された 1 行だけを読む。書かず、払い出し器のキャッシュにも触れない）。文言は `wire_server::oid_floor_opt` の固定文言で、数字・パス・テナントを含まない
- 出力位置: `run_server` は読み取りレプリカの構成の直後・`change_log_required` による起動拒否の前の 1 か所（拒否される起動でも出す）。`replica` は DB を開いた後・`started` 行の前。ちょうど 1 行で、#4380 の「allocation is suspended」の skip 行は廃止した
- 読み取りの失敗: 「印なし」とは扱わず、別の固定文言で警告する。起動可否は変えない（プライマリは従来どおり付与の失敗で拒否し、レプリカは払い出さず、払い出し器も拒否し続ける）。起動の拒否までは広げない

値・欠番・枯渇・応答時間は自スコープの状態だけで決まる。決まるまで・前提がそろうまでカタログは既定の拒否（O1・D2）のままにし、テナント境界（RLS 相当）は緩めない。

**実装記録（#4374）**: 2 表は `oid_ledger_forward`（`(スコープ, 種別 u8, 鍵)` → 版 1・OID u32）と `oid_ledger_reverse`（`(スコープ, OID u64)` → 版 1・種別・鍵）で、遅延作成する。型は `SHAPES` の既存の形（`acl_init` 型・`sequence_state` 型）の再利用で足りるため `SHAPES` は変えず、変更ログ・スナップショット・整合検査・savepoint は追加の登録なしで運ぶ。論理ダンプでは `ddl_export` の `NOT_SCHEMA_TABLES` に分類する（OID は運ばない）。OID はテナントの範囲だけ書ける。逆引きの範囲走査は両端を閉じた範囲で、範囲内に別スコープのキーが出たら拒否する。墓標の表現（版を上げる）と従属物の鍵の組み立ては #4376〜#4379 で決める。実装は `crates/engine/src/catalog/oid_ledger.rs`。

**実装記録（#4375）**: 払い出しは `catalog/oid_alloc.rs`（`pub(crate)`。本番経路の呼び出しは #4376 が入れるまで無い）。

- 媒体: 主 DB の表 `oid_ledger_scope`（`スコープ` → 版 1・`next` u32・`ceiling` u32。`SHAPES` の既存の形）。別 redb ファイル・追記ファイルは、U3 (i) と衝突する（スナップショット・変更ログ・レプリカ適用は主 DB だけを運ぶ）うえ、計測でも利点が無いため退けた。
- 計測（`benches/oid_prefetch_medium_bench.rs`。ext4・SSD、各 300 回）: CREATE TABLE の autocommit は p50 0.85 ms / p95 1.8 ms、主 DB の 1 行更新の commit は p50 0.83 ms / p95 1.1 ms（既存データ 0 件と 20 万行で差なし）、別 redb ファイルは p50 0.85 ms、追記 + fdatasync は p50 1.6 ms。主 DB の commit は DDL 1 件と同程度で、別媒体に利点が無い。
- 幅 B = 4096: DDL 1 件が 5〜10 個を使うとして、償却コストは約 0.2%（5% 以下の最小は 256 だが、1 つの Tx の移行が数百表で約 2000 個を使うため、追加の先取りなしで収まる 4096 を採る）。再起動 1 回で失う値は最大 B で、範囲の寿命は約 25 万回の再起動。
- 上限の進め方: 先取り（`ensure_oid_headroom`）は writer を取る前の独立した短い commit で、`commit_cleanup` を使う（変更ログへ載せ、キャッシュの世代を進めない）。Tx の中（`allocate_in_txn`）は永続化済みの上限未満だけを払い出し、行へは値からの blind write、メモリのカウンタは ROLLBACK で戻さない。再起動後の開始位置は永続化済みの上限。
- Tx 中の超過（自動運転下の判断。オーナーの確認待ち）: 先取り済みの量を超える要求は、何も払い出さず別の固定文言の `54000` で拒否し、必要量を記録して次の先取りが確保する。writer を持つ Tx からは上限を別 commit で進められないため。
- メモリの状態は追い出さず、件数による拒否も置かない（他テナントの数・活動で結果が変わるため。R1）。
- 結線の契約（#4376）: autocommit の DDL は `begin_write_txn` の前に、明示 Tx は writer の遅延取得の直前（最初の書き込み文）に `ensure_oid_headroom` を呼ぶ（DML・ロックだけの文では、条件を満たすと省く。下の「実装記録（#4462）」）。読み取りだけの Tx は呼ばない（R6）。`OidAllocError::Suspended`（`55000`）を握りつぶさず、DDL をそのまま拒否する（U3 (iii)・#4382）。

#### 復元・昇格の後の非再利用（U3 の決定。オーナー判断 2026-12-13）

案 (iii)（(i) を含む）を採る。

- (i) 先取りの上限と台帳（墓標を含む）を、既存のバックアップ・PITR・レプリケーションで一緒に運ぶ
- (iii) 復元（バックアップ・PITR）・昇格をした DB には、起動時に印を付ける。運用者が管理経路で新しい下限（復元元の最終の上限以上）を与えるまで、OID を払い出す DDL を固定文言で拒否する。拒否は全スコープに一様に掛かり、他テナントの状態に依らない。読み取りとカタログの参照の挙動は変えない
- (ii)（固定の幅で進める）は、復元点の後に払い出した数が分からず保証にならないため採らない
- SQLSTATE・文言・管理経路の具体は #4382 で決めた（下の実装記録）

値・欠番・枯渇・応答時間は自スコープの状態だけで決まる。決まるまで・前提がそろうまでカタログは既定の拒否（O1・D2）のままにし、テナント境界（RLS 相当）は緩めない。

**実装記録（#4382）**（自動運転下の判断を含む。オーナーの確認待ち）:

- 印と下限: 主 DB の表 `oid_floor_state`（キー `state` の 1 行。版 1・停止中フラグ・下限 u32 LE の 6 バイト。DB 全体で 1 つでテナント情報を含まない）。表が無ければ「停止していない・下限は範囲の先頭」。版・長さ・フラグ・範囲が不正なら払い出しも管理経路も拒否する。変更ログの対象外（`is_excluded_table`）で、増分・PITR・レプリカの適用は印を消さない。論理ダンプでは `NOT_SCHEMA_TABLES` に分類する
- 印を付ける経路: 物理・増分・PITR の復元の完了点（`advance_in_txn`）と、レプリカの昇格（`promote_in_txn`）が、世代・timeline の分岐と同じ保守 commit で付ける。論理の `dump-restore` は付けない（論理ダンプは OID を運ばず、復元先は新しい OID 空間で、DDL の再生は完了点より前に払い出しを終えるため、完了点の印は保証にならない。対応しない）。(i) の運搬は構造上満たされ、結合試験で固定する。本機能の導入前に復元した DB は印を持たないが、導入前は本番の払い出しが無く再利用の恐れも無い
- 拒否: `55000`（`SqlSurfaceError::ObjectIdentifierAllocationSuspended`。固定文言 `object identifier allocation is suspended until an administrator sets a new floor`）。`check_context` の中でレプリカ・一時 DB の次、スコープの検証・読み書きより前に判定するので、全スコープで一様で、表も要求量も残さない。判定値は払い出し器にキャッシュする（変えるのは復元・昇格・管理経路だけで、いずれも払い出し器を作り直す）
- 下限: スコープの行を初めて読むとき `max(行の上限, 下限)` を開始位置にする。行の無いスコープにも適用し、復元点の後に復元元で初めて払い出したスコープが範囲の先頭から再開しない
- 管理経路: 運用者専用の `Storage::oid_floor_status`・`Storage::set_oid_floor` と、停止中の DB に対する `wire-server oid-floor --db <path> (--show | --floor <N>)`。`minimum` は現在の下限・全スコープの上限・運ばれた下限（#4460 以降）の最大値で、未満・範囲外は何も書かずに拒否する（終了コード 7）。停止中でなくても受理し、同じ値は冪等、下げられない。`EngineCore`・SQL・NoSQL からは届かない
- 復元元の最終の上限の調べ方: 復元元が残っていれば、復元元を止めた上で `oid-floor --show` の `minimum` 以上を与える（稼働中の値や過去のバックアップの値は、その後の払い出しを含まない）。昇格では止めた旧プライマリの `minimum` を使う（#4460 以降は、適用済みの範囲の下限はレプリカの `minimum` にも入るが、未適用の末尾は分からない）。復元元が失われた場合は、変更ログのアーカイブを末尾まで適用した DB の `minimum` を、アーカイブされていない末尾が無い（復元元の最後の commit までアーカイブ済み）と確かめられたときだけ使う。未観測の区間の払い出し量には上限が無く、固定の余裕を足しても再利用を防げない（(ii) を採らないのと同じ理由）。確かな上限を確かめられなければ下限を与えず、停止（DDL の `55000`）を維持する（fail-closed）
- R1: 一様な下限は全テナントの欠番を運用者が決めることになる。値は他テナントの活動ではなく運用者の操作で決まるため、R1 は保たれる
- 起動時の警告（停止中であることを標準エラーへ出す）は #4459 で入れた（下の「実装記録（#4459）」）

**実装記録（#4460）**（自動運転下の判断を含む。オーナーの確認待ち）:

- 運ぶもの: 下限の値だけを、変更ログの対象の別表 `oid_floor_carried`（キー `floor` の 1 行。版 1・下限 u32 LE の 5 バイト。テナント情報を含まない）で運ぶ。表が無ければ範囲の先頭（表があって行が無いのは破損として拒否）。版・長さ・範囲が不正なら状態の取得・下限の設定・昇格・復元・変更ログの有効化を拒否し何も書かない。`oid_floor_state`（印と下限）は対象外のまま変えない。適用が印を消すと fail-open になるため
- 運ばないもの・採らないもの: 停止の印と自動再開。非同期のレプリケーションでは、適用済みの LSN より後の旧プライマリの先取りの上限を昇格の時点で確かめられない。下限の値を運んでも塞げるのは「値が届かない」ギャップだけで、「未適用の末尾」は残る。よって昇格・復元は従来どおり印を付け、管理経路が `minimum` 以上を与えるまで `55000` を返す（U3 (iii) は変えない）
- 公開: `enable_change_log` の直後（移行と同じ位置）に、状態の下限が運ばれた値を上回るときだけ、記録される commit で運ぶ値を引き上げる（単調・冪等）。読み取りで判定してから書くので、通常の起動では commit が増えない。`set_oid_floor` は変更ログ無効の保守 commit のため、ここには書かせない。失敗すれば有効化を取り消す。レプリカは変更ログを有効にせず開くので書かない（R6）
- 運搬表の更新条件: 状態の下限を引き上げる入口は `set_oid_floor` だけで、変更ログを有効にした `Storage` では拒否される（`NotAllowed`）。よって変更ログが有効な間は状態の下限が動かず、運搬表が追随し損なう経路は無い。変更ログの無効中に引き上げた下限は、次の有効化の `publish_floor`（記録される commit）で運搬表へ反映される。有効化前の下限は運ばれないため、運ばれる値の確かさは「有効化後」の範囲に限る
- 引き継ぎ: 印を付ける保守 commit（昇格・物理/増分/PITR の復元の完了点）が `floor = max(状態の下限, 運ばれた値)` にする。`minimum` の算出にも運ばれた値を含める
- 効果: 昇格・復元をした DB の `minimum` と `BelowMinimum` の検査が、適用済みの範囲で旧プライマリの下限を含む。アーカイブを末尾まで適用した DB の `minimum` を使う規則も、下限の変更を含めて正しくなる
- 互換: 表を足すだけでレコード形式・ストレージ形式の版は変えない。論理ダンプは OID を運ばないので `NOT_SCHEMA_TABLES` に分類する

**実装記録（#4462）**（自動運転下の判断を含む。オーナーの確認待ち）:

- 省く条件（すべて満たすときだけ。それ以外と不明な場合は先取りする）: (1) writer を取る文が DML・ロック（INSERT・UPDATE・DELETE・MERGE・データ更新 CTE・TRUNCATE・COPY FROM・行ロック・`LOCK TABLE`。ビュー経由を含む）の許可リストに載る、(2) 自テナントの払い出し器に未充足の要求が無い、(3) 自テナントが SCHEMA を持たない。DDL・`DO`・ルーチン呼び出し・未知の文・文脈なしの取得は常に先取りする。入れ子の文は、外側が常に先取りなら格下げしない
- 理由: 払い出しは SCHEMA 配下の作成と、テナント単位のオブジェクト（関数・ロール・トリガ・ポリシー）の作成だけで起こる。DML・ロックの文自体は払い出さないため、SCHEMA を持たないテナントでは先取りの commit（Immediate durability の fsync 1 回と変更ログ 1 件）が無駄になる。autocommit の `oid_prefetch_needed` と同じ考え方を明示 Tx へ揃えた
- 省いた後に払い出しが要るとき: 既存の Tx 中の超過の契約で fail-closed に拒否する（固定文言の `54000`・必要量を記録）。条件 (2) により再試行は先取りするため成功し、収束する。writer を持つ Tx の中で上限を進める案は、ROLLBACK で永続化済みの上限が戻り再起動後に値を再利用しうる（R4 違反）ため採らない
- 受け入れる劣化: 「明示 Tx の最初の書き込みが DML で、その後に払い出しを要する DDL が続く」形は、プロセス内でテナントごとの初回だけ `54000` になる（再試行で成功）
- 判定は自テナントの状態だけ（払い出し器のスコープ点引きと、テナント先頭の SCHEMA 範囲走査）。読み取りの失敗は先取りする側へ倒す。他テナントの状態では結果が変わらない
- 追加コスト: 先取りが要る未読み込みのテナントで、1 Tx あたり SCHEMA 表の読み取り txn 1 回と範囲走査の先頭だけ。省ける commit（fsync 1 回と変更ログ 1 件）より十分小さい。枠が足りていれば読み取りも行わない
- 対象外: 暗黙 Tx の開始時の先取りは変えない（開始時に文の分類が無く、対象が明示 Tx のため）

**実装記録（#4377）**（自動運転下の判断を含む。オーナーの確認待ち）:

- 改名・移動は払い出さず、同じ write txn の中で `move_renamed_in_txn` が正引きの鍵と逆引きの行を同じ OID で付け替える。停止中でも通る（払い出しを伴う作成だけが `55000`）。経路は表の `RENAME`・`SET SCHEMA`（随伴する索引と所有 SEQUENCE を含む）と SEQUENCE の `RENAME` だけで、ビュー・matview・ENUM 型・索引の単独の改名・移動の経路は無い。`ALTER SCHEMA ... RENAME` は関係の鍵（schema_id 基準）を書き換えないため台帳の行は動かない
- 巻き戻しの非再利用: カウンタはメモリと永続化済みの上限で保たれ、ROLLBACK・失敗した文・`ROLLBACK TO`（書き込み前の方式・書き込み後の差分方式の両方）・再起動の後も払い出し済みの値を再利用しない。Tx 内で読んだ未 commit の OID も同じ
- 固定したテスト: 既存の中断テストのスナップショットに台帳の正引き・逆引きを加え（`oid_ledger_scope` はカウンタ表のため除く）、改名・SET SCHEMA の各中断位置で台帳が中断前と一致することを確かめる。`core/oid_ledger_rename_tests.rs` に巻き戻し・再起動・停止中・2 テナントの独立・カタログの `0A000` を置いた

**実装記録（#4378）**（自動運転下の判断を含む。オーナーの確認待ち）:

- 鍵: UDF は正規化済みの `function_key`、ロールはロール名だけ、トリガ・ポリシーは `<表の鍵>/<名前>`（`catalog/oid_ddl.rs` の `*_ledger_key`）。いずれも識別子由来で `/` を含まず単射。長さが `MAX_OBJECT_KEY_LEN` を超えたら固定文言で拒否する。ログイン識別子・`role_id`・内部 ID は鍵にも値にも入れない
- `public`: 4 種別は鍵の形によらず、テナントのオブジェクトとして払い出す（`register_tenant_object_in_txn`）。引数のスコープが guard のスコープと違えば固定文言で拒否する。SCHEMA を持たないテナントでも先取りが走るよう、`oid_prefetch_kind`・`oid_prefetch_needed` に 4 種別の作成を足した
- 削除・移動は、掃除された行が持つスコープの点操作で行う（`forget_tenant_object_in_txn`・`move_tenant_object_in_txn`）。表の削除・改名は全テナントのトリガ・ポリシーの鍵を動かすため、guard のスコープだけでは他テナントの台帳が追随しない。他テナントの行を読んでから捨てることはせず、値・カウンタは変えない。`DROP SCHEMA` の安全網の範囲削除に Function・Trigger・Policy を足した
- UDF の多重定義は未対応のため、鍵に引数シグネチャを含めない。対応するときは鍵の付け直しが要る
- 起動時の `bootstrap_tenant` が作る初期ロールと、本変更より前に作られた 4 種別は OID を持たない（#4380）。管理経路（guard なし）による共有 `public` 表の改名・削除は、本番に該当経路が無いことを確かめた（U1 の「実装記録（#4384）」）

**実装記録（#4379）**（自動運転下の判断を含む。オーナーの確認待ち）:

- 鍵は親の OID を先頭に置く。親の OID は 10 桁の 10 進数（テナントの範囲はすべて 10 桁）で、固定長なので名前に `/` が入っても単射になる。表の改名・`SET SCHEMA` で従属物の鍵は動かない（R4）
  - 制約: PK は `<表OID>/p`（導出名が表名に依存するため名前を使わない）、UNIQUE・CHECK・FK は `<表OID>/{u,c,f}/<名前>`
  - 既定値: `<表OID>/<物理スロット位置>`。`default_expr` を持つ列と生成列が対象。位置は列の寿命の間は変わらない
  - 行型: `<relation OID>`（表・ビュー・matview）。配列型: `<要素型 OID>`（行型と ENUM 型）
- 対象にしないもの: NOT NULL・IDENTITY（PostgreSQL でも `pg_constraint`・`pg_attrdef` に入らない）、索引・SEQUENCE の行型、UNIQUE・PK が使う索引の OID（#3346）、一時表（guard が無効）
- 行型・配列型は親の払い出しと同じ block から続けて払い出す（親 → 行型 → 配列型）。制約・既定値は、スキーマを書き戻す各箇所の直後に `sync_table_dependents_in_txn` を呼び、スキーマから導いた鍵の集合と台帳の閉じた範囲の差を取る（足りない鍵は払い出し、余った鍵は消し、両方にある鍵は OID を保つ。`SET DEFAULT` の置き換えでも OID は変わらない）。親の OID がなければ何もしない
- 親の削除（`CASCADE`・`DROP SCHEMA` の安全網・`public` への移動・取り残しの置き換えを含む）で、従属物を同じ txn で消す。カウンタは戻さない。新しい中断の確認点は足さない（1 つの表の従属物は 353 件以下で有界）
- 先取り: 1 文の最悪値は 356（表・行型・配列型 3 + PK 1 + 各制約 32×3 + 既定値 256）で `PREFETCH_WANT` に収まる。明示 Tx の合計が超える場合は #4375 の挙動（`54000`・必要量を記録して再試行）のまま。従属物の分だけ到達しやすくなるが定数は変えない
- 本変更より前に作られた表・ビュー・matview・ENUM 型への付与は #4380、共有 `public` の従属物は #4384

**実装記録（#4380）**（自動運転下の判断を含む。オーナーの確認待ち）:

- 呼び出し位置: `Storage::open` の中には入れず、`EngineCore::assign_missing_object_identifiers` を wire-server の起動手順（プライマリのみ・`bootstrap_users_file` の後・listen の前）から 1 回呼ぶ。理由は 4 つ
  - 復元の staging の open は停止の印を付ける前に走り、そこで払い出すと復元元が復元点の後に払い出した値を再利用しうる（U3）
  - open の時点では `is_read_replica()` がまだ偽で、R6 の検査が意味を持たない
  - 初期ロールは open の後の bootstrap が作るため、bootstrap の後なら同じ起動で付く
  - 変更ログは構築の後に有効化されるため、付与の commit が記録される
- 何もしない条件（engine 側の多層防御）: レプリカ・一時 DB・変更ログが要るのに無効・停止中（停止中は `suspended` を返し、DB を開けるまま `oid-floor` の運用を妨げない）。SQL・読み取りの文・遅延付与（案 F）の経路は作らない
- 付与順: `(SCHEMA 名, 種別の順位, 名前部)`。全テナント共有の `#<id>.` の数値は並びに使わず、そのテナントの SCHEMA 名へ置き換える。テナントに無い ID の鍵（取り残し）は付与しない。1 オブジェクトの中は作成時と同じ順（親 → 行型 → 配列型 → 制約・既定値）。テナントごとに独立に処理し、台帳はそのテナントのスコープの点操作だけで触る
- 冪等: `oid_ddl::backfill_object_in_txn` は既存の行を消さず値も変えない（取り残しを払い直す作成時の結線とは別）。読み取りの段階（`backfill_needed`）で不足が無ければ write txn も先取りの commit も開かない。batch は 256 件かつ最悪値（表 360・ビュー 3・ENUM 型 2・他 1）の合計が `OID_TXN_RESERVE` 以下で、batch ごとに先取り → write txn（対象を読み直す）→ commit する。途中の異常終了は再実行で重複・欠落なく完了する（欠番は残りうる）
- 失敗の扱い: 範囲の枯渇・台帳の破損・上限超過はそのテナントだけを見送る（`skipped_tenants`。他テナントは続ける）。読み書き（redb）の失敗は `Err` で起動を拒否する。エラー・標準エラーは固定文言と件数だけ
- 対象外にした判断: `OidObjectKind::Schema`（SCHEMA 自体の OID）は作成時の結線が無いため後付けだけを入れない。`public` の表・ビュー等と従属物は #4384。`public` から SCHEMA へ移したオブジェクト（移動時は OID を持たない）は、この付与で OID が付く
- 追記: SCHEMA 自体の OID は、下の「実装記録（#4552）」で作成時の結線と後付けを入れた

**実装記録（#4552）**（自動運転下の判断を含む。オーナーの確認待ち）:

- 鍵: `#<schema_id>`（内部 ID だけで末尾の `.` は付けない）。改名で変わらず単射で、`DROP SCHEMA` の安全網の範囲 `#<id>.`..`#<id>/` に入らないため、`SCHEMA_KINDS` には足さず削除本体が点削除する。内部 ID は鍵の中だけに置き、応答・ログ・付与順には使わない
- 払い出し位置: `create_schema_in_txn` の 1 か所（autocommit・明示 Tx・暗黙 Tx・要素つき）。guard が無い直接呼び出しでは何もしない。`ALTER SCHEMA ... RENAME` は鍵が変わらないためコードを変えない
- 先取り: 裸の `CREATE SCHEMA` も autocommit で先取りする。静的に拒否する名前（不正な識別子・予約名・組み込み名）では先取りせず、拒否が追加の commit や writer の競合（`55P03`）に化けないようにする
- 起動時の付与: 順序は `(SCHEMA 名, 順位 0)` で、同じ SCHEMA の配下より先。生存確認は batch ごとに 1 回、自テナントの SCHEMA 範囲だけを走査し、他テナント・消えた ID へは払い出さない
- 受け入れる挙動の変化
  - SCHEMA を持たないテナントの明示 Tx が DML で始まり、後から `CREATE SCHEMA` が来ると、プロセス内の初回は `CREATE SCHEMA` が `54000` になる（再試行で成功する）。「実装記録（#4462）」の受け入れる劣化と同じ契約を広げる
  - 復元・昇格の後の停止中は、新規の `CREATE SCHEMA` も `55000` になる。既存名への `IF NOT EXISTS`・`DROP`・`RENAME` は通る
  - 既存名への `CREATE SCHEMA IF NOT EXISTS` も、プロセス内の初回は先取りの commit を起こしうる（払い出しはしない）
- カタログの参照は `0A000` のまま。`pg_temp` の OID は対象外

**実装記録（#4383）**（自動運転下の判断を含む。オーナーの確認待ち）:

- テストの置き場: 台帳 API と払い出し器の試験用アクセサが `pub(crate)` のため、`core/oid_ledger_three_tenant_tests.rs`（crate 内の単体テスト）に置く。本番コードは変えない
- R5 の確かめ方: 壁時計は使わず、`scan_reverse_in_txn` の `limit` を件数ちょうど・1 件少ない値で成否を分けて走査キー数を固定し、B・C を大きくしても A の結果が同一であることを見る。さらに他スコープ（A の両隣と擬似スコープ）へ復号できない行を植えても A の DDL・走査・点引きが成功することで、他スコープの行を読んでから捨てていないことを固定する。共有 `public` の表の DDL と起動時の付与は他スコープを読むため、このテストでは使わない

#### 共有の `public` の払い出し（U1 の決定。オーナー判断 2026-12-13）

- 比較の基準 K1〜K5 を確定する
  - K1: 他テナントの `public` の DDL が、欠番・進み幅・順序に現れない
  - K2: R4
  - K3: R6
  - K4: 可用性（既存の接続・読み取り専用の接続・レプリカでも出る）
  - K5: 作成の成否と所要時間が、他テナントの履歴に依存しない
- 採れる案が無い構成では、カタログ（段 1 以降）を有効にしない。組み込み SCHEMA の relation は `0A000` のままにし、起動時に構成から判定して警告を出す
- 案 a と案 d の比較・採否・枯渇の扱い・比較の検証方法は、下の「実装記録（#4384）」に記録した
- 案 c は、オーナーが `public` の DDL を管理経路に限る方針（role ADR D6 は DROP・ALTER を既に限っている）を作成にも広げる場合だけ候補にする
- U2（案 d の時間差）は未決で、推奨（案 (i)）を既定とし着手時に確認する（§9）

**実装記録（#4384）**（自動運転下の判断を含む。オーナーの確認待ち）:

- 結論: 現状の構成に採れる払い出し方式は無い。`public` のオブジェクトは OID を持たず、カタログ（段 1 以降）は有効にしない（`0A000` のまま）。判定は `catalog/shared_public_oid.rs`（`shared_public_oid_scheme`・`system_catalog_may_enable`・`EngineCore::system_catalog_availability`）で、構成だけで決まりテナントに依存しない。`wire-server` は listen の前に 1 回、固定文言の警告を出す（プライマリ・レプリカ共通。`system_catalog_opt.rs`）
- 計測: `crates/engine/benches/shared_public_oid_bench.rs`（手動。`BENCH_OID_DIR` にディスク上のディレクトリ。ext4・release・3 回。判定の式は計測の前に固定した。案 a は反復ごとに鍵が重ならない新規の付与だけを測り、案 d は計測ごとに予約表を空にして同じ初期状態から始め、占有・既存の予約と重なる値は採らない。指摘を受けて 2026-12-18 にこの方法で再計測した）

  | 項目 | 実測（3 回の範囲） |
  | ---- | ------------------ |
  | 基準: `CREATE TABLE` の autocommit の p50 | 833〜927 us |
  | 案 a: 追いつきの付与の commit の p50（P = 0・64・1024。書き込みは 0・128・2048 行） | 0.81〜0.82 ms・1.63〜3.05 ms・4.19〜9.95 ms（disk の fsync で揺れる） |
  | 案 d: m = 10 の p50 の増分（占有 T/2・T。T = 2^20・2^24） | −25〜+47 us（許容 41.7〜46.4 us）。許容超は 4 条件中、1 回目の T = 2^24・占有 T（+47 us）と 2 回目の T = 2^20・占有 T/2 と T = 2^24・占有 T（+17・+27 us。p95 の増分が +425 us で超過）。3 回目は全条件が許容内 |
  | 案 d: m = 10 の p95 の増分 | −2003〜+425 us（占有 0 の p95 が高く揺らぐため。符号が回ごとに変わる） |

- 案 a は採らない。K4: 他テナントの `public` の表は、自テナントが払い出すまで OID を持たず、読み取り専用の接続・レプリカでは出ない。K1・K5: 追いつきの付与の書き込み件数と commit 時間が、他テナントの `public` のオブジェクト数 P に比例して増える（上表）
- 案 d は U2 の条件（案 (i)。m = 10 で占有 T の p50 の増分と p95 の増分が、基準の p50 の 5% 以下。3 回とも）を満たさない（3 回のうち 2 回で、いずれかの条件が許容を超える。増分は小さく、揺れが許容と同程度のため、上界を示せたとは言えない）。満たしたとしても、採るには総枠 T をテナントの追加・廃止・枠の変更を通じて保つ管理経路と、復元・昇格の後に乱数の値を再利用しない手段（U3 (iii)。下限はカウンタにしか効かない）が要り、どちらも未整備。ε = m_max × (T ÷ N)^k（N = 2^30 − 16384、k = 8、m_max = 356）は T = 2^20 で約 3×10^-22、T = 2^24 で約 1×10^-12
- 比較の方法: 方式が無い構成では `public` のオブジェクトは台帳を消費しないので、B・C の `public` の履歴（作成・削除・`ROLLBACK`・`SAVEPOINT`・従属物）を挟む DB と挟まない DB で、A の台帳の全行と払い出し器の状態が完全一致することを固定した（`core/oid_ledger_shared_public_tests.rs`）。統計的な検定・壁時計は使わない。案 d を採るときは、値の置き換えと分布・失敗率の検定を別途定義する
- 枯渇: 共有の範囲を使わないので起きない。A の枯渇の点は B・C の履歴に依存せず、同じ固定文言の `54000` になる（同テスト）。案 d を採るときは、テナントごとの枠 M の超過を自テナントの履歴だけで決まる固定文言の `54000` にする（方針のみ。実装は分割先）
- 管理経路の追随: `Storage::drop_table`・`rename_table` を呼ぶ本番経路は SQL の文の実行だけで、`arm_oid_ddl_scope` の中で動く。guard の外から他テナントのトリガ・ポリシーの行へ届く本番経路は無いため、コードは変えない（組み込む側が公開 API を直接呼ぶ場合は、台帳が追随しない）
- 分割先に回す事項（受入基準 2・5 は未達）: 共有の台帳と墓標、M・T の値と管理経路の形、U3 の解き方（候補: 乱数の範囲を復元の世代で区切る）、DDL と従属物への結線、起動時の付与、案 d の統計の検証。起票はユーザー承認が要る。U2 は推奨 (i) を既定として適用した（オーナーの確認待ち）

値・欠番・枯渇・応答時間は自スコープの状態だけで決まる。決まるまで・前提がそろうまでカタログは既定の拒否（O1・D2）のままにし、テナント境界（RLS 相当）は緩めない。

## 5. 実装 Issue の分け方と受け入れ条件の骨格（案。起票はオーナー承認の後）

| Issue | 内容 | 前提 | テスト観点 |
| ----- | ---- | ---- | ---------- |
| I1 OID 台帳 | D4 の範囲と要件 R1〜R6 を満たす払い出し（方式は D4 の U3・U4・U1 の決定。案 a・d の採否は #4384）、全 DDL 経路（作成・削除・改名・`SET SCHEMA`・`CASCADE`・ロールバック）への結線、既存のオブジェクトへの付与、一時表のセッション内 OID | なし | (a) テナント B の作成・削除・ロールバックの前後で、テナント A の次の OID と既存の OID が変わらない（R1） (b) A と B のオブジェクトの OID が同じ値でも、どちらからも他方のオブジェクトが観測できない（R2） (c) 再起動・改名で OID が変わらず、削除・巻き戻しの後に再利用しない。トランザクションの中で読んだ未 commit の OID も含む（R4。復旧・昇格の後の条件は D4 の U3 の決定） (d) レプリカ・読み取り専用トランザクションで書かない（R6） (e) バックアップ・PITR・レプリケーション後に OID が一致 (f) 既存のオブジェクトへの付与が冪等で、付与順が他テナントに依存しない (g) 範囲の枯渇が `54000` で、他テナントの状態に依存しない (h) 逆引きのコストが自テナントの可視集合だけで決まる（R5） (i) `public` の DDL の作成・削除・従属物の増減が、他テナントの OID の欠番・進み幅・順序に現れないことを 3 テナントで確かめる（O1。方式が無い構成では完全一致で固定した。U1 の「実装記録（#4384）」） (j) 一時表を作った 2 つのセッションで `pg_type` と型ロードの結果が食い違わない |
| P1〜P10 カタログ外の前提 | §3.4 の表（修飾した関数名・型名、`OPERATOR(...)`・`COLLATE pg_catalog.default`、`oid`・`name`・`"char"` 型、`version()`・`current_database()`・`current_setting`・`set_config`、一般の `SHOW`／`SET SESSION`、FROM のある文での `current_schemas`、`pg_advisory_lock`、`pg_is_in_recovery()`、`generate_series`・`array_upper`、`unnest`・`generate_subscripts`・`row_number() OVER`） | なし | 各関数・構文の PostgreSQL 17 との突き合わせ。テナント依存の値を返さないこと。`version()` はテナントに依らない固定値。`current_setting(k)`・`SHOW k` は、すべての k で同じ値を返す（同じ状態を読む）。公開する GUC を 2 つに分け、一覧を P4・P5 の Issue で決める。サーバーで固定のキー（`server_version`・`server_version_num` 等）は固定値を返し、セッションの状態のキー（`transaction_read_only`・`default_transaction_read_only`・`TimeZone`・`search_path`、`set_config`・`SET SESSION` で変えられるキー）は自セッションの現在値を返す。一覧に無いキーは固定文言で拒否する。P5・P8: `transaction_read_only` は現在のトランザクションが書き込みを拒否する状態か（レプリカでの接続、読み取り専用のトランザクション）を返し、`default_transaction_read_only` はセッションの既定（設定どおりの値。PostgreSQL 17 はレプリカでも強制しない）を返し、`pg_is_in_recovery()` はレプリカで true・プライマリで false を返す。固定値にしない。libpq の `target_session_attrs` は、`read-only`・`read-write` を読み取り専用の状態（P5）だけで、`primary`・`standby` をリカバリーの状態（P8）だけで判定する。3 つの接続先と 4 つの値の受理・拒否を、下の「P5・P8 の `target_session_attrs` の期待」の表のとおり PostgreSQL 17 と突き合わせて固定する（Issue #3578）。P7: (a) 同じテナントの 2 セッションが同じキーを取り合うと後者が待つ (b) 別テナントの 2 セッションは同じキーでも待たない (c) 他テナントがロックを保持しているかどうかで、自テナントの取得の成否・待ち時間・`pg_try_advisory_lock` の結果が変わらない (d) ロックの寿命: セッション単位のロックは `pg_advisory_unlock`・`pg_advisory_unlock_all`、セッションの終了、異常切断のいずれでも解放され、保持者が切断した後に同じテナントの待機セッションが取得できる。トランザクション単位のロックを提供する場合は txn の終わりで解放される (e) 待機中のセッションが切断した場合、待ちは取り消され、ロックを取得しないまま残らない（後続の待機セッションの取得を妨げない） |
| I2 仮想カタログの基盤 | 組み込み SCHEMA の relation を読み取り専用の仮想表として解決する層、D2 の規則 W（ビルド固定の定数である提供済み一覧との照合）・規則 C の `42501` と `0A000`、未修飾の名前の解決（U5 の決定に従う。D3。同名の利用者の表の起動時の検出・警告と CHANGELOG への記載を成果物に含む）、結果の上限、キャッシュの規則（可視行はキャッシュせず実行のたびに導く。束縛の結果を再利用するなら、再利用の条件にテナント・`search_path`・実効ロール・ACL の世代・カタログ世代・セッションの一時カタログの状態を含めるか、可視性に依存する部分を実行時に再評価する） | I1 | (a) 次の 3 つを別々のテストで固定し、どれも副作用ゼロ。(a1) 提供済み一覧にあるカタログへの書き込み・DDL が `42501` (a2) 一覧に無いカタログへの書き込み・DDL が `0A000`（提供しない `pg_stat_activity` と、D3 にあってもそのビルドで未提供の名前） (a3) 組み込み SCHEMA を作成先・移動先にする作成系 DDL が `42501`（作成名が提供済みの名前と同じ場合・修飾名・`search_path` の場合を含む）。(a1)〜(a3) の応答が、利用者のオブジェクトの存否にも他テナントの状態にも依らないこと（B が同名の表を持つ場合と持たない場合で一致）も確かめる。優先順位（対象の判定が先）の例として、提供済みのカタログへの `INSERT ... SELECT` で元もカタログを読む場合が `42501` になることも固定する。カタログを読み元にする禁止された文（CTAS・`INSERT ... SELECT`・`COPY (SELECT ...) TO` の元、`UPDATE`・`DELETE`・`MERGE` の読み側。可視集合を読む関数・キャストを含む）は `0A000` で副作用ゼロ。両者を別のテストで固定する。`INSERT ... VALUES`・`UPDATE ... SET` の式にカタログの関数・キャストを置いた場合、`EXPLAIN ANALYZE` で DML を実行する場合、拡張クエリで DML を準備する場合も `0A000` になる。書き込みを含む CTE と、カタログを読む兄弟の CTE・副問い合わせ・外側の SELECT を組み合わせた文も `0A000` になる。カタログの参照と `nextval`・`setval`・`set_config`・書き込みを行いうる UDF の呼び出しを同じ文に置いた場合も、更新の前に `0A000` になり、SEQUENCE の状態・GUC が変わらない (b) 永続定義からの参照（可視集合を読む関数・キャストを含む）が `0A000` (c) NoSQL が `0A000` (d) 準備済み文の再利用がテナント・ロール・セッションをまたがない（同じテナントで `SET ROLE` の前後、`GRANT`／`REVOKE` の前後、一時表の作成・削除の前後、別セッションで結果が正しく変わる） (e) 組み込み SCHEMA で修飾した未提供の表が、参照・書き込み・DDL のいずれでも `0A000` のまま（(a2) と同じ固定文言） |
| I3 段 1 | D3 段 1 の表・関数・型、組み込み型の行と RowDescription の型 OID の一致（方式は #3562 の U7） | I2・P1〜P4（Npgsql は `version()` を送る）・P6・P9（pgjdbc の `TypeInfoCache` が `current_schemas` を FROM のある文で使い、`generate_series`・`array_upper` を使う） | (a) 3 テナントで互いの ENUM 型が `pg_type`・`pg_enum` に出ない (b) B の ENUM の作成・削除で A の行・件数・OID・並びが変わらない（A の出力をバイト単位で比較） (c) `pg_type` の組み込み行と `WireType` の一致 (d) 層 B: Npgsql の接続、pgjdbc の未知 OID 照会、psycopg の `TypeInfo.fetch`、Rails の型の遅延読み込み |
| I4 段 2 | D3 段 2 と `regclass` | I3・P4〜P7 | (a) B の SCHEMA・表の名前で `'b.t'::regclass`・`'t'::regclass`・`to_regclass` が不在と同じ応答・同じ文言 (b) B のオブジェクトの OID 値 v を A の `regclass` 出力に渡すと、v が A の可視集合に無ければ数のまま、A の可視集合に同じ値のオブジェクトがあれば A のオブジェクトの名前になる（B の名前は出ない。R2）。両方の場合をテストで固定する (c) `adbin` の `text` へのキャストと `pg_get_expr` の出力に内部の鍵・テナント ID・見えない参照先の名前が出ず、見えない参照を含む定義は NULL になる（D1） (c') `public` の表の `reltuples` 等が固定値で、B の行数に依存しない (d) `relowner`・`relhastriggers` が自テナントの分だけで決まる (e) 明示トランザクションの中の DDL が commit 前に他セッションへ出ない (f) 一時表が同じテナントの別セッションに出ない (g) 層 B: Rails のスキーマ読み込みと、索引のメタデータを要しない `db:migrate`（表の作成・列の追加など。`dump_schema_after_migration = false` で実行し、索引の存在確認など Rails が `pg_index`・`pg_am`・`pg_get_indexdef` を引く操作を含まない）、Django の `migrate`、Alembic の `upgrade`、Prisma の `migrate deploy`（対象はテナント固有の SCHEMA に限る。テスト用に事前に作った自テナントの SCHEMA を Prisma の接続設定で指定し、マイグレーション履歴の表と、マイグレーションが作る・変えるオブジェクトをその SCHEMA の中に閉じる。共有の `public` を対象にする実行は I4 の受け入れ条件に含めない。P7 のロックの名前空間はテナントで閉じるため、別テナントから同じ共有の `public` へ当てるマイグレーションを直列化しないことによる。テナント固有の SCHEMA は自テナントからしか届かないので、同じテナントのセッション間の競合（P7 の (a)）で直列化が足りる。SCHEMA 配下と `public` の間の依存は schema ADR の D7 で `42501` になるため、マイグレーションは `public` のオブジェクトを参照しない） (h) SQLAlchemy の dialect 初期化（`pg_catalog.version()`〔P1・P4〕・`current_schema()`・`SHOW standard_conforming_strings`〔P5〕）を通って Alembic が接続できる |
| I5 段 3 | D3 段 3、`information_schema`、RowDescription の table OID・attnum | I4・P10・#3562 の U7 のうちロール権限による絞り込みの規則の確定と、`information_schema` の domain 型（`sql_identifier`・`character_data`・`yes_or_no`）の型 OID の扱い（`information_schema` の行の絞り込みに要る。決まるまで段 3 の `information_schema` のビューは提供しない） | (a) `information_schema` の行がロール権限で PostgreSQL 17 と同じく絞られ、他テナントの ACL を見ない (b) `pg_roles` にログイン識別子・他テナントのロールが出ない (b') `pg_views.definition`・`pg_index.indexprs`・`indpred`・`pg_proc.prosrc`（列の直接の読み出しと `text` へのキャスト）と `pg_get_viewdef`・`pg_get_constraintdef`・`pg_get_indexdef`・`pg_get_functiondef` の出力が D1 の定義を返す経路の契約に従う（内部の鍵・テナント ID・見えない参照先の名前が出ず、該当する定義は NULL） (b'') `pg_get_partkeydef` は引数によらず NULL を返す（見える表・他テナントの表の OID・存在しない OID のいずれも。存在の手がかりにならない。D1） (c) B のロールの OID 値を A の `pg_get_userbyid` に渡すと、A に無ければ `unknown (OID=<n>)`、A に同じ値のロールがあれば A のロール名（R2） (d) 層 B: Rails の索引のメタデータを引くマイグレーション（索引の存在確認や列で指定する `remove_index` など。該当する操作は原文で確かめる）と `db:schema:dump`（通常の表（`r`）で `pg_get_partkeydef` が NULL を返し、出力に `PARTITION BY` のオプションが出ない）、SQLAlchemy の reflection、Alembic の autogenerate、Prisma の `db pull`、Django の `inspectdb`、pgjdbc の `getTables`・`getColumns`・`getPrimaryKeys` |
| I6 段 4 | D3 段 4、`aclitem` | I5 | (a) 公告する `server_version`（O3）のもとで psql 17 の `\d <名前>` が表の種別ごと（表・ビュー・matview・索引・SEQUENCE）に発行する SQL を原文で確かめ、使う関数・表がすべて提供範囲にあることを確認する。範囲外のものが見つかったら本書の段 4 に足してから実装する (b) 層 B: psql 17 の `\d`・`\d <表>`（上の種別ごと）・`\dt`・`\dn`・`\df`・`\du`・`\l` の出力を PostgreSQL 17 と突き合わせる (c) `pg_policy.polqual`・`polwithcheck`（列の直接の読み出しと `text` へのキャスト）と `pg_get_triggerdef`・`pg_get_ruledef` の出力が D1 の定義を返す経路の契約に従う |

- 確定するのは段の分け方と受け入れ条件の骨格である。未決の決定（#3562 の残り。§9）に合わせて、各 Issue の受け入れ条件を
  具体化する。起票済みのツリー #3343 との対応付けは U8 の決定（下）。
- U8 の決定（オーナー判断 2026-12-13。案 Y）: #3343 のツリーを残し、#3344 を I1（台帳）と OID 別名の型の親にする。対応は次のとおり。#3347・#3348 はオーナーが割り当てを決めていないため、既存の Issue のまま扱う

  | ADR | #3343 のツリー |
  | --- | -------------- |
  | I1（台帳） | #3344 の子 #4374〜#4383（10 件。ラベルは 1-1〜1-9 で、#4378 と #4379 が 1-5 を共有する）と #4384（2-1。共有の `public`） |
  | D3 の各段の「OID 別名の型」の行 | #3344 の子 #4385〜#4388（3-1〜3-4。前提は I2・P1・P3。#4386 は I2・P1 を待たない。§9 の 2026-12-22 の決定） |
  | I2 | #3343 の子として新設する（未起票。起票は #3562） |
  | I3〜I6 | #3345（`information_schema`）・#3346（`pg_catalog`）の配下に段ごとに置く（未起票。起票は #3562） |
  | P1〜P10 | U9 のとおり（未起票。起票は #3562） |

- 各段の Issue は、棚卸しの該当行の SQL を原文で確かめ直すことを受け入れ条件に含める（§3.1）。
- 各段の Issue（I3〜I6）は、提供済み一覧に足した名前について、書き込み・DDL が `42501` になること（I2 の (a1) の形）と、その段で提供しない名前が `0A000` のままであること（(a2) の形）をテストに加える。I2 の時点で一覧が空でもテストを skip させない（一覧から生成するテストと、未提供の例の固定テストを分ける）。
- P 群と段の前後関係（Issue #3580）。確定済みの依存は上の表の前提の列である。
  - 各段は、その段の前提がそろうまで提供しない（必要条件）。前提は前の段から引き継ぐ（D3 の「各段は前の段に依存する」）。D3 の段 2 の関数の行の「前提 P1〜P6」は、引き継ぎを含めた集合（P1〜P7）に収まる
  - O7 の「P 群は段 1 の前に置く」は、前提の列より厳しい。差分は次の 4 つである

    | 差分 | 前提の列での位置 |
    | ---- | ---------------- |
    | P5・P7 | 段 2（I4）の前提 |
    | P10 | 段 3（I5）の前提 |
    | P8 | どの段の前提でもない（P 群の行にだけ出る） |
    | P3 の段 2〜4 の分の型 | 各段がその段の分を前提にすることまでは確定。後段の型を段 1 の前に置くかは未確定 |

  - U9 の決定（案 (i)。オーナー判断 2026-12-13。[判断材料](https://github.com/Fandhe-AI/fandhe-db/issues/3562#issuecomment-7676062855)・[採用](https://github.com/Fandhe-AI/fandhe-db/issues/3562#issuecomment-7676299204)）: O7 の「段 1 の前」を、前提の列まで緩める。各 P は、それを前提にする最初の段の前にそろえればよい。P8 は P5 と同じ Issue にする（したがって段 2 の前）。P3 は段ごとに分け、各段がその段の分の型を前提にする。P1〜P10 の Issue 化は #3562 で行う
  - 各段は、その段の前提がそろうまで提供しない（既定の拒否（O1・D2）のまま）。緩めるのは Issue を置く順序だけで、テナント境界は緩まない
  - P10 の実 SQL での確認は、§5 では I5 の前提である。確かめる時期は I5 の前
- P5・P8 の `target_session_attrs` の期待（PostgreSQL 17・libpq 17。Issue #3578）。受理・拒否の結果を PostgreSQL 17 と突き合わせる。

  | 接続先 | `read-write` | `read-only` | `primary` | `standby` |
  | ------ | ------------ | ----------- | --------- | --------- |
  | プライマリ（書き込み可） | 受理 | 拒否 | 受理 | 拒否 |
  | 読み取り専用に設定したプライマリ（`default_transaction_read_only=on` が接続の開始時点で有効） | 拒否 | 受理 | 受理 | 拒否 |
  | レプリカ（ホットスタンバイ／本サーバーの読み取りレプリカ） | 拒否 | 受理 | 拒否 | 受理 |

  - 判定の対応: 左 2 列は読み取り専用の状態（P5）、右 2 列はリカバリーの状態（P8）だけで決まる。読み取り専用のプライマリは 2 つの状態が分かれる唯一の組み合わせなので、必ず含める
  - 判定の経路: 本サーバーは現在 `default_transaction_read_only`・`in_hot_standby` を ParameterStatus で報告しないため、libpq は問い合わせの経路（§3.2 の libpq の行）で判定する。PostgreSQL 17 は両方を報告する（`GUC_REPORT`）ので ParameterStatus の経路で判定する。突き合わせるのは経路ではなく受理・拒否の結果である。報告しないことに決めた（「P5・P8 の実装（#4529）」）。報告する場合は、報告値と `SHOW`・`pg_is_in_recovery()` の値が一致することもテストする
  - 問い合わせの経路の条件: `SHOW transaction_read_only` は接続直後（トランザクションの外）に 1 行・text の `on`／`off` を返す。`SELECT pg_catalog.pg_is_in_recovery()` は 1 行・`t`／`f` を返す（修飾名のため P1 にも依存する）。失敗・行数違いは libpq がその接続先を拒否するため、P5・P8 の未実装は `any` 以外の接続をすべて拒否する方向（fail-closed）に倒れる
  - レプリカの読み取り専用: PostgreSQL 17 はホットスタンバイでトランザクションの読み取り専用（`transaction_read_only`）を強制し、`default_transaction_read_only` は設定どおりに保つ（`xact.c` の `StartTransaction`。`REL_17_STABLE` を 2026-12-12 に確認）。固定コミット `df9e6d7c` は `REL_17_STABLE` の系譜にある
  - 読み取り専用のプライマリの作り方: PostgreSQL 17 側はサーバー設定・DB やロールの既定・起動パラメータで `default_transaction_read_only=on` にする。本サーバー側の手段は #4529 では設けていない（未決。この行は本サーバー側が未検証で、扱いはオーナーの確認が要る。受け皿は #3562）。条件は、接続の最初の問い合わせより前に有効であること（libpq はクライアントの `SET` より前に判定する）
  - 対象外の値: `prefer-standby` は `standby` と同じ判定を 2 巡で使い、`any` は判定しない。この表の対象外とする
  - テナント境界: 2 つの状態はサーバーとセッションの状態でテナントに依存しない。他テナントの存在・状態を映さず、RLS 相当の境界を緩める記述は加えない
- 共通の検証: 3 テナント A・B・C で、オラクル比較を 2 つに分けて固定する。
  - テナント固有の操作: B と C が自テナントのオブジェクト（SCHEMA 配下・UDF・ロール・トリガ・ポリシー・一時表）の作成・削除・
    改名・ロールバックを繰り返す場合と何もしない場合とで、A が引くすべての提供カタログの出力（行・件数・OID・並び・エラーの
    SQLSTATE と文言）が一致する
  - 共有の `public` の DDL: `public` の定義は全テナントに見えるため（D1）、比較は同じ `public` の定義の集合が見える
    スナップショット同士で行う。B と C が `public` のオブジェクトを作って消す・ロールバックする履歴を挟んだ場合と挟まない場合
    とで、終わりの `public` の定義の集合が同じなら A の出力が一致する（O1）。払い出し方式によって新しい `public` の OID が
    履歴に依存しうる方式を採るときの比較の方法（値の置き換え・分布と失敗率の検定の定義）は U1 の「実装記録（#4384）」に従う。現状は方式が無く、完全一致で比べる

## 6. OWASP Top 10 の観点

| 観点 | 本書での対応 |
| ---- | ------------ |
| アクセス制御の不備 | 可視集合を名前解決と同じ規則で導き、テナント先頭のキーの範囲だけを引く（D1）。ロール権限による絞り込みは可視集合の後段に置く（細部は #3562 の U7） |
| インジェクション | カタログの行は内部の値から組み立て、SQL 文字列を連結して別の問い合わせを作らない。`pg_get_*def` の出力は既存の正規化済み定義から作り、D1 の定義を返す経路の契約に従う |
| 不安全な設計 | OID 等が欠けて行を組み立てられないときは返さない。永続定義からの参照は拒否（D2）。読み取りで書き込まない（D4 R6） |
| 情報漏えい | 他テナントの行を映す件数は固定値、統計・サイズ系は提供しない（D3）。OID の値・空きは他テナントの操作で変えない（D4 の R1） |
| DoS | 結果の行数は既存の上限、走査は可視集合の大きさ、台帳はスコープごとの上限に収まる |
| 脆弱な依存 | 依存を追加しない |

## 7. 決定（オーナー、2026-11-21）

本書の初版で未決事項として挙げた O1〜O10 は、オーナーが 2026-11-21 に決定した（いずれも本書の提案どおり）。その後の範囲の
絞り込み（#3342 のコメント）で、確定範囲の外の O2・O5・O10 は本書では確定せず #3562 で決める（決定の内容は #3562 に移した）。

| ID | 事項 | 決定 |
| -- | ---- | ---- |
| O1 | 共有の `public` のオブジェクトの OID の払い出し方（D4。共有カウンタのままでは、他テナントの `public` の DDL の有無・回数・従属物の数が欠番と進み幅から観測できる） | 既定で塞ぐ。払い出し方式（案 a: テナントのカウンタで払い出す、案 d: 作成時に乱数で引く）を I1 で比較して決める。案 c（共有のカウンタのまま許容）は `public` の DDL をサーバー管理経路に限る場合だけ。比較と採否は #3562 の U1〜U3（2026-12-13 の U1 の決定で K1〜K5 と採れる案が無い構成の扱いを確定。D4） |
| O2 | ENUM・VECTOR 系の列の型を、現状の公告（`text`）に合わせるか、WIRE-13 を変えるか | 本書では確定しない。#3562 の U7 で決める |
| O3 | `server_version=14.0` の公告を維持するか、17 系へ上げるか | 本書の範囲では維持し、層 B は公告する版数で確かめる。17 系への変更は全クライアントに影響するため別 Issue |
| O4 | サイズ系関数を提供しない（psql の `\dt+`・`\l+` が動かない）ままでよいか | 当面は提供しない。テナントの行だけを数える測り方を設計できたら再検討する |
| O5 | `pg_database` の 1 行の `datname` | 本書では確定しない。#3562 の U7 で決める |
| O6 | 共有の定義の仮想所有者（自テナントの所有者行が無い `public` のオブジェクトの `relowner`）の OID と名前 | 組み込みの範囲の固定 OID と固定の予約名の NOLOGIN ロールを全テナントで同じに出す。その名前での作成は他テナントの状態に依らない固定の応答で拒否する |
| O7 | 実装 Issue の分け方と、P 群（カタログ外の前提）を本ツリーに含めるか | §5 の表（I1〜I6・P1〜P8。決定の後の PR レビューで P9・P10 を加えた）のとおり。P 群は段 1 の前に置く。起票の時期はオーナーが判断する（起票済みのツリー #3343 との対応付けは #3562 の U8）（「P 群は段 1 の前に置く」は 2026-12-13 に U9 で §5 の前提の列まで緩めた。下の注記。U8 の決定は §5） |
| O8 | 書き込みの文の元としてカタログを使うこと（CTAS・`INSERT ... SELECT`・`COPY (SELECT ...) TO`、`UPDATE`・`DELETE`・`MERGE` の読み側）を許すか | 初期はすべて `0A000`（D2）。需要が出たら、書き込み先が自テナントの行に限られ、カタログの内容で書き込みの成否が他テナントに依らないことを確かめてから文ごとに解禁する |
| O9 | 層 B の対象に Npgsql・pgjdbc・Rails・Django・Prisma・SQLAlchemy を加えるか | 段ごとに必要なものだけ opt-in で加える。既存の 3 クライアントの基盤（[three-client-e2e-harness.md](three-client-e2e-harness.md)）を広げる |
| O10 | 既存 DB にカタログと同名の利用者の表がある場合の扱い | 本書では確定しない。#3562 の U5 で決める（U5 で決定。D3） |

O7 の「P 群は段 1 の前に置く」は、2026-12-13 の U9 の決定で §5 の前提の列まで緩めた（オーナーの承認の記録は [#3562 のコメント](https://github.com/Fandhe-AI/fandhe-db/issues/3562#issuecomment-7676299204)。判断材料は [こちら](https://github.com/Fandhe-AI/fandhe-db/issues/3562#issuecomment-7676062855)）。前後関係は §5 の「P 群と段の前後関係」に書く。O7 の元の文言は履歴として残す。

## 8. 対象外

- コードの変更（本 Issue は設計記録のみ）
- spec の TABLE-51 への追記（spec リポで扱う）
- `pg_stat_*` 等の統計・サイズ系（D3）、`COMMENT ON`、継承・パーティション・拡張・publication の実体
- NoSQL（HTTP）表層へのカタログの追加
- §9 の未決事項（#3562 で扱う）

## 9. 未決と決定済みの事項

なお #3562 の U1・U3・U4・U5・U8・U9 は 2026-12-13 にオーナーが決定した（[判断材料](https://github.com/Fandhe-AI/fandhe-db/issues/3562#issuecomment-7676062855)・[採用](https://github.com/Fandhe-AI/fandhe-db/issues/3562#issuecomment-7676299204)）。U6 と、U7 のうち型 OID の整合は 2026-12-22 にオーナーが決定した（下の「決定済み（2026-12-22）」）。U2・U7 の残り・U10 は未決で、推奨を既定とし着手時に確認する。
比較・決定の検討材料（本書の以前の版の D4 の払い出し方式の案・退けた代替案、D5〜D10、O2・O5・O10 の内容）は [#3562 のコメント](https://github.com/Fandhe-AI/fandhe-db/issues/3562#issuecomment-7068360472) にある。
未決の間は既定の拒否（O1・D2）のままにする。決めたら本書に決定を追記するか、実装 Issue の受け入れ条件に移す。

### 未決

| ID | 未決事項 |
| -- | -------- |
| U2 | 案 d の、共有の台帳の履歴（生存行・墓標の蓄積量）による応答時間の差。時間差を制限する条件を採用条件に入れるか、満たせない構成で案 d をどう扱うかを #3562 で決める |
| U7（残り） | 列挙・逆引きのコスト、ENUM・VECTOR 系の列の型、`information_schema` の domain 型（`sql_identifier`・`character_data`・`yes_or_no`）の型 OID の扱い、件数の固定値、ロール権限による絞り込み、`pg_database.datname` と `current_database()` の値 |
| U10 | [schema-tenant-namespace.md](schema-tenant-namespace.md) の D9 と D4 の手順 3 を本書へのポインタに改める（本書の承認後）。spec 側の追記は spec リポで扱う |

### 決定済み（2026-12-13、#3562 のオーナー判断）

| ID | 決定の要旨 | 記録先 |
| -- | ---------- | ------ |
| U1 | 比較の基準 K1〜K5 を確定。採れる案が無い構成ではカタログを有効にせず、起動時に警告する。案 a・d はどちらも採らず現状は採れる方式が無い（#4384。自動運転下の判断で、オーナーの確認待ち）。U2 は推奨 (i) を既定として適用 | D4 |
| U3 | 復元・昇格をした DB は、運用者が新しい下限を与えるまで OID を払い出す DDL を拒否する（案 (iii)） | D4 |
| U4 | 案 B（テナント先頭のキーの台帳・非トランザクションの払い出し）。先取りの媒体と幅は #4375 で決める | D4 |
| U5 | 案 (ii)（カタログ名を予約し、暗黙の `pg_catalog` で打ち切り、未提供は `0A000`） | D3・§5 の I2 |
| U8 | 案 Y（#3343 を残し、#3344 を I1 と OID 別名の型の親にする） | §5 |
| U9 | 案 (i)（O7 の「段 1 の前」を前提の列まで緩める） | §5・§7 の O7 |

### 決定済み（2026-12-22、#4386 のオーナー判断）

| ID | 決定の要旨 | 記録先 |
| -- | ---------- | ------ |
| U6 | PostgreSQL 17 に合わせ、名前の解決は自テナントの可視集合に閉じる。binary 形式は初期は `0A000` | [cast-conversion-rules.md](cast-conversion-rules.md)「Issue #4386 で確定した差分」 |
| U7 のうち型 OID の整合 | 組み込み型の情報源を 1 つにし、`WireType` との一致を単体テストで固定する。ENUM・VECTOR 系の列の型と、`information_schema` の domain 型の型 OID は含まない（未決のまま） | [wire-type-oid-mapping.md](wire-type-oid-mapping.md)「Issue #4386 追記」 |
| #4386 の前提 | `regtype`・`regproc`・`regnamespace` の入出力は、I2 と P1 の成立を待たずに提供する。カタログの relation の参照は I2 まで既定の拒否（`0A000`）のままで、テナント境界は緩めない。D2 のうち別名の型に関わる制約は I2 を待たず #4386 で満たす（永続して保存される式・本文と、書き込みを含む文での入出力は `0A000`。可視集合と解決の結果を保存せず、準備済み文は実行のたびに解決し直す）。#4387・#4388 の前提は変えない | D2・§5 |

**実装記録（#4386）**:

- 組み込みの固定行は PG17 実測で生成した（`information_schema` は 13283）。解決の読み取り元は文と同じ（明示 Tx の書き込み Tx または新しい読み取り Tx）。
- 共有の `public` のオブジェクトは OID を持たないため `0A000`。
- 追記: 利用者の SCHEMA 自身の OID は #4552 で割り当てた（D4 の「実装記録（#4552）」）。`regnamespace` の入出力は #4553 で実装した。台帳は USAGE を通った自テナントの SCHEMA だけを同じ読み取り元・同じテナントのスコープで点引きし（全体の逆引きはしない）、行の無い SCHEMA の名前は `0A000` にする。内部 ID は鍵の中だけで使う。
- Tx 内で未コミットの ENUM は、解決の読み取り元が書き込み Tx（`TxnReadSource::Writer`）のため、同一 Tx 内では見える。
- 共有の `public` の ENUM は列挙せず、必要な名前だけを点引きする。件数の上限は自テナント分にだけかける（D1）。
- D2 の実装: ルーチンの本体・`DO`・トリガの `WHEN`・CTAS の実行中は解決を無効にする（`RegBlock`）。関数と `WHEN` は定義時にも本体の字句で拒否する（`EXECUTE` の文字列と `DO` は実行時だけ）。
