# SELECT DISTINCT ON の構文解析と ORDER BY 先頭一致の検証

- ステータス: 実装記録（Issue #3260・#3261・#3262・#3558・#4358・#4586。親 #3259・#3534）
- 対応ビヘイビア: SQL-25 のポインタ（`docs/spec/04-behavior/sql-surface.md`）。spec 本文は転記しない
- 依存・unsafe の変更なし

## 1. 範囲

Issue #3260 は構文解析・個数上限・`ORDER BY` 先頭一致の検証、#3261 は行を返す実行段（ソート後重複排除）を担う。`ORDER BY` なしの決定性の固定・`sort-determinism-check` への登録・RLS 越境の網羅試験は #3262 が担う（§6）。

整合した文は、セッション最上位の入口に限り受理して行を返す（§5。Issue #3558 で CTE 本文・JOIN・集合演算の枝・派生表・FROM なしの文を加えた。§7）。それ以外の入口と未対応の形は、通常の広域取得として黙って実行せず `0A000` で fail-closed に拒否する（重複排除を黙って落とした結果を返さない）。

## 2. 判定順序

| 順 | SQLSTATE | 内容 |
| -- | -------- | ---- |
| 1 | `42601` | 構文（空リスト・閉じ括弧欠落・末尾カンマ・SELECT リスト欠落） |
| 2 | `54000` | `ON` リストの式数が `MAX_SCALAR_ORDER_KEYS`（8）超。確保前に検査 |
| 3 | `42P01` | FROM の関係が未知（`view::resolve_from`） |
| 4 | `42703`／`42P10` | `ORDER BY` 先頭との不一致。直前に未知列を先に判定する（§4） |
| 5 | `0A000` | 整合しているが実行段へ運べない文脈・形（§5） |
| 6 | `54000` | 実効ソートキー（ON キー＋`ORDER BY`）が `MAX_SCALAR_ORDER_KEYS` 超 |

- FROM ありの文では、`GROUP BY` の無い集計・ウィンドウ・距離順位付け・`USING PLAN`・投影のスカラーサブクエリとの併用は `0A000`（`GROUP BY` との併用は §10）
- 検出位置は共有の検証経路 `validate_select_statement`。Parse／Describe・ビュー本文・カーソル等の入口は同じ分類になる
- WITH 主クエリ（JOIN を含む）は §9、CTE 本文・JOIN・集合演算の枝・派生表・FROM なしは §7 で受理する。セッション最上位以外の入口の WITH 主クエリは `0A000`
- 列名 `on` は `DISTINCT` 直後でも、3 番目のトークンが `(` でなければ従来の経路で解釈する

## 3. 先頭一致の規則

PostgreSQL と同じ。`ORDER BY` キーを先頭から見て、`ON` 集合に含まれるキーは結果列へ加え、含まれないキーを読み飛ばした後に `ON` 集合のキーが現れたら `42P10`。さらに `ON` のキーで結果列に無いものがあり読み飛ばしが起きていれば `42P10`。`ASC`／`DESC`・`NULLS` は影響しない。`ORDER BY` なしは整合（決定性は §6）。

- 比較は式の構造的等価（識別子は書かれたとおりに比較）
- 出力別名・序数は、一意に解決できるときだけ式へ置き換えて比較する。曖昧・位置が確定しない（`*` 含む）・範囲外は推測せず `0A000`
- ビューの別名書き換えより前の、利用者が書いた名前どうしで比較する

## 4. 既知の差と引き継ぎ

- 未知列: PostgreSQL は未知列を `42P10` より先に判定する。本実装は、先頭一致を拒否する直前に限り、実テーブルの列集合で ON 式・`ORDER BY` キーの裸の列参照を照合して `42703` を先に返す（もともとエラーになる経路で SQLSTATE が変わるだけ）。整合した文の未知列は束縛段の `42703`。ビュー越し・集合演算の枝のビュー越し・式の内側の列参照は先行判定の対象外で、この場合だけ `42P10` が先に出る（受け皿 #3534）。CTE 本文・派生表は §7 の遅延で、最上位と同じ 42P01 → 42703 → 42P10 の順になる
- 実効ソートキー数の上限: ON キーと `ORDER BY` の合計（重複除く）が `MAX_SCALAR_ORDER_KEYS`（8）を超えると `54000`。PostgreSQL にはこの上限がない（受け皿 #3534）
- `INTERVAL` 型の ON キーは `0A000`（グループ同一性の規則が未確定。`GROUP BY`／`DISTINCT` と同じ扱い）（受け皿 #3534）
- `ORDER BY` なしの決定性の固定・`sort-determinism-check` への登録・RLS 越境の網羅試験: §6（Issue #3262 で完了）
- 受理していない形（受け皿 #3534）は §11。FROM なしの集計項目・`HAVING` と集合演算の FROM なし定数枝は #4358、FROM なしの `ORDER BY` と式の ON キーは #4586 で受理（§8）
- 受理しない入口（挙動を変えない）: サブクエリ内側・評価後射影形ビュー・カーソル・`COPY`・`INSERT ... SELECT`・CTAS・ビュー本文・`EXPLAIN` 文脈の DISTINCT ON（#3534）
- 集合演算の括弧付きの枝は、`DISTINCT ON` でなくても `LIMIT` が必須（`42601`）。PostgreSQL は `LIMIT` なしの括弧付き枝を受理する。先頭一致の不一致は `LIMIT` の検査より先に `42P10` で報告する
- FROM なしの文と集合演算の定数枝の `DISTINCT ON` は 0 行か 1 行で重複排除は恒等。ON キーと `ORDER BY` は出力位置（範囲外は `42P10`）・別名（未知の名前は `42703`）・定数式・集計を受ける。`ORDER BY` との先頭一致は §3、列参照の無いキー式は評価だけ行う（`1 / 0` は `22012`）。キー内の関数呼び出し・連番は `0A000`

## 5. 実行段（Issue #3261）

### 受理する形

セッション最上位の SELECT（簡易・拡張クエリ。`validate_session_sql_tokens`）の、単一表または畳み込み可能ビューへの `SELECT DISTINCT ON (...) <投影> FROM <表> [WHERE] [ORDER BY] [LIMIT/OFFSET]`。`WHERE` の `IN`／`EXISTS` サブクエリは通常の広域取得と同じに解決される。

次は `0A000`: 他の入口（上記）・評価後射影形ビュー・`FETCH ... WITH TIES`・式内のスカラーサブクエリ・`SELECT ... FOR UPDATE／SHARE`・`GROUP BY` の無い集計／ウィンドウ（`GROUP BY` との併用は §10）・距離順位付け・`USING PLAN`。

### 実効ソートキーとグループ

- PostgreSQL と同じく、`ORDER BY` に無い ON キーは `ASC` で末尾へ暗黙に足す。実効キー列の先頭 `k`（異なり ON キー数）個が ON 集合で、これが等しい行が 1 グループ
- 実効キーは `ValidatedScan::order_keys` に全キーを入れ（`order_by` は空）、通常のソートキーとして束縛段・ビュー畳み込み（公開列検査・別名の物理名書き換え）に乗る。第 2 の名前解決器は持たない。非公開列を ON 経由でグループ化の oracle にはできない
- `ValidatedScan::distinct_on`／`BoundScan::distinct_on` が前置長 `k` を運ぶ。束縛段が `order_by.len() >= k`、ウィンドウ・`WITH TIES` 非併用、`INTERVAL` キー拒否を再確認する（多層防御）

### 実行（`sql::scan` 経路 (B)）

- `distinct_on` を持つ文は必ず経路 (B)（`id` 先頭の範囲走査は使わない）。`BinaryHeap` の代わりに、全順序で整列したグループ代表行の `Vec` を保持する。グループ間の順序は前置 `k` キーだけで決まるため二分探索で位置を引ける
- 同一グループは代表行より全順序で前の行だけが置き換える。新グループは容量（`limit + offset`）まで挿入し、満杯なら最悪グループより前のときだけ挿入して末尾を追い出す。追い出したグループの行は後から来ても復帰しない
- NULL 同士・NaN 同士・`-0.0` と `0.0` は既存の比較器で同順位のため同一グループ（PostgreSQL の `DISTINCT` と一致）。照合は deterministic で、等値はバイト列の等値と一致する
- 重複排除は `OFFSET`／`LIMIT` より前。`LIMIT` 省略・`LIMIT ALL` の上限（`54000`）は入力行数ではなくグループ数に掛かる（可視一致行数による早期中断は使わない）。保持量は `limit + offset` 以下に有界で、挿入は O(n) の移動だが n は `MAX_SEARCH_K` の 2 倍以下
- 予算は既存の不変条件（計上額 ≥ 同時保持量）を保ち、確保前に照合する。置き換え・追い出しは drop 後に解放する
- RLS: 候補判定はすべて `with_visible_row`（RLS → TABLE-12 → デコード → `WHERE` → 可視性の再判定）の内側。不可視行は代表行・グループ数・`54000` の成否に現れない。エラー文言は固定の英語で件数・値・テナントを含めない

### 入口の分類

受理は `validate_sql_tokens_impl` の `allow_distinct_on`（`AllowMaterialize` かつ深さ 0 の入口だけが真）で制御する。この 1 つの判定を、単一表・JOIN・集合演算・FROM なしの各経路が共有する（§7）。ビュー本文・CTAS・カーソル・サブクエリ内側・`INSERT ... SELECT`・`COPY`・`EXPLAIN` は偽のため `0A000`。`scan_has_unrendered_explain_shape` と `check_row_locking` にも DISTINCT ON の明示拒否を置く。

## 6. ORDER BY なし・同点の決定性（Issue #3262）

PostgreSQL は `ORDER BY` なし（および ON キーだけの `ORDER BY`）で、どの行がグループ代表になるかを定めない。本実装は暗黙のキー順ソートを持つ分岐を採り、PostgreSQL が返しうる結果のうち 1 つを決定的に選ぶ。新しいソートは追加せず、既存の挙動を契約として固定する。

### 契約

- 実効キーは ON キーの `ASC`（NULL は末尾）。グループ順はこれで決まる
- 同点（実効キーが等しい行）は `id` 昇順、続いて `tenant_id` のバイト順で全順序にする。代表はグループ内でこの順序が最小の可視行
- `ORDER BY grp DESC`・`NULLS FIRST` はグループ順だけを変え、代表の選び方は変えない
- 結果は挿入順・走査順・実行回数に依存しない

### 不変条件（sort-determinism-check）

- グループ保持は整列済み `Vec` と二分探索で行い、`sort_unstable_by*`・`select_nth_unstable_by*` を使わない
- `scripts/check_sort_determinism.sh` は `crates/engine/src` を全体走査するため、本経路（`sql/scan.rs`）は既に監視対象で、`sort-determinism: allow` による除外も無い。表の登録先は `docs/design/rrf-tie-break-determinism.md`

### RLS（テナント境界）

代表選択・グループ数・`54000` の成否は、可視性判定を通過した行だけで決まる。他テナントの public 行は可視なので代表になりうる。他テナントの private 行は代表にならず、グループ数・上限判定にも数えられない。エラー文言は件数・値・テナント名を含まず全テナントで同一。

### 固定しているテスト

- `crates/engine/tests/sql_t01_39/sql25_distinct_on_determinism.rs`: 代表の (id, tenant) 最小、ON キーのみの `ORDER BY`、再現性と挿入順非依存、不可視行の非影響（private 行を除いた対照 DB との一致）、`LIMIT`／`OFFSET` の総当たり、`LIMIT` 省略・`LIMIT ALL` の上限、不可視グループが上限に影響しないこと、未対応形の fail-closed
- `crates/engine/tests/sql_t01_39/sql25_distinct.rs`: `ORDER BY` なしの代表 id を順序込みで比較
- `crates/wire-server/tests/wire_sql/wire_sql25_distinct.rs`: 簡易クエリ（末尾 `;` 単独送信を含む）・拡張クエリでの固定行

## 7. CTE 本文・JOIN・集合演算の枝・派生表・FROM なし（Issue #3558）

セッション最上位（`allow_distinct_on` が真）の 5 つの入口で受理する。判定（`42601`・`42P10`・`54000`・`0A000`）は最上位と共有し、第 2 の検証器を持たない。

### 検証の共有

- `validate_distinct_on_select` を `parse_distinct_on_shape`（併用不可・構文・個数）、`check_distinct_on_prefix`（FROM 解決後の窓・未知列・先頭一致）、`finalize_distinct_on`（`WITH TIES`・式内サブクエリ・実効キー）に分けた。最上位・CTE 本文・集合演算の枝が同じ関数を呼ぶ
- JOIN の先頭一致は束縛後の同一性で比べるため、規則本体を `distinct::check_prefix_keys`・`effective_order_plan`（キー型に依らない）へ切り出し、式版と共有する

### 入口ごとの扱い

| 入口 | 受理の形 | 実行 |
| ---- | -------- | ---- |
| CTE 本文・派生表 | `CteBodyTail::distinct_on`（前置長）を持つ tail 付き本文。tail を常に持つので具体化経路でだけ評価される | `tail_cte_body_scan` が `ValidatedScan::distinct_on` を載せ、`sql::scan` 経路 (B) を共有する。CTE を JOIN の入力にする slot も同じ |
| 集合演算の枝 | 括弧なし・括弧付き（`ORDER BY`／`LIMIT` 付き）。評価後射影形ビュー・列別名つきビューは `0A000` | 通常の広域取得の構築経路を通す。保持量は枝の上限（`MAX_SET_OP_ROWS`）までのグループ数 |
| JOIN | 構文段が ON キー（列参照・出力位置・式。式は下の「JOIN の式キー」）を `ValidatedJoin::distinct_on` に保持。`GROUP BY` の無い集計形との併用は `0A000`（併用は §10） | 束縛段が `ORDER BY` と同じ解決器（`bind_plain_order_key`）で列は `(rel, pos, fallbacks)`、式は入力列へ正規化した式の同一性を比べ、実効キーを組む。実行段（`order_tuples`）がキー値をタプルごとに 1 回取り出して整列し、先頭 `k` キーの先頭タプルだけを残す |
| FROM なし | ON キーと `ORDER BY` を検証し、式キーは `ValidatedConstSelect::hidden_keys` に持つ | 0 行か 1 行のため重複排除は恒等。隠しキーは評価だけして出力しない |

- 括弧なしの枝の末尾 `OFFSET`／`FETCH` は集合演算全体に掛かるため、`set_branch_end` が枝の終端にする。両語は非予約語で列名にもなるうえ、`NOT`・`OR`・`ON` などの語も引用付きを含めて `Token::Ident` になる。字句は変えず、直後のトークンの形で句を決める（`starts_trailing_clause`）
  - `OFFSET <数値>`・`OFFSET $n`・`FETCH FIRST|NEXT`: 列名の直後に数値や `FIRST` が並ぶ文は無いため、直前の語（引用付きの `"not"` を含む）によらず句
  - `OFFSET (`・`OFFSET +`・`OFFSET -`: 関数呼び出し・二項演算の列名とも読めるため、直前で項が完結している（`BranchScan`。FROM 句の表参照・別名は綴りによらず完結、式の位置だけ項を待つ語を未完とする）ときだけ句
  - 曖昧なら枝を切らず通常経路に任せる（枝内の句は `42601` で拒否され、句を黙って落とさない）
- lexer・名前解決・権限検査・search_path の走査器は変えない（引用付きの語を別トークンにすると、綴りで構文語を見る走査器の読みが食い違うため。表名・列名・別名の権限・RLS・テナント境界の回帰は `sql25_quoted_operator_word_names.rs`）
- 別名は集合演算の枝では `42601`（既存の制約）のため、別名の形は単体テスト（`set_branch_end_tests`）だけで固定する
- CTE 本文・派生表の `ORDER BY` 先頭一致の不一致は、解析時に拒否せず `CteBodyTail::distinct_on_prefix_mismatch` に載せる（ON キーと `ORDER BY` は列の解決の検査にだけ使い、実行しない）。FROM の解決（42P01）と列の解決（42703）は `validate_cte_definition_at` が先に行い、その後に 42P10 を返す。`tail_cte_body_scan` も不一致の本文は組み立てずに拒否する（多層防御）。参照されない CTE も同じ検証を通るため、受理範囲は広がらない
- JOIN の代表は、実効キーが等しいグループの中で、結合直後の決定的なタプル順（安定ソート前の順）で最初の可視タプル。PostgreSQL は `ORDER BY` で決まらない同点の代表を定めないため、PostgreSQL が返しうる結果の 1 つを決定的に選ぶ。`sort_unstable*` は使わない
- JOIN の `LIMIT` 省略時の上限（`54000`）は並べ替え前の件数ではなく、重複排除後のグループ数に掛かる。最終段の早期中断（`final_stop_of`）は `DISTINCT ON` では使わない。キー値の抽出は確保前に `JoinBudget` へ計上する
- 集合演算の枝・CTE の上限も可視行ではなくグループ数に掛かる（経路 (B) の契約。§5）
- `EXPLAIN` は重複排除の段を描画できないため、CTE 本文・派生表を含め `0A000`（固定文言）で拒否する
- CTE→CTE の導出層と LATERAL の再評価は、評価後射影形の層の重複排除（§9）を通す。集計・素の `DISTINCT`・窓・サブクエリを含む本文は従来どおり `0A000`
- RLS: どの入口も行は既存の RLS 済み走査（scan の `with_visible_row`・JOIN の側の走査・具体化した CTE の評価）から来る。不可視行は代表・グループ数・`54000` の成否に現れない。ON キーは通常のソートキーとして公開列検査に乗る

### JOIN の式キー（Issue #4586）

- 受理は `DISTINCT ON` を持つ JOIN の ON キーと `ORDER BY` だけ（`GROUP BY` 併用の追加の条件は §10）。`DISTINCT ON` の無い JOIN の式 `ORDER BY` は `42601` のまま（ビュー本文・カーソル・`EXPLAIN` 等の入口へ受理を広げないため）
- 列名 1 語・序数のキーは従来の経路で読み、括弧だけで囲んだ列は列キーへ畳む。`GROUP BY` を併用しない文では、集計・窓・距離順位付けを含むキーも列の経路へ回し、従来の SQLSTATE を保つ（併用形の集計を含むキーは §10）
- 組み込み以外の呼び出し（ルーチン・`nextval`・`set_config` 等）・サブクエリは走査前に `0A000`、文字列・数値・`NULL`・真偽の定数は `42601`（列名 1 語の `true` 等は列の経路）
- 式の中の裸の `true`／`false`／`NULL` はリテラルとして読む。条件式（比較・述語・`CASE`）を含み式の文法が受理しない形は固定文言の `0A000`（条件式の無い構文誤りは `42601`）
- 引用付きの `"true"`／`"false"`／`"null"` は列参照。`DISTINCT ON (...)` のキーと、その SELECT の `ORDER BY` の位置だけ、字句段が引用の印を残す。`WITH`（`RECURSIVE` を含む）の主クエリは印を保つため元のトークン列から切り出し、LATERAL の参照列の収集は印つきの列名も数える。従来の単一表・派生表・LATERAL・`GROUP BY` 併用は `coalesce("null", ...)`・`CASE ... THEN "null"` のキーを `NULL` リテラルとして読んでいたため、結果が変わる。CTE の本文は対象外（§11）
- 引用なしの値関数（`CURRENT_DATE`・`CURRENT_TIMESTAMP` 等）だけのキーは式として読み、単一表と同じく文で 1 つの値になる。引用付きの `"current_date"` は列参照
- 式中の名前は入力列としてだけ解決する（出力別名は `42703`）。束縛は投影と同じ型付き算術（整数の除算は整数）で、疑似列 `id`・CTE の行 `id` は `BIGINT` として読む（収まらない値は `22003`）。配列・ベクトル型の列を読む式は `0A000`。式内参照を持たない型（`ENUM`・`NUMERIC`・`BIT`・`BOOLEAN`・`UUID` 等）の列は、単一表と同じく束縛段が `22000`（文言は利用者の列名）
- 評価は `WHERE` 残余を通った可視タプルだけに行う。外部結合で補完された側の列は NULL。不可視行の値はエラーの有無に現れない
- 列の `INTERVAL` キーは従来どおり `22000`、結果型が `INTERVAL` の式キーは `0A000`

### PG17 との照合（Issue #3558）

`scripts/pg17_compare/distinct_on/` のシナリオを `postgres:17.11` と本実装に流した結果（SQLSTATE・受理か否か・行と行順）。

- 一致: CTE 本文（`MATERIALIZED` 指定・本文と外側の `LIMIT`／`OFFSET`・JOIN の入力・`42P10`・`42703`）、派生表（単独・JOIN の入力・`42P10`）、JOIN（内部・左外部・修飾・別名・序数の ON キー・`NULLS FIRST`・`LIMIT`／`OFFSET`・複数キー・`42P10`・`42703`・範囲外序数の `42P10`）、集合演算（`UNION [ALL]`・`INTERSECT`・`EXCEPT`・括弧付き `ORDER BY ... LIMIT` の枝・不一致の `42P10`。括弧なしの枝は代表が一意に決まる行だけ）、FROM なし（行・0 行・`LIMIT`／`OFFSET`・`42703`・`42601`・範囲外序数の `42P10`）
- 差（本実装が拒否し PostgreSQL は受理する形）は §11 と `fandhe_only_rejections.scn`
- JOIN の式キー（`join.scn`。Issue #4586）: 行・行順・SQLSTATE が一致。差は実行時エラー（`22012`）の前に列定義を送るかどうかだけ（本実装は送らない）
- 括弧なしの枝で `ORDER BY` を持たない `DISTINCT ON` の代表は、PostgreSQL が定めない。本実装は §6 の契約（`id` 昇順）を選ぶため、グループに複数行があると PostgreSQL の実行結果と異なりうる

### 固定しているテスト

- `crates/engine/tests/sql_t01_39/sql25_distinct_on_contexts.rs`: 5 入口の行と行順（独立オラクル・3 テナント・private 可否・`LIMIT`／`OFFSET` の総当たり・NULL キー・複数参照・JOIN の入力）、JOIN の決定性（再実行・挿入順）、不一致・個数超過・併用・未知列の SQLSTATE と文言が全テナントで同一、private 行を除いた対照 DB との一致、`LIMIT` 省略時の上限がグループ数に掛かること、他の入口の拒否
- `sql::allowlist::tests`（`distinct_on_in_cte_join_set_derived_and_from_less_contexts` ほか）・`sql::distinct::tests`（先頭一致の総称版）・`sql::join::residual::dedup_tests`（NULL・NaN・`-0.0` の同一視と予算超過）

## 8. 実装記録（Issue #4358）

- 受理: FROM なしの集計項目・`HAVING`（最大 1 行で重複排除は恒等）、集合演算の FROM なし定数枝（括弧なしの枝。ON キーは出力序数・別名のみで `check_from_less_distinct_on_keys` を最上位の FROM なしと共有）。非最上位の入口は固定文言の `0A000`
- 集合演算の定数枝の集計項目と式の ON キーは #4586 で受理した
- PG17 照合: `scripts/pg17_compare/distinct_on/from_less_const.scn` が全件一致（集計・HAVING の 0/1 行、定数枝の UNION／UNION ALL、範囲外の序数 `42P10`、未知列 `42703`）
- PG17 照合: `from_less.scn` の `ORDER BY`・式キーを含め一致（`postgres:17.11`）
- キーの裸の名前は、`AS` が無くても項目の暗黙の出力名（`count`・`version` など）を指せる。裸の `current_schema` は列名でなく式。`NULL`・真偽値は定数で、明示の別名だけが指せる
- 差（`DISTINCT ON` の無い同形も同じ）: `current_schema` の列の型 OID は PostgreSQL の `name` でなく `text`

## 9. WITH 主クエリとその JOIN（Issue #4586）

- 受理: セッション最上位の `WITH` 主クエリ（派生表の外側・再帰 CTE・データ変更 CTE の主クエリを含む）と、その JOIN。検証は最上位と共有し、ビュー本文・カーソル・`COPY`・CTAS・`INSERT ... SELECT`・`EXPLAIN` は `0A000`
- JOIN の例外（`0A000`・受け皿 #3534）: 自己参照を持つ再帰 CTE を読む主クエリの JOIN と、データ変更 CTE を持つ文の JOIN。全定義が非再帰の `WITH RECURSIVE` は通常の `WITH` と同じく受理する
- 実行: インライン展開は `ValidatedScan::distinct_on`（`sql::scan` 経路 (B)）。具体化経路・再帰 CTE・データ変更 CTE の主クエリは評価後射影形の層 `BufferedRows::distinct_on` が、安定ソート後・`OFFSET`／`LIMIT` の前に先頭キーの重複を除く。同点の代表は本文の行順の先頭（本文に `ORDER BY` が無い表の走査なら `id` 昇順）で決まる
- 明示 `MATERIALIZED` は `DISTINCT ON` の主クエリではインライン展開で評価し、評価方式で代表が変わらないようにする
- 序数キー（`ON (1)`）が式項目を指す主クエリはインライン展開で受理する。本文に `LIMIT` を持つ CTE を読む評価後射影形の層では、投影が列名のときだけ解決する（§11）
- 未知列と `ORDER BY` 先頭不一致が同時にある文は、未知列がどの句（投影・`WHERE`・`ORDER BY`・ON）にあっても、FROM の公開列名が静的に決まるとき `42703`（PostgreSQL と同じ順）。単一表・ビュー・派生表・集合演算の枝でも同じで、非公開列は存在しない列と同じ応答になる
- 差: 大文字の列名・裸の `current_schema` のように本実装が列として解決できない名前は、先頭不一致と同時でも `42703`（`DISTINCT ON` を外した同形も `42703`。PostgreSQL は受理するため `42P10`）。受け皿 #3534
- 式の中の裸の `true`・`false`・`null` は定数で、未知列に数えない（投影・`WHERE`・ON・`ORDER BY` で同じ規則）
- 差: 式の中の引用付き `"true"`／`"false"` は裸の語と区別できないため定数扱いになり、先頭不一致と同時なら `42P10`（PostgreSQL は列参照で `42703`）。§7 の引用の印はこの判定に効かない。受け皿 #3534
- 差: 公開列名が静的に決まらない形（集計・`LIMIT` を持つビュー、データ変更 CTE を持つ文、`SEARCH`／`CYCLE` つきの再帰 CTE）は同じ場合に `42P10`。いずれにせよ拒否する。受け皿 #3534
- 差（WITH 主クエリの既存の制限で、`DISTINCT ON` の無い同形も同じく拒否する。PostgreSQL は受理する。受け皿 #3534）
  - CTE を読む主クエリの `ORDER BY`・ON キーは、投影の出力別名を指せない（`SELECT DISTINCT ON (g) grp AS g, id FROM c ORDER BY g, id DESC` は `42703`。表を直接読む同形は受理する）
  - 本文に `LIMIT` を持つ CTE を読む主クエリは、投影の別名や式を持てない（`42601`）
- `INTERVAL` の ON キーは層でも束縛段が `0A000`
- 新しく作るビュー・マテリアライズドビューの本文は、派生表・LATERAL（相関の有無を問わない）・CTE のどの入れ子の `DISTINCT ON` も `0A000`。作成の入口だけが通る `validate_view_body_for_storage` の 1 か所でトークン全体を見て拒否する
- 非相関 LATERAL の内側は以前は `CREATE VIEW` で受理していた。その形で保存済みのビューは、参照・依存検査を通る DDL・再起動後の参照が以前と同じに動く（保存済みの本文を読む分類には拒否を置かない。`core::view_stored_distinct_on_tests` で固定）
- PG17 照合: `scripts/pg17_compare/distinct_on/with_main.scn` が全件一致（`postgres:17.11`）
- LATERAL の内側と CTE→CTE の連鎖も同じ層を通り受理する（外側の行ごとに重複排除する。LATERAL の内側の `GROUP BY` は §11）。照合は `scripts/pg17_compare/distinct_on/lateral.scn` が全件一致

## 10. GROUP BY との併用（Issue #4586）

- 受理: セッション最上位の単一表・畳み込み可能ビュー・`WITH` 主クエリ・サブクエリ内側・CTE 本文・派生表・集合演算の枝・JOIN。`HAVING`・`LIMIT`／`OFFSET`・式の `GROUP BY` キー・`ROLLUP`／`CUBE`／`GROUPING SETS`（JOIN を除く。§11）と併用できる
- 解決: ON キーは `ORDER BY` と同じ解析器・束縛器で解決する（`GroupByClause::order_by` の末尾に置くため、非公開列の検査も同じ）。方向・`NULLS` は `42601`。同じ式・同じ集計は出力名や序数の書き方が違っても同じキー
- 実行: グループの整列後、`OFFSET`／`LIMIT` より前に、先頭キーが等しい連続グループの先頭だけを残す。結果行数上限（`54000`）は重複排除後のグループ数に掛かる。`ORDER BY` で決まらない同点はグループキー昇順の先頭
- `0A000` のまま: `WITH TIES`・ウィンドウとの併用・`EXPLAIN`。JOIN の集計形は、ON キー・`ORDER BY` がグループキー以外の列を読めば `42803`（集計呼び出し 1 つの引数は除く）。同じ組のグループの代表はグループキー昇順の先頭
- JOIN を含まない `WITH` 主クエリは通常の集計主クエリと同じく `ORDER BY`・`ON` に集計呼び出しを直接書けない（出力名・序数で指す）
- JOIN の `ORDER BY`・ON キーは、集計呼び出し 1 つ（`<集計名>(*)` か列参照 1 つ）と、`GROUP BY` キー列だけを読む組み込みの式も受理する。式の文法と拒否は非集計形（§7）と同じ
  - 選択リストに無い集計は結果列・Describe に出ない隠し項目にする。同じ集計は再利用し、集計項目の上限（`54000`）は隠し項目を含めて数える
  - 式のキー以外の列は `42803`。全キー（`ORDER BY`・ON）の名前解決の失敗（`42703`・`42P01`・`42702`）と範囲外の序数（`42P10`）を先に返す
  - 式は `HAVING` を通ったグループだけで、整列前に 1 グループ 1 回評価する（`LIMIT` によらず評価エラーを返し、不可視行の値は現れない）
  - 式が読まないキー列は評価の入力へ写さない（その型や値で文は失敗しない）
  - この形は最上位と `WITH` 主クエリの JOIN だけ。CTE 本文・派生表・集合演算の枝・サブクエリに置いた JOIN の集計本文は、`DISTINCT ON` の無い同形と同じく `42601`（派生表は #4532 から JOIN 本文の形の固定の `0A000`）
- PG17 照合: `scripts/pg17_compare/distinct_on/group_by.scn` が全件一致。`22012` の前に列定義を送るかどうかの差は JOIN の式キー（§7）と同じ
- 式キーは `DISTINCT ON` の有無によらず投影と同じ束縛（整数除算を保つ）で評価する（例外は §11 の疑似列 `id`）
- 浮動小数の ON キーは、走査側・評価後射影形の層・`GROUP BY` 併用のどれでも `-0.0` と `0.0`、NaN 同士を同値にする。`DISTINCT ON` を持つ集計文の集計キーは、比較器を走査側と同じ `compare_f64` にする（`sql::group_by`）。列の `-0.0` は格納時に `0.0` になり、`-0.0` は式で生じる。非有限値は SQL から作れないため、NaN は単体テストで固定する
- 差（本 Issue の範囲外の既存の挙動）: `DISTINCT ON` の無い集計文の `ORDER BY <浮動小数の集計>` は `-0.0` を `0.0` より前に並べる（PostgreSQL は同値）
- 実効の ON キーの結果型が `INTERVAL`（`min`／`max`／`sum`／`avg` の集計・式・グループキー）の文は、書き方によらず束縛段で `0A000`

## 11. 未対応の形（受け皿 #3534）

PostgreSQL は受理するが本実装が拒否する形。拒否は固定文言で、テナントによらず同一。

| 形 | 応答 | 備考 |
| -- | ---- | ---- |
| `DISTINCT ON` の無い JOIN の式 `ORDER BY` | `42601` | `DISTINCT ON` を持つ非集計形は受理する（§7） |
| 単一表の走査の `ORDER BY` の、`\|\|`・括弧始まり・数値始まりのキー（`ORDER BY s \|\| 'x'`・`ORDER BY (a / 2)`・`ORDER BY 2 * a`） | `42601` | `DISTINCT ON` が無くても同じ。`DISTINCT ON` のキーには書ける。列名に `+ - * / %` が続くキーは受理する |
| `GROUP BY` 併用の JOIN の、集計を含む式・括弧つきの集計・`DISTINCT`／`FILTER`／`OVER` を持つ集計のキー | `0A000` | 集計呼び出し 1 つか出力名・序数で指す |
| JOIN の式キー内の組み込み以外の関数・サブクエリ、配列・ベクトル列を読む式 | `0A000` | |
| 比較・`IS NULL`・`NOT`・`AND`・`LIKE`・`IN`・`BETWEEN`・`~` を演算子に持つ JOIN のキー、`CASE` の比較でない条件 | ON キーは `0A000`、`ORDER BY` は `42601`／`0A000` | 列・序数・別の式で指す |
| `ENUM`・`NUMERIC`・`BIT`・`BOOLEAN`・`UUID` 等の列を読む JOIN の式キー | `22000` | 単一表と同じ束縛段の拒否 |
| `DISTINCT ON` の無い JOIN 集計形の `ORDER BY` に書く集計呼び出し | `42601` | 出力名・序数で指す |
| 自己参照 CTE を読む主クエリの JOIN | `0A000`／`42601` | `DISTINCT ON` が無くても拒否する |
| データ変更 CTE を持つ文の主クエリの JOIN | `0A000` | 同上 |
| `WITH` 主クエリの出力別名参照、`LIMIT` を持つ CTE を読む主クエリの別名・式 | `42703`／`42601`／`0A000` | 同上 |
| JOIN の `GROUP BY ROLLUP`／`CUBE`／`GROUPING SETS` | `42601` | `DISTINCT ON` が無くても同じ |
| 集合演算の定数枝の裸の `current_schema`（キーを含む） | `22000` | `DISTINCT ON` が無くても同じ |
| LATERAL の内側の `GROUP BY` | `0A000` | 集計本文を JOIN の入力にできない |
| FROM なし・定数枝のキー内の関数呼び出し・連番 | `0A000` | |
| 表の走査（一時表を含む）の `DISTINCT ON` と `nextval`・`currval` の併用 | `0A000` | 採番の前に拒否する。表の走査の受け皿は #3534 の F31（`sequence-namespace-and-ledger.md`） |
| 出力項目に無い式キーを持つ FROM なしの `set_config` | `0A000` | 値を適用せず拒否する |
| 集計の無い `GROUP BY` サブクエリ（`IN (SELECT id FROM t GROUP BY id)`） | `42601` | サブクエリの一般の制限 |

拒否ではないが PostgreSQL と結果が異なる形（受け皿 #3534。引用付きの列 `"null"` の 2 項目は #4620）。

- 整数の式キーが 2^53 を超える `BIGINT`（中間値を含む）を読むと `22003`（投影と同じ。PostgreSQL は値を返す）
- 疑似列 `id` を読む除算は、投影と同じく浮動小数で評価する。`DISTINCT ON` の無い集計文で、`id` の `sum`／`min`／`max` を読む `ORDER BY` の式も浮動小数のまま
- `CHECK`・UDF 本体・式索引・部分索引の述語・ポリシーの述語の整数の除算は浮動小数で評価する（受け皿 #4647）。最上位の文の結果の列でない集計の式引数（派生表・CTE・部分クエリ・集合演算の枝・関数の本文・カーソル・`COPY`・ほかの文の元）も同じ
- キー全体が裸の `true`・`false`・`null` の 1 語のキーは列名として読む。同名の列があれば行を返し、無ければ `42703`（PostgreSQL は `42601`）
- CTE の本文の中のキーの `coalesce("null", ...)`・`CASE ... THEN "null"` は、引用付きの列 `"null"` を `NULL` リテラルとして読む
- 投影の式の `coalesce("null", ...)`・`CASE ... THEN "null"` は、引用付きの列 `"null"` を `NULL` リテラルとして読む（`DISTINCT ON`／`ORDER BY` のキー位置は列参照）。そのため同じ式を投影とキーに書くと、投影だけが `NULL` 扱いになる

`WITH TIES`・ウィンドウ・ビュー本文・カーソル・`EXPLAIN` などの入口は #3534 が受け皿。
