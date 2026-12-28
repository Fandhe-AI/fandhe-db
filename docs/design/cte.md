# 非再帰 CTE（`WITH` 句）の設計判断

Issue #928・対象ビヘイビア: SQL-29 (b)（TASK-213）。関連ポインタ:
RLS-10 (b)・RLS-7・RLS-8（暗黙適用）。

spec 本文は転記しない（`.claude/rules/spec-confidentiality.md` 準拠）。本ドキュメントは
本リポ側の実装判断・設計記録のみを扱う。

## 概要

CTE を「クエリの中だけで有効な名前なしビュー」として扱い、参照時にインライン
展開する。`docs/design/create-view.md`（TABLE-18・TASK-205、Issue #909）と
同型の設計で、第 2 の SQL パーサー・実行器は作らない。CTE 本文は `CREATE
VIEW` 本文と同一の許可パーサー（`sql::allowlist::parse_view_body`）で検証し、
名前解決は `sql::view::resolve_from` と同じ「内側から外側へ畳み込む」処理を
`sql::cte::resolve_relation` へ切り出して共有する。

## 受理する構文

```
WITH <name> [(<列名>, ...)] AS (SELECT <* | 列名リスト> FROM <table | view | cte> [WHERE <単純述語> [AND ...]])
    [, <name> [(<列名>, ...)] AS (...)]*
<主クエリ: SELECT <* | 列名リスト> FROM <name> [WHERE ...] LIMIT n>
```

- CTE 本文は `parse_view_body` の受理範囲（`USING PLAN`・式項目・UDF 呼び出し述語は `42601`。
  `LIMIT`・`ORDER BY` は #1862、集計・窓は #1863 の追記節で受理）に加え、本文内の `;`
  （`Token::Punct(';')`）も明示的に拒否する。`parse_view_body` が使う
  `expect_end_of_statement` は末尾の単一 `;` を許容してしまうため、CTE の
  括弧内トークン列に対しては呼び出し前に別途検査する。
- 主クエリは広域取得（SQL-15。`ParsedSelect::Scan`。スカラー `ORDER BY`・`OFFSET`
  を含む）と、Issue #1191 で追加した集計 SELECT（`GROUP BY`／`HAVING`／`ORDER BY`／
  `SELECT DISTINCT` の脱糖形を含む）を受理する。集計主クエリは `build_scan_from_resolved`
  の兄弟 `build_aggregate_from_resolved` で `ValidatedAggregate` へ畳み込み（CTE の
  `WHERE` は主クエリの `WHERE` の前へ合成）、集計引数・グループキー・`GROUP BY` 列・
  `WHERE` は CTE の公開列集合に収まることを `sql::view::check_aggregate_columns_within_view`
  で検査する（範囲外は `22000`）。`HAVING`・集計 `ORDER BY` は SELECT リストの出力名を
  指すため列検査の対象外。順位付き（`ORDER BY <ベクトル>`／`USING PLAN`）は明示的な
  メッセージで `42601` に拒否し、`WITH` 句を剥がして後段へ流すことは絶対にしない
  （同名の実テーブルを黙って読む危険があるため）。
- CTE 名の重複は `42601`。データ変更 CTE（`WITH x AS (DELETE
  ...)` 等）は本文の構文・名前・`RETURNING` の公開列までを受理する。最上位の文として、副文を主クエリが読む形と、
  副文を読まず実表等を読む形を書き込み経路で実行し（全副文と主クエリは文の開始時点の状態を読む。
  SQL-63・Issue #1876・#1877）、それ以外の形・読み取りの入口（cursor・COPY・ビュー・CTAS 等）は
  固定 `0A000` で止める
  （[data-modifying-cte.md](data-modifying-cte.md)）。
  `WITH RECURSIVE` は本経路に流さず `sql::recursive_cte` へ分岐する
  （構造検証の `42P19`・評価未実装の `0A000`。[recursive-cte.md](recursive-cte.md)）。
- 定義数上限（`MAX_CTE_DEFINITIONS = 16`）・連鎖の深さ上限
  （`MAX_CTE_NESTING_DEPTH = 4`）はハード上限（＝既定値）で、起動フラグ
  `--max-cte-definitions`・`--max-cte-nesting-depth` により下げられる
  （Issue #1552。[nesting-limits-cli.md](nesting-limits-cli.md)）。超過はいずれも `54000`。加えて、CTE 名の
  解決回数を「1 回のトップレベル呼び出し（1 つの CTE 定義の事前検証、または
  主クエリの解決）」単位でリセットするカウンタ（`MAX_CTE_REFERENCES = 32`。
  将来 JOIN が入ることに備えた明示的な上限）も超過時は同じく `54000`。この
  3 つは独立の上限ではなく、深さ上限が 1 回の呼び出し系列の長さを構造的に
  `MAX_CTE_NESTING_DEPTH + 1` 段に抑えるため、参照回数上限は現状の単一
  リレーション解決では実質到達しない（Issue #928 レビュー指摘: 文全体で
  1 つのカウンタを共有する実装は、事前検証ループが各定義のチェーンを
  再帰的に辿るたびに参照回数が累積し、定義数・深さのどちらも上限内の
  有効なクエリを誤って拒否する不具合があったため、呼び出し単位のリセットに
  修正した）。
- 拡張クエリプロトコルの `$n` を含む `WITH` 文は一律 `42601`（カーソルと同じ
  fail-closed 方針。理由は下記「対象外」節）。

## 名前解決（PostgreSQL と同じ意味論）

CTE 名はカタログのテーブル・ビューを隠す。i 番目の CTE の本文から見えるのは
0..i-1 番目の CTE だけで、見つからなければ `sql::view::resolve_from`
（ビュー→テーブル）へ進む。この可視範囲の境界により、自己参照・循環は構造的
に作れない（自己参照に見える名前は同名の実リレーションへ解決される。
`sql29_cte.rs::cte_name_hides_real_table_of_the_same_name` で固定）。

## 展開方式（検証段階でのインライン展開）

`sql::allowlist::validate_sql_tokens` に `WITH` 分岐を追加した。

- `parse_with_clause`（`Parser` のメソッド）が CTE 定義列を切り出し、各本文を
  `parse_view_body` で検証する。括弧の対応取りは `COPY (<SELECT>) TO STDOUT`
  と共有する `split_parenthesized` を再利用する。
- `sql::cte::resolve_relation` が CTE 名の解決を行い、一致すれば本文の FROM を
  再帰的に解決してから `sql::view::check_columns_within_view` で列スコープを
  検証し、内側の述語を先頭に置いて合成する。一致しなければ `sql::view::
  resolve_from` へ委譲する。
- ビュー・CTE いずれの解決結果（`sql::view::Resolved`）も、新設した
  `build_scan_from_resolved`（`sql::allowlist` 内、`validate_sql_tokens` の
  `Statement::Scan` 分岐と `WITH` 分岐の双方から呼ぶ）へ合流させ、
  `ValidatedScan` を組み立てる。これにより VIEW の既存の挙動をビット単位で
  変えずに CTE 経由の畳み込みと処理を共有する。
- 参照されない CTE も含め、すべての定義本文の FROM を検証する（決定性・
  fail-closed のため。構造検証・存在確認を省略しない）。

## RLS-10 (b)・RLS-7・RLS-8 の不変条件

`sql::cte::CteDef` は `tenant_id`／`PolicyContext`／作成者の情報を一切保持
しない（CTE はクエリ実行のたびに使い捨てで、カタログに永続化すらされない）。
畳み込み後の文は、参照した**セッション自身**の `PolicyContext` を使う既存の
実行経路（VIEW と共有する `build_scan_from_resolved` → `Statement::Scan`）
でしか評価されないため、作成者・他テナントの可視性が引き継がれることは構造
的に起こらない（`sql29_cte.rs` で 3 テナント対照検証済み）。

## 行数上限が構造的に満たされる根拠

CTE は原則として実体化しない（インライン展開。明示 `MATERIALIZED` の具体化経路だけは
末尾の「Issue #1860 追記」節の上限に従う）。主クエリ（`ParsedSelect::Scan`）の
`LIMIT` は既存の許可リストが `1..=MAX_SEARCH_K` に制限しているため、CTE 経由
でも直接クエリと同じ行数上限が構造的に適用される。CTE 自身が返す「中間結果」
という概念は実行時に存在しない（畳み込み後は基底テーブルへの `WHERE` 述語の
連言になる）。

## 対象外・申し送り

- サブクエリ、集合演算（別 Issue の対象）。CTE を JOIN の入力にする併用は Issue #1861 で対応済み
  （セッションの最上位 SELECT の入口に限る。末尾の「Issue #1861 追記」節）。
- 順位付き（`ORDER BY <=>`／`USING PLAN`）の主クエリで
  CTE を参照すること（VIEW と同じスコープ縮小。集計は Issue #1191 で対応済み。
  ベクトル順位付き主クエリはキャッシュ・precision 契約への影響が未検証のため
  fail-closed で `42601` を維持した）。
- 拡張クエリプロトコルで `WITH` 文に `$n` を束縛すること。`sql::params::
  validate_param_positions` の等価述語判定（パターン 4）はトークン列上の
  位置だけで許可位置を判定するが、CTE を含む文では CTE の `WHERE` 述語が
  主クエリの述語の前へ挿入される（`build_scan_from_resolved`）ため、束縛時に
  `$n` の対応先が組み立て後の述語列とトークン列上の位置とでずれる恐れがある。
  この対応ずれを解消してから別 Issue で扱う。
- `WITH RECURSIVE` の評価（構文・構造検証は受理済み。[recursive-cte.md](recursive-cte.md)）。
- NoSQL（HTTP）表層での CTE（SQL-28〜30 は非対応のまま）。

## Issue #1857 追記: 列名リスト（SQL-62 (2) ポインタ）

`WITH <name>(a, b) AS (...)` を受理し、CTE 本文の出力列へ先頭から順に名前を付け直す。

- 実現方式はビューの列別名（TABLE-41）と同じ「公開名 → 物理名」の対応表（`column_map`）。
  読み取りは `parse_optional_view_column_aliases`、適用は `sql::view::apply_column_aliases` を
  ビューと共有し、第 2 の実装は持たない。外側の `WHERE`・`ORDER BY`・集計は別名で書け、
  元の名前は公開列の外として既存の列スコープ検査で拒否される。
- リストが出力列より短いときは残りを元の名前のまま受理し、**長いときだけ `42P10`**
  （PostgreSQL 17 と同じ。エラーコードの対応は `docs/spec/04-behavior/error-format.md`）。
  文言には利用者が書いた CTE 名と件数だけを含める。
- 参照されない CTE も事前検証ループで同じ検査を受ける（長すぎるリストは参照の有無に関係なく `42P10`）。
- リスト内の重複は構文段で `42701`、短いリストの別名が残りの元の列名と重なる場合は `42702`、
  空リスト `()` は `42601`、件数超過は `54000`。PostgreSQL は重複を参照時の曖昧エラーにするが、
  本実装は fail-closed 側に倒して早期に拒否する（差分）。
- CTE の連鎖（`WITH a(x) AS (...), b AS (SELECT x FROM a) ...`）では内側の対応表を伝播する。
  従来の「列別名付きビューを CTE から参照すると `0A000`」は外し、同じ伝播で受理する。
  段の `WHERE` は内側の公開名で検査してから物理名へ書き換える。
- 疑似列 `id` に別名が付く形（`WITH c(x) AS (SELECT * FROM t)`）を外側の述語で参照すると、
  ビューの列別名と同じく `0A000`（fail-closed）。投影だけなら受理される。
- 元の名前での参照は本実装では既存の列スコープ検査の結果（`42703` 相当）に従う。
- RLS-10 (b) の不変条件は不変。`CteDef` は列名の写像だけを追加で持ち、テナント情報を持たない。

## Issue #1858 追記: `MATERIALIZED`／`NOT MATERIALIZED`（SQL-62 (3) ポインタ）

- `WITH x AS [[NOT] MATERIALIZED] (<body>)` を構文として受理し、`parse_with_clause` が読み捨てる。
  `CteDef` は変更せず、実行経路にも渡さない。現行の CTE は常にインライン展開されるため、
  指定の有無で結果は変わらない（ビュー本文内の CTE にも同じく適用される）。
- `NOT` の後に `MATERIALIZED` が無い形・重複指定・括弧なし・`AS` より前や本文の後ろへの指定は `42601`。
- 既知の差分: 引用識別子 `"MATERIALIZED"` も識別子トークンとして受理される（PostgreSQL は構文エラー）。
  既存の文脈キーワードと同じ扱いで、受理側に緩いだけで安全性に影響しない。
- 実際に一度だけ評価する実体化は対象外（別項目）。

## Issue #1860 追記: 具体化経路（SQL-62 (1)(3)(5)(6) ポインタ）

- 発火条件: セッションの最上位 SELECT の入口（`validate_session_sql_tokens`）で、明示 `MATERIALIZED`
  の CTE を主クエリの FROM が**直接**参照するときだけ。指定なし・`NOT MATERIALIZED`・
  ビュー本文・cursor・COPY・`INSERT ... SELECT`・CTAS・サブクエリ内側の再検証は従来のインライン展開
  （結果は同じ）。CTE 連鎖の内側は `MATERIALIZED` でもインライン合成する（文単位の保持は #1861）。
- 方式: 第 2 の実行器は作らず、既存の評価後射影形ビュー経路（`Statement::BufferedView`）を再利用する。
  本文を先行 CTE をインライン合成した 1 つの `Statement::Scan`（`LIMIT` なし＝暗黙上限つき）にし、
  主クエリの射影・`WHERE`・`ORDER BY`・`LIMIT`・外側集計を評価済みの行に適用する。`CteDef` は
  評価方式のヒントだけを追加で持ち、テナント情報を持たない。
- エラー契約: 先に従来のインライン解決・畳み込みを通して列スコープ等の検証を行い、失敗はそのまま返す。
  外側が評価後射影形として受理できない形（式投影・UDF 述語・サブクエリ・`WITH TIES` 等）は
  インライン展開へフォールバックする（現行の本文形ではインラインと結果が等しい）。
- スナップショット・RLS: 本文は参照したセッション自身の `PolicyContext`・外側と同一の `read_txn`
  で評価される。具体化結果は文の実行中のスタック上にだけ存在し、文の終了で破棄される
  （他の文・他セッションとは共有しない）。
- 上限: 本文は呼び出し段の `--max-result-rows` で実行し（ビュー本文は従来どおり既定値）、可視行が
  上限を超えたら黙って切り詰めず `54000`。判定は RLS 適用後の可視行だけで行い、他テナント行の
  存在は漏れない。Describe と Execute は同じ上限を使う。
- 対象外: 同一 CTE の複数回参照時の 1 回評価・JOIN 入力・指定なし CTE の既定の具体化は #1861、
  本文の `LIMIT`／`ORDER BY` は #1862 で対応済み（下の「Issue #1862 追記」節）、本文の集計・窓は #1863 で対応済み（下の「Issue #1863 追記」節）。`EXPLAIN` での表示は対象外。

## Issue #1861 追記: CTE を JOIN の入力にする（SQL-62 (1)(3)(5)(6) ポインタ）

- 発火条件: セッションの最上位 SELECT の入口（`validate_session_sql_tokens`）で、`WITH`（非再帰）の
  主クエリが JOIN の形のとき。FROM の各リレーションを**カタログより先に**大文字小文字を区別せず CTE 名と
  照合する（CTE は同名の表・ビューを隠す）。CTE を 1 つも参照しない JOIN は通常の JOIN として返す。
  ビュー本文・COPY・CTAS・`INSERT ... SELECT`・サブクエリ内側・`EXPLAIN` は従来どおり `42601`。
  `DECLARE CURSOR` の内側は cursor 専用の評価モードで JOIN 主クエリだけを受理する（Issue #3176。
  予算はカーソル残容量で縛る。tail CTE・具体化・派生表・再帰は cursor では従来どおり。
  [sql-cursor.md](sql-cursor.md)）。
  データ変更 CTE を含む文は、検証を通した後に固定 `0A000`（SQL-63 の契約）で止める。
- 評価計画: `ValidatedJoin` に `cte_inputs`（`pub(crate)`。`None` なら従来の JOIN）を足し、到達できる CTE を
  slot（`Scan` 起点＝実表を読む本文、`Derived` 起点＝別 CTE の評価済みの行へ層を重ねる本文）にする。
  新しい `Statement` の variant は足さない（公開 enum を壊さない）。`collect_join_tables` は CTE の
  リレーションを含めず、同名の実表を黙って読む経路を作らない（schema 欠落は `Internal`＝fail-closed）。
- 評価方式（結果は方式で変わらない）: 参照数は主クエリの FROM からの参照と、到達できる CTE 本文の FROM
  からの参照の合計。`MATERIALIZED` は共有、指定なしは参照数 2 以上で共有（PostgreSQL と同じ既定）、
  `NOT MATERIALIZED` は共有せず参照ごとに評価する。共有する slot の本文は文内で 1 回だけ評価し、
  CTE→CTE の連鎖の内側も文単位で保持する。単一表の主クエリ（Issue #1860 の経路）での連鎖は、構造上
  1 回しか参照されずインライン合成でも評価は 1 回で結果も等しいため据え置く。
- 側入力: JOIN の側スキャン（プッシュダウン済みの述語・側投影）を、評価済みの行へ
  `view_buffered::plan_rows_layer`／`apply_rows_layer`（評価後射影形ビューの外側と同じ束縛・評価の規則）で
  適用する。JOIN はビュー入力（インライン合成の側スキャン）に未対応のため、方式指定にかかわらず
  すべての CTE リレーションを評価済みの行の側入力にする。側入力は `JoinBudget` と `max_input_rows` に
  課金する（自己結合では行を複製し 2 回分）。
- メモリ予算（PR #2729 指摘対応）: CTE 本文の評価結果・共有キャッシュへの保持・参照ごとの複製・
  `Derived` の層適用は、後続の JOIN と共有する文全体の 1 つの `JoinBudget` へ**確保の前に**計上する
  （`Scan` 起点の本文は走査へ残予算を上限として渡し、生成中に打ち切る）。側入力は所有権ごと渡して
  消費し、複製を作らない。層（導出・側スキャン）の出力行は、射影の出現回数（同じ列の複数回選択を含む）から
  `OuterPlan::rows_output_bytes` で見積もり、適用の前に `JoinBudget::charge_layer_output`（唯一の入口）で計上する。超過は `54000`。独立した既定予算を複数持たない。
- 導出できない層: 本文が先行 CTE を読むのに層（`WHERE` の UDF・`ILIKE` 等）を評価後の行へ導出できない形は、
  親をインライン合成すると親が slot とは別に基底表から再評価され `MATERIALIZED` の文内 1 回評価・可視行上限を
  迂回するため、評価前に固定文言の `0A000` で拒否する。
- 行 `id`（符号なし）: CTE が公開した `id`（別名含む）の列は、側述語・導出層では `plan_rows_layer` が
  `NUMERIC` 相当（`u64` を損失なく評価）で束縛し、JOIN の束縛器は疑似列 `id` と同じ扱い（型なし）で
  `ColumnMeta::Id`／`AliasedId` として公告する（`int8` へ丸めない）。この列への集計は `0A000`。
  リテラルの束縛も同じ型で揃える: `CteIdColumns` を唯一の情報源に、側述語の事前束縛（`bind_side_scans`）と単一
  リレーションの残余述語（`build_residual`）は `plan::cte_id_binding_schema` の numeric 型で束縛し、残余の評価は
  `u64` のセルを numeric へ写す（`i64` を経由しない）。結合キー・列同士の比較は整数クラスのまま。
- 合成スキーマ: slot の結果列（列名リスト適用後）から `RowIdentity::Allocated` のスキーマを作る。暗黙の
  疑似列 `id` を持たないため、`*` は CTE の公開列だけを展開し、`c.id` は本文が公開した `id` 列にだけ
  解決される。疑似列 `id` の結果列は `BIGINT` の実列として載せるが、セルは `u64` のまま（結合キーでは整数クラスで比較され、
  `i64::MAX` 超でも誤比較しない。公告・束縛は下の「行 `id`」項）。Execute と Describe は同じ `join::cte_schema` で作る。
- fail-closed（`0A000`、固定文言）: 非バイト列順の照合（ICU）の列を持つ表を読む CTE（照合は評価済みの行へ
  運ばれず、インラインへ退避する経路が無いため）、重複した列名を返す本文、型を持たない列。
  VECTOR／ARRAY 列は素通しでき、キー・述語での参照は既存の JOIN 束縛の規則で拒否される。
- 上限: slot の本文は呼び出し段の `--max-result-rows` で実行し、可視行が超えたら黙って切り詰めず `54000`
  （SQL-62 (5)）。外側の述語がプッシュダウンされないため、PostgreSQL のインライン展開より早く `54000`
  になりうる。判定は RLS 適用後の可視行だけで行う。
- スナップショット・RLS: slot は参照したセッション自身の `PolicyContext`・同一の `read_txn` で評価する。
  保持した行は文の実行関数のローカル変数だけに置き、文の終了で破棄する（他の文・他セッションとは共有しない）。
  明示トランザクション内では同じトランザクションの未 commit の書き込みを読む（dirty 判定は文全体）。
- Describe: 本文は実行せず、slot の結果列だけを導出する（`Scan` は広域取得の Describe、`Derived` は層の計画）。
- 一時表: 本文が一時表だけを読む文は一時コアで実行し、永続表と混在する文は従来どおり `0A000` で拒否する。
- 観測: 本文の評価回数は結果から観測できないため、`EngineCore::materialized_cte_eval_stats`
  （`VectorCore` trait 外の固有 API。テナント ID・行数を含まない）で「記憶域に対する本文の実行回数」を
  公開する。`Derived` の導出は数えない。
- 対象外: 派生表の個別仕様（FROM の部分クエリ。構文受理と解決は #1865、実行は #1866、JOIN 入力は #1867。各追記節参照）、
  主クエリのサブクエリからの CTE 参照、集合演算の主クエリ、`EXPLAIN` での具体化の表示、NoSQL 表層、
  JOIN 入力の非共有 CTE への述語プッシュダウン。

## Issue #1862 追記（SQL-62 ポインタ）

CTE 本文の `ORDER BY`（スカラー列・式・序数キー）・`LIMIT`・`OFFSET`（`FETCH FIRST n ROWS ONLY` は
`sql::fetch_clause` が `LIMIT` へ正規化）を受理する。本文に `ORDER BY`／`LIMIT`／`OFFSET` を持つ CTE を
tail CTE と呼ぶ（`CteDef.tail`）。関連: SQL-34（暗黙上限・`54000`）・RLS-10 (b)。

- 受理範囲: 本文の頭部は従来と同じ（`*`／列名投影・単一 relation・単純 `WHERE`）に tail を足したもの。解析は
  `parse_view_body` が失敗し、深さ 0 に tail の語があるときだけ `parse_select_shape` で再解析し、`WHERE` の
  判定表は `check_view_body_predicates` を `parse_view_body` と共有する。
- インラインへ戻さない: インライン展開は本文の `LIMIT` を表現できず、畳み込むと黙って落ちて誤結果になる。
  tail CTE は常に具体化経路で評価し、`cte::resolve_relation` が tail CTE のインライン解決を固定 `0A000`
  で拒否する（1 箇所のゲート）。
  - 単一表の主クエリ: セッション最上位 SELECT が直接参照すると、`[NOT] MATERIALIZED` によらず
    `Statement::BufferedView`（`MaterializedCte`）で評価する（`tail_cte_statement`）。`NOT MATERIALIZED` でも
    具体化するのは PostgreSQL との差分（結果は等しい）。外側が評価後射影形として受理できない形は、
    インラインへ戻らずそのままのエラーを返す。
  - JOIN の主クエリ: slot（`CteSlotSource::Scan`）の本文に tail を載せる。tail CTE が先行する非 tail CTE を
    読む形（`Derived`）は導出層に `ORDER BY`・`LIMIT`・`OFFSET` を載せる。
- 上限・RLS: 本文は参照者自身の `PolicyContext`・同一の `read_txn` で評価し、`LIMIT` は RLS 適用後の可視行に
  掛かる（RLS-10 (b)）。`LIMIT` なし（`ORDER BY` のみ・`OFFSET` のみ）の本文は暗黙上限で評価し、可視行が
  `--max-result-rows` を超えたら `54000`。本文 `ORDER BY` のキーは FROM の公開列に限定する（非公開列を
  並べ替えの oracle にしない。参照されない CTE にも適用）。
- JOIN の導出層（`Derived`）の制限: 本文が `SELECT *` で序数 `ORDER BY`（`ORDER BY 1`）を使う形は、親の
  結果列が評価前に確定しないため固定 `0A000`（列名を明示した本文、または単一表の主クエリでは序数も使える）。
  `LIMIT` なしの導出層は単一表経路と同じく `OFFSET` 適用後の件数で上限を判定する（親が他の読み手と共有されない
  ときだけ、親の暗黙上限を `OFFSET` 適用前は hard cap まで緩め、JoinBudget で抑える）。
- 外側に `ORDER BY` がなければ外側の順序は保証しない（PostgreSQL と同じ）。外側の `WHERE` は本文の `LIMIT`
  の後に適用される。
- 拒否: tail CTE を別の CTE が読む連鎖・インライン専用の文脈（ビュー本文・cursor・CTAS 等）での参照・データ
  変更 CTE を含む文での参照は固定 `0A000`。本文のベクトル順位付け・集計・窓・式投影・サブクエリは `42601`、
  `WITH TIES` は `0A000`。
- 対象外: tail CTE の連鎖、インライン専用の文脈での参照、`EXPLAIN` での表示、NoSQL 表層。

## Issue #1863 追記（SQL-62 ポインタ）

CTE 本文の集計・`GROUP BY`・`SELECT DISTINCT`・ウィンドウ関数を受理する。関連: SQL-34（暗黙上限・
`54000`）・RLS-10 (b)。

- 受理範囲と解析: `parse_view_body` が失敗した本文を、まず集計形か判定する（先頭項目が集計関数・
  `GROUP BY`・トップレベルの `HAVING`・`DISTINCT` 修飾子。述語は通常 SELECT の入口と共有）。集計形は
  `parse_aggregate_shape`／`parse_distinct_shape` で解析して `CteBody::Aggregate` にする。ウィンドウ項目
  （`) OVER (`）を持つ本文は #1862 の `parse_select_shape` 再解析に載せ、窓項目を `CteBodyTail.window_items`
  に詰める（`ORDER BY`／`LIMIT` の語が無い窓本文も `tail` を持つ）。`WHERE` は単純形のみ
  （`check_view_body_predicates`）。
- インラインへ戻さない: 集計・窓は外側の `WHERE` を基底表へ合成すると意味が変わるため、tail CTE と同じく
  常に具体化経路で評価し、インライン解決は `cte::resolve_relation` が固定 `0A000` で拒否する
  （`CteDef::requires_materialization`）。単一表の主クエリは `forced_cte_statement` が
  `Statement::BufferedView`（`MaterializedCte`）を組む（本文は集計なら `Statement::Aggregate`、窓なら窓項目つきの
  `Statement::Scan`）。
- 上限・RLS: 本文は参照者自身の `PolicyContext`・同一の `read_txn` で評価し、集計値・窓の値は可視行だけから
  計算される（RLS-10 (b)）。`LIMIT` なしの本文は暗黙上限で、可視行（集計ならグループ数）が
  `--max-result-rows` を超えたら `54000`。集計引数・`GROUP BY` キー・窓の `PARTITION BY`／`ORDER BY` は
  FROM の公開列に限定する（`22000`／`42703`。参照されない CTE にも適用）。
- 列名リスト: 集計・窓の本文は `compose` を通さず、出力列数から静的に検査する（リストが長ければ `42P10`、
  改名後の重複は `42702`）。参照の有無によらない。
- JOIN の入力: 窓本文は slot（`CteSlotSource::Scan`）に載せられる。集計本文は集計の実行器が JoinBudget の
  バイト予算（確保前の計上）を受け取れないため固定 `0A000`。先行 CTE を読む窓本文（導出層）も `0A000`。
- 拒否: 集計・窓 CTE を別の CTE が読む連鎖・インライン専用の文脈・データ変更 CTE を含む文での参照・
  `WITH TIES` は `0A000`。式項目・`GROUPING SETS`／`ROLLUP`／`CUBE`・式の `GROUP BY` キー・`HAVING` 内の
  集計呼び出し（`WITH` の主クエリ・ビュー本体と同じ制限。集計値の絞り込みは外側の `WHERE` で行う）・窓と
  `GROUP BY` の併用・ベクトル順位付けは `42601`。
- 対象外: 集計 CTE の JOIN 入力、連鎖、インライン専用の文脈、式項目／`GROUPING SETS`、窓の導出層、
  `EXPLAIN` での表示、NoSQL 表層。

## Issue #1865 追記: 派生表の構文受理（SQL-62 ポインタ。親 #1864）

`SELECT ... FROM (SELECT ...) [[AS] 別名 [(列名, ...)]]` の構文を受理し、別名と列名リストを静的に解決する
（`sql::derived_table`）。実行（外側の WHERE・投影・ORDER BY からの参照と RLS 適用）は #1866、JOIN 入力・
入れ子・深さ上限・EXPLAIN は #1867 の担当で、本 Issue では検証を通過した文を単一のゲートで固定文言の
`0A000` で止める（`derived_table::execution_unsupported`。#1866 はこの呼び出しを置き換える）。

- 方式: 前置き抽出。深さ 0 の FROM 句から派生表を検出して本文を切り出し、外側のトークン列では内部名
  （`?derived<n>`。`validate_identifier` を通らず利用者が書けない）のプレースホルダ 1 トークンへ置き換える。
  深さを追わない既存の検出器（`GROUP BY`／`OVER` の走査）が内側を見て誤振り分けしないよう、他の判定より前に行う。
- 発火する入口: セッション最上位の `SELECT`（`validate_sql_tokens_impl`）と非再帰 `WITH`（`validate_with_statement`）の
  `AllowMaterialize` のみ。ビュー本文・cursor・COPY・CTAS・サブクエリ内側・`EXPLAIN`・`WITH RECURSIVE`・
  深さ 0 に集合演算子を持つ文は従来どおり `42601`。
- 位置: `FROM`・`JOIN`・FROM 句内のカンマの直後。`LATERAL` は固定 `0A000`（実行方式の設計は [lateral-derived-table.md](lateral-derived-table.md)）。
- 本文の解析・検証は CTE と共有する部品（`parse_cte_select_body`・`validate_cte_definition_at`）。
  `WITH` の主クエリの派生表からは先行する CTE が見える。派生表どうしは互いに見えず、1 件ずつ独立に検証する。
  データ変更 CTE を含む文は解決の前に固定 `0A000`（書き込みを発生させない）。
- 列名リスト: 件数上限（`54000`）・重複（`42701`）・空（`42601`）は CTE と共通。別名なしの列名リストは `42601`。
  出力列より長いと `42P10`（`table "<別名>" has N columns available but M columns specified`。
  `SqlSurfaceError::DerivedTableColumnListTooLong`）、短いと残りは元の名前。改名後の重複は `42702`。
- 判定順序: 字句 → 抽出（`42601`・LATERAL の `0A000`）→ 本文の構文（`42601`）→ 解決（`42P01`／`42703`／`22000`／
  `42P10`／`42702`）→ ゲートの `0A000`。外側の文の構文検証は #1866。
- 入れ子の派生表は本 Issue 時点では本文パーサーが `42601`（#1867 で受理と `54000` を扱った。下記追記節）。同一 FROM 句の別名重複は `42601`。
- RLS-10 (b): 型はテナント・`PolicyContext` を持たず、エラーは行・テナントに依存しない。

## Issue #1866 追記: 派生表の実行（SQL-62 ポインタ。親 #1864）

先行 Issue #1865 の固定 `0A000` のゲートを実行経路へ接続した。`SELECT ... FROM (SELECT ...) [[AS] 別名 [(列名, ...)]]` の
うち **FROM 直後の派生表 1 件で、外側が JOIN／カンマ区切りでない文**を実行する。それ以外（JOIN／カンマ位置・
2 件以上）は従来どおり固定 `0A000`（#1867 の担当）。入れ子・深さ上限・`EXPLAIN`・`LATERAL` も本 Issue の対象外。

- 方式: 派生表を「名前を利用者が書けない合成 CTE 1 件（`?derived1`）」として扱い、単一表 `WITH` 主クエリと
  同じ部品（`allowlist::single_relation_main_over_ctes`）へ流す。本文が単純形ならインライン展開、
  `ORDER BY`／`LIMIT`／`OFFSET`・集計・窓を含むなら具体化（`BufferedView`・`MaterializedCte`。
  `LIMIT` なしは `--max-result-rows` 超過で `54000`）。第 3 の実行器は作らない。
- 外側のトークン列には、プレースホルダの直後に別名を暗黙別名の形で残す（`t.col` の修飾参照を既存の
  修飾列正規化が解決する）。列名リストは合成 CTE の `column_aliases` が適用する。別名なしの派生表は
  非修飾参照のみ可（修飾参照は `42P01`）。別名が実表・CTE 名と同じでも実表は読まれない。
- スコープ: `WITH` では利用者の CTE の後ろへ合成 CTE を付けるため、本文から先行する CTE が見え、
  利用者の CTE からは派生表が見えない。データ変更 CTE との併用は解決の前に固定 `0A000`（変更なし）。
- `$n`: 内側の述語が外側の前へ合成され `validate_param_positions` の位置判定とずれうるため、派生表を含む文の
  `$n` は `42601` で一律拒否（`derived_table::contains_derived_table`。`WITH`・JOIN と同じ fail-closed）。
- RLS-10 (b): 内側のスキャンは参照したセッション自身の `PolicyContext`・同一 `read_txn` で評価され、
  具体化・集計・上限判定は RLS 適用後の可視行だけに掛かる。型・合成 CTE はテナント情報を持たない。
- 既知の差分: 一部のエラー文言は WITH 前提（`WITH does not support ...`）のまま派生表の文にも出る
  （SQLSTATE は正しい）。外側の `WHERE x IN (SELECT ...)` は CTE の主クエリと同じく `42601`。

## Issue #1867 追記: 派生表と JOIN の組み合わせ・深さ上限（SQL-62 ポインタ。親 #1864）

派生表を JOIN／カンマ区切りの入力にでき、本文に派生表を入れ子にできる。第 3 の実行器は作らず、#1866 と同じく
派生表は名前を利用者が書けない合成 CTE（`?derived<番号>`）として扱う。

- 振り分け（`derived_table::build_statement`）: 派生表 1 件・`FROM` 直後・外側が JOIN でない文は従来の単一表
  経路。それ以外（派生表と実表・派生表どうしの JOIN、カンマ区切り、2 件以上）は `WITH`＋JOIN 主クエリ経路
  （Issue #1861 の `allowlist::validate_with_join_main`）へ、利用者の CTE ＋合成 CTE をスコープとして流す。
  slot の評価・RLS・`JoinBudget`・`--max-result-rows` はこの経路の契約をそのまま引き継ぐ。
- JOIN パーサー（`parse_join_relation`）は合成名（`derived_table::is_derived_placeholder`）だけをカタログ検証の
  対象外にする。字句解析器は `?` を含む識別子を作らず引用形も受理しないため、利用者が書く経路はない（テストで固定）。
- 別名なしの派生表は、複数リレーションの FROM では固定 `0A000`（公開名が内部名になるため）。単一 FROM では
  従来どおり受理する。PG 17 は JOIN 入力でも受理するため既知の差分。
- 入れ子: 本文の FROM の派生表を再帰的に切り出し、内側の合成 CTE を外側より前に積む。プレースホルダの番号は
  文全体で一意。本文側では別名を残さないため、本文内で内側の別名による修飾参照（`x.col`）は `42601`
  （CTE 本文は修飾列の正規化を持たない。既知の制限）。
- 深さ上限: 最上位の派生表を深さ 1 とし、運用者設定のサブクエリ深さ上限（`NestingLimits::max_subquery_depth`。
  既定・ハード上限は `MAX_SUBQUERY_DEPTH` = 4）を超えたら `54000`。判定は本文の解析より前で、内側の構文エラー
  （`42601`）に先行する。派生表の総数は `relation::MAX_TABLE_REFS`、利用者 CTE を含む定義数は
  `max_cte_definitions` で打ち切り、いずれも `54000`。深さ 4 の入れ子は既定の CTE 連鎖深さ上限でも成功する。
- 引き継ぐ制限（固定文言の `0A000`。文言は CTE 前提のまま）: 集計本文の派生表を JOIN 入力にすること、
  非バイト列順の照合を持つ表を読む本文、層を導出できない述語を持つ先行 CTE 読み。入れ子の内側が
  `ORDER BY`／`LIMIT`／集計・窓を持つ場合も、外側の合成 CTE からの参照は `0A000`。
- `EXPLAIN`: Issue #2048 で、FROM 直後の単一の派生表（入れ子を含む）はインライン展開の合成 CTE として受理する
  （`cte_source: derived_table`。[explain-search-engine-exposure.md](explain-search-engine-exposure.md) の #2048 追記）。
  JOIN の入力になる派生表は従来どおり `42601`。
- RLS-10 (b): 派生表は参照したセッションの `PolicyContext`・同一 `read_txn` の slot だけで評価され、別名が実表名と
  同じでも実表は読まれない。エラーは行・テナントに依存せず、内部名（`?derived`）は文言・結果列名に出ない。

## Issue #2744 追記: 単一表の具体化経路での行 `id`（SQL-62・RLS-10 ポインタ）

- 修正点: 単一表の外側（`view_buffered::plan_outer_parts`）が合成スキーマへ載せる公開 `id` 結果列の型を
  `BIGINT` から numeric(20,0)（疑似列 `id` と同じ `ALIASED_ID_TYPE`）へ変えた。`BIGINT` だと
  `normalize_cell` が `i64` 変換で `i64::MAX` 超の行 id を `22003` にしていた。JOIN 入力側
  （`plan_rows_layer`）・再帰 CTE の作業表（`work_column`）と同じ写像に揃う。
- 公告は変えない: 行形の結果列は `ColumnMeta::Id`・セルは `Cell::Integer(u64)` のまま。`ORDER BY id` の
  比較クラスも従来どおり。NULL 可能な実列として束縛する性質（NULL を 0 と評価しない）も同じ。
- 意図した型変化: 外側の `MIN`／`MAX(id)` と `GROUP BY id` のキー列は numeric(20,0)、`SUM`／`AVG(id)`・
  `id` を引数にする窓関数は numeric 入力の型になる（値はインライン展開と一致）。
- fail-closed: `id` 以外の `BIGINT` 列（`COUNT` 等）の `22003` は維持。`u64` を超えるリテラルは numeric
  として比較され、どの行にも一致する形で切り詰めない。テナント境界の検査は変更しない。
- 残置: `materialized_cte_statement` の `outer_may_evaluate_pseudo_id` によるインライン展開への
  回避は残す（撤去は型公告差の扱いを含む別判断）。

## Issue #2048 追記: EXPLAIN での表示

`EXPLAIN WITH ...` は、インライン展開で単一表の広域取得・集計に畳み込まれる非再帰 CTE を受理し、`cte` 段
（`cte_source: with`・`cte_mode: inline`）の下に畳み込み後の段を返す（詳細は
[explain-search-engine-exposure.md](explain-search-engine-exposure.md) の #2048 追記）。`WITH RECURSIVE`・具体化経路
（`MATERIALIZED`・本文に `ORDER BY`／`LIMIT` を持つ CTE）・JOIN／集合演算の入力になる CTE・主クエリに部分クエリを持つ形は
従来どおり `42601`、データ変更 CTE は `0A000`（書き込みなし）。上の「`EXPLAIN` での表示は対象外」の記述のうち、
インライン展開の範囲は本追記で更新された。

## Issue #2976 追記: 具体化 CTE の EXPLAIN

具体化経路（`MATERIALIZED`・本文に `ORDER BY`／`LIMIT`／集計を持つ CTE・派生表）と、CTE／派生表を入力にする JOIN の `EXPLAIN` は、Issue #2976 で段の木として受理する（`cte_mode: materialized`・`cte_shared`。詳細は [explain-search-engine-exposure.md](explain-search-engine-exposure.md) の #2976 追記）。上の対象外節の「`EXPLAIN` での具体化の表示」「`EXPLAIN` での表示」は本追記で更新された。集合演算の入力になる CTE・派生表は非 EXPLAIN でも未対応のため、`EXPLAIN` も `42601`。

## Issue #4598 追記: 評価済みの行を述語・集計へ渡す型と numeric の scale（SQL-62・RLS-10 ポインタ）

`MATERIALIZED` の CTE の `INTERVAL` 列の集計などが `XX000` になっていた。対象は評価後射影形ビューの外側と、CTE・派生表を入力にする JOIN の集計である。

- **変換の入口**: セルから行スカラーへの変換は `join::values::cell_scalar` に集める。`cell_scalar_supports` は「式・述語へ渡してよい型」のゲートで、変換できる型の部分集合。ゲートの集合（`LAG`／`LEAD`・再帰 CTE・DML などの `0A000`）は変えていない。
- **写せない型**: `HALFVEC`・`INT8VEC`・`SPARSEVEC`・`oid`・`reg*` の列を述語や集計で評価する文は、束縛の成功後に型だけで判定して固定文言の `0A000` にする（Describe と Execute で同じ）。射影で運ぶだけなら受理する。`MATERIALIZED` の CTE はインライン展開へ戻る。
- **整数のセル**: `BIGINT` でセルが符号なし整数の列（ランキング窓・件数）は、JOIN の集計でも宣言型へ合わせてから写す。
- **numeric の scale**: `avg` の結果などは値ごとに scale が違う。`SUM`／`AVG`／分散の累積器は最初の値の scale で始め、大きい scale が来たら checked で桁合わせする（あふれは `22003`。桁は落とさない）。`MIN`／`MAX` は極値を元の scale のまま返す。`count(DISTINCT)` は scale が違っても同じ値を 1 つに数える。保存列の結果は変わらない。
- **PostgreSQL 17.11 との照合**: `INTERVAL` 列の `min`／`max`／`sum`／`avg`／`count` と `avg(int)` の再集計の値が一致することを確かめた。numeric の表示の桁数は PostgreSQL と異なる場合がある。
- **テスト**: `sql_t40_up/sql4598_buffered_aggregate_types.rs`・`wire_sql/wire_cte.rs`。

## Issue #4532 追記: 組み込みの `generate_series` の派生表（SQL-62・SQL-67 ポインタ）

- 組み込みの整数 `generate_series` 1 件を FROM に持つ派生表の本文は、`CteBody::Series`（FROM の関数呼び出しと
  同じ文）にして具体化する。単独は具体化経路、JOIN の入力は slot（`CteSlotSource::Series`）で評価する。
- 単独の派生表の本文の射影・`WHERE`・`ORDER BY`・`LIMIT`・`WITH ORDINALITY`・集計は、最上位の FROM の関数呼び出しと
  同じ範囲。JOIN の入力は、必要量が行を作る前に決まる形（系列の列と定数配列の添字）だけを受理する
  （`system-catalog-tenant-boundary.md`「P9 の実装（#4532）」）。
- 集合返却関数・JOIN の順位付け窓関数を本文に持つ形は下の「Issue #4533 追記」。他の関数を本文に持つ形の応答は変わらない。
- 集合返却関数も順位付け窓も持たない JOIN を本文に持つ派生表は、列参照と `WHERE` だけの形を `CteBody::Join` にして slot（`CteSlotSource::Join`）で
  具体化する。JOIN の予算は文全体で 1 つを共有する（範囲は同じ節）。

## Issue #4533 追記: 集合返却関数・JOIN の窓を本文に持つ派生表（SQL-62・SQL-64 ポインタ）

- 本文は最上位の文と同じ組み立ての文（`CteBody::Expanded`）にし、必ず具体化する。利用者の CTE には現れない。
- この組み立ては `FROM` の名前をカタログから直接引くため、CTE と同じ名前の relation は `0A000`。
- JOIN の入力にできる形と予算の計上は `system-catalog-tenant-boundary.md`「P10 の実装（#4533）」。
