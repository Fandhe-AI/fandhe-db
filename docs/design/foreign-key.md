# `FOREIGN KEY` 制約の設計判断

Issue #907・対象ビヘイビア: TABLE-17（TASK-205）・TABLE-20（参照アクション）・
TABLE-21（`MATCH`・遅延属性。いずれも TASK-232）。関連ポインタ: TABLE-12
（物理キー `(tenant_id, id)`）・TABLE-15（`DROP TABLE` の依存オブジェクト検査）・
TABLE-16（主キー・UNIQUE・単一検査点）・RLS-9・RLS-10 (c)（他テナントの存在情報の
非漏えい・可視性を問わない判定母集合）・ERR-6（新設 `wire_code` と HTTP 射影）・
SQL-31・TASK-221（明示トランザクション）。

Issue #1077（`MATCH FULL`・`DEFERRABLE`）で D5・D6・「対象外・後続候補」を改訂し、
D13〜D15・「COMMIT 時の遅延検査」節を追加した。対応ビヘイビア: TABLE-21（2026-09-28
新設・spec 側判断記録は `04-behavior/records/phase8-constraint-index-followups-2026-09-28.md`
ポインタ。本文は転記しない）。

spec 本文は転記しない（`.claude/rules/spec-confidentiality.md` 準拠）。本
ドキュメントは本リポ側の実装判断・設計記録のみを扱う。

## 決定事項

| # | 決定 | 理由 |
| --- | ---- | ---- |
| D1 | 参照先列は、参照先テーブルの `id` 疑似列（物理キー）・宣言済み主キー・UNIQUE 制約のいずれかと**列集合**が一致すること。それ以外は `42830` | 一意性を保証しない列を参照先にすると、同値の参照先行の 1 行を削除しても残りが参照を満たし続ける等、`NO ACTION` の意味論が定まらない |
| D2 | 参照先列の省略（`REFERENCES <t>`）は参照先の主キー、未宣言なら `id` へ解決し、解決済みの列名をカタログへ永続化する | PostgreSQL と同じ規約。解決結果を永続化することで、後から参照先が変わっても宣言の意味が変わらない |
| D3 | 参照元列と参照先列の型は位置ごとに一致すること（型タグ＋パラメータ。ENUM は型名を含む）。ただし整数型（`SMALLINT`／`INTEGER`／`BIGINT`）の組は混在を許し、実行時に読み替える（Issue #1435・#1560）。`id` 参照の参照元列は整数型。それ以外の不一致は `42830` | 参照先の照合を一意性検査と同じ型タグ付き正準キーで行うため、型が異なる組は常に違反になる（黙って常に失敗する宣言を受理しない） |
| D4 | SQL 表層 `CREATE TABLE` の列型へ `INTEGER`／`BIGINT` を追加（`NOT NULL`／`DEFAULT <数値>`／`UNIQUE`／`PRIMARY KEY` も受理） | `id` を参照する参照元列を SQL で宣言するための最小限の前提整備 |
| D5 | ~~参照動作は既定の `NO ACTION` のみ~~（Issue #1076 で改訂。D16〜参照）。`MATCH`（D13）・遅延属性（D14）は Issue #1077 で受理するようになった。表制約 `CONSTRAINT <name> FOREIGN KEY (...)` 前置は Issue #1069 で受理するようになった（列制約 `<col> ... CONSTRAINT <n> REFERENCES` も Issue #1428 で受理。詳細は [alter-table-foreign-key-constraint.md](./alter-table-foreign-key-constraint.md) F6 参照） | 対象外の動作を黙って既定動作へ丸めない（fail-closed） |
| D6 | `MATCH SIMPLE`（既定）は NULL を含む値の組を検査しない。`MATCH FULL`（D13）は全 NULL の組のみ検査しない | PostgreSQL の既定 |
| D7 | 検査は文単位・即時。台帳記録・行の書き込みの**後**、テーブル世代 bump・commit の**前**に同一 write トランザクション内で行う | 既存の制約検査（TABLE-16）と同じ位置。`operation_id` の再送判定（`23505`／`22023`）が本検査より優先される |
| D8 | 自己参照を受理する。~~循環参照は `CREATE TABLE` の時点で参照先が存在する必要があり、`ALTER TABLE ... ADD FOREIGN KEY` を持たないため、自己参照以外の循環は構造的に作れない~~（Issue #1069 で `ALTER TABLE ... ADD FOREIGN KEY` を追加したため、自己参照以外の循環〔A↔B〕も後から作成できるようになった。循環した両テーブルの `DROP TABLE` はどちらも `2BP01` になり、先に `DROP CONSTRAINT` が必要。詳細は [alter-table-foreign-key-constraint.md](./alter-table-foreign-key-constraint.md) F9 参照） | 自己参照は参照元＝参照先のスキーマで解決・検査でき、特別な経路を要さない |
| D9 | 参照先名がビュー・索引名なら `42809`、存在しなければ `42P01`。作成対象名の重複（`42P07`）はそれらより先に判定する | テーブル・ビュー・索引は名前空間を共有する（`CREATE TABLE` の既存判定と同じ順序） |
| D10 | 参照先テーブルの `DROP TABLE` は他テーブルから参照されていれば `2BP01`（データの有無を問わずカタログのみで判定）。自己参照は依存に数えない | TABLE-15 |
| D11 | 参照元列の `DROP COLUMN` は `DependentObjectsStillExist` で拒否。参照先側の列は主キー・UNIQUE 構成列（既存の検査で拒否済み）か `id`（予約列）に限られる | 制約を黙って消す暗黙 cascade を作らない（`DROP COLUMN` の話。UNIQUE 制約自体の明示 `DROP CONSTRAINT` は Issue #1067 で追加済みで、参照されている UNIQUE の DROP は `2BP01` で拒否する。詳細は [alter-table-unique-constraint.md](./alter-table-unique-constraint.md) D7 参照） |
| D12 | 宣言面は SQL 表層の `CREATE TABLE` に加え、Issue #1069 で `ALTER TABLE ... ADD [CONSTRAINT <name>] FOREIGN KEY` を追加した（既存行の全テナント検証を伴う。詳細は [alter-table-foreign-key-constraint.md](./alter-table-foreign-key-constraint.md) F7 参照）。`ALTER TABLE ... ADD COLUMN ... REFERENCES` は引き続き `42601`。Rust API の `TableSchema::with_foreign_keys` は `pub(crate)`。新設 `Storage::alter_table_add_foreign_key` も `pub(crate)`（宣言面は SQL 表層のみ） | 後付けの宣言は既存の全テナント行の検証を要するため、別途 Issue #1069 で設計した |
| D13 | `MATCH {SIMPLE\|FULL}`（既定 `SIMPLE`）を受理する。`MATCH FULL` は複合 FK で NULL と非 NULL が混在する組を違反にする（単一列は `SIMPLE` と同じ挙動）。`MATCH PARTIAL` は非対応のまま `42601` | PostgreSQL の 3 値のうち実装コストに見合う 2 値のみを対象にする |
| D14 | `[NOT] DEFERRABLE`／`INITIALLY {DEFERRED\|IMMEDIATE}`（任意順・各グループ高々 1 回）を受理する。明示トランザクション中の文単位検査を COMMIT まで遅延できるのは、`INITIALLY DEFERRED` の宣言と、`SET CONSTRAINTS { ALL \| name [, ...] } DEFERRED` で遅延に切り替えた `DEFERRABLE` の FK（Issue #4242。下記「SET CONSTRAINTS」節）。`NOT DEFERRABLE` は常に文単位。`ON DELETE`／`ON UPDATE RESTRICT` と `DEFERRABLE` の併用は受理し、親側の検査だけを常に即時にする（D25・D26。Issue #4509 で改訂。従来は宣言時に `42601`）。`SET CONSTRAINTS` は PostgreSQL 17 と同じく制約・表の権限や所有者を検査しない（SCHEMA 修飾名の `USAGE` は検査する）。他テナントの制約は名前解決で見えない（`42704`） | 宣言（初期値）と実行時の切り替えを分け、`NOT DEFERRABLE` を切り替えの対象外に保つ。切り替えは自 Tx の検査時点を変えるだけで、他者のデータも権限も変えない |
| D15 | 遅延は「検査しない」ことを意味しない。autocommit（1 文＝1 トランザクション）は宣言・`SET CONSTRAINTS` に関わらず必ず文単位で検査する。省略できるのは明示トランザクション中の、実効モード（宣言を `SET CONSTRAINTS` で上書きしたもの）が遅延の FK の文単位検査だけで、COMMIT 時にまとめて検査する（下記「COMMIT 時の遅延検査」節） | 「遅延」を「検査省略」と混同すると、autocommit や切り替えの経路で fail-open になる |

### 参照アクション（Issue #1076・TASK-205 拡張・対応ビヘイビア TABLE-20）

TABLE-17 が定めていた「`ON DELETE CASCADE`／`SET NULL` は `42601`」の拒否契約を、
TABLE-20（2026-09-28 新設。spec 側判断記録は
`04-behavior/records/phase8-constraint-index-followups-2026-09-28.md` ポインタ。
本文は転記しない）の確定をもって受理形へ改訂する対応で実装した。

| # | 決定 | 理由 |
| --- | ---- | ---- |
| D16 | `ON DELETE`／`ON UPDATE` は `NO ACTION`・`RESTRICT`（Issue #4509 で `NoAction` と区別して保存。D25）・`CASCADE`・`SET NULL`・`SET DEFAULT` を受理する。列リスト形の `SET NULL (col, ...)`／`SET DEFAULT (col, ...)`・`CONSTRAINT <name>` は引き続き `42601` | PostgreSQL の基本形に揃えつつ、対応しない形は fail-closed に拒否する |
| D17 | 実行順序: (1) 参照アクションを再帰的にすべて適用する → (2) 元の文の対象テーブルと連鎖で変更した各テーブルについて、それを参照する全 FK（アクションを問わない）の事後状態検証（既存の `NO ACTION` 検証）を行う。`RESTRICT` も (2) の文末検証で扱う（PG は行の操作の時点で検査するため、同じ文の中でキーを付け替える UPDATE など、PG が拒否する一部の文を受理しうる既知の差分は残る）。~~`RESTRICT` を区別して永続化せず `DEFERRABLE` との併用を `42601` で拒否する~~（Issue #4509 で改訂。区別して保存し併用を受理する。D25〜D28） | PG の `NO ACTION` が文末に検査される意味論に合わせつつ、アクション実装の不具合があっても最終状態の参照整合性を fail-closed な最終防御として保証する |
| D18 | `TRUNCATE` は参照アクションを発火させない（`ReferencedRowsChange::Truncated`。事後検証のみ行う） | PostgreSQL の `TRUNCATE` も `ON DELETE` アクションを発火させない（`TRUNCATE ... CASCADE` も参照元の表を空にするだけで発火させない。Issue #1644。RESTRICT の拒否はカタログ宣言による `0A000` が先に働く） |
| D19 | 宣言時検査（`42830`）: (a) `SET NULL` で参照元列に `NOT NULL` の列がある、(b) `SET DEFAULT` で参照元列に「`DEFAULT` 無し・`NOT NULL`」の列がある、(c) `ON UPDATE CASCADE` で参照元列が `NOT NULL` なのに参照先列が nullable、のいずれも拒否する | `ALTER` で FK 列の nullability・`DEFAULT` を変える経路が無いため、宣言時検査が恒久的に有効であり続ける |
| D20 | 連鎖の深さ・1 文あたりの対象行数に実装既定の上限（`constraint::MAX_REFERENTIAL_ACTION_DEPTH`＝16・`MAX_REFERENTIAL_ACTION_ROWS`＝10,000。spec 由来ではない）を設け、超過は `TenantWriteError::ReferentialActionLimitExceeded`（`54000`）で副作用ゼロに拒否する | 永続索引を持たないテナント範囲走査の再帰であり、無制限だと DoS になり得る（coding-rust.md「不安全な設計」） |
| D21 | FK の重複判定は構造（`columns`・`parent_table`・`parent_columns`）のみで行い、アクション・`MATCH`・遅延属性の違いは無視する（`ForeignKeyDef::shares_reference_shape`） | 同じ列の組に矛盾するアクション・オプションを 2 つ宣言できる抜け穴を塞ぐ |
| D22 | カタログ v8 の `fk:` 行は、参照アクション・`MATCH`・遅延属性のすべてが既定値の場合は従来の 3 フィールド形のままバイト列を変えず、いずれか 1 つでも既定値以外の場合のみ 7 フィールド形（D13・D14 の `MATCH`・遅延属性を含む。「永続化」節参照）でカタログ v9 として永続化する | 既存 v8 ゴールデンテスト・カタログ後方互換を保ちつつ、アクション・`MATCH`・遅延属性を単一のフォーマット拡張として素直に表現できる |
| D23 | 同じ親の変更（`ON DELETE`／`ON UPDATE` 1 回分）に対する全 `FOREIGN KEY` の対象特定は、いずれの FK もまだアクションを適用していない子テーブルの状態から先にまとめて行う（Pass 1）。適用（Pass 2）は `referencing`（カタログ走査順＝概ね宣言順）ではなく、子テーブル名・参照元列・参照先テーブル・参照先列で決まる正準キーの昇順で行い、`CREATE TABLE` での FK 宣言順に一切依存しない。`CASCADE`（削除）は行そのものを消すため他アクションとどちらの順で交差しても最終状態は削除に収束するが（`SET NULL`／`SET DEFAULT` は削除済み行を素通りし、`CASCADE` は `id` で読み直すため既に書き換えられた行も削除できる）、同じ列に `SET NULL` と `SET DEFAULT` が競合する退化ケース（同じ子列を異なる `UNIQUE` 経由で参照する複数 FK）だけは適用順で最終値が変わり得るため、この正準キーで固定する——正準順で**後**に適用される FK（キーが辞書順で大きい方。`parent_columns` が異なる同一子テーブル・同一参照先列数の FK では概ね `parent_columns` の辞書順が支配的）の SET 結果が最終値として残る。キーの大小関係自体に PostgreSQL 由来の意味はない。PostgreSQL は参照整合性トリガーを行キューの順で逐次発火し、後続のトリガーは先行トリガーの効果を可視のまま参照するため、本実装（対象を確定してから適用する 2 パス方式）は PG よりこの種の交差に厳格という既知の差分がある | codex-review 指摘（PR #1138）: FK ごとに対象を収集し即座に適用すると、先に適用した FK の書き込みが後続 FK の対象特定に影響し、宣言順で最終結果が変わってしまう |
| D24 | 永続化した参照先列名 `["id"]` の意味は**親の行識別方式**で決まり、永続形式は増やさない。従来方式（LegacyId／MigratedId）の親では物理キーの別名（`id` 疑似列）、採番方式（Allocated）の親では宣言した普通の列。採番方式の親への `REFERENCES parent (id)`・列省略の `REFERENCES parent`（主キーが `id`）・自己参照・`ALTER TABLE ... ADD CONSTRAINT` は列参照として D1・D3・D19 の検査へ流し、DDL 束縛で受理する（Issue #3178）。参照元列は整数型に限る（整数でない `id` や、`UNIQUE (id, x)` への複合 FK は `42830` のまま）。子の INSERT／UPDATE の親存在検査は列参照経路（永続キー索引 `k:id`。テナント単位）で行い、存在しない親・他テナントだけが持つ値は `23503`、NULL は通る（Issue #3179）。親側の UPDATE・DELETE も列参照経路で検査し、ON DELETE／ON UPDATE の連鎖（CASCADE・SET NULL・SET DEFAULT・RESTRICT・NO ACTION・自己参照）と `INITIALLY DEFERRED` の COMMIT 時検査も同じ経路で動く（子の走査キーは疑似列を持つ親のときだけ物理キー、それ以外は正準キーバイト列。深さ 16・行数 10,000 の上限は D20 のまま。疑似列用の集約点は採番方式の親に到達したら `0A000` を返す多層防御として残す。Issue #3180）。#3181 の ALTER 系の追随は実装済み（`ADD CONSTRAINT` の既存行再検証・索引衛生〔親側索引は疑似列参照だけ除外〕・`ALTER COLUMN TYPE` の型の組の照合は採番方式の親の `id` を列参照として扱う。`id` 列の型変更・改名は SQL 構文段が予約名として拒否したまま〔`42601`／`42703`〕で、採番方式の `id` への緩和は未対応）。越境（RLS）・再送冪等・crash 耐性・論理ダンプのデータ入り往復の試験は #3182 で固定した（[rowid-primary-key-separation.md](rowid-primary-key-separation.md) §15） | 行識別方式が変わる経路は LegacyId から MigratedId への移行だけで、どちらも疑似列を持つため、永続値の解釈は一意に決まる。DDL だけを先に通しても fail-closed（子に NULL 以外の値が入らなければ孤児は生まれない）で、`DROP CONSTRAINT`（主キー）は `2BP01` で依存として拒否する |
| D25 | `catalog::ReferentialAction::Restrict` を新設し、`RESTRICT` を `NoAction` と区別して保存する（公開 enum への variant 追加。BREAKING CHANGE）。行へは何も適用しない（`NoAction` と同じ。`ReferentialAction::modifies_rows` が連鎖・生成列・DM CTE の「アクションを持つか」の判定を担う）。違いは親側の文単位検査が遅延しないことだけ（`ForeignKeyDef::restricts`）。判定の時点は従来どおり文末の事後検証（行の操作の時点の検査との差分は D17 のまま） | PG 17 は `RESTRICT` と `DEFERRABLE` の併用を受理し、親側だけを即時に固定する。区別して持てば宣言を拒否せずに済む |
| D26 | 検査の時点: **親側**（参照先の DELETE・キー UPDATE・TRUNCATE・置換）は、そのイベントの側（DELETE 系は `on_delete`、UPDATE 系は `on_update`）が `Restrict` の FK を、遅延属性・`SET CONSTRAINTS` に関わらず文単位で検査する（`FkCheckMode::includes_parent_side`）。連鎖で変わった表の事後検証は、変更の種別（削除・更新）と変更前の行を `ActionState::touched` に保持し、実効モードで即時の FK は子行を全件検証する。遅延中の FK は、種別に対応する側が `Restrict` のものだけを、連鎖で失われ得たキーを参照する子行に絞って即時検証し、無関係な遅延中の未解決行は実効遅延モード（COMMIT 時）に従わせる。**子側**（参照元の INSERT／UPDATE）は実効モードに従い、`INITIALLY DEFERRED` の RESTRICT 子は COMMIT まで遅延する（PG と一致）。COMMIT 時の検査と `IMMEDIATE` への切り替えは変えない。`DEFERRABLE` の RESTRICT への名前指定の `DEFERRED` は受理し、`NOT DEFERRABLE` は従来どおり `42809` | 検査を増やす向きだけに変え、外す経路を作らない（fail-closed） |
| D27 | カタログ v17: 次のいずれかの FK を持つスキーマだけが書く（最優先）。(a) どちらかの側が `Restrict`、(b) 遅延属性が `DEFERRABLE INITIALLY IMMEDIATE`。形は v16 と同じ本体（7 フィールド列行・`pkname:`・`rowmode:`・名前付き `fk:` 行）で、`rowmode:` は `legacy` も許し、`gens:` は 0 件を許し、`fk:` 行の参照アクションに `restrict` を許す。該当 FK が 0 件の v17 は decode で拒否する。v16 以前の `restrict` は語彙外で、decode 経路は `CorruptSchema`、軽量パーサー経路は `Invalid` で拒否する。`FK_BEARING_FORMAT_VERSIONS`・読み取りゲート（`rowmode:` が `allocated` の v17 は行 API を通さない）・軽量パーサーも v17 を認識する。旧バイナリは v17 を未知の版として拒否する（前方互換なし） | (b) を含めるので、新バイナリは `noaction…:deferrable` を旧版へ書かなくなり、旧版にその形があれば必ず旧バイナリが書いたものと言える（D28） |
| D28 | 区別できない既存データ: v9・v11・v12〜v16 で遅延属性が `deferrable`（`DEFERRABLE INITIALLY IMMEDIATE`）の FK は、`noaction` の側を `Restrict` として読む（`upgrade_legacy_deferrable_restrict`）。旧バイナリが併用の拒否を広げる前に作られた `RESTRICT DEFERRABLE INITIALLY IMMEDIATE` と、本物の `NO ACTION DEFERRABLE INITIALLY IMMEDIATE` を区別できないため、親側の検査を遅延させない側に倒す（fail-closed）。`INITIALLY DEFERRED` の RESTRICT は従来から拒否していたので曖昧なのはこの形だけ。`deferred`・`immediate` と `cascade`／`setnull`／`setdefault` の側は変えない。子側の遅延と名前指定の `SET CONSTRAINTS DEFERRED` は保つ。その表の次のスキーマ書き込みで v17 に `restrict` が明示され、論理ダンプにも `ON ... RESTRICT` が出る。本物の `NO ACTION` へ戻すには `ALTER TABLE ... DROP CONSTRAINT` で外し `ADD CONSTRAINT ... NO ACTION DEFERRABLE` で付け直す。却下した案: 旧版の形を `NotDeferrable` として読む（子側の遅延と名前指定の `DEFERRED`〔`42809` に変わる〕まで壊す）、曖昧なまま遅延を許す（fail-open） | 親側の検査が遅延する fail-open を作らない。厳しくなる側（本物の `NO ACTION DEFERRABLE INITIALLY IMMEDIATE` の親側が即時になる）は PG との差分として許容する |
| D29 | 論理ダンプ（`ddl_export`）は `Restrict` を必ず `RESTRICT` と描画する（落とすと復元後に遅延できる `NO ACTION` へ化ける）。NoSQL の `"restrict"` は既に `RESTRICT` トークンへ写像しており、`Restrict` として保存される（遅延属性の NoSQL での露出は対象外のまま）。`pg_constraint.confdeltype`／`confupdtype` は未実装で、実装時は `'r'` を返す | ダンプ → 復元で意味が変わらないこと |

## 構文

```
CREATE TABLE <table> (
  <col> <type> [<列制約>]* [REFERENCES <parent> [(<pcol>[, <pcol>]*)]
                            [MATCH (SIMPLE|FULL)] [<参照動作>]* [<遅延属性>]*]
  | FOREIGN KEY (<col>[, <col>]*) REFERENCES <parent> [(<pcol>[, <pcol>]*)]
                                   [MATCH (SIMPLE|FULL)] [<参照動作>]* [<遅延属性>]*
  [, ...]
) [;]

<参照動作> ::= ON DELETE <アクション> | ON UPDATE <アクション>
<アクション> ::= NO ACTION | RESTRICT | CASCADE | SET NULL | SET DEFAULT
<遅延属性> ::= [NOT] DEFERRABLE | INITIALLY (DEFERRED | IMMEDIATE)
```

`SET NULL`／`SET DEFAULT` の列リスト形（`SET NULL (col, ...)`）は未実装のまま
`42601`（D16）。表制約 `CONSTRAINT <name> FOREIGN KEY (...)` 前置は Issue #1069
で受理するようになった（D5 参照）。

- 列制約 `REFERENCES` は `PRIMARY KEY` の後ろ・`CHECK` の前に高々 1 個置ける。
- 表制約は列リスト中の任意の位置に置ける（列数上限の判定対象外。`PRIMARY KEY`／
  `UNIQUE`／`CHECK` の表制約と同じ位置非依存の判定）。参照元列の実在は列リスト
  全体の構文判定後に判定する（未宣言列・`id` は `42601`）。
- 同一リスト内の列名重複は `42701`、件数・列数の上限（32）超過は `54000`。
- `MATCH` は列リストの直後・`ON` 句の前にのみ置ける（PostgreSQL の句順序）。
  `MATCH PARTIAL`・重複指定・`ON` 句より後ろに置いた `MATCH` は `42601`（D13）。
- 遅延属性は `ON` 句の後ろに任意順・各グループ（`[NOT] DEFERRABLE` と
  `INITIALLY ...`）高々 1 回で置ける。矛盾（`NOT DEFERRABLE INITIALLY DEFERRED`）・
  重複は `42601`（D14）。`REFERENCES` 句の後ろで `NOT` を消費するのは次の識別子が
  `DEFERRABLE` のときだけで、他の `NOT ...`（`NOT NULL` 等）は消費しない。
- `REFERENCES`／`FOREIGN`／`ON`／`NO`／`ACTION`／`RESTRICT`／`MATCH`／`SIMPLE`／
  `FULL`／`DEFERRABLE`／`INITIALLY`／`DEFERRED`／`IMMEDIATE` は `lexer::Keyword` へ
  含めない文脈的キーワード。

## 永続化: カタログ v8／v9（`TableSchema` の拡張）

`RESTRICT` を持つ FK と `DEFERRABLE INITIALLY IMMEDIATE` の FK を持つスキーマは v17 で書く（D27）。以下の v8／v9 の記述は v17 より前の形で、v9・v11・v12〜v16 の `deferrable` の `noaction` は読み込み時に `Restrict` として扱う（D28）。

`TableSchema` に `foreign_keys: Vec<ForeignKeyDef>` を追加し、`FOREIGN KEY` を
1 件以上持つスキーマはカタログ v8 で永続化する。v8 は v7 の上位集合で、`pk:` 行・
6 フィールドの列行・`uniq:` セクション（0 件可）・`checks:` セクション（v8 に限り
0 件可）の後ろに `fks:<n>`（`n >= 1`）と `n` 行の
`fk:<col1,col2,...>:<parent_table>:<pcol1,pcol2,...>`（すべてのオプションが既定値
の場合）を追記する。`FOREIGN KEY` を持たないスキーマは従来どおり v2〜v7 のまま
バイト列を変えない（v2〜v8 は互いに排他な正規形）。

`ForeignKeyDef` に `on_delete`／`on_update`（`ReferentialAction`。Issue #1076）と
`match_type`（`ForeignKeyMatch`）・`deferrability`（`ForeignKeyDeferrability`。
Issue #1077）を追加した。**既定以外**の値（参照アクションが `NoAction` 以外、
または `Full`・`NotDeferrable` 以外）を 1 件でも持つスキーマはカタログ v9 で
永続化する。v9 は v8 の上位集合で、`fk:` 行のみ 7 フィールド
（`fk:<cols>:<parent>:<pcols>:<on_delete>:<on_update>:<match>:<deferral>`。
`on_delete`／`on_update` は `noaction`／`cascade`／`setnull`／`setdefault`、
`match` は `simple`／`full`、`deferral` は `immediate`〔`NotDeferrable`〕／
`deferrable`〔`DeferrableInitiallyImmediate`〕／`deferred`
〔`DeferrableInitiallyDeferred`〕）に拡張する。全 FK が既定オプションのスキーマは
（`FOREIGN KEY` の有無に関わらず）引き続き v8 のバイト列のまま書く（正規形の
一意性。v2〜v9 は互いに排他）。**旧バイナリは v9 を未知の版として拒否する
（前方互換は持たない）。**

- decode は構造（件数・フィールド数・識別子形状・重複・列数一致・`id` 単独・
  `MATCH`／遅延属性トークン）を共有パーサー（`parse_foreign_key_section`）で
  検証し、参照元列の実在・型・自己参照の照合を `validate_schema` で再検証する。
  全 FK が既定オプションの v9（正規形の一意性違反）も同じパーサーが拒否する。
  破損は `CorruptSchema`。
- `DROP TYPE` の依存判定用の軽量パーサー（`catalog_value_references_enum_type`）も
  v8／v9 を認識し、同じ共有パーサーで構造を検証する（decode より緩くならない）。
- 参照先側の逆引き（このテーブルを参照している宣言の列挙。
  `referencing_foreign_keys_in_txn`）はカタログ全走査だが、`FOREIGN KEY` を
  持つスキーマは必ず v8 か v9 のため、値の 1 行目が `v8` または `v9` の
  エントリだけを decode する。**v9 を見落とすと、v9 の子テーブルに対して
  参照先側の検査（`enforce_referencing_rows_in_txn` 経由の DELETE／TRUNCATE／
  キー UPDATE）と `DROP TABLE` の `2BP01` が効かなくなる fail-open 経路になる**
  （codex-review 指摘・回帰テスト
  `table17_foreign_key.rs::v9_catalog_children_are_covered_by_reverse_lookup_checks`）。

以前の試作では専用 redb テーブル `foreign_keys` に分離していたが、主キー・UNIQUE・
`CHECK` がいずれも `TableSchema` とカタログ版で表現されるようになったため、
それらと同じ機構（単一のスキーマ値・版による正規形）へ揃えた。

## 検査の単一実装（`constraint.rs`）

TABLE-16 と同じ単一検査点に置く（表層ごとに検査を持たない）。

- 参照元側: `constraint::enforce_row_constraints_in_txn` の末尾（`CHECK` → 一意性 →
  `FOREIGN KEY` の順）。書き込んだ各行を同一 write トランザクション内で読み戻し
  （UPSERT の `DO UPDATE`・`UPDATE` の SET 適用後の最終値。SET で触れない既存値も
  含む）、値の組が参照先に存在することを確かめる。`id` 参照は物理キーの点照会、
  列参照は永続キー索引（`key_index.rs`、Issue #1071）が登録済みなら索引照会、
  未登録なら参照先のテナント範囲を走査して判定した上で索引を構築する
  （下記「計算量」節参照）。
- 参照先側: `constraint::enforce_referencing_rows_in_txn`。削除・更新・`TRUNCATE`・
  置換の後に、このテーブルを参照先とする各宣言について、参照元の同一テナント
  全行の値の組が変更後の参照先にすべて存在することを確かめる（事後状態の検証）。
  削除前の値を保持する必要がなく、自己参照・複数行の同時削除・置換のいずれにも
  同一の実装で効く。`ALTER TABLE ... ADD FOREIGN KEY` を持たないため各文の開始時点で
  参照整合性は常に成立しており、この検証は `NO ACTION` と等価になる。
- 更新（`UPDATE`・UPSERT の `DO UPDATE`・全列置換）で主キー・UNIQUE 構成列に
  触れない場合は、参照先キーが変わり得ないためカタログの逆引きも行わない
  （`id` は予約列で `SET` できない）。
- 同一文・同一明示トランザクション内で先に書いた行（自己参照で同じ文が書いた行を
  含む）は、redb の write トランザクションが自身の未 commit の書き込みを読める
  ため母集合に含まれる（`BEGIN; INSERT 親; INSERT 子; COMMIT` が成立する）。
- エラーは `TenantWriteError::ForeignKeyViolation` 単一 variant（参照元側・参照先側の
  いずれの原因も区別しない固定文言）。
- `MATCH FULL`（D13）の判定は `constraint::push_required_key` に実装する。構成列の
  NULL 個数を数え、`0 < NULL 数 < 構成列数`（一部だけ NULL）なら即座に違反、
  全 NULL なら検査対象外、全非 NULL なら `MATCH SIMPLE` と同じ照合を行う。
- 実効モードが遅延の FK（D14・D15。宣言が `INITIALLY DEFERRED`、または `SET CONSTRAINTS` で切り替えたもの）は `constraint::FkCheckMode`
  （`All`／`ImmediateOnly`）で文単位検査から除外できる。`ImmediateOnly` を
  渡してよいのは `tenant::WriteTarget::InTxn` 経由の書き込み（`WriteTarget::
  fk_check_mode()` が導出する。Issue #1179 で INSERT・複数行 INSERT・UPSERT・
  UPDATE・DELETE・TRUNCATE の全書き込み関数が `WriteTarget` を受け取る形になった。
  ファイル形 INSERT の `replace_typed_rows_by_text_key` のみ autocommit 専用で
  `FkCheckMode::All` を明示する）だけで、`Autocommit` は常に `All`。詳細は下記
  「COMMIT 時の遅延検査」参照。

### 参照アクションの適用（Issue #1076）

`enforce_referencing_rows_in_txn` の内部で、事後検証（上記）の**前**に
`constraint::propagate_referential_actions` が連鎖を適用する（D17）。

- 対象特定（Pass 1。D23）: このテーブルを参照する全 FK について、いずれの FK も
  まだアクションを適用していない子テーブルの状態から対象を確定する。`ON DELETE`
  は事後状態（削除済みの参照先）に存在しなくなった参照元キーを持つ子行、
  `ON UPDATE` は呼び出し元が書き込み前に捕捉した `constraint::UpdatedKeyPreImages`
  （更新前の全列値。`record` は同じ id への 2 回目以降の呼び出しを無視し最初の
  値を保持する契約——同じ id を同一文内で複数回記録する呼び出し元は現状無い）と
  現在の参照先行を突き合わせて「旧キー→新キー」が変わった子行を特定する。`id`
  参照は `ON UPDATE` で発火しない（`id` 疑似列は不変）。子テーブルの走査
  （`constraint::scan_child_fk_rows_for_keys`）は、削除・更新で失われた旧キーの
  集合（呼び出し元が先に確定する）に一致する行だけを保持し、一致件数が
  `MAX_REFERENTIAL_ACTION_ROWS` の残り枠を超えた時点で走査を打ち切って `54000`
  を返す（無関係な子行を保持せず、上限判定も収集完了を待たない）。
- 適用（Pass 2。D23）: 対象特定を終えた全 FK を、子テーブル名・参照元列・参照先
  テーブル・参照先列で決まる正準キーの昇順に並べ替えてから適用する（宣言順は
  一切参照しない）。`CASCADE`（`ON DELETE` は子行を削除、`ON UPDATE` は子の FK 列を
  新キー値へ書き換え）・`SET NULL`（FK 列を `NULL` に）・`SET DEFAULT`（FK 列を
  それぞれの列 `DEFAULT`、無ければ `NULL` に）。孫段への連鎖対象特定に使う
  pre-image は必ず Pass 1 の時点のスナップショット（`snapshot_child_rows_
  before_pass2`）から作り、Pass 2 で正準順が先の別 FK が既に書き換えた中間状態は
  使わない（レビュー指摘・PR #1138: 同じ子行を複数の FK が対象にし
  `SET NULL`／`SET DEFAULT` が `CASCADE` より先に適用される場合、中間状態を
  pre-image にすると孫段が本来の旧キーを見失い `23503` になる）。書き込み自体
  （read-merge-write のマージ元）は引き続き「現在の行」を使い、他 FK が既に
  適用した書き換えを正しく引き継ぐ。同じ子テーブルへ複数 FK が action を
  適用していても、そのテーブルの全 FK 適用が終わってから
  `enforce_row_constraints_in_txn`（`CHECK` → UNIQUE → 子自身の FK 参照元側）で
  1 回だけ再検証し、テーブル世代も bump する（TABLE-16 の単一検査点を再利用）。
- 再帰: 子テーブル自身がさらに親であれば、Pass 1・Pass 2 とも完了した後に同じ
  経路で孫段へ連鎖する（`depth` を 1 段ずつ進め、上限は D20）。自己参照では親役・
  子役で同じ行ストアハンドルを同時に持たないよう、走査（読み取り専用ハンドル）→
  適用（書き込みハンドル）→ 次段の再帰、の順に厳密に分離する（redb の
  `TableAlreadyOpen` 回避）。
- `TRUNCATE` は連鎖を起こさない（D18）。

### 計算量（Issue #1071 で索引化）

`crates/engine/src/key_index.rs` の永続キー索引により、参照元側（列参照の
存在確認）・参照先側（被参照確認）とも**テナントの保有行数に比例しない**
判定へ切り替えた（`id` 参照は索引導入前から物理キーの点照会で行数に比例
しない）。

- 索引の形: `(テーブル, 索引名)` で識別する 2 本の redb テーブル（順引き
  `(tenant, key, row_id) -> ()`・逆引き `(tenant, row_id) -> key`。テナントを
  跨いで共有）。索引名は対象列集合から一意に決まり、参照先側（親の被参照列）・
  参照元側（子の FK 列）が同じテーブル・同じ列集合を指す場合は 1 本に集約
  される（自己参照等）。登録簿（`key_index_registry`）は**テナント単位**
  `(table, name, tenant) -> ()`（Issue #1071 レビュー指摘 P0: テーブル単位の
  登録だと 1 テナントの backfill が他の全テナントの索引済み状態まで確定させ
  てしまい fail-open になり得るため）。
- 維持点: `constraint::enforce_row_constraints_in_txn`（書き込み直後）が
  登録済み索引を同期する単一箇所（一意性・`CHECK` 検査と同じ検査点）。
  `DELETE`／`TRUNCATE` は `enforce_referencing_rows_in_txn` が自ら同期・
  消去する。`ON DELETE CASCADE`（Issue #1076）による子行の物理削除は
  `constraint::apply_referential_action` が直接行うため、削除した id を
  同関数から `key_index::sync_rows_in_txn` へ渡して同期する（この同期を
  怠ると、削除済み行の索引エントリが残留し、孫段の列参照 FK による
  `NO ACTION` 事後検証が索引照会で「参照先はまだ存在する」と誤判定して
  違反を見逃す）。
- フォールバック: 索引がそのテナントで未登録（旧 DB・初回参照）の FK・
  テーブルの組み合わせに限り、索引導入前と同一の全行走査で判定し、成功後に
  索引を構築・登録して以後の文から索引経路に切り替える。この構築
  （backfill）は**要求元テナントの行だけ**を 1 回読み、他テナントの行数・
  破損状態には一切触れない（テナント境界節参照）。
- 走査上限（`tenant::MAX_SCANNED_ROWS`）を継承しない理由は変わらない
  （フォールバック走査に限りテナントの保有行数に比例するため、上限を課すと
  索引未構築のテナントが書き込めなくなる fail-closed 過ぎる制約になる）。
- 破損検知: 登録簿にエントリがあるのに順引きテーブルが実在しない状態
  （`ensure_index_in_txn` が両者を同一 write_txn で作成する不変条件が破れた
  破損 DB）は、`redb::WriteTransaction::open_table` が get-or-create で
  `TableDoesNotExist` を返さないため `list_tables` によるテーブル名の明示
  確認で検出し、`CorruptSchema` として fail-closed に拒否する（Issue #1071
  レビュー指摘 P0。黙って空テーブル扱いすると「参照なし」の誤判定で
  `DELETE`／`TRUNCATE` を許してしまう）。
- 同一 write_txn 内で「このテーブルの既存行を削除してから新規行を挿入する」
  呼び出し元（`tenant::replace_typed_rows_by_text_key` のファイル形置換等）は、
  この削除より前に `constraint::prepare_referenced_key_indexes_in_txn` で
  参照先列の索引を backfill しておく契約（レビュー指摘: 自己参照 FK で
  この事前 backfill を省くと、索引の初回構築が削除後の状態から行われ、
  削除された旧行の旧キーが逆引き索引の pre-image に一度も現れず、参照先側
  検査の `lost` 差分に載らないまま検査をすり抜ける。同関数ドキュメント参照）。
- 対象外: `enforce_referencing_rows_in_txn` が呼ぶ
  `catalog::referencing_foreign_keys_in_txn`（このテーブルを参照する FK の
  逆引き）はカタログの**テーブル数**に比例する走査のままで、行数には比例
  しない（索引化は別課題。§対象外・後続候補参照）。
- 参照アクションの連鎖（Issue #1076）は索引化のスコープ外: `propagate_
  referential_actions`（対象特定〔Pass 1〕の `scan_child_fk_rows_for_keys`）は
  索引を使わず、引き続き参照元の同一テナント全行数に比例する時間がかかる
  走査で対象を特定する（保持するメモリは一致した行数〔高々
  `MAX_REFERENTIAL_ACTION_ROWS`〕に有界化されている。無関係な行は一致判定の
  直後に捨てる）。同様に、連鎖で変更した各テーブルの事後検証
  （`verify_no_action_backstop_by_scan`）も、テーブルごとの索引差分を追跡
  していないため索引導入前と同じ全行走査で行う（索引化は元の直接変更テーブル
  の検査に限る。連鎖テーブルの索引化は後続課題）。

## テナント境界（RLS-9・RLS-10 (c)）

- 判定の母集合は同一テナントが所有する**全行**（`Public`／`Private` を問わない。
  RLS 可視集合ではない）。可視スナップショット由来の二次索引・世代整合キャッシュは
  流用せず、生の redb 走査で判定する。
- 走査・点照会のキーはサーバー側導出テナント（`ctx.tenant_id()`）の物理キー空間
  `(tenant, 0)..=(tenant, u64::MAX)` のみで組み立て、他テナントのキー空間に触れる
  分岐を持たない。他テナントだけが持つ参照先は「不在」と同じ結果になり、成否・
  `wire_code`・文言のいずれからも区別できない（`table17_foreign_key.rs` の
  `violation_response_does_not_reveal_other_tenant_parent_rows` で固定）。
- 他テナントの参照元行は参照先の削除・`TRUNCATE` を阻止しない
  （`other_tenant_referencing_rows_do_not_block_parent_changes`）。
- 単一行 `DELETE` で対象行が不在・他テナント所有（`0` 行）の場合は参照先側の検査
  自体を行わない（他テナントの行の有無で処理経路が分岐しない）。
- `DROP TABLE` の `2BP01` はカタログ情報のみで判定し、テナントデータを参照しない。

## COMMIT 時の遅延検査（Issue #1077）

明示トランザクション（SQL-31・TASK-221）中は `sql::transaction::ActiveTxn` に
`written_by_tenant: BTreeSet<(tenant_id, table)>` を持たせ、書き込みのたびに
`SessionTransaction::mark_written(tenant_id, table)`（`core.rs` の INSERT・
TRUNCATE の 2 呼び出し口）で記録する。`SessionTransaction::commit` は
`commit_boundary::commit` の**前**に、この記録集合の各要素について
`constraint::enforce_deferred_foreign_keys_in_txn(write_txn, tenant_id, table)` を
呼ぶ——`table` を子とする `INITIALLY DEFERRED` 宣言と、`table` を親とする他
テーブルの `INITIALLY DEFERRED` 宣言（`referencing_foreign_keys_in_txn` 経由。
v9 対応が前提）の両方について、COMMIT 直前の事後状態を全件検証する
（`constraint::enforce_referencing_rows_by_scan_for_fk` を
`enforce_referencing_rows_in_txn` の索引未登録時フォールバック経路と共有し、
ロジックを 2 か所で重複させない。Issue #1071 の索引化スコープ外——事後状態の
全件検証は差分ベースの索引同期に乗らないため全行走査のまま据え置く）。

- 検査対象範囲は「`written_by_tenant` に現れるテナント × dirty テーブル」の直積
  （呼び出し元が渡す ctx には依存しない。テナント集合は上位集合＝fail-closed）。
  dirty テーブルは `mark_written` で記録した集合と、テーブル世代が確定済みの世代から
  変化したテーブル（`SessionTransaction::dirty_tables`）の和にする（Issue #1179）。
  参照アクション（`CASCADE`・`SET NULL`・`SET DEFAULT`）の連鎖で書き換わった子
  テーブルは文が直接対象にしたテーブルではなく `mark_written` されないが、その子を
  親とする別の `INITIALLY DEFERRED` FK は文単位検査から外れているため、記録だけに
  頼ると COMMIT で違反を見逃す（fail-open）。世代は行を書き換える全経路が bump する
  契約で、連鎖先も bump するため、記録漏れに依存せず検査対象に入る。`mark_written` は
  シグネチャに `tenant_id` を要求し、呼び出し漏れをコンパイル時に検出する。
- 違反時は `write_txn` を drop（abort）し、`SessionState` を `BEGIN` 時点へ復元して
  `Idle` へ戻り `23503` を返す（`session_at_begin` の復元は commit 自体の失敗と
  同じ分岐。COMMIT 後の `ReadyForQuery` は `'I'`）。持続時間上限超過（`54000`）の
  判定は遅延検査より前に行う（既存の順序を維持）。
- 計算量: 子テーブルの当該テナント全行走査（事後状態の全件検証のため索引化
  スコープ外。上記参照）に比例し、COMMIT 中はライタを保持し続ける（親側の
  存在確認は `verify_required_parent_keys` 経由のため索引登録済みなら索引
  照会で済む）。既存の検査と同じく走査上限は設けない（大きなテナントでは
  COMMIT が遅くなるトレードオフとして記録する）。同一トランザクションで複数文が
  同じ `(child, fk)` の組に触れても、`written_by_tenant` はテーブル単位の集合の
  ため検査は高々 1 回で済む——ただし親・子の双方が同一トランザクション内で
  書き込まれた場合、同じ `(child, fk)` の組がそれぞれのループ（子として・親の
  逆引きとして）から 2 回検証されることがある（結果に影響しない冗長な再検証で
  あり、fail-open ではない）。
- COMMIT の検査対象は、`SET CONSTRAINTS ... DEFERRED` を 1 度も受理していない Tx では
  宣言が `INITIALLY DEFERRED` の FK、受理した Tx では `NOT DEFERRABLE` 以外のすべての FK
  （`constraint::DeferredScope`。下記「SET CONSTRAINTS」節）。

## SET CONSTRAINTS（Issue #4242）

`SET CONSTRAINTS { ALL | name [, ...] } { DEFERRED | IMMEDIATE }` で、`DEFERRABLE` な FK の
検査時点を明示トランザクションの中で切り替える。対応ビヘイビア: TABLE-17・TABLE-21・SQL-31・SQL-69
（ポインタのみ。TABLE-21 は受理側へ改訂済み: fandhe-db-spec#78・TASK-354）。

- **状態**: `ActiveTxn.constraint_modes`（`constraint::ConstraintModes`）が唯一の正。`ALL` の指定、
  `(子表の内部キー, FK 名)` ごとの個別指定、`DEFERRED` を 1 度でも受理したかの印 `deferred_ever`
  （単調。`ROLLBACK TO` でも下ろさない）を持つ。実効モードは「`NOT DEFERRABLE` なら常に即時 →
  個別指定 → `ALL` → 宣言」の順で決まる。`ALL` は個別指定を消し、後からの個別指定は `ALL` に優先する。
- **文の途中での参照**: 書き込み経路は `WriteTarget::InTxn(&WriteTransaction)` しか持たないため、
  モードの写しを write トランザクションの frame（`storage::commit_log`）へ置き、
  `FkCheckMode::includes`・MERGE の補完走査が引く。frame も写しも無ければ宣言どおり
  （区間の張り忘れは、即時側は厳しく倒れ、遅延側は COMMIT の検査が拾う。fail-closed）。
  写しは writer 取得時・`SET CONSTRAINTS`・`ROLLBACK TO` で同期する。
- **IMMEDIATE への切り替え**: writer があり書き込み済みなら、切り替え後に即時になる FK
  （`DeferredScope::NowImmediate`）を、書いたテナント × dirty テーブルについて検査する。違反は
  その文が `23503` で失敗し、モードは変えず Tx は `Failed`（savepoint があれば回復可能）になる。
  writer が無ければ検査するものが無いので取得しない。
- **COMMIT**: `deferred_ever` が偽なら宣言が `INITIALLY DEFERRED` の FK、真なら `NOT DEFERRABLE` 以外の
  すべて。個別指定の鍵は同じ Tx の `RENAME`・`SET SCHEMA`・`DROP CONSTRAINT` + 再作成でずれ得るため、
  実効モードだけで対象を決めると素通りする。真のときは広く検査して fail-closed にする（冗長な走査になるだけ）。
- **savepoint**: `WriteMarks` が `ALL`・個別指定を控え、`ROLLBACK TO` で戻す。`RELEASE` は戻さない。
- **寿命**: Tx 内に限る。COMMIT・ROLLBACK・失敗のどれでも `ActiveTxn` と一緒に捨てられ宣言へ戻る。
  Tx の外では PostgreSQL と同じ警告 `25P01` を出して成功し、効果は無い（名前の解決エラーは出る）。
  `SET CONSTRAINTS` は最初の問い合わせとして数えず、後続の `SET TRANSACTION` を妨げない。READ ONLY でも受理する。
- **名前の解決**（`sql::set_constraints`・`catalog::find_constraints_by_name_in_txn`）: カタログを 1 回だけ走査し
  （表の総数では失敗しない。一致した関係の数の上限 `MAX_LIST_TABLES` と、期限・切断の確認点がある。Issue #4550）、
  FK・PK・UNIQUE・CHECK の制約名を照合する。
  対象は `public` と**自テナントの SCHEMA だけ**で、他テナントの schema の relation はキーの段階で捨てる。
  未修飾名は `search_path` の順に見て、最初に一致した schema の同名の制約すべて（複数の表にまたがってよい）。
  修飾名の schema が無ければ `3F000`、一致が無ければ `42704`、`DEFERRED` が `NOT DEFERRABLE` に当たれば `42809`
  （`IMMEDIATE` は黙って受理）。エラー文言は入力した名前だけを載せる。解決は読み取り集合
  （SQL-38 の `read_set`）に記録しない（別セッションの commit で後続の writer 取得が `40001` になる回帰を避ける）。
- **PostgreSQL 17 との照合**: 挙動は PG17 の文書とソース（`AfterTriggerSetState` 周辺）による。
  実機での照合は未実施。
- **名前解決の対象（一時表）**: 自セッションの一時表の PK・UNIQUE・CHECK も引く（`sql::set_constraints::temp_constraint_hits`）。
  未修飾名は暗黙の `pg_temp` として永続の関係より先に見て、修飾名は `pg_temp.<名前>`。一時表は `FOREIGN KEY` を持てない
  ため `DEFERRED` は `42809`、`IMMEDIATE` は受理（検査時点の状態は変わらない）。一時カタログはセッション単位で、
  他セッション・他テナントの一時表は引かない。
- **複数文メッセージ（簡易クエリ）**: PostgreSQL は 2 文以上のメッセージ全体を暗黙のトランザクションブロックにする。
  本実装も `SET CONSTRAINTS` を含む 2 文以上のメッセージ（`BEGIN` 等の制御文・明示 Tx 中を除く）は書き込みの位置に
  よらず暗黙 Tx で実行する（`statement_splitter::plan_multi_statement`）。効果はメッセージの終わりまで、警告 `25P01` は出ない。
  1 文だけのメッセージは Tx の外として警告つきで成功する。
- **RESTRICT**（Issue #4509）: `RESTRICT` と `DEFERRABLE` の併用は受理する（D25・D26）。親側の検査（DELETE・キー UPDATE）は
  `ALL DEFERRED`・名前指定の `DEFERRED` でも文の実行時点で行い、子側の検査は遅延属性に従う。`NOT DEFERRABLE` の名前指定の
  `DEFERRED` は `42809`、`DEFERRABLE` なら受理する。以前に `RESTRICT DEFERRABLE INITIALLY IMMEDIATE` で作った FK は
  `NO ACTION` と区別できないため、読み込み時に `RESTRICT` として扱う（D28。PG の挙動は文書による理解で実機未照合）。
- **既知の差分**: (1) RESTRICT の検査を行の操作の時点でなく文末の事後検証で行うこと（D17）と、D28 の読み替えで `NO ACTION DEFERRABLE INITIALLY IMMEDIATE` の親側が即時になること。 (2) PL/pgSQL 本体・`DO`・`EXECUTE` の中の
  `SET CONSTRAINTS` は受理する（下記「PL/pgSQL・`DO`（Issue #4507）」）。 (3) 個別指定の鍵は `(子表の内部キー, FK 名)`
  （COMMIT の規則で fail-closed）。

### PL/pgSQL・`DO`（Issue #4507）

- 構文は定義時に検証し（不正な形は `42601`）、名前は実行時に解決する。実行は `CorePlHost::run_set_constraints` が
  トップレベルと同じ `execute_set_constraints_in_active_txn`（名前解決・`SessionTransaction::set_constraints`）へ渡す。
  名前は本体を呼んだ側のテナントの範囲だけで解決する（新しい解決経路は無い）。`EXECUTE '...'` も同じ経路。
- 効果は Tx の終わりまで続く（ブロックを抜けても戻らない）。autocommit の `DO`・`SELECT f()` では暗黙 Tx の COMMIT まで。
  `ROLLBACK TO` と、ブロックに入る時点で未書き込みの例外ブロックは `constraint_modes` を入った時点へ戻す。
- `IMMEDIATE` で溜まった違反はその文自身が `23503`（モードは変えない）。Tx は入口で `Failed` になる。
- `GET DIAGNOSTICS ROW_COUNT` は 0、`FOUND` は変えない。文は Tx の文数・持続時間の上限へ 1 文として数える（トップレベルと同じ検査）。
- 揮発でない関数は `0A000`（PG17 と一致）。トリガ関数・`LANGUAGE sql` 関数の本体は `0A000` のまま（受け皿は #3534）。
- 既知の差分: 書き込み済みの Tx で入った例外ブロックの中の `IMMEDIATE` 切り替えの `23503` は、既存の制限（巻き戻せないブロックは
  捕捉しない）により `0A000` で Tx が失敗する（PG は捕捉する。fail-closed 側の差。受け皿は #3534）。
- 本リポには `CREATE PROCEDURE`・`CALL` が無いため、プロシージャ内の `SET CONSTRAINTS` は適用対象外。

## 書き込み経路への結線

参照元側（`enforce_row_constraints_in_txn` 経由。既存の一意性・`CHECK` 検査と同じ
呼び出し点）: `insert_row_unchecked`・`insert_rows_unchecked`・
`insert_typed_row_unchecked`・`insert_typed_rows_unchecked`・
`upsert_typed_rows_unchecked`・`update_row_unchecked`・
`update_row_columns_unchecked`・`update_rows_where_unchecked`・
`replace_typed_rows_by_text_key`（新規チャンク行）。

参照先側（`enforce_referencing_rows_in_txn`）: `delete_row_impl`（単一行 DELETE・
`RETURNING` を包含。実際に削除した場合のみ）・`delete_rows_where_unchecked`・
`truncate_tables_unchecked`（明示トランザクション内の `TRUNCATE` を含む）・
`update_row_unchecked`・`update_row_columns_unchecked`・
`update_rows_where_unchecked`・`upsert_typed_rows_unchecked`（`DO UPDATE`）・
`replace_typed_rows_by_text_key`（置換で消える旧行）。

ファイル形 `INSERT` の違反は `sql::exec::map_incremental_error` を経由するため、
行形の `map_write_error` と同じく `23503` への写像アームを持つ（`_` 節の `XX000` へ
丸めない）。

`catalog.rs` の生書き込み API（`#[cfg(test)]` 限定・production では到達不能）は
一意性検査と同じくこの検査点を経由しない。Issue #1078 で、これら 3 API 自身が
`FOREIGN KEY` を含む制約付きテーブルへの書き込みを fail-closed に拒否するガードを
追加したため、検査点を経由しなくても違反状態は作れない。参照先（親テーブル）側は、
PK／UNIQUE で参照される場合は親テーブル自体が制約付きとしてガードに拒否され、
`id` 疑似列（D1）で参照される制約なしの親でも、生 API は `(tenant_id, id)` キーへの
追加・置換のみで既存の `id` を削除しないため参照元が孤児化することはない。

## エラー・公開 API（BREAKING CHANGE）

- 新設 `wire_code`: `23503`（`FOREIGN_KEY_VIOLATION`。HTTP 409）・`42830`
  （`INVALID_FOREIGN_KEY`。HTTP 400）。`2BP01`・`42809`・`42P01` は既存分類を再利用。
- `ErrorClass::ForeignKeyViolation`・`InvalidForeignKey`（32 → 34 分類）
- `CatalogError::InvalidForeignKey`・`TenantWriteError::ForeignKeyViolation`・
  `SqlSurfaceError::ForeignKeyViolation`／`InvalidForeignKey`
- `ValidatedCreateTable.foreign_keys`（公開フィールド追加）・
  `catalog::ForeignKeyDef`（公開型）・`TableSchema::foreign_keys()`
- SQL 表層 `CREATE TABLE` が `INTEGER`／`BIGINT` 列を受理するようになった
- **Issue #1076 の破壊的変更**: `TenantWriteError::ReferentialActionLimitExceeded`
  （新 variant。`54000`）の追加、`catalog::ReferentialAction`（公開型）・
  `ForeignKeyDef::on_delete()`／`on_update()`（公開メソッド）の追加、`ON DELETE`／
  `ON UPDATE` に `CASCADE`／`SET NULL`／`SET DEFAULT` を宣言できるようになったこと
  （従来 `42601` だった宣言が受理される）、カタログ v9 `fk:` 行の 7 フィールド形は
  旧バイナリでは読めない（decode 時に `CorruptSchema` として拒否される）

- **Issue #4509 の破壊的変更**: `catalog::ReferentialAction::Restrict`（公開 enum への variant 追加）、カタログ v17（旧バイナリでは読めず、
  decode 時に未知の版として拒否される）

いずれの enum も `#[non_exhaustive]` ではない
（`docs/design/error-enum-non-exhaustive-policy.md`）ため、外部クレートの網羅
`match` を破壊しうる破壊的変更として扱う。

Issue #1077（`MATCH FULL`・`DEFERRABLE`）は上記とは異なり非破壊的変更として扱う:
`catalog::ForeignKeyMatch`・`catalog::ForeignKeyDeferrability` は新規かつ
`#[non_exhaustive]`（将来 `MATCH PARTIAL` 等の追加時に呼び出し元の網羅 `match` を
破壊しない設計）で、`ForeignKeyDef` へのフィールド追加は非公開フィールド＋
`with_options` ビルダー方式（既存の `with_checks` と同じ設計）のため
`ForeignKeyDef::new` の呼び出し元は無変更で動く。`TenantWriteError`・
`SqlSurfaceError`・`ErrorClass` への variant 追加もない（`23503`・`42601` の
既存分類を再利用する）。

## NoSQL（HTTP）表層

NoSQL `create_table.constraints[kind=foreign_key].references.on_delete`／
`on_update`（Issue #1148）は、SQL 表層と同じ固定語彙
（`no_action`／`restrict`／`cascade`／`set_null`／`set_default`）から
`ON DELETE`／`ON UPDATE` の固定トークン列へ写像し、同一の実行器
（`validate_create_table_tokens`・`EngineCore::execute_parsed_in_session`）へ
渡す（`crates/wire-server/src/http/query/ddl.rs::referential_action_tokens`）。
そのため宣言時検査の `42830`・連鎖適用後の参照違反 `23503`／409・連鎖上限
超過の `54000`／413 のいずれも NoSQL 表層の実要求から到達する
（`crates/wire-server/docs/nosql-api.md`・`crates/wire-server/tests/
nosql13_ddl.rs`・`crates/wire-server/tests/err4_http_projection.rs` の
`err4_f_foreign_key_violation_reachable_via_*`・
`err4_f_invalid_foreign_key_reachable_via_nosql_create_table`・
`err4_f_referential_action_limit_reachable_via_nosql_delete`）。SQL・NoSQL
いずれの宣言面でも、連鎖適用は engine 側の単一検査点（`constraint` モジュール）
だけが担う（第 2 の実行経路を作らない）。

## 列型が食い違う FOREIGN KEY（Issue #1402・TABLE-19・TABLE-17）

`ALTER COLUMN TYPE` の `INTEGER → BIGINT` が参照元・参照先の片側だけに適用されると、列型が
食い違う FK が永続スキーマ上に生じる。正準キーは型タグ付きのため、境界で読み替えないと
参照先側の検査が素通りする（fail-open）か参照元側で誤検知する。

- **型照合の規則**: `CREATE TABLE`・`ADD FOREIGN KEY` の宣言と永続スキーマの再検証
  （decode・`encode_schema`）は同じ規則で、整数型（`SMALLINT`／`INTEGER`／`BIGINT`）の組は混在を許し
  （Issue #1435・#1560。それ以前は宣言のみ完全一致だった。SMALLINT は PK／UNIQUE／FK 参照元にもなれる）、それ以外の食い違いは `42830`。
- **読み替え**: `constraint::recode_key_for_types` が正準キーを値を保って相手側の型へ
  再エンコードする。参照元の型で作った必須キー（`verify_required_parent_keys`）、参照先の
  失われたキー（`enforce_referencing_rows_in_txn`）、参照アクションの対象特定
  （`collect_action_targets`）の 3 境界で適用し、型が全位置で等しければ恒等（挙動不変）。
  相手側の列に収まらない値は存在し得ないため、参照元側は違反（`23503`）、参照先側は
  対象なしとして扱う。長さ・成分数・タグの不整合は内部矛盾として fail-closed。
- **ON UPDATE CASCADE**: 新しい親キー値を子列の型へ合わせる。子列に収まらない場合は
  副作用なしで `23503` により拒否する（専用の `22003` variant は公開 enum の破壊的変更に
  なるためスコープ外）。
- `id` 疑似列を参照する FK は子列の型で処理済みのため変更なし。
- **REAL／DOUBLE PRECISION（Issue #1434）**: D3 により FK 列になれないため混在状態は生じない。
  宣言面が `42830` で副作用なしであること、REAL の UNIQUE 列を拡大した後の一意性、浮動小数の組の
  読み替えが `Err` になることは `tests/sql_alter_column_type_key_columns.rs` と
  `constraint::tests::recode_rejects_real_double_pairs_fail_closed` で固定している。

## 対象外・後続候補

- ~~`ALTER TABLE ... ADD/DROP CONSTRAINT FOREIGN KEY`・制約名
  （`CONSTRAINT <name> FOREIGN KEY`）~~（Issue #1069 で実装済み。詳細は
  [alter-table-foreign-key-constraint.md](./alter-table-foreign-key-constraint.md)
  参照）
- `SET NULL (col, ...)`／`SET DEFAULT (col, ...)`（列リスト形。Issue #1076）
- `TRUNCATE ... CASCADE` による参照アクションの発火（`TRUNCATE ... CASCADE` 自体は Issue #1644 で実装済みで、参照元の表を空にするだけ。D18）
- ~~`RESTRICT` を `NO ACTION` と区別して永続化すること~~（Issue #4509 で実装済み。D25〜D28）。
  残る差分: `RESTRICT` を行の操作の時点で検査すること（現状は文末の事後検証。D17）
- ~~`SET CONSTRAINTS { ALL | name } { DEFERRED | IMMEDIATE }`~~（Issue #4242 で実装済み。
  下記「SET CONSTRAINTS」節）
- `MATCH PARTIAL`（Issue #1077 のスコープ外。D13）
- `PRIMARY KEY`／`UNIQUE` 制約への `DEFERRABLE`（Issue #1077 のスコープ外）
- `catalog::referencing_foreign_keys_in_txn`（テーブル数比例のカタログ走査）の
  索引化（Issue #1071 の対象外。テーブル数は行数と異なり実運用上小さいため）
- COMMIT 時の遅延検査（`enforce_deferred_foreign_keys_in_txn`。Issue #1077）の
  索引化。事後状態の全件検証という性質上「失われたキー」の差分を持たず、
  索引の増分同期が前提とする差分ベースの判定に乗らないため、索引導入前と
  同じ全行走査のまま据え置く（Issue #1071 の対象外）
- `#[cfg(test)]` の生書き込み API（`catalog.rs`）が索引・制約を迂回する点
  （production では到達不能。Issue #1078）
- NoSQL `references` への `MATCH {SIMPLE|FULL}`・`[NOT] DEFERRABLE`・
  `INITIALLY {DEFERRED|IMMEDIATE}` の露出（Issue #1148 のスコープ外。
  `on_delete`／`on_update` の宣言自体は解消済み）
- `UPDATE ... SET col = NULL` 経由の `MATCH FULL` 検証（SQL 表層の `NULL` リテラルは
  Issue #1524 で受理済み。この経路での `MATCH FULL` テストは未追加）

> Issue #2194 注記: 索引・FK の行参照は rowid 型で扱う（従来方式の表ではバイト列は `id` と同一）。本書の「行の `id`」「物理キー `(tenant_id, id)`」は rowid に読み替える。詳細は [rowid-primary-key-separation.md](rowid-primary-key-separation.md) の §8。
