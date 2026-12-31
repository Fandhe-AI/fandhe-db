# 行セキュリティポリシーとテナント境界の合成設計

- ステータス: Proposed（設計記録。後続 sub-issue の実装で Accepted 化する）
- 対応 Issue: #2273（親 #2272・Phase 6）。後続の実装は #2274〜#2281
- ビヘイビア ID ポインタ: RLS-13・RLS-12・RLS-1〜4・RLS-6〜10（`docs/spec/04-behavior/rls.md`）、
  ERR-4（`docs/spec/04-behavior/error-format.md`）、TASK-331（`docs/spec/05-tasks.md`）。
  契約本文は spec を正とし、本書へは転記しない
- 構成方針: 本書は公開 Issue #2272 の記述・PostgreSQL 17 の公開ドキュメントの挙動・本書独自の実装上の決定だけで構成する。
  spec が定める細目はポインタ表記に留め、独自の決定は「本書で確定」と明記する
- 関連コード: `crates/engine/src/policy.rs`（`PolicyContext`）・`crates/engine/src/rls.rs`
  （`ImplicitRlsHook`・`PrefilterIndex`・`SearchTimeFilter`・`RlsSafetyNet`）・`crates/engine/src/tenant.rs`
  （`insert_row`／`update_row`／`delete_row`・`upsert_typed_rows_impl`・`ConflictTargetNotVisible`）・
  `crates/engine/src/sql/{exec,scan,aggregate,pk_point,scalar_index,hnsw_cache,hnsw_hybrid,upsert_where,copy,explain,view_insert}.rs`・
  `crates/wire-server/src/http/query/{gate,op,scan,search,aggregate,insert,update,delete}.rs`
- 関連 doc: [rls-generalized-read-paths.md](rls-generalized-read-paths.md)・
  [row-level-isolation-comparison.md](row-level-isolation-comparison.md)（他 DB 横断の比較）・
  [privilege-check-paths.md](privilege-check-paths.md)・
  [hnsw-rls-cardinality-switch.md](hnsw-rls-cardinality-switch.md)・
  [hnsw-hybrid-iterative-scan.md](hnsw-hybrid-iterative-scan.md)・
  [scalar-index-mask-search.md](scalar-index-mask-search.md)・
  [visible-bitmap-cache.md](visible-bitmap-cache.md)・[sql-upsert.md](sql-upsert.md)・
  [wire-copy-protocol.md](wire-copy-protocol.md)・
  [explain-search-engine-exposure.md](explain-search-engine-exposure.md)。
  固定テナント方式の方針は [fixed-tenant-boundary.md](fixed-tenant-boundary.md)。ロール・権限モデルの ADR は PR #2828（#1960。未マージのため番号で参照）

## 背景・目的・範囲

親 #2272 は、利用者が定義する行セキュリティポリシー（`CREATE／ALTER／DROP POLICY`、
`ENABLE／DISABLE／FORCE／NO FORCE ROW LEVEL SECURITY`、`PERMISSIVE`／`RESTRICTIVE`、`FOR`・`TO`・`USING`・`WITH CHECK`、
`BYPASSRLS`、`row_security`）を PostgreSQL 17 と同等に受け付けるツリーである。
現状は `CREATE POLICY` 等が未対応文として拒否され、行の制御は fandhe のテナント境界だけが担う。

後続 sub-issue が経路ごとに実装する前に、「テナント境界の内側で AND 合成し、狭めることしかできない」という
親の不変条件を、差し込み位置・キャッシュ・索引走査・評価順まで具体化して判断のぶれと漏えい経路の見落としを防ぐ。
本書は設計記録のみでコードを変えない。ポリシーのカタログ形（#2274）・個別 SQLSTATE の細目・試験網羅（#2281）は
担当 sub-issue へ委ねる。

## 論点 1: 評価順と差し込み位置

### 評価順（本書で確定）

テナント境界は 2 段に現れる。#2828 の「名前解決 → 権限ゲート → RLS 暗黙適用」と親の「テナント境界 → 権限検査 → ポリシー」を
次の順で統合する。

1. カタログ段のテナント境界: 名前解決は自テナントのカタログだけを対象にする。他テナントのポリシーは解決対象にならない
2. 権限検査: ロール・GRANT の共通ゲート（未実装の間は現行の `require_ddl_permission` 等）
3. 行段のテナント境界: `ImplicitRlsHook`／`PolicyContext::is_visible`。常に適用され、解除できない
4. 利用者ポリシー: 3 の内側で AND 合成する
5. 呼び出し元の `WHERE`・投影・ランキング

### PG 17 との対比

| 観点 | PG 17 | fandhe の合成規則 | 担当 |
| ---- | ----- | ----------------- | ---- |
| 行の可視性の基準 | ポリシーのみ（テナントの概念なし） | テナント境界が常に先。ポリシーは内側で AND され狭めるだけ | #2276・#2277 |
| 権限検査との順序 | 表権限を先に確認し、通った文にポリシーを適用 | 同じ。名前解決（自テナント）→ 権限 → 行段 | #2278 |
| 適用の起点 | 表に RLS が有効なとき文種ごとにポリシーを選ぶ | 同じ。ただし有効化状態とポリシーはテナントごとに独立 | #2274・#2275 |
| 実行器の数 | 単一 | SQL・NoSQL・COPY は同じ実行器・束縛済み計画へ到達し、第 2 の判定系を作らない | #2280 |

### 差し込み位置インベントリ

`rls-generalized-read-paths.md` の R1〜R6 を土台とする。symbol は実装時に origin/main と再照合する。

| 区分 | 経路（実装の位置） | ポリシーの適用 | 担当 |
| ---- | ------------------ | -------------- | ---- |
| 読み取り | 任意形状 SELECT（`sql/exec.rs`）・広域取得（`sql/scan.rs`）・PK 点取得（`sql/pk_point.rs`） | SELECT の USING | #2276 |
| 読み取り | 集計（`sql/aggregate.rs`。`VisibleBitmapCache` の高速経路を含む） | 適用表では高速経路の結果をそのまま返さない（論点 5） | #2276・#2279 |
| 読み取り | 結合・部分クエリ・CTE・ビュー・カーソル | 参照する表ごとにその表のポリシーを適用 | #2276 |
| 読み取り | `EXPLAIN`（`sql/explain.rs`） | 除外前の件数・候補数を露出しない | #2276・#2279 |
| 書き込み | `INSERT`（`tenant::insert_row*`） | WITH CHECK。`RETURNING` があれば新行に SELECT の USING | #2277 |
| 書き込み | `UPDATE`／`DELETE`（`tenant::update_row`／`delete_row`。`UPDATE … FROM`・`DELETE … USING`・データ変更 CTE・分割実行 DML を含む） | 対象行の選択に USING、更新後の行に WITH CHECK | #2276・#2277 |
| 書き込み | `INSERT … SELECT`・ビュー経由（`sql/view_insert.rs`）・トリガ経由の書き込み | 最終的に書く表のポリシーを適用 | #2277 |
| 書き込み | `ON CONFLICT`（`sql/upsert_where.rs`・`tenant::upsert_typed_rows_impl`） | 後述「経路別の書き込み規則」 | #2277 |
| COPY | `COPY … FROM`（`commit_copy_in`）／`COPY … TO`（`run_scan_plan`） | FROM は INSERT と同じ WITH CHECK、TO は SELECT と同じ USING | #2280 |
| 検索 | kNN 厳密走査（`PrefilterIndex`・`SearchTimeFilter`） | 論点 5 のマスク合成 | #2279 |
| 検索 | HNSW（`sql/hnsw_cache.rs`）・ハイブリッド（`sql/hnsw_hybrid.rs`）・二次索引（`sql/scalar_index.rs`）・`RlsSafetyNet` | 論点 5 のマスク合成 | #2279 |
| NoSQL | `http/query/{scan,search,aggregate,insert,update,delete}.rs`（`upsert` は SQL と同じ束縛・実行器を通る。Issue #2087） | SQL と同じ実行器へ束縛済み計画で渡す既存設計を維持（経路の対応は「NoSQL・COPY への適用（#2280）」節） | #2280 |

## 論点 2: PERMISSIVE・RESTRICTIVE・既定拒否

| 観点 | PG 17 | fandhe の合成規則 | 担当 |
| ---- | ----- | ----------------- | ---- |
| 適用ポリシーの選択 | 文種（`FOR`）と現在のロール（`TO`）で選ぶ | 同じ | #2276・#2278 |
| 合成 | PERMISSIVE は OR、RESTRICTIVE は AND | `テナント境界 AND (PERMISSIVE_1 OR … OR PERMISSIVE_n) AND RESTRICTIVE_1 AND …` | #2276 |
| 既定拒否 | 有効化済みで適用される PERMISSIVE が無ければ全行拒否 | 同じ。読み取り・`UPDATE`・`DELETE` は 0 行、`INSERT` は `42501`（親 #2272 の非対称をそのまま記録） | #2276・#2277 |
| NULL の扱い | 式が NULL なら偽扱い | 同じ | #2276 |
| 有効化・定義の範囲 | クラスタ内の表ごと | テナントごとに独立。共有カタログの表でも A の定義は B に作用しない | #2274・#2275 |

## 論点 3: BYPASSRLS・所有者・FORCE・row_security が外す範囲

いずれも外れるのは利用者ポリシーだけで、テナント境界は外れない（親 #2272 の不変条件）。

| 条件 | PG 17 | fandhe（外れるもの） | 担当 |
| ---- | ----- | -------------------- | ---- |
| `BYPASSRLS` ロール | ポリシーを適用しない | 利用者ポリシーのみ。テナント境界は適用 | #2278 |
| 所有者（`FORCE` なし） | ポリシーを適用しない | 利用者ポリシーのみ | #2278 |
| `FORCE ROW LEVEL SECURITY` | 所有者にもポリシーを適用 | 所有者にも利用者ポリシーを適用 | #2275 |
| `NO FORCE` | 所有者除外を戻す | 同じ | #2275 |
| `DISABLE` | ポリシーが残っていても適用しない | 利用者ポリシーのみ停止 | #2275 |
| `row_security = off` | 適用されるはずの文をエラーで拒否（黙って素通りにしない） | 同じく `42501` で拒否。利用者ポリシーの素通りにも使えない | #2278 |

- `BYPASSRLS` の指定・変更の規則と初期ロールの保持は親 #2272 のとおり（RLS-12・RLS-13 はポインタ）。`SUPERUSER` 相当は作らない
- 現在ロール・所有者・`row_security` の判定材料は `SessionState` 側（#2828 D4）から取り、`PolicyContext` には入れない（論点 5 の判断 A）

## 論点 4: 評価コンテキストと存在秘匿

| 観点 | PG 17 | fandhe の合成規則 | 担当 |
| ---- | ----- | ----------------- | ---- |
| `current_user` | 現在のロール（`SET ROLE` 後はその値） | 同じ。値は認証済み `SessionState` から取る | #2278 |
| 式内の部分クエリ・関数 | 呼び出し元の権限で評価。参照先表にもその表のポリシーを適用 | 呼び出し元のテナント境界内で評価。`SECURITY DEFINER` でもテナントは切り替わらない（現状は `SECURITY DEFINER` 自体を拒否） | #2276 |
| 評価の順序 | security barrier と leakproof により、ポリシー述語を呼び出し元の述語より先に評価 | 本書で確定: テナント境界・ポリシー述語を、エラーを起こしうる呼び出し元の式（CAST・UDF 等）より先に評価する。索引による候補削減は先行してよいが、最終判定はポリシー通過後 | #2276 |
| ポリシーの再帰 | 検出してエラー | 同じく検出して拒否し、評価深さに上限を置く（DoS 対策。#2276 で「入れ子なし（深さ 1）」と確定） | #2276 |
| 除外行の見え方 | 存在しない行と同じ | 同じ。0 行・0 件・`RETURNING` に出ない・`UPDATE … SET` の参照に出ない | #2276・#2277 |
| `WITH CHECK` 違反 | `42501` | `42501`。文言は表・ポリシー名のみで行の値を含めない | #2277 |
| 一意性・参照整合性・`ON CONFLICT` 判定 | テナント（PG ではクラスタ）内の全行で判定。ポリシーで隠れた行の存在が推知されうる | テナント内の全行で判定（同じ）。他テナントの行は従来どおり判定に含めない | #2277 |
| `EXPLAIN`・統計 | 実行計画に推定件数が出る | 除外前の件数・候補数を露出しない（`explain-search-engine-exposure.md` の非露出方針に合わせる） | #2279 |

## 論点 5: 索引走査との合成

| 観点 | PG 17 | fandhe の合成規則 | 担当 |
| ---- | ----- | ----------------- | ---- |
| ポリシー述語の位置 | 述語を表の制約としてプランに組み込む。索引走査は述語で絞られる | 索引の候補にテナント可視スナップショットとポリシーの 2 段のマスクを掛け、ランキングの前に適用 | #2279 |
| 件数・順位の漏えい | LIMIT は述語通過後の行で数える | 除外行が上位 k の枠を消費しない。件数・順位・スコアから存在を推測できない | #2279 |

### 判断 A（本書で確定）: `PolicyContext` はテナント・可視性だけに保つ

`PrefilterIndex`・`SqlArenaCache`・`VisibleBitmapCache`・`HnswIndexCache` は、`PolicyContext` の等値とテーブル世代を
キャッシュ照合の契約に使っている。ロール・ポリシー版・`row_security` を混ぜるとこの契約が崩れるため、
`PolicyContext` には入れない（#2828 D4 と同じ理由）。

### 判断 B（本書で確定）: 利用者ポリシーは第 2 のマスクとして合成する

既存の id マスク機構（`SearchProvider::search_subset`・HNSW の `Subset`／`NodeMask`・
[scalar-index-mask-search.md](scalar-index-mask-search.md)・
[hnsw-rls-cardinality-switch.md](hnsw-rls-cardinality-switch.md)）を再利用し、ランキング（top-k）より前に適用する。
第 2 の判定系は作らない。

### 判断 C（本書で確定）: マスクは初期実装では問い合わせごとに作る

キャッシュする場合のキーは「ポリシーカタログ世代・有効ロール・`row_security`・除外判定結果」を含め、
式が決定的（部分クエリ・`current_user`・揮発関数を含まない）な場合に限る。キー不一致・判定不能は再計算する（fail-closed）。
キャッシュ化は #2279 以降の任意課題とする。

### 個別規則

- 集計の高速経路（`VisibleBitmapCache` の COUNT 等）・スカラー索引集計・PK 点取得は、ポリシー適用表では
  高速経路の結果をそのまま返さず、ポリシーマスク後の値を返す。適用表かの判定は束縛時に行う
- ハイブリッド検索の密側の再取得ループと HNSW の縮退判定は、ポリシーマスク後の候補数で行う。
  除外行数が縮退・ラウンド数に現れないようにし、これらは従来どおり非露出とする
- ハイブリッド検索の疎側（`SparseIndex`）は、候補へのマスクだけでは存在秘匿を保証できない。
  `SparseIndex` は可視集合から文書数・df・平均文書長を算出するため、`PolicyContext` を変えずに候補へ
  第 2 マスクを掛けると、ポリシーで隠れた文書が BM25 統計に残り、可視文書のスコア・順位が変わる。
  そこで（#2279 では `SparseIndex::search_within` を新設せず、疎コーパスの蓄積自体をポリシー適用後に限る形で実現した。
  「検索・索引走査への適用」節参照。以下は当初の設計意図）候補だけでなく BM25 統計
  （文書数・df・平均文書長）もテナント可視集合とポリシーマスクの積集合から算出する。
  統計は top-k の前に確定させ、除外行がスコア・順位に影響しない（スコアから存在を推測できない）ことを保つ。
  積集合を作れない・判定不能な場合は疎側の結果を返さず拒否する（fail-closed）
- `RlsSafetyNet` は第 2 層の防御としてテナント境界の再判定を維持する。ポリシーの再判定は #2279 で足さないと確定した
  （「検索・索引走査への適用」節。`is_visible` の単一照合パスは変えない）

## 経路別の書き込み規則

| 文 | PG 17 | fandhe |
| -- | ----- | ------ |
| `UPDATE` | 対象行の選択に USING（`WHERE`／`RETURNING` が列を読めば SELECT のポリシーも）、更新後の行に WITH CHECK（無ければ USING） | 同じ。テナント境界の判定が先 |
| `DELETE` | DELETE の USING（と必要なら SELECT のポリシー） | 同じ |
| `INSERT` | WITH CHECK。`RETURNING` があれば新行に SELECT のポリシー | 同じ |
| `ON CONFLICT DO UPDATE` | 既存行が UPDATE の USING（と SELECT のポリシー）を満たさなければエラー。更新後の行は WITH CHECK | 2 層を区別する。テナント境界外・不可視の衝突は現行の `ConflictTargetNotVisible`（`42501`・存在情報を出さない既存契約）を維持し、テナント内でポリシーにより隠れた衝突行は PG 17 の挙動に揃える。判定順はテナント境界 → ポリシー |
| BEFORE トリガとの順序 | BEFORE トリガ後の行に WITH CHECK | 同じ |
| 失敗時の原子性 | 文全体が失敗し何も書かない | 同じ。ただし利用者が明示する非原子の分割実行 DML（`PARTITIONED`）はチャンク単位で、違反したチャンクは何も書かずにジョブを止め、確定済みのチャンクは残る（`CHECK` 違反と同じ契約。#2277） |

## エラー契約と HTTP 射影

- 新しい `wire_code` は設けない。`42501` は既存の分類で表し、HTTP 射影は `http/status.rs` の既存写像に従う
- NoSQL（HTTP）からのポリシー管理は `http/query/gate.rs`・`op.rs` の `classify_op` 許可リストの外として扱い、
  既存経路どおり `0A000` で拒否する
- `WITH CHECK` 違反は HTTP では 403・`wire_code` `42501`（`code` は既存の補助ラベル `FORBIDDEN_TENANT_MISMATCH`。
  新しいラベルは作らない）になる（#2280）。適用表への `search` + `plan` の辞書構築は SQL の `USING PLAN` と同じ
  経路で拒否され、現状の分類は `XX000`・500（`0A000` への分類替えは未対応。後述）
- DDL の SQLSTATE（`42501`・`42710`・`42704`・`42703`・`42804`）は PG 17 と同じとし、詳細は ERR-4・RLS-13 のポインタに委ねる

## 親 #2272 の合成規則との対応

| 親の箇条（要約） | 本書の節 |
| ---------------- | -------- |
| テナント境界が先で、ポリシーは内側の AND。狭めるだけ | 論点 1（評価順）・論点 2 |
| 初期ロールは `BYPASSRLS`。指定・変更できるのは同一テナントの権限を持つロールだけ | 論点 3 |
| `BYPASSRLS`・所有者除外・`NO FORCE`・`row_security = off` が外すのは利用者ポリシーだけ | 論点 3 |
| 除外行は存在しない扱いで、件数・`RETURNING`・検索順位から漏れない | 論点 4・論点 5 |
| 一意性・参照整合性・`ON CONFLICT` はテナント内の全行で判定。他テナントは含めない | 論点 4・経路別の書き込み規則 |
| `WITH CHECK` 違反は `42501`。エラーは書こうとした行の情報だけ | 論点 4・エラー契約 |
| 式内の部分クエリ・関数も呼び出し元のテナント境界内で評価。`SECURITY DEFINER` でも切り替わらない | 論点 4 |

## 有効化状態（#2275）

`ALTER TABLE ... ENABLE／DISABLE／FORCE／NO FORCE ROW LEVEL SECURITY`（RLS-13 のポインタ）の状態の保存形と判定式。
本 Issue が入れるのは構文・DDL の実行・永続化・ライフサイクル追随・判定 API だけで、行の見え方への適用は #2276 以降。

- **保存形**: redb 表 `table_row_security`。キーは `(表キー, tenant_id)`、値は `[版, flags]` の 2 バイト（bit0 = enabled、
  bit1 = forced、他は 0 必須）。最初の書き込みまで表を作らず、両ビットとも false なら行を消す（行が無い＝既定）。
  decode は長さ・版・予約ビットを検証し、不正は固定文言の `CorruptSchema`（`XX000`）で断片を出さない
- **2 ビットの独立**: PG の `relrowsecurity`・`relforcerowsecurity` と同じ。各アクションは自分のビットだけを変える
  （`ENABLE`／`DISABLE` は enabled、`FORCE`／`NO FORCE` は forced）。FORCE だけで ENABLE していなければ誰にも適用しない
- **判定式**: `RowSecurityState::user_policies_apply(is_owner) = enabled && (!is_owner || forced)`。`BYPASSRLS`・
  `row_security` は #2278 が前段に足す。`is_owner` は引数で受け、所有者の根拠は #2278 が決める
- **テナント独立**: 状態はテナントごと。全 API が `tenant_id` を必須に取り、範囲走査でも突き合わせる。
  テナント境界（`PolicyContext`・`ImplicitRlsHook`）には触れない（判断 A）
- **再指定**: 状態が変わらない再指定は成功の no-op（カタログも表の世代も変えない）。変わったときは世代を進める
- **ライフサイクル**: `DROP TABLE`（`DROP SCHEMA ... CASCADE` 経由を含む）で全テナント分を削除し、`RENAME TO` で
  新しい表キーへ移す。`SET SCHEMA` は表キーが変わらないので追随不要
- **所有者の代替**: DDL を実行できる主体は #2274 と同じく DDL 実行権限ゲート（カタログ照会より前）で判定する。
  権限の無い主体には対象の有無を問わず `42501`
- **PG との差**: (1) `ENABLE ..., FORCE ...` のように RLS アクションを含む複数アクションの `ALTER TABLE` は `0A000`
  （PG は受理）。(2) 明示トランザクション内の DDL は既存どおり `0A000`。(3) 一時表が同名の永続表を隠しているとき、
  永続表の状態を黙って変えず `0A000`（一時表の行セキュリティは未対応）。(4) NoSQL の `alter_table` op は閉じた
  JSON スキーマで本 DDL に到達しない（#2280）
- **暫定状態**: #2276 で行の見え方へ適用された（下の「USING の適用（#2276）」節）。所有者の扱いは #2278 が入るまで暫定で、
  常に「所有者ではない」として適用する（ENABLE 済みならすべてのセッションにポリシーが適用され、FORCE の有無で結果は
  変わらない）。行の見え方の PG 17 照合（4 状態 x 所有者/非所有者）のうち所有者側は #2278 へ申し送る

## 対象ロール・BYPASSRLS・row_security（#2278）

実装は段階を分けた。本節は **段 1（ロール DDL・ロールカタログに依存しない機構）** の確定事項。段 2 のうち `TO` の名前付きロール・
メンバーシップの継承・`DROP ROLE` の依存は #4371 で実装した（次の「`TO` の名前付きロール（#4371）」節）。ロール属性 `BYPASSRLS` と所有者による除外は
未実装で、判定点では引き続き false 固定（所有者表 #2236 の結線は別 Issue）。

### 判定点（段 1）

- 単一の判定は `sql::policy_applicability::decide`。順序は PG 17 の `check_enable_rls` と同じ（無効化 → `BYPASSRLS` → 所有者かつ
  `FORCE` なし → `row_security = off` → 適用）。`row_security = off` は適用されるはずの文だけを `RejectRowSecurityOff`
  （`42501`）にし、素通りには使えない。読み取り側（#2276）・書き込み側（#2277）の判定点はここを呼ぶ（第 2 の判定系を作らない）
- `Skip` で外れるのは利用者ポリシーだけで、テナント境界（`PolicyContext`・`ImplicitRlsHook`・`RlsSafetyNet`）は常に適用される
- ロール・`row_security` は `SessionState` に持ち、判断 A のとおり `PolicyContext` にもキャッシュキーにも混ぜない。判定は実行時

### 確定事項（安全側）

| 項目 | 内容 |
| ---- | ---- |
| ロール ID の無いセッション | 現状の全セッション・NoSQL は「`BYPASSRLS` なし・非所有者」。利用者ポリシーを適用する（狭める側）。初期ロールの `BYPASSRLS` は #2238 の初期ロール投入が属性で満たす。接続利用者を一律 `BYPASSRLS` 扱いにする逆向きは採らない（fail-open になる） |
| 所有者 | 所有者表（#2236）が入るまで `is_owner` は常に false |
| `BYPASSRLS` の継承 | しない（現在のロール自身の属性だけを見る。PG 17 と同じ） |
| ロール ID の設定 | 認証層が認証成功後に 1 回だけ `SessionState::bind_role_ids` を呼ぶ契約。SQL 文から書き換える経路は無い（呼び出し元は #1971） |
| メンバーシップ探索（段 2） | 循環検出と深さ上限を置き、超過は文を `54000` 系で拒否する。黙ってロールを落とさない（RESTRICTIVE の対象が外れて広がるのを防ぐ） |

### `row_security` の受理（段 1）

- `SET [SESSION] row_security {TO|=} <値>`・`RESET row_security`・`SHOW row_security`。値は on/off/true/false/yes/no/1/0
  （大文字小文字無視。識別子・文字列・数値）と `DEFAULT`。不正値は `22023`（固定文言・値を含めない）、`SET LOCAL` は `0A000`
- PG との差: 一意な接頭辞形（`of` 等）は受理しない（受理を狭める側）。SQL 文の `SET` は ROLLBACK／abort で取り消される（PG と同じ）
- StartupMessage の `row_security` は認証成功後に解釈して初期値・reset 値にする。不正値は FATAL `22023` で切断、重複は `08P01`。
  従来の黙った読み捨ては、`off` を期待するクライアントが部分的な結果を無言で受け取るため解消した。`options`（`-c row_security=off`）は未対応
- NoSQL（HTTP）は変更できない（既定 on・ロール未紐付け）

### 段 1 で結線していないもの・申し送り

- 書き込み側（#2277 の WITH CHECK）は結線済み: `policy_eval::compile_in_txn` が `decide` を呼び、RLS 有効かつ
  `row_security = off` の表への INSERT・UPDATE・UPSERT・COPY は行を書く前に `42501` で拒否する。`row_security` は
  `SessionState` を持たない検査点へ、文の実行区間の RAII（`RowSecurityScope`。`session_time_zone_scope` と同じ張り方。
  スコープ外の NoSQL・内部書き込みは on）で渡す
- 読み取り側（#2276）も結線済み: `sql::row_policy::policies_apply` が書き込み側と同じ判定（`decide`）へ接続され、
  RLS 有効かつ `row_security = off` の表は行を読む前に文全体を拒否する。`COPY ... TO`（`COPY (SELECT ...) TO` を含む）は
  入口（`begin_copy`・`begin_copy_in_txn`）でセッション値を `RowSecurityScope` に束縛するため、自動コミット・明示
  トランザクションのどちらでも off が反映される。残作業はロール・所有者・`BYPASSRLS` 属性の実値の供給（下の各 Issue）のみ
- 拒否の文言は PG と同じ `query would be affected by row-level security policy for table "..."`（`42501`）で、専用 variant
  `SqlSurfaceError::RowSecurityOffRejected`・`TenantWriteError::RowSecurityOffRejected` が表す（`WITH CHECK` 違反の
  `RowSecurityPolicyViolation` や DDL 権限の `InsufficientPrivilege` とは別。新しい `wire_code` は作らない）。表名は呼び出し
  テナント自身の表だけで、RLS 状態を自テナントのカタログから読んだ後にのみ拒否が起きるため、他テナントの存在は漏れない
- `CREATE/ALTER ROLE ... BYPASSRLS` の受理と指定・変更の権限規則（42501）・`DROP ROLE` とポリシー `TO` の依存（`2BP01`）: #1962・#1963
- 認証主体とロール ID の紐付け: #1971。所有者: #2236。初期ロールへの `BYPASSRLS`: #2238
- 段 2: ロール属性 `BYPASSRLS`、実効ロール集合（INHERIT 真の付与のみ・循環と上限）、`PolicyRole` へのロール ID 保存（再利用されない ID）、
  `TO` 句の名前解決（不在と他テナントは同一の `42704`）、ポリシー選択への反映、`BYPASSRLS` 付与規則

## `TO` の名前付きロール（#4371）

Issue #2278 は段 1（判定点 `decide`・`row_security`）だけで close された。名前解決・ポリシー選択への反映・`DROP ROLE` の依存は #4371 が担う。

### 仕様

- **構文段**（`sql/allowlist/policy.rs`）: `TO` は未解決の `PolicyRoleSpec`（`PUBLIC`・名前・`CURRENT_USER`／`CURRENT_ROLE`・`SESSION_USER`）で返す。
  カタログは読まない。`TO NONE` は `42939`、修飾名は `42601`、17 件目以降は読み進めずに `54000`。重複は除く
- **解決**（`sql/policy_ddl.rs`）: ポリシーの書き込みと同じ write txn の中で、表・式の検査より前に解決する（PG 17 と同じ順）。
  不在の名前と他テナントにだけ在る名前は同じ `42704`（文言は利用者が書いた名前だけ）。`CURRENT_USER` 系は束縛中のロール ID で、
  未束縛は `42501`。`PUBLIC` を含む指定は `PUBLIC` だけを保存する。拒否は採番・行・世代・台帳より前に返る（明示 Tx の共有 txn でも痕跡なし）
- **保存**（`catalog/policy.rs`）: blob の `roles` はタグ 0（`PUBLIC`）かタグ 1 + `u64` のロール ID。版は 1 のまま（既存の blob はそのまま読める）。
  ID 0・重複・`PUBLIC` との混在・未知タグ・切断・件数超過は固定文言の `CorruptSchema`。改名は ID を指すので追随する
- **適用**（`sql/policy_applicability.rs`）: `retain_applicable` が、読み取り（`row_policy`）・書き込み（`policy_eval`）・カーソルの指紋
  （`cursor_recheck`）の 3 点で定義の選択前に呼ばれる単一の判定。現在ロールから `INHERIT` の辺で到達できるロール
  （`catalog::role::graph::effective_roles_in_txn`）に含まれる名前付き定義だけを残す。現在ロールは `RowSecurityScope` が文の区間へ束縛する
  （COPY は開始時の値をバッチが運ぶ）。未束縛のセッションで、その文の層に名前付きロール宛の定義があれば固定文言の `0A000`
  （読み取りは `SqlSurfaceError`、書き込みは `TenantWriteError::PolicyRoleUnbound`）。「どれにも一致しない」とすると RESTRICTIVE が外れ、
  「全部に一致する」とすると PERMISSIVE が広がるため、どちらも採らない。保存 ID の不在・探索の上限・破損は `XX000` で文を拒否する
- **`DROP ROLE`**: `role_has_dependents_in_txn` が `policies_reference_role_in_txn`（全件走査・他テナントは復号しない）を見て `2BP01`。
  応答にポリシー名・表名を含めない。
- **DDL 出力**: `TO "<名前>"` を ID から引いて出す。引けなければ `PUBLIC` へ置き換えずダンプ全体を失敗させる

### PG 17 との照合

`postgres:17` の使い捨てコンテナ（非所有者・`NOBYPASSRLS` のロール、`SET ROLE` で主体を切り替え）で次を実行し、結果を照合した。

| 形 | PG 17 の結果 | 本実装 |
| -- | ------------ | ------ |
| `CREATE POLICY p ON t TO r` ／ `TO r1, r2` | 受理。`pg_policy.polroles` はロール ID の配列 | 同じ（ID で保存） |
| `TO r, r`（重複） | 受理し 2 件保存 | 受理し 1 件に畳む（適用結果は同じ。意図的な差） |
| `TO PUBLIC, r` | WARNING（`22023`）を出し `PUBLIC` だけ保存 | `PUBLIC` だけ保存（WARNING は出さない。差） |
| `TO CURRENT_USER` ／ `CURRENT_ROLE` ／ `SESSION_USER` | 作成時のロール ID で保存。後の `SET ROLE` で変わらない（所有者でないと `42501`） | 同じ（束縛中の現在ロール／セッションのロール。未束縛は `42501`） |
| `TO none` | `42939` | `42939` |
| `TO pg_monitor`（`pg_` 接頭辞） | 実在すれば受理 | 実在しなければ `42704`（`pg_` ロールは作れない） |
| 不在のロール ／ 修飾名 | `42704` ／ `42601` | 同じ |
| 不在のロールと不在の表 | ロールの `42704` が先 | 同じ（解決を表より前に行う） |
| `ALTER POLICY p ON t TO r` ／ 不在 | 受理 ／ `42704` | 同じ |
| `DROP ROLE r`（ポリシーが `TO r`） | `2BP01`。`DROP POLICY` の後は成功 | 同じ |
| `ALTER ROLE r RENAME TO r2` | `pg_policy` は新しい名前を指す | 同じ（ID 保存） |
| 本人・`INHERIT` 付与の継承・2 段の継承 | ポリシーが効く | 同じ |
| `NOINHERIT` の付与（`INHERIT FALSE`） | `SET ROLE` の前は効かず、後は効く（`SET TRUE` の付与でも同じ） | 同じ |
| RESTRICTIVE だけの対象ロール | 0 行（PERMISSIVE が無い） | 同じ。PERMISSIVE を足すと合成される |
| `FOR INSERT` の `WITH CHECK` | 対象ロールは違反で `42501`、対象外のロールは PERMISSIVE が無く `42501` | 同じ |

実行した SQL（要点）: `CREATE ROLE g1; CREATE ROLE m1 IN ROLE g1; CREATE ROLE n1; GRANT g1 TO n1 WITH INHERIT FALSE;`、
`CREATE POLICY pp ON t TO g1 USING (id <= 2); CREATE POLICY pr ON t AS RESTRICTIVE TO ot USING (id >= 2);`、
`ALTER TABLE t ENABLE ROW LEVEL SECURITY;`、各ロールで `SET ROLE x; SELECT ...`。結果は上の表のとおり。結合テストは
`crates/engine/tests/table_rls/rls13_policy_named_roles.rs`。

### 意図的な差・対象外

- `TO` の上限は 16 件（`54000`）。PG 17 にこの上限は無い（保存形式と untrusted 入力の確保量を縛るため）
- 重複の畳み込み・`PUBLIC` 混在時の WARNING を出さないこと・`pg_` 接頭辞のロールが作れないこと（上の表）
- `BYPASSRLS` と所有者（`is_owner`）による除外は従来どおり false 固定。非所有者・`NOBYPASSRLS` のロールでだけ PG 17 と一致する
- 名前付きロール宛のポリシーがある表を、ロール未束縛のセッションが読み書きすると `0A000`（PG 17 に未束縛の概念が無い）
- 未結線: DDL の後の `SET ROLE`、ロールとポリシーの印が混ざった Tx の後続文（`explicit-transaction.md`）、`DROP OWNED`／`REASSIGN OWNED`
  によるポリシーの `TO` の掃除（固定文言の `0A000`）

## sub-issue への申し送りと未決事項

| Issue | 本書で担当する節・判断 |
| ----- | ---------------------- |
| #2274 | カタログとテナントごとの独立（論点 2）・名前解決（論点 1 の評価順 1） |
| #2275 | 有効化・`FORCE`・`DISABLE`（論点 3） |
| #2276 | USING・合成・評価順序・再帰上限（論点 1・2・4） |
| #2277 | WITH CHECK・`ON CONFLICT`（経路別の書き込み規則） |
| #2278 | ロール・`BYPASSRLS`・`row_security`（論点 3）・判断 A |
| #2279 | 索引走査・HNSW・ハイブリッド（論点 5）・判断 B・C |
| #2280 | NoSQL・COPY（論点 1 のインベントリ・エラー契約） |
| #2281 | 非漏えい試験（論点 4・5 の各規則）。下の「非漏えい試験（#2281）」節 |

未決事項: マスクのキャッシュ化（判断 C）、Rust API の検索・`USING PLAN` の辞書構築への適用、PR #2828 のマージ後の相互リンクの追従。
（ポリシー再帰の深さ上限は #2276 で「入れ子なし（深さ 1）」と確定した。下の「USING の適用（#2276）」節の判断 6）

## カタログ形（#2274）

RLS-13 のポインタ。ポリシーの定義だけを持ち、読み書きの経路への適用（USING・WITH CHECK の評価と合成）は
Issue #2276・#2277 の担当のため、本節の導入後も行の可視性は変わらない（テナント境界は従来どおり）。

### 保存とキー

- 専用表 `policies`（キー `(table_key, tenant_id, policy_name)`、値は版付き blob）と採番表 `policy_id_counter`。どちらも
  最初の書き込みまで作らない（遅延作成）。`catalog::trigger` と同じ型で、表キーを先頭に置くので表の DROP・RENAME は
  全テナント分を前方一致の範囲走査だけで処理する
- 全 API が `tenant_id` を必須引数に取り、範囲走査でも突き合わせる。他テナントの定義は構造上引けない。他テナントにしか
  無い名前への `ALTER`／`DROP` は本当に無い場合と同じ `42704`（`IF EXISTS` は成功の no-op）
- blob は版 1。並びは `version / id / owner(予約・常に 0) / permissive / command / roles / using / check / 参照列`。
  未知の版・タグ・予約バイトが 0 以外・切断・末尾の余り・上限超過・キーと値の不整合は固定文言の `CorruptSchema`
  （断片・tenant_id・式本文を含めない。応答は `XX000`）
- 保存するのは束縛・往復一致を確認した正規化テキストだけ。読み出し時は untrusted として再解析する
- 上限: 1 表・1 テナントあたり 64 件（超過は `54000`）、式は 4096 バイト、参照列は列数上限まで。確保の前に検証する

### 判断

| 項目 | 内容 |
| ---- | ---- |
| 所有者の判定 | ロール・所有者は未実装のため、既存の DDL 権限ゲート `require_ddl_permission`（`42501`）で代替する。権限ゲートはカタログ照会より前に置き、対象の有無を問わず同じ応答にする（[privilege-check-paths.md](privilege-check-paths.md)）。blob には予約バイトだけを置き、判定は持たない |
| `TO` 句 | `PUBLIC`（既定）・名前付きロール・`CURRENT_USER`／`CURRENT_ROLE`・`SESSION_USER`（#4371。解決と適用は次の節）。存在を確かめられない名前は保存しない（fail-open になるため） |
| 式の受理範囲 | `CHECK` 本体と同じ文法・`WHERE` と同じ束縛。存在しない列は `42703`、真偽値でない式（非真偽値列・リテラル・算術）は `42804`、`tenant_id`・`visibility`・`visible()` は `42601`。決定性（`42P17`）は要求しない |
| `FOR` と句 | `SELECT`／`DELETE` の `WITH CHECK` と `INSERT` の `USING` は `42601`。`ALTER POLICY` で既存の `FOR` と矛盾する句を足す形は実行段で同じ `42601` |
| `ALTER POLICY` | `RENAME TO` は他の句と併用できない（`42601`）。句が 1 つも無い形は PG 17 と同じく受理する（対象の存在だけ確かめる）。指定しない句は保持し、式は同じ txn のスキーマで再束縛して参照列を求め直す |
| 句の順序 | PG 17 と同じ `AS`→`FOR`→`TO`→`USING`→`WITH CHECK`。順序違い・重複は `42601` |

### ライフサイクル追随（同じ write txn）

- `DROP TABLE`・`DROP SCHEMA ... CASCADE` の表削除は全テナント分のポリシーを消す（同名再作成で復活しない）。
  `ALTER TABLE RENAME` は新しい表キーへ移す。`SET SCHEMA` は表キーを変えないため追随は不要
- `DROP COLUMN` は、いずれかのテナントのポリシーが参照する列なら `2BP01`（RESTRICT・CASCADE とも。ポリシー名・テナントを
  応答に含めない）。`RENAME COLUMN`・`ALTER COLUMN TYPE` は暫定で `0A000`（trigger の `UPDATE OF` と同じガード）
- 対象表の世代（`bump_table_generation_in_txn`）を作成・変更・削除のたびに進める

### PG 17 との差

| 項目 | PG 17 | 本実装 |
| ---- | ----- | ------ |
| `DROP POLICY IF EXISTS` の NOTICE | 出る | 出さない（wire に NOTICE の仕組みが無い。`DROP TRIGGER IF EXISTS` と同じ） |
| 明示トランザクション内の DDL | 受理 | `0A000`（権限なしは `42501`）。ポリシー DDL は独立した write txn で commit され ROLLBACK で取り消せない |
| 式中の部分クエリ・`current_user` | 受理 | 拒否（評価側の再帰・認証情報の合成は #2276・#2278 の担当） |
| `RENAME COLUMN` の追随 | ポリシーの式を自動で書き換える | 暫定ガードで拒否（自動追随は後続の課題） |
| `DROP COLUMN CASCADE` | 依存ポリシーを連鎖削除 | `2BP01` で拒否 |

行値の比較（`(a, b) < (3, 5)` 等）はポリシー式でも受理する（PG17 照合は `row-compare-definition-contexts.md` §7）。

## USING の適用（#2276）

RLS-13 のポインタ。読み取り（SELECT）と UPDATE・DELETE の対象行選択へ、利用者ポリシーの `USING` を適用する。
実装は `sql::row_policy`（束縛・合成・評価段）と、各実行器・`tenant` の DML 列挙段への差し込み。
`WITH CHECK`（#2277）・ロール／所有者／`row_security`（#2278）・索引走査／検索（#2279）・NoSQL／COPY の網羅（#2280）は担当外。

### 判断

1. **所有者の扱い（暫定）**: `RowSecurityState::user_policies_apply(is_owner)` に常に `is_owner = false` を渡す。ENABLE 済みの
   表はすべてのセッションにポリシーが適用され、現時点では FORCE の有無で結果は変わらない。`allow_ddl()` 済みのセッションを
   所有者とみなさない（照合できる範囲が狭まり、PG 17 との比較が成り立たなくなる）。狭める側の判断なので fail-closed。
   ロールによる選別（`TO`）は #4371 が `policy_applicability::retain_applicable` で定義の選択前に足した。#2278 がこの前段へ
   `BYPASSRLS`・所有者除外・`row_security` を足す
2. **ポリシーは文の `WHERE` の AST へ混ぜず、独立した評価段として持つ**: `BoundConjunction` は
   `metadata_filters → expr_filters → or_groups` の順で評価し宣言順の保証がないため、混ぜると利用者の式（CAST・UDF・0 除算）が
   ポリシーで隠れた行に先に走り、エラーの有無から存在が分かる（論点 4 違反）。台帳の内容ハッシュ（RECOVER-11）は文の AST から
   出すため、混ぜるとカタログ状態に依存してしまう。各走査は `テナント境界 → キーとヘッダのテナント整合 → 行の復号 →
   ポリシー段 → 利用者の WHERE` の順で評価する。式の評価は `sql::where_tree` の既存評価器を再利用する
3. **合成規則**: PG 17 と同じ。文ごとにコマンドの集合を選ぶ（SELECT は `FOR SELECT`＋`FOR ALL`、UPDATE は `FOR UPDATE`＋`FOR ALL`、
   DELETE は `FOR DELETE`＋`FOR ALL`）。UPDATE・DELETE は既存行を読む（`WHERE` が列を参照する・`RETURNING` がある・UPDATE の
   `SET` の右辺が式）ときに限り、SELECT の集合も別の層として AND する。各層は `(PERMISSIVE の OR) AND (RESTRICTIVE の AND)`、
   適用される PERMISSIVE が無ければ全行拒否、式の NULL は偽。式を省略した PERMISSIVE は TRUE の分岐として OR に加わる（書き込み側 `policy_eval` と同じ。RESTRICTIVE の TRUE は AND に何も足さない）
4. **解決は行を読むのと同じスナップショットで行う**: `resolve_row_policy` が有効化状態と定義を `ReadSource`（読み取り txn・
   write txn・明示トランザクションの窓口）から引き、保存テキストを untrusted として再束縛する（`bind_where_predicates`）。
   書き込みは列挙と同じ write txn・同じスキーマの中で解決する（TOCTOU を作らない）。再束縛の失敗・破損は固定文言の `XX000`
   （式本文・名前を含めない）で拒否し、ポリシーを無視して素通しにしない。一時表・導出表・CTE の作業表は対象外
5. **適用できない経路は適用表に限り `0A000` で拒否する（固定文言・表名やポリシー名を含めない）**:
   ランキング付き検索（距離順・ハイブリッド・`USING PLAN`）、`VectorCore::search`・辞書構築、`rls.rs` の
   `PrefilterSnapshot::build`・`SearchTimeFilter::search`、`tenant::visible_rows`、生の全列置換・id 指定削除（Rust API の
   `EngineCore::update_row`・`delete_row`）。これらは `PolicyContext` をキーにしたアリーナ・HNSW・スカラー索引・疎索引・
   各キャッシュに依存し、ポリシーを反映できない（#2279）。集計は適用表に限り、可視 id ビットマップ・アリーナ・スカラー索引の
   高速経路を使わずポリシー段を通る通常の走査へ倒す。点取得（`get_row`）は取得した 1 行へポリシーを評価し、通らなければ
   不在と同じ `NotFound`。適用表がこれらの経路を黙って通ることは無い。分類は構造テスト
   `tests/table_rls/rls13_policy_read_path_coverage.rs` が固定する
6. **ポリシーの再帰上限は「入れ子なし（深さ 1）」と確定する**: #2274 の段階でポリシー式中の部分クエリ・UDF・`current_user` は
   DDL で拒否されるため、ポリシー展開が他の関係を参照して再帰することは構造上起きない。再束縛で部分クエリ系の葉や
   `visible()` が出たら破損として固定文言の `XX000` にする。再帰の検出機構は作らず、部分クエリを受理する将来の Issue で
   実体化する

### 経路の分類

| 経路 | ポリシー | 備考 |
| ---- | -------- | ---- |
| 広域取得（順序なし・経路 A・B・PK 点取得・GIN 候補） | 適用 | `sql::scan::with_visible_row` が全経路で共有。復号マスク・段階をポリシーの参照列へ引き上げる |
| 集計・`GROUP BY`・ウィンドウ関数 | 適用 | `ReferencedColumns::include_policy`。適用表は高速経路・索引・アリーナを使わない |
| 結合・部分クエリ・CTE・ビュー・カーソル・集合演算・`COPY TO` | 適用 | 参照する表ごとに広域取得・集計の実行器を通るため自動で継承する |
| 述語形 UPDATE／DELETE・結合形・分割実行 | 適用 | `tenant::enumerate_dml_candidates_with` と `partitioned_dml::scan_chunk`（所有かつ可視の内側・利用者の述語より前）。総走査数は従来どおりテナント所有行で数える |
| id 形 UPDATE／DELETE（`RETURNING` 版・トリガ表を含む） | 適用 | 所有・可視と確認した行だけ本体を復号して評価し、通らなければ 0 件（不在と同じ） |
| ランキング付き検索（距離順・ハイブリッド） | 適用（#2279。「検索・索引走査への適用」節） | #2279 |
| Rust API の検索・辞書構築（`USING PLAN`） | 拒否（`0A000`）を維持 | #2279 でも維持 |
| `INSERT`・`ON CONFLICT`・`INSERT ... SELECT` の書き込み側 | 対象外 | #2277。`ON CONFLICT DO UPDATE` はポリシーで隠れた行も従来どおり更新する |
| 制約検査（一意性・参照整合性・CHECK）・索引保守・DDL の書き換え・採番 | 適用しない | テナント内の全行で判定する（親 #2272 の規則） |

### 存在の非漏えい

- 除かれた行は 0 件・`RETURNING` に出ない・エラーにならない。ポリシー段が利用者の式より先に走るため、隠れた行にだけ 0 除算を
  起こす値を置いても利用者の式はその行を評価しない（`rls13_policy_using.rs` の `n = 0` カナリアで固定）
- 評価エラーと隠れた行: 次の「評価エラーと隠れた行」
- 件数の漏えい: `max_affected_rows` はポリシーを通過した行だけを数える。走査上限（`MAX_SCANNED_ROWS`）はテナント所有行で数え、
  ポリシーで落ちた行も数える（他テナントの行数には依存しない）。テナント内で粗い行数の信号が出る点は、一意制約と同じ扱い
- 拒否・破損の文言は固定で、表名・ポリシー名・式本文を含めない

### 評価エラーと隠れた行

ポリシーの式の評価が、行の値が原因のエラー（範囲外・ゼロ除算のほか、結果の長さや評価の段数の上限の `54000` など）になることがある。文が失敗するかどうかは応答に現れるので、
隠れた行を原因にしない（Issue #4647。実装は `BoundRowPolicy::passes`）。

- 評価の順は、テナント境界 → `SELECT` の層 → `UPDATE`・`DELETE` の層 → 利用者の `WHERE`・投影など。層の中では `RESTRICTIVE`
  （名前順）が先、`PERMISSIVE` の `OR` が後。前の条件で隠れると決まった行では、後の式を評価しない。層の中の順は PostgreSQL
  17.11 と同じ。層の順は、文の種別の層を先にする PostgreSQL 17.11 と違い、読めない行で書き込み用の式を評価しない側を選んだ。
- 順だけでは、先に評価する式が、後の条件で隠れる行で失敗する形が残る。式が失敗したら、残りの条件（1 つのポリシーの `AND` の中を
  含む）を確かめ、どれか 1 つでも偽なら、エラーにせず行を隠す。`OR` は全部の分岐が偽のときだけ偽とする。
- どの条件も偽に決まらなければエラーを返す。エラーを真とみなすことは無く、これまで通らなかった行が通ることも無い。
- 対象のエラーはコードを列挙せず、1 行の式の評価で出たものを全部とし、内部エラーと取り消しだけを除く
  （`where_tree::is_row_value_error`）。この 2 つは行の値の問題ではないので、確かめ直さずに返す。文やトランザクション全体の
  上限（時間・行数・メモリの合計）は式の評価の外で判定するので、対象にならない。
- 確かめ直しは、条件を多くて 1 回ずつ、通常の評価と同じ上限の下で評価する。結果の長さの上限は確保の前に検査するか、入力の
  長さの合計で抑えているので、行の値しだいで使うメモリの最大は通常の評価と変わらない。
- 走査の量: 以前は最初に失敗した行で止まっていた文が、失敗した行がどれも隠れる行なら、最後まで走査する。失敗した行では、条件の
  評価が最大で 2 回分になる（1 回目と確かめ直し）。走査する行数の上限と文の期限は変わらない。
- 限界: 確かめ直すのは、`AND`・`OR`・`NOT` で分けた条件（1 つの比較など）の単位で、その中までは見ない。隠す条件が 1 つの比較の
  中に入る形（`a + n > CASE WHEN owner = 'me' THEN 0 ELSE ... END` など）では、`a + n` が失敗すると、PostgreSQL 17 と同じく文が
  エラーになる。行を隠す条件は、独立した条件か別の `RESTRICTIVE` ポリシーとして書く。
- 書き込む行の検査（`sql::policy_eval`）は変えていない。`ON CONFLICT DO UPDATE` が隠れた行に当たる場合は、PostgreSQL 17 と
  同じくエラーになる。
- 経路ごとの試験は `tests/table_rls/rls13_policy_hidden_row_errors.rs`。PostgreSQL 17 との差は
  [stored-definition-arithmetic.md](stored-definition-arithmetic.md) §3。

### PG 17 との差・既知の制約

- `reads_existing` の判定は、`WHERE` に述語（宣言的フィルタ・式・OR 群）がある・`RETURNING` がある・`SET` に式がある、のいずれかで真。
  `WHERE true` のような列を参照しない定数述語も「読む」側に倒す（PG 17 は読まない側。狭める方向なので fail-closed）。
  id 形・結合形・分割実行は常に「読む」
- `UPDATE ... SET` の後の行に対する `WITH CHECK`／SELECT の `USING`（`42501`）は #2277
- `SELECT ... FOR UPDATE／SHARE`（行ロック付き SELECT）の実行は現状 `0A000`（#2230）。実装時は SELECT と UPDATE の両方の USING を使う
- `get_row` は行・スキーマ・有効化状態・ポリシーを同一の read txn（同一スナップショット）から取得して評価する（行の取得とポリシー評価の間に別の変更が割り込まない）
- Rust API の拒否は `CoreError::Catalog(Invalid)`／`RlsError::Arena(Catalog(Invalid))`／`TenantError::Catalog(Invalid)` で表す
  （`CoreError` 等に `0A000` 相当の variant が無いため。SQL 表層では `0A000`）
- 一括検索（`batch_search`・`batch_fallback`・`gpu_batch`）は呼び出し元が渡す配列を扱いテーブルを読まないため対象外。
  表と接続する時点で #2279 が分類する
- `tenant::replace_typed_rows_by_text_key`（再取り込み）・`update_row_unchecked` の内部経路は #2277 の書き込み側の担当

## 検索・索引走査への適用（#2279）

ポインタ: RLS-13。#2276 で `0A000` としていたランキング付き検索（距離順・ハイブリッド・`USING PLAN`）を、
SQL 表層（wire・HTTP の `op: search`・`USING PLAN` が共通に通る `sql::exec::execute_statement_with_cache`）で適用に変えた。

### 原則

判断 A の帰結として、`(PolicyContext, 世代)` をキーにするキャッシュ（アリーナ・HNSW・疎索引・スカラー索引・
プリフィルタ・辞書）はテナント境界だけの内容のまま保つ。ポリシーはキャッシュの下流で、問い合わせごとに
候補集合へのマスクとして掛ける（判断 C）。ポリシーは入口で `resolve_row_policy` により、アリーナ構築と同じ
read txn から 1 回だけ解決する（`row_security = off` は `42501`、解決失敗は `XX000`）。

### 経路ごとの処置

| 経路 | 処置 |
| ---- | ---- |
| アリーナ構築（行フック `on_visible_row`） | テナント境界（RLS 段）の直後・利用者の `WHERE` より前に無条件で評価する。`HINT ORDER` で切り替えない。偽の行はスロットを消費せず、疎コーパスにも蓄積しない |
| アリーナキャッシュ | 内容はテナント境界だけ（`rls_capture` は行フックの判定と無関係に RLS 段の行を採取する）。適用表ではキャッシュの高速経路（行フックを呼ばない恒等写像）と遅延投影を使わず、毎回行フックでマスクする |
| スカラー二次索引 | 候補削減は使えるが、信頼マスク経路（行フックを呼ばない）は使わず、候補へ行フックを再適用する |
| 疎索引（BM25） | 適用表ではキャッシュを使わず、ポリシー適用後の行だけから問い合わせごとに作る。文書数・df・平均文書長が隠れた行に依存しない（`SparseIndex::search_within` は新設しない。設計時の案からの逸脱） |
| HNSW | 適用表は `FullVisible`（アリーナ＝索引ベースの入力）に分類せず `Subset` 系へ補正する（`hnsw_cache::ann_shape_with_row_policy`。`EXPLAIN`・Describe も同じ補正を通す）。索引ベースはテナント可視の全集合スナップショットから用意し（`prepare_base_from_full_visible`）、返る候補はポリシー適用後のアリーナへ写像され、部分集合の外のノードは除外される |
| ハイブリッド密側の再取得ループ | 入力のアリーナがポリシー適用後なので、縮退・ラウンド判定は適用後の件数で動く。除外行が上位 k の枠を消費せず、候補が足りる限り `LIMIT k` 件を返す |
| `RlsSafetyNet` | ポリシーの再判定は足さない。アリーナのスロットは同じ read txn でポリシーを通った行だけで、安全網の役割はテナント境界の第 2 層。代わりに全形状で「隠れた id が出ない」ことを独立オラクルのテストで固定する |
| `EXPLAIN` | 静的判定のみ。適用表は `Subset` 系を報告し、件数・候補数は出さない |

### 拒否を維持する経路（後続候補）

- Rust API の検索（`EngineCore::search`・`PrefilterIndex`・`SearchTimeFilter`）と `tenant::visible_rows`:
  プリフィルタは行のメタデータを持たず、同じスナップショットでポリシーを評価できない。wire・HTTP からは到達しない
- `USING PLAN` の辞書構築: 辞書は別 txn の列挙とキャッシュを使うため、判断 A を崩さずに合成する設計が要る。
  適用表では固定文言の `0A000` を維持する

### 存在の非漏えい（時間差）

HNSW のグラフ走査はテナント内の隠れたノードを経由しうるが、結果へは写像されない。時間差の粗い信号はテナント内に
限られ、一意制約と同じ扱い（親 #2272 の規則）とする。

## セキュリティ観点（OWASP Top 10）

| 観点 | 本設計での扱い |
| ---- | -------------- |
| アクセス制御の不備 | テナント境界は常に先に適用し、ポリシー・`BYPASSRLS`・所有者・`FORCE`・`row_security` のいずれも外すのは利用者ポリシーだけ。`PolicyContext` を緩める経路を作らない |
| 情報漏えい（存在オラクル） | 除外行は件数・`RETURNING`・順位・スコア・集計の高速経路・`EXPLAIN`・HNSW の縮退判定・エラー文言から判別できない。他テナントのポリシーは名前解決の対象外 |
| 不安全な設計 | キャッシュ照合契約を壊さない（判断 A）。キャッシュ化は決定的な式に限り不一致は再計算（fail-closed）。再帰の検出と深さ上限で DoS を防ぐ |
| インジェクション | ポリシー式は既存の式束縛器・評価器で扱い、SQL 文字列を組み立てない。NoSQL は束縛済み計画で同じ実行器へ渡す |
| 認証の不備 | `current_user` 等は認証済み `SessionState` だけから取り、クライアント申告のテナント・ロールを使わない |
| 秘密情報・設定 | 実ユーザー名・資格情報を載せない。private spec の本文は転記せずポインタのみ |
| 脆弱な依存 | 依存追加なし |

## WITH CHECK の適用（#2277）

`INSERT`・`UPDATE`・`INSERT ... ON CONFLICT DO UPDATE` で書いた行に利用者定義ポリシーの `WITH CHECK` を適用する
（RLS-13 のポインタ）。実装は `sql::policy_eval`（選択・合成・評価）と、書き込みの単一の検査点
`constraint::enforce_row_constraints_in_txn` の新しい段。

- **種別は明示引数**: 検査点は `RowPolicyWrite`（`Insert`・`Update`・`Upsert { updated_ids }`・`Internal`）を必須引数に取る。
  thread-local にしないので、指定の付け忘れはコンパイルエラーになり「検査なし」（fail-open）の経路ができない
- **合成**: `(PERMISSIVE の OR) AND (RESTRICTIVE の AND)`。式が NULL なら偽、該当する PERMISSIVE が無ければ既定拒否。
  `WITH CHECK` が無ければ `USING` で代用する。代用後も式が無い適用ポリシーは TRUE として合成する（PERMISSIVE は OR に TRUE が入る。「適用ポリシーなし」のときだけ既定拒否）。
  違反の報告は PERMISSIVE の合成を先に、続けて RESTRICTIVE を名前順に個別に評価する
- **段の順序**: 索引同期の前、つまり `CHECK`・UNIQUE・ビューの `WITH CHECK OPTION`・`FOREIGN KEY` より前に評価する
  （PG の RLS の検査が制約・索引挿入より前であることに合わせた。PG 17 のソースでの照合は未実施で、要確認）
- **ON CONFLICT**: (1) 提案行に INSERT 側の `WITH CHECK` を、衝突判定より前に全行へ評価する。(2) 既存行に UPDATE 側と
  SELECT 側の `USING` を、テナント境界（所有 ∩ 可視。外れは従来の `ConflictTargetNotVisible`）の後・`DO UPDATE ... WHERE` の
  前に評価する。(3) 更新後の行に UPDATE 側の `WITH CHECK` を検査点で評価する。(1) の PG 17 との順序は要確認
- **エラー**: `TenantWriteError::RowSecurityPolicyViolation`（`42501`。新しい `wire_code` は作らず HTTP 射影も既存の
  `42501` のまま）。文言は PG と同形で、含めるのは自テナントの表名とポリシー名（RESTRICTIVE 違反のときだけ）に限る。
  行の値・id・テナントは含めない
- **原子性**: 検査点で失敗すると write txn は commit されず、台帳・行・索引とも残らない。明示トランザクションでは
  既存の文失敗の扱いに乗る
- **暫定（#2278 まで）**: 所有者・`BYPASSRLS` の機構が無いので、全セッションを非所有者として扱う
  （`policy_eval::user_policies_apply_for_write` の 1 か所）。そのため `ENABLE` だけで INSERT ポリシーの無い表は
  全員の INSERT が `42501` になり、`FORCE`／`NO FORCE` の違いはまだ観測できない
- **連鎖書き込み**: `FOREIGN KEY` の参照アクションが子表へ書く行（`Internal`）には適用しない（暫定。PG の RI は
  ポリシーを実質的に掛けない。#2278 で再検討）
- **一時表**: 一時表への `ENABLE` は `0A000`（#2275）のため、一時表への書き込みは検査対象にならない
- **未対応（後続）**: `RETURNING` の新しい行への SELECT ポリシー、対象行の選択への `USING`（#2276）
- **PG との差**: NOT NULL・行キー衝突（`23505`）は検査点より前に検出されるため、RLS 違反と同時に起きたときのエラーが
  PG と異なりうる（他テナントへの漏えいはない）

## NoSQL・COPY への適用（#2280）

親 #2272 の合成規則は、SQL 以外の入口にも同じ形で成立する。engine のポリシー段は NoSQL・COPY が通る共有実行器へ
すでに組み込まれており、wire-server に第 2 の評価器は作っていない（`PolicyContext` も変えない）。本 Issue の
成果物は経路のトレース確認と、表層ごとの一致・非漏えいテストである（本番コードの変更なし）。

### 経路の対応

| 表層の入口 | engine の入口 | ポリシー段 |
| ---------- | ------------- | ---------- |
| HTTP `scan` | `execute_bound_scan_in_session` | `sql/scan.rs` の SELECT USING（PK 点取得・GIN 候補を含む） |
| HTTP `search`（`vector`） | `execute_bound_search_in_session` → `run_select_plan` | `sql/exec.rs` の SELECT USING（#2279） |
| HTTP `search`（`plan`） | `execute_bound_plan_search_in_session` | 適用表では辞書構築を拒否（SQL の `USING PLAN` と同じ） |
| HTTP `aggregate`（`group_by` 含む） | `execute_bound_aggregate_in_session` | `sql/aggregate.rs`・`sql/group_by.rs` の SELECT USING |
| HTTP `insert` | `execute_bound_insert_in_session` | INSERT の WITH CHECK（`RowPolicyWrite::Insert`） |
| HTTP `update`／`delete`（単一行・述語・`partitioned`） | `execute_bound_{update,delete}_*` | 対象選択に USING、書く行に WITH CHECK（SQL と同じ実行器） |
| pg wire `COPY … FROM`（text・csv・binary） | `commit_copy_in*` → `execute_bound_insert_with_target` | INSERT と同じ WITH CHECK。1 行でも違反すれば全体を拒否（`42501`） |
| pg wire `COPY … TO`（表形・`(SELECT …)` 形） | `begin_copy*` → `run_scan_plan`／SELECT 実行器 | SELECT と同じ USING（SELECT ポリシーが無ければ 0 行） |

### `get`・`upsert` の扱い

NoSQL の op 語彙（`Op::ALL` の 12 値）に `get` は無く、語彙は広げない（許可リストの閉包は P0 性質）。
点取得は `scan` の主キー等値と `update`／`delete` の `where` 単一行形で表し、いずれも SQL の同じ形と同じ実行器を通る。
`upsert` は Issue #2086 で語彙とスキーマ（`on_conflict`。NOSQL-21 ポインタ）が加わり、Issue #2087 で SQL 表層と同じ束縛関数・実行器へ結線した。ON CONFLICT の規則（#2277）は NoSQL の `upsert` にも同じく適用される。
`insert` は `on_conflict` を持たないので、`ON CONFLICT` の規則（#2277）は SQL 表層と NoSQL の `upsert`（結線後）に現れる。

### HTTP の主体

HTTP の主体はロール未束縛で、`row_security` は常に on（NoSQL から変更できない）。所有者除外・`BYPASSRLS`
（#2278）は engine 側に実体があっても HTTP 主体には効かず、利用者ポリシーを適用する側（fail-closed）に倒れる。
HTTP のロール束縛は #2238 の担当で、入ると SQL のロール束縛あり主体との差が埋まる。本 Issue のテストは
`FORCE ROW LEVEL SECURITY` を付けた表で書き、束縛の前後どちらでも成り立つ。

### 非漏えいの固定内容

- ポリシーで隠れた id への `update`／`delete`／主キー等値の `scan` は、存在しない id と応答（Date ヘッダ以外）が一致する
- `explain: true`（`scan`・`aggregate`・`search`）は隠れた行を増やしても応答が変わらない（除外前の件数・候補数を出さない）
- 拒否本文に行の値・テナント ID・トークンを含めない
- 隠れた同テナント行との id 衝突は `23505`（一意性はテナント内で判定する。親 #2272 の規則・PG 17 と同じ）。
  他テナントの行と衝突する id は成功する（他テナントの存在は漏れない）
- NoSQL からポリシー DDL へは届かない（`create_policy` は `0A000`、`alter_table` の行セキュリティ用キーは `42601`）

### 既知の差・申し送り

- 適用表への `USING PLAN`（HTTP の `search` + `plan` を含む）の拒否は、現状 `XX000`・500 で fail-closed に
  なっている（`run_using_plan_select` の辞書構築が `CatalogError::Invalid` を返し、SQL・HTTP とも内部エラーへ写る）。
  設計の意図（`0A000`）に分類を合わせるのは別 Issue。テストは SQL との一致と非漏えいだけを固定している
- 非漏えいの網羅（スコア・順位・件数・エラー・応答のバイト一致）は #2281 の「非漏えい試験（#2281）」節。
  タイミング差の統計的検証は同節の「対象外」を参照

### テスト

| 場所 | 内容 |
| ---- | ---- |
| `crates/engine/tests/table_rls/rls13_policy_with_check.rs` | COPY FROM の WITH CHECK（autocommit・明示 Tx・既定拒否・テナント独立） |
| `crates/engine/tests/table_rls/rls13_policy_using.rs` | COPY TO（表形・括弧形）が組合せ行列で SELECT のオラクルと一致 |
| `crates/wire-server/tests/http_nosql/rls13_nosql_policy.rs` | HTTP 各 op の SQL 一致・非漏えい・403／`42501` 射影 |
| `crates/wire-server/tests/wire_proto/wire_policy_copy.rs` | pg wire の COPY FROM（text・csv・binary・Tx）・COPY TO |

## 非漏えい試験（#2281）

テストのみを追加した（本番コードは変えていない。RLS-13 ポインタ、補助 RLS-12・ERR-4）。親 #2272 の不変条件
「テナント境界が先に適用され、ポリシーは内側で AND 合成されて狭めるだけ」を、兄弟 Issue の経路別テストを
書き直さずに、経路横断の回帰として固定する。

### 双子 DB 方式

観測側テナントの表・行・RLS・ポリシーを先に作り（内部 ID を揃える）、他テナントが Private 行（観測側と同じ id
を含む）・自前の RLS・ポリシー・同名の関数・観測側に無い表を置いた DB（X）と、置いていない DB（Y）を比べる。
同じ文の列を流し、結果行・件数・スコア・順位・`EXPLAIN`・SQLSTATE・`client_message`・失敗した段（SQL）、
ステータス・ヘッダ・本文（HTTP）、全メッセージ（pg wire）がバイト一致することを固定する。期待値は
テスト側の独立なオラクル（Rust の真実表）で出し、production の可視性判定は呼ばない。陽性対照として、
観測側が見る行集合がオラクルと一致すること・拒否応答に WATCH 値（他テナントだけの名前・値・テナント ID・
内部キーの印）が出ないこと・検査器自身が捏造した違反を検出することを同じテストで固定する。

### 要件とテストの対応

| 要件 | テスト |
| ---- | ------ |
| 他テナントの行は全組合せで読めず書けない・除外行の存在が応答に出ない | `rls13_policy_tenant_nonleak.rs`（RLS 状態 4 種 × ポリシー集合 × `row_security` × 入口 3 種。読み取り 11 プローブ・書き込み 8 プローブ・COPY の双方向）、HTTP の `rls13_nosql_policy_nonleak.rs`、pg wire の `wire_policy_nonleak.rs` |
| 制約判定はテナント内の全行で行い、他テナントの行は入らない | `rls13_policy_constraint_scope.rs`（一意性・主キー・FK・`ON CONFLICT`・COPY FROM の一意性） |
| ポリシー式・関数・部分クエリが他テナントの行へ届かない | `rls13_policy_expr_scope.rs`（式内の部分クエリ・UDF・`current_user` の拒否、`SECURITY DEFINER` の `0A000`、呼び出し元権限の関数・`DO`・部分クエリ・CTE・ビュー） |

### 到達不能な分岐

`BYPASSRLS`（`CREATE／ALTER ROLE ... BYPASSRLS` は構文段で `42501`）と所有者（所有者表の結線は #2236 待ち）の
Skip 分岐は、現状 SQL から値を供給できない。判定そのものは `sql/policy_applicability.rs` の全組合せ単体テストが担い、
本試験は SQL から届く拒否応答が X/Y で一致することだけを固定する。テスト用のバイパスフックは本番コードへ足さない
（fail-open 経路になりうる）。#2278 段 2・#2236 でこれらが結線されたら、双子 DB の組合せ軸へ足す。

### 対象外

- タイミング差の統計的検証: 他テナントの行の有無による時間差はポリシー固有の性質ではなくテナント境界側の既存性質で、
  テナント内の時間差は一意制約と同じ扱いで許容している（#2279 節）。必要なら別 Issue とする
- 適用表への `USING PLAN` の分類（`XX000`・500）は #2280 節の既知の差のまま。SQL と HTTP の一致と非漏えいは既存テストで固定済み
