# VIEW 本文・部分索引・CHECK 本体での行値の比較（Issue #4365。SQL-9 のポインタ。親 #3534）

- 依存の追加・更新・`unsafe`・CI 構成の変更なし。spec は ID・パスのポインタだけで参照する。

## 1. 範囲と規則

- 対象: VIEW 本文（`CREATE VIEW`・`CREATE MATERIALIZED VIEW`・保存本文の再検証）・部分索引の述語（UNIQUE を含む）・CHECK 本体（`CREATE TABLE` の列・表制約、`ALTER TABLE ... ADD CONSTRAINT`）。
- 受理する形: `=`・`<>`・`!=`・`<`・`<=`・`>`・`>=` と、そこから脱糖される行値の `[NOT] IN`。構文の範囲は平文の `WHERE` と同じ。
- 規則: 定義の文脈は、手で展開した形（`a < 3 OR (a = 3 AND b < 5)` 等）が受理される位置でだけ行値の比較を受理し、結果も展開形と一致させる。
  - 成分の式には、その文脈の式の葉と同じ検査を成分ごとにかける（VIEW 本文は組み込み関数だけ、部分索引は決定性・UDF・サブクエリ等、CHECK は禁止要素）。
  - 評価は束縛段の既存の展開（`sql::row_compare`）を通る。第 2 の評価器は作らない。
- POLICY は #4366 で受理（本書「POLICY（#4366）」節）。対象外: CTE／派生表本文・評価後射影形ビューへの外側 `WHERE`・`ON CONFLICT ... WHERE`・トリガ `WHEN`（いずれも現状の SQLSTATE を変えない）。

## 2. 実装の要点

| 箇所 | 内容 |
| ---- | ---- |
| `allowlist` の `row_paren_close`・`postfix_follows_group` | CHECK 本体でも行値の括弧と行値の `[NOT] IN` を認識する（式左辺の `IN` は CHECK で従来どおり拒否） |
| `check_view_body_pred_leaf`・`check_body_pred` | 成分ごとに `first_non_builtin_call` を検査（評価後射影形の `Reject` 位置は展開形の式述語と同じ拒否） |
| `render_row_compare`（`check_constraint`） | VIEW・CHECK・部分索引が共有する唯一の描画器。`!=` は `<>` へ正規化 |
| `normalize_session_local_predicates`・`map_expression_leaves` | 成分ごとに TIMESTAMPTZ リテラルの畳み込みを適用（往復ガードの一致） |
| `referenced_column_names` | 成分の列を CHECK の依存列に含める（整数比較は式フィルタで他の情報源に入らず、取りこぼすと DROP COLUMN／ALTER TYPE が制約を黙って壊すため） |
| `bind_index_predicate` | `row_compare::lower_all` で展開した木に対し型依存の決定性（`42P17`）を再判定（素通りさせない） |

## 3. PG17 照合

- 手順: `scripts/pg17_compare.sh scripts/pg17_compare/row_compare_definitions`（`PG17_IMAGE=postgres:17`。PostgreSQL 17.12 で実測）。シナリオは `view.scn`・`index_check.scn`。
- 一致した形（VIEW・matview・`WITH CHECK OPTION` の `44000`・集計・LIMIT・部分索引・部分 UNIQUE の `23505`・CHECK の `23514`・`ADD CONSTRAINT` の既存行違反・成分数不一致の `42601`・NULL 成分の受理）: 結果行・コマンドタグ・SQLSTATE が PG17 と同じ。
- 差が残る形（PG17 は受理、本実装は拒否。平文の `WHERE` と同じ既存の扱いで、受け皿は #3534）:
  - `ROW(a, b) < ROW(3, 5)` 形: `42601`。
  - 行とサブクエリの比較 `(a, b) < (SELECT 3, 5)`: VIEW 本文は `0A000`。
- 本 Issue が新たに作った拒否はない（PG17 も拒否する形を新たに受理しない）。

## 4. 保存形

- 保存テキストは `(a, b) < (3, 5)`。PG の `pg_get_viewdef` は `ROW(a, b) < ROW(3, 5)` と描くが、本実装は保存時の往復ガード（描画 → 再解析 → 元 AST と一致）で意味の化けを拒否するため、PG の描画形に合わせない。

## 5. テナント境界

- ビューの定義はテナント・`PolicyContext` を保持しない。畳み込み後は参照者自身の文脈で評価される。
- 非公開列の filter oracle 対策（`check_predicate_columns_within`）は行値の全成分に効く。
- 拒否文言は固定で、値・列名・テナントを含めない。
- 結合テスト `sql_t40_up/sql4365_row_compare_definitions.rs` が 3 テナント（alice・bob・carol）で、結果の id・エラー文言に他テナントが現れないことを固定する。

## 6. テスト

- 結合: `sql_t40_up/sql4365_row_compare_definitions.rs`（展開形パリティ・matview・評価後射影形・`WITH CHECK OPTION`・部分索引・CHECK・DDL の追随・成分の検査・往復・副作用なし）。`sql_named/sql_where_row_compare.rs`・`sql_where_row_in.rs` の POLICY の定義は #4366 で受理へ更新した。
- 単体: `sql::row_compare`（`lower_all`）・`sql::check_constraint`（描画の往復）。
- 部分索引のプランナ選択（EXPLAIN）は束縛済みの表現で動くため本 Issue では変更しない。

## 7. POLICY（#4366）

- 受理: `CREATE／ALTER POLICY` の `USING`・`WITH CHECK` で行値の比較（`= <> != < <= > >=`・行値の `[NOT] IN`）。`policy_expr::bind_policy_expr` の明示ゲートを外しただけで、束縛段の展開・`render_row_compare`・往復ガード（`parse_index_predicate_text`）を既存部品のまま通る。読み取り（`row_policy`）と書き込みの検査（`policy_eval`）も同じ束縛を使う。
- 保存形: `(a, b) < (3, 5)`（`!=` は `<>`）。`ALTER POLICY` で指定しない側は保存テキストから再束縛する。
- 検査: 予約列（`tenant_id`・`visibility`）を成分に置くと展開形と同じ `42601`、`visible()` を成分に置くと関数未解決の `42883`（スカラー形の `visible()` は `42601`）で、いずれも fail-closed で拒否する。成分にだけ現れる列も `referenced_columns` に入り、DROP／RENAME／ALTER TYPE の依存ガードが効く。
- PG17 照合: `PG17_IMAGE=postgres:17 scripts/pg17_compare.sh scripts/pg17_compare/row_compare_definitions/policy.scn`（PostgreSQL 17.12）。全演算子・`IN`／`NOT IN`・算術成分・PERMISSIVE の OR・RESTRICTIVE の AND・既定拒否・`FOR INSERT／UPDATE／DELETE／ALL` と `ALTER POLICY`・成分数不一致・未知列の拒否まで、結果行・タグ・SQLSTATE が一致した。PG 側は `SET ROLE r`（非 superuser）の区間で SELECT・DML を流し、DDL は元のロールで流す。
- 差が残る形は §3 と同じ（`ROW(...)` 形・行とサブクエリの比較。受け皿 #3534）。POLICY 固有の差はない。
- テナント境界: ポリシーは常にテナント境界の内側で AND され狭めるだけ。他テナントの行では評価されず（0 除算カナリアで固定）、自分の行で評価が失敗すれば行を返さず何も書かない。拒否された DDL は定義を残さない。
- テスト: `table_rls/rls13_policy_row_compare.rs`（展開形パリティ・3 テナント・往復・列依存・拒否の副作用なし・上限）、単体 `sql::policy_expr`。
