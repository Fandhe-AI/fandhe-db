# LATERAL 派生表の実行方式（再評価の数え方・上限・RLS・対象外）

## ステータス・対象

- ステータス: 採用。#3321 で構文受理と左側の列の束縛（L3・L4・L6・L17 の入口）、#3322 で INNER／CROSS／コンマの外側の行ごとの再評価（L1・L2・L7〜L15。「実装メモ（#3322）」参照）を実装済み。#3323 で `LEFT JOIN LATERAL` の外側保持と NULL 補完・ON 条件・RIGHT／FULL の `42P10`（L16。「実装メモ（#3323）」参照）を実装済み。#3360 で `LATERAL unnest(<左側の配列列>) [WITH ORDINALITY]`（L18〜L24。「実装メモ（#3360）」参照）を実装済み。#4361 で `EXPLAIN` の中の `LATERAL unnest` を受理（「実装メモ（#4361）」）。行ごとの集計（L5 の後半）は #3322 では実装せず、固定文言の `0A000`。#3324 で `EXPLAIN`・拡張クエリの `$n`・ビュー本文の LATERAL・3 テナントの越境試験（L15・L17。「実装メモ（#3324）」参照）を実装済み
- ポインタ: SQL-60・SQL-61・SQL-62・TASK-344（spec 本文は転記しない）
- 対象: `FROM` の `LATERAL (SELECT ...)` の実行方式、再評価の数え方と上限、RLS の適用、対象外の形
- 親: #3319。先行記録: [nested-loop-join.md](nested-loop-join.md)・[outer-join.md](outer-join.md)・[multi-way-join.md](multi-way-join.md)・[join-limits-cli.md](join-limits-cli.md)・[sql-subquery.md](sql-subquery.md)（#1842・#1847）・[cte.md](cte.md)（#1865〜#1867）
- 後続: #3321（構文と束縛）・#3322（INNER／CROSS／カンマの再評価）・#3323（LEFT JOIN LATERAL・RIGHT／FULL）・#3324（EXPLAIN・`$n`・ビューと入れ子・越境試験）・#3360（集合を返す関数の LATERAL）

## 背景

派生表は「前置き抽出 → 合成 CTE（`?derived<n>`）→ 1 回だけ評価して JOIN の側入力にする」方式で動く。内側が外側から独立していることが前提で、左側の列を参照する LATERAL には使えない。このため抽出段で固定文言の `0A000` として拒否している。

相関サブクエリは「内側を外側と同じ `PolicyContext`・同じ `read_txn` で 1 回だけ実体化し、外側の行ごとにプローブする」方式で、外側の値を内側の AST に埋めて再実行する案は却下済みである（sql-subquery.md の #1842・#1847 追記）。1 文あたりの内側の実行回数予算（`MAX_SUBQUERY_EXECUTIONS` = 16）は、外側の行数と同じ回数の再実行を許さない。

## 方式の比較

| 案 | 内容 | 判定 |
| -- | ---- | ---- |
| A: 入れ子ループ結合の内側を外側行でパラメータ化する | 内側のうち左側に依存しない部分（FROM の関係と、外側参照を含まない WHERE の連言）を 1 回だけ実体化して側入力にする。外側の各タプルで、相関述語と内側の残りの句をその行集合にかける | 採用 |
| B: 外側行ごとに派生表を再束縛して再実行する | 外側の値を内側に埋め、行ごとに内側の文を束縛・実行し直す | 却下 |

案 B を却下する理由は次のとおり。

- 1 文の実行回数予算が 16 で、外側の行数と同じ回数の実行は成り立たない。予算を引き上げるのは別の判断になる
- 外側の値をトークン列や AST のリテラルとして埋めることになり、インジェクションの危険と、型ごとのリテラル表現・NULL の扱いの分岐が生じる（#1842 の却下理由と同じ）
- 走査が外側の行数 × 内側の表に比例して増え、結合の入力行数上限（`max_input_rows`）や共有バイト予算と同じ単位で数えられない

案 A は、内側の実体化に既存の側スキャン、または派生表の合成 CTE slot の評価をそのまま使う。このため入力行数・リレーション数・`JoinBudget`・比較回数・再評価回数を既存の定義のまま共有できる。

## 決定

| # | 決定 |
| - | ---- |
| L1 方式 | 案 A を採る。LATERAL の relation は left-deep の連鎖の 1 段（新 relation）として置き、結合方式に `Lateral` を足す（`plan::StepPlan` の方式、`exec::join_step` の分岐、新モジュール `sql/join/lateral.rs`）。第 2 の述語評価器・第 3 の実行器は作らない。相関述語は `residual`／`where_tree` の既存評価器で評価し、内側の後処理は `view_buffered` の部品（`plan_outer`／`apply_outer`、`Derived` slot の層）を共有する |
| L2 内側の分解 | 内側 `WHERE` の最上位の連言を「外側参照なし」と「外側参照あり」に分ける。前者は実体化時の WHERE（側スキャンのプッシュダウン、または合成 CTE slot の本文）に残し、後者は外側タプルごとに評価する相関述語にする。等価の相関（`内側の裸の列 = 外側参照`。型クラスは一致）は `semi.rs` と同じキー正準化（`join::values::encode_key_component`）でバケット化し、そのバケットの行だけを評価してよい。これは結果・SQLSTATE を変えない最適化で、#3322 の任意実装とする（L10 の予算判定はバケット化の有無に依存させず同一の式で行う）。バケット化しない場合は全内側行を評価する |
| L3 外側参照の束縛 | 外側参照は「LATERAL より左にある relation（結合連鎖の 0..=k）」の列に限る。束縛は #1842 と同じく、内側スキーマに外側参照ごとの予約内部名の列を足した合成スキーマで行い、評価時はその列へ外側タプルのセルを渡す。外側の値を SQL 文字列やトークン列へ連結しない。右側や後続の FROM 項目への参照、存在しない列は拒否する。SQLSTATE は「関係が見えない」が `42P01`、「列が無い」が `42703` を想定し、#3321 で PostgreSQL 17 実機と照合して固定する。未照合の形は fail-closed で拒否する。予約内部名はエラー文に出さない（固定文言の `42601` に置き換える。#1842 と同じ） |
| L4 外側参照を置ける位置 | 内側 `WHERE` の中だけ（`AND`／`OR`／括弧の中を含む）。内側の投影・`ORDER BY`・`GROUP BY`・`HAVING`・`LIMIT`／`OFFSET` の外側参照と、直近より外のスコープへの参照（`levels_up >= 2`）は固定文言の `0A000` で拒否する |
| L5 内側として受理する形 | 既存の派生表本文の受理範囲（`parse_cte_select_body`。単一の関係〔表・ビュー・CTE〕、WHERE、裸の列の投影、集計・`GROUP BY`・`HAVING`、`ORDER BY`、`LIMIT`／`OFFSET`）をそのまま使う。外側の行ごとの top-n（内側の `ORDER BY` と `LIMIT` の併用。#1847 で `42601` のまま残した形）は、L1 の後処理を外側タプルごとに適用するので #3322 で受理する。行ごとの集計（行が無ければ `count` は 0、それ以外は NULL）も同じ後処理の適用で受理できる設計だが、#3322 では実装せず固定文言の `0A000` とする（後続。受け皿の Issue は未起票）。内側の結合・集合演算・内側に入れ子の LATERAL を置く形・内側の相関サブクエリは `0A000`。`DISTINCT ON` は外側の行ごとに重複排除して受理する（素の `DISTINCT` は `0A000`。`select-distinct-on.md` §9） |
| L6 外側参照が無い LATERAL | 内側が外側を参照しなければ既存の派生表として扱い（合成 CTE slot として 1 回だけ評価）、再評価を数えない。PostgreSQL と同じく FROM の先頭の `LATERAL (SELECT ...)` もこの扱いにする（#3321）。`LATERAL` を `0A000` と固定している既存テストは、#3321 で受理後の挙動へ更新する（期待値を弱めない） |
| L7 再評価の単位 | 再評価 1 回＝`on_acc` を通過した外側タプル 1 件について内側（相関述語と後処理）を評価すること。バケット化の有無・内側の行数に関係なく 1 回と数える |
| L8 再評価回数の上限 | 新しい上限・CLI フラグは設けない。相関サブクエリと同じ `CorrelatedLimits::max_reevaluations()`（既定・ハード上限 100,000、`--max-correlated-reevaluations` で下げる方向だけ）を使う。カウンタは文全体で 1 つにする。`JoinBudget` に再評価の累計を足し、`checked_add` で数えてオーバーフローも超過扱いにする。相関サブクエリ（`CorrelatedBudget`）と LATERAL の再評価が 1 文に併存する形は、#3322 で 2 つのカウンタを 1 つにまとめる。まとめられない形は `0A000` で拒否し、合計が上限の 2 倍になる経路は作らない |
| L9 比較回数 | 比較 1 回＝外側タプル 1 件と内側の行 1 件について相関述語を評価すること。NLJ と同じ `MAX_JOIN_COMPARISONS` を文全体で共有する。LATERAL の段が消費する量は実際に評価した回数ではなく L10 の見積り（論理予算）とする |
| L10 事前判定と副作用ゼロ | LATERAL の段は、評価を始める前に (a) 通過した外側タプル数を残りの再評価予算と、(b) 比較数の見積り（バケット化の有無にかかわらず常に「外側タプル数 × 内側の行数」。`checked_*`）を残りの比較予算と照合する。見積りはバケット化に依存させない。依存させると最適化の有無で受理入力・SQLSTATE が変わり、L2 の不変性と矛盾するため。バケット化で実際の比較が減っても、判定は変わらない。超過なら評価も確保もせずに `54000` を返す。予算の計上は見積り全量の予約・消費で行う。段の評価前に見積り全量を `JoinBudget::charge_comparisons` で一括して消費し、後続段が参照する残予算は実際の比較数・バケット化の有無に依存しない（例: 上限 1,000万・2 段で各見積り 600万なら、1 段目の後の残りは常に 400万で、2 段目は常に `54000`）。ループ内の実比較は消費済みの見積りを超えないことの検査（安全網）だけを行い、予算へ二重に計上しない。判定は可視行（RLS と WHERE のプッシュダウン適用後）の件数だけで行い、`LIMIT`／`OFFSET` の値に依存させない。超過したら文全体を拒否し、部分結果を返さない。SELECT の経路のため、文をまたぐキャッシュ・台帳・世代へは何も書かない |
| L11 入力・出力・リレーション数 | LATERAL の relation は `MAX_TABLE_REFS`／`--max-join-relations` の 1 relation として数える。内側の実体化は `max_input_rows`（`--max-join-input-rows`。`上限 + 1` 件で取得を止めて検出）の対象にする。外側タプルごとの内側の結果行と外側の組（LEFT の NULL 補完行を含む）の累計は `max_output_rows`（`--max-join-output-rows`）で判定し、追加の前に照合する。最終段の早期停止（#1797）の契約は変えない |
| L12 メモリ | 新しいメモリ上限は設けない。内側の実体化、LATERAL の出力領域（L13）、ペア列は、確保の前に `JoinBudget`（`MAX_ARENA_TOTAL_BYTES`）へ計上する。外側タプルごとの作業領域は再利用し、その最大値を確保前に計上する |
| L13 中間表現と決定的順序 | LATERAL の relation の `sides[new_rel]` は、内側の実体化結果ではなく「外側タプル順 → 内側の後処理後の行順」に追記する出力領域（`Vec<ResultRow>`）にする。タプルの slot はこの領域を指す。下流の投影・残余 WHERE・`ORDER BY`・集計は従来どおり `sides` を読むので変更は要らない。`run_joins` の安定ソートは左の relation の索引を優先し、次に出力領域の索引の昇順で並べるため、順序は「外側の決定的順序 → 内側の後処理順」になる。`sort_unstable*` は使わず、`check_sort_determinism.sh` の対象のままにする。PostgreSQL との照合テストでは、外側に `ORDER BY` を付けるか、順序が一意に決まるデータを使う |
| L14 中断 | 外側タプルごとと、内側を評価するループ（`CHECK_STRIDE` で償却）で `interrupt::check()` を呼び、`57014` に協調する（[statement-interrupt.md](statement-interrupt.md) と NLJ の D9 の方針）。時間の上限値は新設しない |
| L15 RLS | 内側の実体化と外側の各 relation の走査は、呼び出したセッションの `PolicyContext`・同じ `read_txn`（単一スナップショット）で、既存の側スキャン、または合成 CTE slot の評価経路を通す。ポリシー述語は行とセッションの文脈だけで決まり、外側の行には依存しない。そのため「1 回実体化した可視行に外側タプルごとの相関述語をかける」ことは、「再評価のたびに同じセッション文脈で RLS を暗黙適用する」ことと同じ可視集合になる。外側の値は相関述語にだけ渡り、ポリシーの評価・可視性の判定には入らない。実体化した行は文 1 回の実行に閉じ、他の文・他セッションと共有しない。上限の判定・バケット・件数は可視行だけで決まる |
| L16 LEFT と RIGHT／FULL | LEFT JOIN LATERAL は外側タプルごとに一致の有無を持ち、内側の結果が 0 行（または ON で全行が落ちた）外側タプルを、内側の列を NULL にして 1 行出す。この NULL 補完行も L11 の出力上限の対象にする（#3323）。`ON true` 以外の ON は、内側の結果行と外側の組に対する残余として評価できる形だけ #3323 で受理し、それ以外は固定文言の `0A000` にする。左側を参照する LATERAL と RIGHT／FULL の組み合わせの SQLSTATE は記憶で断定せず、#3323 で PostgreSQL 17 実機と照合して固定する。未照合の間は束縛段で fail-closed に拒否する（NLJ の D11 と同じ扱い）。`USING`／`NATURAL` と LATERAL の組み合わせも #3323 で扱い、受理できない形は `0A000` |
| L17 入口 | LATERAL の受理は、派生表と同じセッション最上位の `SELECT`／非再帰 `WITH`（`AllowMaterialize`）に限る。`EXPLAIN`・拡張クエリの `$n`（LATERAL 本文の WHERE の TEXT 列）・左側を持つ LATERAL を含む JOIN 本文のビューは #3324 で受理した（「実装メモ（#3324）」）。派生表の本文の中の LATERAL・LATERAL 本文の中の LATERAL・単一 FROM の派生表／LATERAL のビュー本文は固定 `0A000`／従来のコードのまま（「拒否する形」節）。cursor・COPY・CTAS・DML の `FROM`／`USING`・集合演算の枝・`WITH RECURSIVE` は従来どおり拒否する。Describe と Execute は同じ束縛を通し、上限の判定は実行段で行う（join-limits-cli.md の D5 と同型） |
| L18 関数の relation の形 | `LATERAL unnest(<列参照>) [WITH ORDINALITY] [[AS] 別名 [(列名, ...)]]` を、派生表と同じプレースホルダ（`?derived<N>`）の 1 relation として結合連鎖に置く（#3360）。別名なしは PostgreSQL と同じ relation 名 `unnest` を合成する。実行は `sql/join/lateral_unnest.rs`（`lateral_step` の前段の供給元）。基底の行・後処理の層は持たず、外側タプルごとに引数の配列セルから要素行を作り、外側の文の側スキャンを適用して arena へ追記する。後段（ON の評価・NULL 補完の `materialize_step`）は #3323 と共有し、第 2 の評価器・実行器は作らない。合成 CTE は「左側 relation の当該列を出力列数だけ投影する本文」で、評価はせず（行は使わない）、公開列名・relation の解決と既存の検証を通すための足場にする |
| L19 引数の束縛 | 引数は「左側の 1 つの relation の列の裸の参照」を 1 個以上（修飾あり・左側にだけある非修飾名）。束縛は `lateral_bind::bind_lateral_unnest_arg`（`42P01`／`42703`／`42702`／RIGHT・FULL は `42P10`。引数なしは `42883`）。外側の値は SQL 文字列・トークン列・AST のリテラルへ連結せず（L3）、実行時は外側タプルの当該セル（`Cell::Array`）を直接読む。式・定数の引数、別々の relation の列、既定の列名が重なる複数引数は固定文言の `0A000`。`LATERAL` の語は省略できる（#4533） |
| L20 出力列 | 要素型は左側 relation のスキーマの列型（`ColumnType::Array`）から決める。序数列は `bigint`。名前は PostgreSQL 17.12 と同じ（別名なしは `unnest`／`ordinality`、別名 `u` のみは値の列が `u`・序数は `ordinality`、列名リストで改名、列数超過は `42P10`）。非配列の列は `42883`。Describe と Execute は同じ導出（`unnest_columns_for`）を通す |
| L21 意味論 | NULL 配列・空配列は 0 行（LEFT では NULL 補完行を 1 行出し、序数も NULL）。NULL 要素は値 NULL の行。多次元配列は行優先に平坦化する。順序は「外側タプル順 → 要素順」（L13 と同じ安定順。`sort_unstable*` は使わない） |
| L22 上限 | 再評価 1 回＝`on_acc` を通過した外側タプル 1 件（`max_reevaluations` と照合）。評価の前に、通過した外側タプルの配列の要素数（確保なしで読む）の総和を `checked_add` で求め、`max_output_rows` と照合する。比較数の見積りは候補行の総和で、`MAX_JOIN_COMPARISONS` から一括して消費する。外側タプルごとの出力は側スキャンの出力量を適用の前に計上する。超過・オーバーフローは評価も確保もせずに `54000`。判定は可視行だけで行い `LIMIT`／`OFFSET` の値に依存させない。外側タプルごとに `interrupt::check()` を呼ぶ |
| L23 RLS | 関数は記憶域を読まない。入力は呼び出したセッションの `PolicyContext`・同じ `read_txn` で可視になった外側の行のセルだけで、新しい可視性判定の経路は作らない（L15 と同じ可視集合） |
| L24 WITH ORDINALITY（単独の FROM 関数） | `FROM f(...) WITH ORDINALITY [[AS] 別名 [(列名, ...)]]` も受理し、本体の出力の末尾へ 1 始まりの `bigint` 列 `ordinality` を足す（`function_scan` の抽出と `plan`。実行は本体の行へ序数を付ける）。`WITH` の後が `ORDINALITY` 以外は `42601`。`ROWS FROM (...)` は固定文言の `0A000`（#3160） |

## SQLSTATE

| 事象 | SQLSTATE | 判定位置 |
| ---- | -------- | -------- |
| 再評価回数・比較回数・出力行数・入力行数・共有バイト予算の超過（オーバーフローを含む） | `54000` | LATERAL の段の評価前（L10）。ループ内は安全網 |
| 左側以外への参照・存在しない列・左側の複数 relation で曖昧な非修飾名 | `42P01`／`42703`／`42702`（#3321 で PostgreSQL 17 実機と照合済み） | 束縛段 |
| 相関述語の型が合わない比較（`bigint = text` など） | `42883`（#3322 で PostgreSQL 17.12 実機と照合済み。同じ型の組で同じ SQLSTATE） | 実行段の束縛（基底と左側の評価の後・外側タプルの評価の前。Describe では判定しない） |
| 外側参照を置けない位置・`levels_up >= 2`・受理しない内側の形・`unnest` 以外の集合を返す関数との LATERAL（多引数・式の引数を含む）・`ROWS FROM` | `0A000`（固定文言） | 構文段・束縛段 |
| `LATERAL unnest(...)` の引数が配列でない列・引数なし | `42883`（#3360 で PostgreSQL 17.12 実機と照合済み） | Describe・実行段（左側のスキーマから導出） |
| `unnest` の列名リストが列数を超える・`WITH` の後が `ORDINALITY` 以外 | `42P10`・`42601`（#3360 で照合済み） | 構文段・束縛段 |
| RIGHT／FULL と左側を参照する LATERAL（`ON true`・ON 条件・`USING`） | `42P10`（#3323 で PostgreSQL 17.12 実機と照合済み。左側の修飾子を参照した時点で、列が無くても `42P10`）。左側を参照しない RIGHT／FULL は受理 | 束縛段（外側の文の検証より前） |
| 相関 LATERAL の `USING`／`NATURAL`（PostgreSQL は受理。本実装は未対応） | `0A000`（固定文言） | 外側の文の検証の後 |
| 切断・statement_timeout による中断 | `57014` | `interrupt::check()` |

エラー文は英語の固定文言にし、行・件数・他テナントの存在情報を含めない（含めるとしても上限値だけ）。新しい `wire_code` クラスは追加しない。

## テナント境界（RLS）

L15 のとおり、すべての再評価は呼び出したセッションの `PolicyContext`・同じ `read_txn` の可視行だけを使う。外側の値はポリシーの評価に入らず、テナント境界を緩める経路は作らない。3 テナントの越境試験（ポリシーあり・なし。`crates/engine/tests/table_rls/rls10_lateral_paths.rs`）は #3324 で固定した。

## セキュリティ考慮（OWASP Top 10）

| 観点 | 対応 |
| ---- | ---- |
| アクセス制御 | L15。再評価は呼び出したセッションの文脈の可視行だけを使う |
| インジェクション | L3。外側の値を SQL 文字列・トークン列・AST のリテラルへ連結しない。評価は束縛済みの構造だけで行う |
| 不安全な設計（DoS） | L7〜L12。再評価・比較・入力・出力・バイトを既存の上限で評価前に判定する（`54000`、`checked_*`、確保前の計上）。中断点は L14。CLI は下げる方向だけで新しい設定は増やさない |
| 設定ミス・情報漏えい | エラー文は固定文言で、予約内部名・行・件数・他テナントの存在情報を出さない。SQLSTATE を照合していない形は fail-closed にする |

## 実装メモ（#3322）

- 内側の分解: 左側を参照する LATERAL 1 件を合成 CTE 2 つ（`?derived<N>_base`・`?derived<N>`）へ分ける。基底は「内側の関係から、本文が参照する列を投影し、外側参照を含まない連言だけを `WHERE` に残した本文」（tail なし）で、文内で 1 回だけ評価する（既存の `Scan` slot）。後処理は「元の投影・`ORDER BY`・`LIMIT`・`OFFSET` を基底へ適用する本文」で、既存の `Derived` の層になる。Describe は従来どおりこの `Derived` から列を導出するため、Execute と結果列が一致する
- 相関述語: `lateral_bind` が取り除いた連言を `SELECT * FROM <内側> WHERE <連言>` の形で保持し（予約内部名のまま）、ビュー本文と同じ判定表で `WherePredicate` へ解析して `JoinCteInputs::lateral` で運ぶ。実行段が基底の列と外側参照ごとの予約名の列から成る合成スキーマへ束縛する（基底と左側の評価の後・外側タプルの評価の前に行い、基底や外側が 0 行でも同じエラーになる。束縛はスキーマだけで決まり、行の内容に依存しない）。Describe は相関述語を束縛しないため、型の合わない比較は Execute でだけ `42883` になる
- 実行: 結合方式 `Lateral`（`join/lateral.rs`、`exec::run_joins_lateral`）。外側タプルごとに相関述語 → 後処理の層 → 外側の文の側スキャンの順に適用し、出力領域（arena）を `sides[新 relation]` に据える。外側の WHERE の結合キーへの昇格は LATERAL の段では行わない（内側の `LIMIT` の後に効かせるため）
- 上限: 再評価回数は `JoinBudget` が持つ（上限は `CorrelatedLimits::max_reevaluations()` を `execute_with_cte_inputs` で設定する。`JoinLimits` の構造体リテラルを増やさないための置き場の選択で、L8 の「1 つのカウンタ・同じ上限」は保たれる）。JOIN 経路には `CorrelatedBudget` が無く、LATERAL の本文に相関サブクエリを置かせない（サブクエリを含む形は固定文言の `0A000`、外側の WHERE のサブクエリは JOIN の WHERE が `42601` で拒否する）ため、2 つのカウンタは 1 文に併存しない。比較数は見積り（外側タプル数 × 基底の行数）を評価前に一括して消費し、作業領域（基底の複製の最大値・後処理の出力の上界）は評価前に 1 回だけ計上する。出力行は追加の前に `max_output_rows` と照合する。基底の暗黙の結果行数上限は後処理が外側タプルごとに絞るためハード上限まで緩め、入力行数は `max_input_rows` で判定する
- 等価キーのバケット化は実装していない（L2 の任意最適化。結果・SQLSTATE は変わらず、L10 の判定もバケット化に依存しない）
- 受理しない形（いずれも評価前に固定文言の `0A000`）: 集計・`DISTINCT`・窓を含む本文（行ごとの集計。受け皿 Issue は未起票）、本文のサブクエリ、`SELECT *`
- 照合: PostgreSQL 17.12 の実機で、top-1・`OFFSET`・NULL の外側値・`OR`・2 段の LATERAL・外側 WHERE の結果と、`bigint`／`text` の比較の `42883` を確認した

## 実装メモ（#3323）

- `ON true` の LEFT／RIGHT／FULL は、抽出段が `CROSS JOIN` へ書き換えたうえで `build_statement` が結合段の種別（`JoinStep::kind`）を Left／Right／Full へ戻す（段が `Cross`＋`Inner` でなければ `Internal`）。非相関の形は通常の派生表（L6）として既存の直積経路の NULL 補完に乗る。`ON <条件>` は外側のトークン列に残るため、既存の結合パーサー・ON の分解（キー・`on_acc`・`on_new`・`on_mixed`）をそのまま使う
- 実行（`join/lateral.rs::lateral_step`）は 2 段。前段は外側タプルごとに相関述語・後処理・側スキャンを適用して候補ペアを作る。後段は arena を `sides[新 relation]` へ据えたあと、候補ごとにキー等価・`on_new`・`on_mixed` を `residual::eval_all` で評価して一致を決め、一致の無い外側タプルを `exec::materialize_step` で NULL 補完行にする。ON は内側の `LIMIT`／`OFFSET` の後に効く（PostgreSQL と一致）。`on_acc`（外側だけを参照する ON）は外側タプルごとに 1 回だけ評価し、偽のタプルは再評価予算・比較見積りに数えない
- WHERE の strict な述語が LATERAL の列を参照すると、既存の外部結合の簡約で `preserve_acc` が落ち、実質 INNER になる（PostgreSQL と一致）。NULL 補完された relation を参照する後続の LATERAL は、外側値を NULL として相関述語へ渡し（strict な比較は偽）、INNER は行を落とし LEFT は NULL 補完する
- NULL 補完行も出力上限（`max_output_rows`）と最終段の停止閾値の対象で、実体化の前に判定する。候補数（ON で落ちるものを含む）も追加前に出力上限と照合する
- RIGHT／FULL: 左側を参照する形は束縛段が `LateralReferenceInvalidJoinType`（`42P10`。固定文言）で拒否する。内側の未知列（`42703`）は本文のテキスト順で先に現れた場合だけ `42P10` に先行する。未知の修飾子（`42P01`）は束縛の後段で判定するため、左側参照より前に書かれていても `42P10` が先に出る（PostgreSQL との意図した差。照合した `z.a` のみの形は一致）
- 相関 LATERAL の `USING`／`NATURAL`（INNER／LEFT）は固定文言の `0A000`。左側を参照しない `USING`／`NATURAL`／RIGHT／FULL は通常の派生表と同じ経路で受理する
- 照合: PostgreSQL 17.12 の実機で、LEFT の `ON true`・内側のみ／外側のみ／混在の ON（LEFT と INNER）・`OFFSET` で空になる内側・WHERE の strict／外側のみの述語・LEFT の連鎖・非相関の LEFT／RIGHT／FULL・RIGHT／FULL の `42P10`／`42703`／`42P01` を、alice 相当の 6 行と carol 相当の 5 行で確認した（`crates/engine/tests/sql_t40_up/sql62_lateral_left.rs`）

## 実装メモ（#3360）

- 方式: `LATERAL unnest(<列>)` は本文つき LATERAL の「基底の行を外側タプルごとに絞る」供給元とは別の供給元（`LateralRuntime::Unnest`）で、`lateral_step` の前段だけが分岐する（`base_front`／`unnest_front`）。後段・`materialize_step`・最終段の停止閾値・NULL 補完行の出力上限は共有する。`JoinLateral` へ `unnest` を足し（`correlated` は空、`outer_refs` は引数の列。複数引数は引数の順に 1 列ずつ）、`plan::bind_lateral_steps` が引数の列を左側 relation の側投影へ登録するため、引数の列が SELECT に現れなくてもセルが側スキャンの結果に載る
- 足場の slot: 合成 CTE は「左側 relation の列を出力列数だけ投影する本文」（`SELECT arr, arr FROM <左側>`）で、公開列名・relation の解決と既存の検証（`validate_cte_definition_at`・`derived_output_names`）を通すためだけに置く。`core.rs` の Execute・Describe は `JoinLateral::unnest` が `Some` の relation で slot を評価・Describe せず（記憶域を読まない）、左側のスキーマから列を導く。`EXPLAIN` は #4361 で受理した（「実装メモ（#4361）」）。`LATERAL <名前> (`・`LATERAL ROWS FROM` は従来どおり固定 `0A000`
- 要素のセル化: 行 codec の `ArrayValue`（`flat()`）から結果セルを直接作る（`matview::value_to_cell` と同じ対応）。`cast_value::array_to_values` は使わない（bigint の 2^53 超・ENUM・多次元を扱えないため）。ENUM 要素は配列型が持つ語彙から列型を引く
- 受理しない形（いずれも評価前に固定文言の `0A000`）: `unnest` 以外の関数名（`LATERAL f(...)`・`generate_series` を含む）・多引数・式や定数の引数・`ROWS FROM`・相関の `USING`／`NATURAL`。`LATERAL` を付けない後続位置の関数は従来の `42601` のまま（`generate_series` の扱いは #4532 で変わった。「実装メモ（#4532）」。多引数と `LATERAL` を付けない後続位置の `unnest` は #4533 で受理。L19）
- 照合: PostgreSQL 17.12 の実機で、4 行（NULL 配列・空配列・NULL 要素・多次元・`text[]`・`bigint[]`）の結果と列名、LEFT／INNER の ON 条件（列どうし・文字列リテラル・行 id との比較）、連鎖した 2 つの `unnest`、`42883`（非配列・引数なし）・`42P01`・`42703`・`42P10`（RIGHT／FULL・列名リスト超過）・`42601` を確認した（`crates/engine/tests/sql_t40_up/sql62_lateral_unnest.rs`）。JOIN の述語は列どうし・文字列リテラルとの比較までが書ける範囲で、数値リテラルとの比較は既存の JOIN の制約（本 Issue の範囲外）

## 実装メモ（#4532）

- `LATERAL generate_series(整数, array_upper(<左側の配列列>, 整数) [, 整数]) [WITH ORDINALITY] [AS] 別名` を
  `unnest` の経路へ合流させた（`JoinLateral::unnest` の `series` が定数引数を持つ）。列の束縛は L19 と同じで、
  出力の値列は `integer`。件数は `series_count` で確保の前に総和を判定する。
- 上記以外の引数の形と別名なしは固定の `0A000`、系列の `EXPLAIN` も `0A000`。差は
  `system-catalog-tenant-boundary.md`「P9 の実装（#4532）」。

## 実装メモ（#3324）

- **EXPLAIN**: `EXPLAIN`（`ANALYZE`・`VERBOSE`・`COSTS OFF`・`FORMAT JSON` を含む。`FORMAT JSON` と `ANALYZE`／`VERBOSE` の併用は従来どおり `0A000`）は、非 EXPLAIN と同じ検証本体（派生表ゲート → `explain_cte_target` → JOIN の段の木）を通る。外側参照のある段だけ `join_method: lateral` に `reevaluation: per_outer_row` が付く（外側参照の無い LATERAL は通常の派生表の段で、この行は出ない）。表名・別名・列名・予約内部名・行数・LIMIT 値は出さず、全テナントで同一。LATERAL の側の `cte` 節の下には基底の `cte_source: with` が 1 段入る（基底 slot の内部名。値は出ない）。未知の列は EXPLAIN でも束縛段で `42703`（実行と同じ）。`EXPLAIN` と `$n` の併用は従来どおり `42601`
- **`$n`**: 受理するのは LATERAL 本文（本文の FROM が単一の表のもの）の WHERE の最上位の連言に置いた `<内側列> (= | < | > | <= | >=) $n`。内側の別名／表名で修飾してよく、外側参照の連言と併用できる。型は内側の表の列から引き、**TEXT 系の列に限る**（引けない場合は `Text`。DATE・ENUM・整数・ベクトル等の列は Parse で固定 `42601`）。派生表の本文は整数の比較・`BETWEEN`・`<>` をリテラルでも持てない（既存の本文の文法）ため、これらの `$n` も同じ `42601`。外側の WHERE・投影・ON・LIMIT・`OR`・括弧・`::` 付き・`$n = <列>`・外側参照の列との比較・LATERAL を 2 つ持つ文・非 LATERAL の派生表の `$n` は `42601`。Describe 用の等価述語の序数フラグは LATERAL 文では渡さない（空＝すべての実リテラルを検証する）。Bind は検証済みのリテラルへ置換して再解析するため、結果は簡易クエリと同一。実装は `sql::params::lateral_param_layout`（受理位置の単一情報源）
- **ビュー本文**: 本文が「左側を持つ LATERAL を含む JOIN（CTE 入力はすべて派生表。利用者 CTE を含まない）」で、非集計なら `LIMIT` を持つときに受理する。構造検証（`CREATE VIEW` の構文段。列を引けない）は固定文言の `0A000`（`lateral_bind::UNRESOLVABLE_LEFT_COLUMNS`）を合図に受理を保留し（`ViewBodyKind::LateralDeferred`。relation 一覧は本文を構文解析して列挙する。「Issue #4584 追記」）、`create_view` が write txn 内の実カタログ（`Resolved`）で再検証して確定する。格納済み本文の形状導出（`DROP TABLE` の `2BP01`・`OR REPLACE` の循環検査）は保留形のまま保守側（`buffered`・`join`）に倒す。参照時は同じ分類を再実行し、参照者自身の `ctx`・同じ `read_txn` で既存の CTE 入力つき JOIN の実行器が評価する（作成者の可視性は引き継がない。第 2 の実行器なし）。LATERAL の内側の表も依存 relation に入る（`DROP TABLE` は `2BP01`、`OR REPLACE` は再検証）。`public.` の修飾は作成時に落とす。解決されずに残るスキーマ修飾は、構造検証の構文解析が `42601` で拒否する。ビュー経由の `EXPLAIN` は集計・LIMIT・JOIN 本文のビューと同じ `42601`
- **入れ子**: 派生表の本文の中の LATERAL（`(SELECT ... FROM a, LATERAL (...) b) t`）は、派生表・CTE の本文が単一の関係に限られる（JOIN を持つ本文が無い）ため固定 `0A000` のまま。LATERAL 本文の中の LATERAL も同じ。PostgreSQL の意味での入れ子を動かすには JOIN を本文に持つ派生表が要り、別機能になる
- **越境試験**: `rls10_lateral_paths.rs` が、3 テナント・Private の有無（`PolicyContext::new`／`with_visibilities`）・A の `other` を絞るポリシーの有無・外側と内側が同じ表／別の表・コンマ／CROSS／INNER ON true／LEFT ON true の全組合せを、独立オラクルと照合する。他テナントの Private 行を置いた DB と置かない DB（双子）で、結果・NULL 補完の数・`EXPLAIN`・`54000` の境界と文言（再評価上限・出力上限）・束縛エラーの `wire_code`／文言が一致することも固定した。LATERAL ビューは作成者ではなく参照者の可視行で評価され、`$n` 経路の結果は簡易クエリと一致する
- 照合: PostgreSQL 17 実機との照合は本 Issue では実施していない（未照合）。EXPLAIN の語彙・`$n` の受理位置・ビューの受理範囲は本リポ固有の契約で、PostgreSQL の出力とは一致しない

## 拒否する形（#3324 時点）

本節は意図的な拒否の根拠（`intentional:` 注記の参照先）。いずれも固定文言の `0A000`、または派生表を置いた場合と同じコードで、書き込みは起きない。

| 形 | コード | 理由 |
| -- | ------ | ---- |
| 外側参照を投影・`ORDER BY`・部分クエリの内側に置く | `0A000` | 外側参照は本文の WHERE の連言にだけ置ける（L5） |
| 派生表の本文の中の LATERAL・LATERAL 本文の中の LATERAL | `0A000` | 派生表・CTE の本文は単一の関係に限り、JOIN を持つ本文が無い |
| LATERAL の本文が SELECT 以外（VALUES・WITH） | `0A000` | 本文を単一の関係へ写せない |
| 別名なしの LATERAL（複数リレーションの FROM） | `0A000` | 公開名が内部名になる |
| 書き込みを伴う CTE との併用 | `0A000` | 書き込みを発生させない |
| cursor・COPY・CTAS・具体化ビュー・単一 FROM の派生表／LATERAL のビュー本文 | 派生表と同じコード | 受理する入口は L17 のとおり |
| ビュー経由の `EXPLAIN` | `42601` | 集計・LIMIT・JOIN 本文のビューと同じ |

## 実装の割り当て

| Issue | 範囲 |
| ----- | ---- |
| #3321 | 構文受理（L6・L17 の一部）と左側の列の束縛（L3・L4） |
| #3322 | INNER／CROSS／カンマの再評価の実行器（L1・L2・L5 の top-n・L7〜L15）。行ごとの集計（L5 の後半）は後続 |
| #3323 | LEFT JOIN LATERAL・ON 条件・RIGHT／FULL の SQLSTATE 照合（L16。実装済み） |
| #3324 | EXPLAIN・`$n`・ビュー本文（L17）・3 テナントの越境試験（L15）。入れ子は固定 `0A000` のまま（実装済み） |
| #3360 | `LATERAL unnest(<左側の配列列>) [WITH ORDINALITY]` と単独の FROM 関数の `WITH ORDINALITY`（L18〜L24。実装済み） |

## 対象外

| 項目 | 受け皿 |
| ---- | ------ |
| `unnest` 以外の集合を返す関数との LATERAL（`LANGUAGE sql` の UDF・`generate_series` ほか。`array_upper` を上限にする整数 `generate_series` は #4532 で受理）・単独の `FROM unnest(...)`・式／定数の引数の `unnest` | 固定文言の `0A000`・`42601`（単独の整数 `generate_series` は #3799 で受理、他の組み込み関数は `42883`）。受け皿は #3160（組み込みの集合返却関数）・#3533（Tx 内の内側の形）。UDF の LATERAL は外側行ごとに本体を再実行する方式（案 B 相当）が要るため L1 の枠外 |
| `ROWS FROM (...)` | `0A000` のまま（#3160 の追跡注記） |
| 内側の投影・`ORDER BY` などに置く外側参照、内側の結合・集合演算・相関サブクエリ、DML の `FROM`／`USING` での LATERAL、比較回数上限の CLI 化 | 現時点では対応しない（受け皿の Issue なし）。理由: 1 回の実体化と外側タプルごとの後処理という L1 の方式で、まだ束縛の部品が無い |
| 行ごとの集計・`DISTINCT`・窓を含む相関 LATERAL の本文、相関 LATERAL の本文の `SELECT *`・サブクエリ（`LEFT` での `count(*)` が 0 になる挙動を含む） | #3322・#3323 では固定文言の `0A000`。受け皿の Issue なし（要起票。人間が判断） |
| 相関 LATERAL の `USING`／`NATURAL`（INNER／LEFT） | #3323 では固定文言の `0A000`。受け皿の Issue なし（要起票。人間が判断） |
| 派生表の本文の中の LATERAL（JOIN を持つ本文の派生表）・LATERAL 本文の中の LATERAL | #3324 では固定 `0A000` のまま（意図的な拒否。受け皿の Issue なし。「拒否する形」節） |
| LATERAL 文の外側の WHERE・ON・投影の `$n`（一般の JOIN の `$n`）、LATERAL 本文の整数・日付・ENUM 列・`BETWEEN` の `$n` | `42601` のまま（受け皿の Issue なし。派生表の本文の文法の拡張が前提） |
| 単一 FROM の派生表／LATERAL・LATERAL を含まない派生表のビュー本文、ビュー経由の `EXPLAIN` | 従来のコードのまま（受け皿の Issue なし） |

## Issue #3799 追記（整数 `generate_series` と外側の式項目）

- 単独の `FROM generate_series(整数, 整数 [, 整数])` と、`INSERT ... SELECT` の内側の同形を受理する。`LATERAL generate_series` は #3799 では `0A000` のまま（#4532 で一部の形を受理。「実装メモ（#4532）」）。
- 対象外（未対応。固定の拒否。受け皿は #3160（数値・時刻型の引数）・#3533（`INSERT ... SELECT` の内側の形の拡張））: 数値・時刻型の引数（`0A000`）、`INSERT ... SELECT` の内側のルーチン集合返却関数（`42601`）、ビュー・CTE の外側の式項目（`42601`）。理由: 整数以外は型の決定・精度規則が別設計で要り、外側の式評価は FROM の関数に限って開けたため。

## Issue #3642 追記（左側への同名列の ADD COLUMN）

- 事象: 非修飾の外側参照（`LATERAL unnest(arr)`・内側 `WHERE` の `j`）を持つビューで、左側の別の表へ同名列を足すと参照時の束縛が曖昧になり、固定文言の `XX000` になっていた。内側の表へ同名列を足すと、外側参照が内側の列へ黙って束縛し直され、結果が変わる。
- 方式の比較:

| 案 | 内容 | 判定 |
| -- | ---- | ---- |
| A | 作成時に外側参照を修飾形へ解決して保存する（PostgreSQL に近い） | 採用（#4364。「Issue #4364 実装メモ」）。#3642 の時点では見送っていた |
| B | 追加の前後で依存ビューを同じカタログ照会で分類し、分類が失敗する・外側参照の束縛結果が変わる追加を拒否する | 採用。#4364 以後は、旧形式の格納本文と書き換えなかった形の安全弁として維持 |
| C | 参照時に LATERAL 本文の曖昧・未知の列を `42702`／`42703` で返す | 採用（B の補完。作成時の写像と対称） |

- 判定規則: `ADD COLUMN`（全変種の共通本体 `add_column_to_catalog_in_txn`）が、対象の表を直接・連鎖で読むビューの閉包を追加前に分類して束縛結果（`JoinLateral::sites`）を記録し、追加後に同じ write txn で再分類して比べる。違えば `DependentViewsExist` を返し、呼び出し元が txn を破棄する（部分適用なし）。追加前から分類できない本文は対象外（参照時にもともと失敗する）。
- SQLSTATE: ADD COLUMN の拒否は固定文言の `0A000`（表名・ビュー名を含めない）。参照時の LATERAL 本文の曖昧列は `42702`、未知列は `42703`。LATERAL を含まない破損は従来どおり `XX000`。
- PostgreSQL との差: PostgreSQL は作成時に列を解決して保持するため同名列の追加を受理する。#4364 で本実装も受理へ移した（下の「Issue #4364 実装メモ」）。
- 対象外: LATERAL を含まない相関副問い合わせは、ビュー本文として作成できる形がなく（`42601`）、束縛し直しは起きない（`sql4364_lateral_view_resolution.rs` で固定）。
- 固定した経路: ビューのビュー（下位の LATERAL ビューの束縛が変わる追加を拒否し、上位の結果も変わらない）・SCHEMA 修飾名。`view_body_shape` が失敗して逆辺に載らないビューは、追加の閉包へ含めて束縛の分類を前後で比べる（逆辺に頼らず fail-closed）。追加前に分類できないビューは追加前の参照時にもともと失敗するので対象外で、追加後に分類が成功へ変わるのはエラーが結果へ変わるだけなので受理する。
- 比較する署名は、外側参照の出現ごとの束縛先（本文中の出現順・重複を除かない `sites`）。`outer_refs` は重複を除くため、同じ列を指す別の出現が残ると、一部の出現だけが内側へ束縛し直されても変わらない。外側参照は最上位 `WHERE` の中だけ（L4）なので、SELECT リスト・`ORDER BY` に外側参照が出る形はそもそも受理されず、出現ごとの比較で全ての出現を覆う。
- 一時表・RLS のある表を経由する経路（Issue #4356。`sql4356_lateral_view_temp_rls.rs`。受け皿 #4364）: 保護の欠けは見つからず、実装の変更は不要だった。いずれも 3 テナントで、手で計算した期待集合との一致・結果が空でないこと・他テナントの private 行が出ないことを確かめる。
  - 一時表を外側・内側に置く LATERAL ビューの作成は `0A000` で、ビューは残らない（`view_with_a_temp_table_as_the_lateral_*_is_refused_and_not_created`）。
  - 永続ビューの基表と同名の一時表（`j` を持つ）を各テナントが作っても、永続ビューの結果は変わらず一時表の行は出ない（`temp_tables_shadowing_the_base_tables_*`。受理として固定）。
  - 一時表で隠された名前への `ADD COLUMN j` は `0A000` で永続側へ届かず、一時表を落とした後は永続側のガードが同じ `0A000` で拒否する（`add_column_on_a_name_hidden_by_a_temp_table_*`）。
  - RLS のポリシーは LATERAL の内側・外側のどちらでも、ポリシーを張ったテナントにだけ適用され、他テナントの結果には影響しない（`lateral_view_applies_each_tenants_own_policies_*`）。ポリシーのある表への束縛が変わる `ADD COLUMN`（変種を含む）は、どのテナントから実行しても `0A000` で、ビューとビューのビューの結果が変わらない（`add_column_rebinding_through_policy_tables_*`）。束縛に触れない追加は受理される。

## 実装メモ（#4361）

- `EXPLAIN [ANALYZE]`（`VERBOSE`・`COSTS OFF`・`FORMAT JSON` を含む）の中の `LATERAL unnest(<左側の配列列>) [WITH ORDINALITY]` を受理する。`join_explain_node` は Execute・Describe と同じ `unnest_columns_for` で合成スキーマを導き、足場の slot は評価しない。拒否していた多重防御は外した
- 側の節は `function_scan`（`relation: <N>`・`function: unnest`・`ordinality: present|none`）。結合段は `join_method: lateral`・`reevaluation: per_outer_row`。名前・列名・行数・配列長は出さず、全テナントで同一。`ANALYZE` の `actual_rows` は実行の行数と一致する
- 拒否する形（`unnest` 以外の関数・多引数・式の引数・相関の `USING`・`ROWS FROM`）と束縛エラーは非 EXPLAIN と同じ検証本体を通り、検証段で返るので副作用を残さない
- PG17 照合（使い捨て `postgres:17`、17.12）: `EXPLAIN (COSTS OFF) ... CROSS JOIN LATERAL unnest(d.arr) AS u(v)` は `Nested Loop` の下に `Seq Scan on docs d` と `Function Scan on unnest u`。`LEFT JOIN LATERAL ... WITH ORDINALITY ... ON true` は `Nested Loop Left Join`。`ANALYZE` の最上位は `actual rows` が実行の行数（3 行表・配列 `{1,2}`／NULL／`{}` で 2）。`ROWS FROM (unnest(...))` と `generate_series` の LATERAL も PG17 は受理する（本実装は固定 `0A000`。`generate_series` は #4532 で一部の形を受理した。「実装メモ（#4532）」。`ROWS FROM` は #3160）。語彙は本リポ固有の契約で PG の出力とは一致しない

## Issue #4364 実装メモ（作成時の解決の保存）

- PG17 実機との照合（使い捨ての `postgres:17`。`vector` 列を除いた同形の表）: LATERAL 本文の非修飾の外側参照 `j` は、作成時に `d.j` へ解決されて保持される（`pg_get_viewdef` が `x.body = d.j` を返す）。左側の別の表へ `j` を足しても、内側の表へ `j` を足しても `ADD COLUMN` は受理され、ビューの結果は変わらない。`LATERAL unnest(arr)` も `unnest(d.arr)` に解決され、左側への同名列の追加は受理される。明示 Tx の中の `CREATE VIEW` → `ADD COLUMN` → `COMMIT` も成功する。
- 方式: 実カタログで検証する段（write txn の中。`Storage::create_view_in_txn`・`create_or_replace_view_in_txn`）が、`sql::view_resolution::qualify_stored_body` で最上位の LATERAL 本文の非修飾の外側参照（`unnest` の引数を含む）を `<左側の別名>.<列>` の修飾形へ書き換え、書き換えた本文を保存する。書き換えは本文のテキストそのものに入るので、本文を読み直す経路（ビューのビュー・SCHEMA 修飾・カーソル・論理ダンプ）はすべて同じ解決を見る。
- 自己検証（fail-closed）: 書き換えた本文を同じ lookup で分類し直し、元の本文と文（`Statement`）・読む relation・束縛の署名がすべて等しいときだけ採用する。一致しない・分類に失敗する・本文が上限を超える場合は元の本文を保存する。
- 書き換えない形（安全弁。拒否は従来の `AddColumnViewGuard`）: 修飾子が内側の relation の修飾子と衝突する・左側の複数の relation に当たる・別名なしの SCHEMA 修飾表のように素の識別子の修飾子にできない・ネストした派生表を含む本文・`WITH` 付きの本文。旧形式（#4364 より前に作られた）の格納本文も同じで、前後比較ガードが `0A000` で守る。
- 最上位（`WHERE`・投影・`ON`）の非修飾名は書き換えない。曖昧になる追加は前後比較で分類が失敗し、従来どおり `0A000`。
- 一時表を参照するビューの作成・一時表の `ALTER` は一時表の既知の制約（`docs/design/temp-table.md`）で、`intentional:` として固定した。

## Issue #4584 追記（ビュー作成時の依存先の列挙）

- 事象: 保留した LATERAL 本文の依存先を字句走査で集めていたため、構文の語と同じ綴りの引用つきの表（`"lateral"`）が記録されず、`DROP TABLE` が通ってビューの参照が `XX000` になった。
- 修正: 作成時の存在確認と依存の記録を、`WITH HOLD` の定義の照合（#3641）と同じ構文解析の列挙（`lateral_deferred_body_relations`）にそろえ、字句走査を削除した。列挙できない本文は作成を拒否する。
- 列挙の範囲（`EnumerationScope`）: 左側の列を引けない段では、非修飾の外側参照（`t.x = k2`）が内側の列どうしの比較に見え、述語の解析が落ちる。作成の列挙は、副問い合わせの無い LATERAL 本文の `WHERE` を解析から外す。relation の名前は副問い合わせにしか書けず、外す範囲に `SELECT` が無いことを確かめるので、節の終わりの判定がずれても名前は欠けない。副問い合わせがあれば従来どおり解析して拒否する。
- 権限の判定と `WITH HOLD` の閉包は、範囲を広げない（`EnumerationScope::Stored`）。保存時に修飾されない非修飾の外側参照を持つビューは、所有者がロールなら従来どおり `42501`。広げると読めるようになるため、別に判断する。
- 順序: 先頭（保存する `base_relation`）は構文解析の順になる。左側に派生表がある本文では、内側の表から最上位の実表へ変わる（集合は同じ）。評価後射影形の保存済み `base_relation` は再検査しないので、既存の定義に影響しない。
- 既存のビュー: 依存先は保存せず本文から毎回導出するので、移行は要らない。表が残っていれば次の DDL から正しく拒否する。
- 作成を拒否する形は増減しない。解析で落ちる形の code・文言は、構文解析側のものに変わるものがある（入れ子の派生表の別名修飾は `42601` → `42P01`）。本文の形の検査が実カタログの再検証より先になるので、外側の `LIMIT` が無い本文や式の射影項目を持つ本文は、列の解決の誤り（`42703`）などより先に形の `42601` を返す。
- 保存形の照合: 試験で作る保存済みの定義（SCHEMA の内部キーへの修飾後を含む）で、旧列挙が通って作成の列挙が落ちる本文は無かった。
- 依存先が欠けたビューの参照: `XX000` を `42P01`（`a relation read by view "<文が書いた名前>" no longer exists`）にした。定義の中の名前は出さない。欠けているかは下位のビューを辿って調べる。同じ名前の表を作り直すと再び読める。`DROP VIEW` は通る。ビューへの書き込み（`MERGE INTO` を含む）は、自動更新できないビューの `55000` になる（`TRUNCATE` は従来の `42809`）。
- 所有者がロールのビュー: 欠けた表への所有者の権限を確かめられないため、権限の判定が先に `42501` で拒否する（従来どおり。緩めない）。
- 論理ダンプ: 新しく記録に加わるのは構文の語と同じ綴りの表だけで、その表が無いビューは復元時の実カタログの再検証がもともと失敗する。
- PostgreSQL 17（17.11）との差: PG は参照される表の `DROP` を `2BP01` で拒否し、`CASCADE` はビューごと消すので、依存先が欠けた状態は無い。
- 試験: `sql4584_view_lateral_dependencies.rs`・`core/view_missing_dependency_tests.rs`
