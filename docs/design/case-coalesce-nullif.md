# ADR: CASE 式と COALESCE / NULLIF（Issue #921）

## 対象

対象ビヘイビア: `docs/spec/04-behavior/sql-surface.md` SQL-26。
タスク: `docs/spec/05-tasks.md` TASK-210。
関連: SQL-9（宣言的 UDF、TASK-79）・Issue #353（式評価のステップ列コンパイル化）。

式層（`sql::udf_call` の `Expr`/`BoundExpr`/`ExprValue`、`sql::expr_program` の
ステップ列）に検索形 `CASE WHEN … THEN … [ELSE …] END`・`COALESCE(...)`・
`NULLIF(a, b)` と、これらに伴う NULL の概念を追加した。

## 設計判断

### NULL の表現

- 実行時値 `ExprValue::Null`／ステップ列スタック値 `StackValue::Null` を追加。
  `ExprType`（Scalar/Vector/Bool）は変えず、NULL の静的型は文脈（兄弟枝）から
  単一化する。
- 構文 `NULL` は `Expr::Null` として、`CASE`/`NULL` は既存の `AS`/`WHEN` と
  同じ文脈的キーワード（`Token::Ident` の大文字小文字非区別照合）で扱う。
  `Keyword` enum は変えない。
- `Expr::Null` を受理するのは `CASE` の THEN/ELSE・`COALESCE`/`NULLIF` の引数
  の 3 箇所のみ（`sql::udf_call::bind_null_aware`）。それ以外の位置の裸の
  `NULL`、および結果がすべて NULL で型が決まらない形
  （`COALESCE(NULL)`・`NULLIF(NULL, NULL)`・`CASE WHEN … THEN NULL END`）は
  `FeatureNotSupported`（`0A000`）で拒否する（式層に text 型が無いため）。
- NULL 伝播は共有関数で一元化する: `eval_binary`・`apply_builtin`
  （strict 関数扱い）はいずれかのオペランドが NULL なら NULL を返す。
  WASM UDF は RETURNS NULL ON NULL INPUT（NULL 引数ならバックエンドを
  呼ばない。ABI に NULL を表現する値が無いため）。

### AST・型規則

- `Expr`/`BoundExpr` に `Null`/`Case`/`Coalesce`/`NullIf` を追加（通常の
  `Call` と兼用しない: 遅延評価の意味論が異なる・`content_hash` のタグを
  明示できる・UDF 名前空間との衝突を避けられる、の 3 点が理由）。
  `is_reserved_function_name` に `coalesce`/`nullif` を追加し同名 UDF 登録を
  拒否する。
- 束縛済み `CASE` は `ELSE` 省略時に `BoundExpr::Null` を補って正規化する。
- 型検査: `CASE`/`COALESCE` は兄弟枝の型を単一化（不一致は `DatatypeMismatch`
  ＝`42804`）。`NULLIF` は両辺 Scalar 限定（既存の `=` が Scalar 同士しか
  比較できないため）。`CASE WHEN` の条件は許可リストが常に比較の
  `Expr::Binary` に限定するため実質的に到達しないが、束縛段でも Bool 型を
  重ねて検査する（多層防御）。`bind_binary`/`bind_call` の型不一致は
  Issue #1186 で同じ `42804` へ統一した。

### 上限

- `MAX_CASE_BRANCHES`（64）: 1 つの `CASE` あたりの `WHEN` 数。
- `MAX_CASE_NESTING`（8）: `CASE`/`COALESCE`/`NULLIF` の入れ子段数。構文段
  （`sql::allowlist::Parser::case_nesting`）と束縛段
  （`sql::udf_call::BindEnv::case_nesting`）の双方で独立に検査する。束縛段の
  検査は UDF 本体のインライン展開により実際のネストが構文段の計測値
  （文ごとの字面上のネスト）をすり抜けうるために必要（呼び出し元の現在の
  ネスト段数を `bind_call` のインライン展開時に引き継ぐ）。
- 既存の `MAX_EXPR_DEPTH`（32）・`MAX_EXPR_NODES`（1024）は変えず併用する。

### ステップ列コンパイル（Issue #353 拡張）

詳細は `docs/design/expr-step-compilation.md`「分岐命令の追加」節を参照
（ジャンプ命令・pc ループ・停止性・定数畳み込みの扱い）。

### 消費側の NULL 意味論

| 経路 | NULL の扱い |
| ---- | ---- |
| `WHERE` の式述語 | UNKNOWN として行を除外（`Bool(false)` と同じ） |
| 投影の式項目 | `Cell::Null` |
| 集計の `ScalarExpr` | NULL をスキップ（`SUM`/`AVG`/`MIN`/`MAX` は無視、`COUNT(expr)` は非 NULL のみ数える） |
| `CHECK` の式 | UNKNOWN は充足扱い（PostgreSQL 互換。既存の `Declarative` 腕「参照列 NULL は違反にしない」と同じ判断。NULL を返す式を書けるのは DDL 権限を持つ主体のみで制約の迂回にはならない） |

`VECTOR` 列が NULL の行（`dim == 0`）の既存ガード（WHERE/CHECK で UNKNOWN
扱い）は変えない。

### 永続化・ハッシュ

- `recovery::content_hash::push_dml_expr` に新タグ（5=Null、6=Case、
  7=Coalesce、8=NullIf）を割り当てた。詳細は
  `docs/design/multi-row-dml-operation-id.md` §4.4 参照。
- `sql::check_constraint::render_expr` は `CASE`/`COALESCE`/`NULLIF`/`NULL`
  のテキスト表現（`(CASE WHEN … END)`・`COALESCE(a, b)`・`NULLIF(a, b)`・
  `NULL`）を生成する。このテキストは永続化されて再パースされるため
  `parse(render(x)) == x` を単体テストで固定する（`CASE WHEN` の条件は
  周囲を括弧で囲まず `render_condition` でレンダリングする——`parse_case_expr`
  の `cond` 文法が括弧で囲まれた比較全体を受理しないため）。

## 単純 CASE（Issue #3279。SQL-26・SQL-42 のポインタ）

`CASE x WHEN v THEN … [ELSE …] END` を、CASE が書けるすべての文脈（投影・WHERE・ORDER BY・
集計・GROUP BY・CHECK・ビュー本文・INSERT VALUES の定数式・FROM の無い SELECT・UPDATE SET）で
受理する。意味は各分岐 `x = v_i`（NULL は一致しない）で、被演算子は 1 回だけ評価する。

- **AST**: `Expr::Case` に `operand: Option<Box<Expr>>` を足した。`None` が従来の検索形で、`Some(x)` では
  `whens[i].0` を条件ではなく比較値として読む。構文段で `WHEN x = v` へ脱糖して `x` を複製する案は採らない。
  `routine_fold`（`LANGUAGE sql|plpgsql` 関数の呼び出しを束縛前に畳み込む）は 2 番目以降の WHEN 条件を
  条件付き位置として副作用のある呼び出しを `0A000` にするため、複製すると被演算子の副作用が 1 回にならない。
  構造的な走査（列参照収集・列名書き換え・UDF 参照収集・ノード数・正規化・privilege 等）は `operand` も辿り、
  条件を解釈する箇所（束縛・定数畳み込み・パラメータ型推論）は `udf_call::simple_case_conditions`／
  `case_condition_exprs` で検索形の条件列へ下げてから既存の処理に流す。
- **開始判定**: `Parser::case_expr_starts_at` に一本化した（投影・集計項目・一次式・ORDER BY キーが共有）。
  引用なしの `CASE` の直後が `WHEN` なら検索形、そうでなければ括弧・入れ子の `CASE … END` の外で `WHEN` に
  当たれば単純形、`,` `)` `]` `;`・キーワード・`THEN`/`ELSE`/`END`/`AS`/`AND`/`OR` に当たれば列名 `case`
  （後方互換）。走査は `CASE_START_SCAN_LIMIT` トークンで打ち切り、超えたら偽（後続で `42601`）。
  `THEN case + 1 WHEN …` のように列名 `case` の直後が被演算子の開始（識別子・数値・文字列・`(`）でなければ
  列参照として読み、単純 CASE と取り違えない。
- **束縛**: `bind_case` が各分岐を `Binary Eq` へ下げて既存の比較と同じ型規則で束縛する。被演算子が文字列リテラル（unknown）で比較値が文字列リテラル以外の場合は、PostgreSQL と同じく被演算子を text に確定し、比較値が text でなければ `42804` で拒否する。
  被演算子か比較値が裸の `NULL` の分岐は一致しない条件（`BoundExpr::Null`）にし、もう一方の辺は通常どおり
  束縛して列の存在・型を検査する（存在オラクルにしない）。被演算子の複製は束縛の `node_budget`（`54000`）が
  有界にする。`clock_timestamp()` を被演算子に含む WHEN 2 個以上の形は分岐ごとに壁時計を読み直して
  「1 回評価」と食い違うため `0A000` で拒否する（`now()` 等の取引固定の時刻は受理）。
- **`routine_fold`**: 被演算子を最初に 1 回だけ畳み込む（呼び出しは 1 回だけ起動して値に置き換わる）。
  第 1 分岐の比較値以外・すべての結果・ELSE は従来どおり条件付き位置。
- **描画・ハッシュ**: CHECK・ビュー本文の描画は `(CASE <operand> WHEN <v> THEN <r> … END)` で、
  `parse(render(x)) == x` を単体テストで固定した。内容照合ハッシュは検索形（タグ 6）のバイト列を変えず、
  単純形を新タグ 23（被演算子・分岐数・各 (値, 結果)・ELSE 有無）にした
  （`multi-row-dml-operation-id.md` §4.4）。同値の検索形とは別内容として扱う。
- **パラメータ**: 拡張クエリの `$n` を単純 CASE の被演算子・比較値に置く形は、パラメータ位置の許可リスト
  （`sql::params`）の外のため Parse で `42601`（fail-closed）。型推論（`param_infer`）は下げた条件を辿る。

## 既定の列名（Issue #4608・SQL-26 ポインタ）

`AS` の無い `CASE` は、PostgreSQL 17 と同じく `ELSE` の式の名前を列名にする。`ELSE` が無い・名前を持たない式（定数・
演算・`NULL`・`true`／`false` 等）なら `case`。`CASE` を `CAST` で包んだ形は `ELSE` の名前、無ければ型名。判断は
`sql::parser::default_expr_alias` の 1 か所に置く。

### 名前を参照する側

- 広域取得・`FROM` なし・`RETURNING` は、構文段で名前を別名として確定する。`ORDER BY`・`DISTINCT ON`・CTE の列名は
  この名前を見る。`t.a` のように修飾したキーは入力列を指す（サブクエリの内側・`WITH` の主クエリも同じ。式の中の
  `t.a` は、同じ名前の裸のキーの意味を変えない）。入力列を優先するのは暗黙の出力名だけで、`AS` で書いた別名と
  ビューから読む列は、`ELSE` の名前と同じでも従来どおり扱う。
- 集計は別名として確定せず（`HAVING`・`GROUP BY` は入力列を指す）、`ORDER BY` の裸の名前だけを同じ位置の序数キーに
  読み替える。
- 同じ名前で別の対象を指す出力があれば `42702`。ウィンドウ関数と併用した同名の `ORDER BY` は `42601`（黙って別の列で
  並べない）。`CASE` の出力名を修飾付きと修飾なしの列キーの両方で書くと（`ORDER BY a, t.a`・
  `DISTINCT ON (a) ... ORDER BY t.a`）区別できないため `42601`。
- `$n` を `ELSE` に置く形は従来どおり Parse で `42601`。

### 保存済みのビュー

ビューの本文は列名を持たず参照のたびに導出する。`ELSE` から名前を決める `CASE` を持つ本文は、作成時に印
（`lexer::STORED_BODY_CASE_NAME_MARKER`）を先頭へ付け、本文は利用者の書いたまま保存する。`AS <名前>` を本文へ
書き足さないのは、暗黙の出力名と明示の別名の区別が失われ、直接の文と `ORDER BY t.a` の意味がずれるためである。
印の無い本文は以前の版の本文なので、読み取り（`lexer::tokenize_stored_view_body`）と DDL エクスポートは以前の名前
（`case`・型名）を補う。本文を描画し直す経路は印を付け直す。印を持つ本文は、列別名リストが無くても出力列名の
重複を `42701` にする（Tx 内も同じ）。検査できない DDL（関数・権限・改名など）を積んだ後の Tx では、別名の無い
この形の `CREATE VIEW` も固定文言の `0A000` で拒否する。

PG17 との照合は `scripts/pg17_compare/case_default_name/`（差なし。下の残る差はシナリオに含めない）。

### PostgreSQL との残る差

- `ELSE` がスカラーサブクエリ: PostgreSQL は内側の列名、本 DB は `case`。
- 集計式の `ELSE extract(...)`: `date_part` になる。
- 引用付きの列 `"true"`／`"false"` を `ELSE` に置く形: `case`。
- `(CASE ... ELSE arr END)[1]`: `?column?`（以前の名前が `AS` で書けず、保存済みビューで固定できないため）。
- データ変更 CTE の `RETURNING` で名前が重複する形は、参照の有無によらず `42702`。
- `AS` で書いた別名と同じ名前の修飾キー（`CASE ... ELSE a END AS a ... ORDER BY t.a`）: PostgreSQL は入力列、本 DB は
  別名（本 Issue より前からの扱いで、保存済みビューの行順を変えないため残す）。
- `CASE` 以外の既定名（`CAST(a AS text)` 等）を `ORDER BY` で参照すると、従来どおり入力列を指す。

## 引用付きの列 "null"・"true"・"false"（Issue #4620。SQL-25・SQL-26 のポインタ）

規則: 値の位置に書いた二重引用符付きの 3 語は列参照（列が無ければ `42703`）。裸の `NULL`・`TRUE`・`FALSE` はリテラルのまま。表名・別名・列リストなど名前の位置は変えない。

### 仕組みと選んだ理由

字句段の出口で、値の位置か名前の位置かを 1 回だけ分類する（`sql/session_word.rs` の `value_positions`。`current_user` などの分類と共用）。値の位置の語だけに引用の印（`Token::QuotedNull`）を残し、名前の位置の語は普通の識別子にする。印を持ちうるほかの語（`"array"`・`"default"`・`"case"`）も同じ規則に従うので、名前を読む側（CTE の自己参照の検査・権限の検査・`search_path`・SCHEMA の要素・DDL・別名など）は、どの語でも・どの段でも印を見ない。日時の 5 語（`"current_date"` など）は印を持たず、裸の値の方を別のトークンにする（[datetime-scalar-functions.md](./datetime-scalar-functions.md)「実装記録（#4636）」）。`SET <設定名> {TO|=} "null"` の値にも、裸の `NULL` と区別するため印を残す。

文法が予約語を待つ位置に引用付きの同じ綴りを書いた文は、普通の名前 `"zz"` を書いた文と同じ扱いにする（多くは `42601`）。解析器は、文脈の語を引用の無い語だけで照合する（`Parser::word_matches_at`）。印の無い引用付きの語は裸の語と区別できないので、字句段は次の位置の印も残す。どれも隣の語だけで名前でないと決まる（`Walker::expects_reserved_word`）。

- `INSERT INTO t` の直後（別名は `AS` を省けない）
- 定義文の `NOT`・`SET`・`PASSWORD`・`GENERATED BY` の直後と、`ALTER [COLUMN] c DROP` の直後。`ALTER TABLE t DROP "default"` は列の名前
- `ALTER` の直後（`ALTER DEFAULT PRIVILEGES`）、`GRANT ... WITH {ADMIN|INHERIT|SET}` の直後
- `COPY` の括弧の外のオプション（`"null" 'x'`）、`CYCLE` 句の `TO <定数>` の直後

問い合わせ（`SELECT`。CTAS・`INSERT ... SELECT`・`MERGE` の `USING`・カーソルの中も含む）では、`"default"`・`"case"` の印を外す（`demote_query_marks`）。`unnest` の引数・LATERAL・JOIN の窓と式など、列を `Token::Ident` だけで探す走査が多く、印を残すと列 `"default"` を拒否するため。値を書き込む文と `SET`・定義文では残す。例外は、裸の語と読むと `CASE` 式の頭になる位置の `"case"`（`quoted_case_heads`）で、印を残して列と読む。判定は、構文解析が `CASE` 式の始まりを決める関数（`case_expr_start`）をそのまま使う。`END` の数などで別に推定すると、列 `"not"`・`"all"` や裸の別名 `case` があるときに見落とす。`"case" n WHEN ... END`（裸の `CASE` の内側も同じ）は PostgreSQL 17 と同じ `42601` になり、`THEN "case" WHEN ...`・`CASE "case" WHEN ...` は列として読む。前者の拒否で、`MERGE` の `USING` や `INSERT ... SELECT` がこの形の値で行を消したり書いたりするのを防ぐ。`COPY (SELECT ...)` も同じ規則で読む（`plain_tokens`）。`DELETE` は `"case"` を式の先頭にできる位置のすべてで残し、`WHERE "case" n WHEN ...` で行を消さないようにする。`EXPLAIN` は、`EXPLAIN` を除いた残りに同じ規則をそのまま適用する（文の種類ごとに分けると、抜けた種類の文を `ANALYZE` が違う読み方で実行する）。

- 却下: 走査を 1 つずつ印に対応させる形。走査が多く、見落としが受理の後退になる。

トリガーの `WHEN` は、条件を保存する前に印を戻して検査し、引用付きの語を普通の名前と同じ `0A000` で拒否する。

`EXPLAIN`・`COPY` の括弧の中のオプションと `SET` の真偽の設定では、`"true"` は文字列の `'true'` と同じ値として受理する（PostgreSQL 17 と同じ）。`SET role TO "none"` が解除になるのも PostgreSQL 17 と同じ（`none` は値の綴りで決まり、予約語ではない）。

- 却下: 名前の位置にも印を残す形。名前を読む箇所が約 60 ファイルにあり、1 か所の見落としが「別の SCHEMA に作る」「権限があるのに拒否する」「再帰 CTE の自己参照を見落として同名の表を読む」誤りになる。
- 却下: 識別子のトークンに引用の有無を持たせる形。公開型の形が変わり、全利用箇所の書き換えになる。

分類するのは、引用の位置をすべて知っている字句段だけにする。部分列を別の解析器へ渡すとき（`Parser::requoted_range`）は、残っている印をそのまま使う。ここで分類し直すと、印の無い引用付きの語（列 `"join"` など）を句の語と取り違え、後ろの `"null"` が定数になる。保存する式の描画（`render_expr`・述語の真偽の列）は 3 語の列名を引用し、真偽のリテラルは裸で書く。裸で保存された語の読み方は変わらない。

名前の位置の印を外すことに伴う扱い:

- 保存するビューなどの本文: 裸で書くと紛らわしい名前は、隣の字句だけで名前と決まる位置で引用符を付けて描画する（`lexer::render_query_tokens`）。決まらない位置では裸で残し、構文の `CASE`・`NULL` を引用しない側に倒す。名前の位置の裸の語は同じ名前として読み直される。
- 冪等性の台帳のハッシュ: 引用付きのこれらの語を含む文は以前の版と値が変わり、更新をまたぐ再送は `22023` になる。引用の無い文の値は変わらない。以前の値へ戻すには引用の位置を推定する必要があり、列 `"join"` などのある文で構文の `CASE` を取り違えるので採らない。
- 例外は `CREATE FUNCTION` の文だけで、名前の位置にも印を残す。標準形の本体を引用符つきの文字列として保存するためで、名前の読み方は、保存した本体を読み直す字句解析で同じ規則に揃う。

併せて直した既存の誤り:

- 行ポリシーの `USING ("true")`・`USING (NOT "false")` を定数の真として保存し、全行を見せていた。保存済みのポリシーは定数のまま残るため、作り直しが要る。
- 逆に、いまの版で作った `USING ("true")`・`USING (NOT "false")` などの行ポリシーを残したまま以前の版へ戻すと、以前の版は定数の真として読み、見える行が増える。戻す前に、該当するポリシーを消すか、別の名前の列を使う形に作り直す。
- `CREATE SCHEMA s CREATE TABLE "array" ...` のように、要素の名前が引用付きの予約語だと、成功扱いで `public` に作っていた。`s` に作る。SCHEMA の中の名前にできない `"null"`・`"default"` は `42601` で文ごと拒否する。
- 引用付きの予約語を名前にした CTE と `public.` 修飾の同名の併記が、検査を外れて CTE の行を返していた。`BEGIN ATOMIC` の本体では、普通の名前でも同じだった。
- `USING OPERATION_ID "null"` を指定なしと読み、冪等性の指定を黙って外していた。どの文でも `42601` にする。
- `IS [NOT] "null"`・列制約の `NOT "null"`・`ON DELETE SET "null"`・`ALTER COLUMN c SET "default"`・`PASSWORD "null"`・`SET role TO "default"`・`GRANT ... WITH ADMIN "true"`・`SET <設定名> TO "default"` を、裸の予約語として実行していた。普通の名前と同じ結果にする。保存済みの定義は裸の形へ直して保存してあるので意味は変わらない。関数の本体だけは書いたまま保存しているので、呼ぶと `42601` になる。

### PostgreSQL 17 との照合

入力は `scripts/pg17_compare/quoted_keyword_columns/`（`relations.scn` は、同名の実表と CTE が両方ある状態を引用付きの 15 語と普通の名前で比べる。15 語の結果が普通の名前と違うのは、`"only"`・`"lateral"` を `JOIN` の直後に置く形だけ。SQL の `PREPARE` 文はどの名前でも `42601`）。両方が受理する形の値に違いは無い（一部の表の行の違いは、手前の書き込みを本 DB だけが拒否したことによる。列名の違いは上の「`ELSE` に置く形」だけ）。同じ台本の 3 語を普通の名前に置き換えた結果とも比べ、引用付きの語だけに起きる拒否は下の「残る拒否」に限られることを確かめた。

| 位置 | 結果 |
| -- | -- |
| 選択リスト（列・`coalesce`・`nullif`・`greatest`・`concat`・検索形と単純形の `CASE`・`CAST`・`::`・`\|\|`・集計・ウィンドウ・配列・スカラーサブクエリ） | 受理する形は一致 |
| `WHERE`・`HAVING`・`GROUP BY`・`ORDER BY`・`DISTINCT ON`・JOIN の `ON`／`WHERE` | 受理する形は一致 |
| CTE・派生表・LATERAL・集合演算の枝・サブクエリ・ビュー・CTAS・`INSERT ... SELECT`・`UPDATE`・`DELETE`・`MERGE`・`ON CONFLICT`・`RETURNING`・カーソル・拡張クエリの準備済み文・SQL／PL/pgSQL 関数・`CHECK`・生成列・索引・行ポリシー | 受理する形は一致（`COPY (SELECT ...)` は結合試験で固定） |
| `INSERT ... VALUES`・`DEFAULT`・`FROM` の無い `SELECT` | 列は見えないので拒否（`42703`。`DEFAULT` は PostgreSQL が `0A000`、`SELECT 1 WHERE "null" IS NULL` は本 DB が `42601`） |
| `currval`・`nextval`・`setval`・アドバイザリロック・`generate_series` の引数 | 拒否。以前は `NULL` や真偽の定数として実行していた形がある。`FROM` の無い形は PostgreSQL も `42703` で拒否するが、本 DB は `nextval` が `42601`、アドバイザリロックが `0A000`、`generate_series` の表関数が `22000` |
| 行値の比較の要素 | `"true"`／`"false"` は列。値の式に使えない `BOOLEAN` 列は `22000`。裸の語は、同名の列があっても、括弧で囲んでも真偽の定数（`(b, n) = ((true), 1)`）。両辺とも裸の語の組（`(true, n) = (true, 1)`）は、比べた結果の定数にする。以前の版が引用なしで保存した本文は、裸の列と `=`・`<>`・`IN` で向き合う語（以前の版でも定数）を除いて列に戻す。いまの版が同じ位置に裸の語を保存するときは、ビューと標準形の関数の本体に印を付け、`CHECK`・索引・行ポリシーの述語では語を括弧で囲んで区別する。マテリアライズドビューのダンプには印を書かない（復元はコメントを含む文を拒否する）。印を外した文を作り直しても同じ意味になると確かめられない本文は、ダンプの時点で拒否する。以前の版は、定数の語も同名の列への参照として `CHECK`・索引の記録に数えていた。読み込むときに、本文が列として参照していない分だけを記録から外す（改名・削除・型の変更が記録の食い違いで止まらないようにするため） |
| `jsonb_path_*` の silent 引数 | 同名の列が無ければ `42703`。列があれば `0A000`（定数だけを受理する。普通の名前の列でも同じ） |
| `CYCLE` 句の `TO`・`DEFAULT` の値 | 定数だけを書ける位置なので、引用付きの語は `42601` |

### 残る拒否

次は PostgreSQL 17 が受理し、本 DB が拒否する（受け皿は #4620）。

- 採番関数と引用付きの 3 語を同じ項目に書く形（`nextval('s') + length("true")`）: `0A000`
- `"null" ~ "null"`（パターンが列）: `42601`
- `unnest`・`array_upper` の引数、LATERAL の中、JOIN と併用した窓や式の隣に置く引用付きの 3 語・`"case"`・`"array"`（`SELECT id, unnest("null") FROM ar` など。本変更の前から。`"default"` は受理する）: `42601`・`42883`・`0A000`
- `setval`・`nextval` の引数に表の列を渡す形（`setval('s', 5, "true") FROM t`）: `0A000`（普通の名前の列でも同じ）
- 行値の比較に `BOOLEAN` 列を値として置く形（`(b, n) = ("true", 1)`）: `22000`（普通の名前の列でも同じ）
- 列 `"true"` と `"TRUE"` が両方ある表で、裸の `true` と列 `"TRUE"` の両方を使う `CHECK` があるときの `RENAME COLUMN "TRUE"`: `0A000`（以前の版は受理。大文字と小文字だけが違う列は記録の食い違いを確かめられない）
- `CHECK` の中の `THEN "case" WHEN ...`（本変更の前から）: `42601`
- 行値の比較で裸の `true` と文字列を比べる形（`(true, 'x') = ('t', 'x')`）: `42883`（以前の版は `42703`）
- 述語の外の修飾付きの列（`t."null"`・`t."true"`）: `42601`
- `JOIN` の直後の表の名前に使う `"only"`・`"lateral"`（`JOIN "only" x ON ...`。本変更の前から）: `42601`
- PL/pgSQL の変数と関数の引数の名前に使う引用付きの予約語（本変更の前から）: `0A000`。変数の `"case"` は作成できるが、値として読むと `42703`
- SCHEMA の中の名前と `public.` 修飾の名前に使う `"null"`・`"default"`（`search_path` の先頭が SCHEMA のときの作成を含む）: `42601` または `0A000`（ほかの名前の位置では普通の名前と同じ）

`BOOLEAN` 列を値の式に置く形（`SET w = "true"` など）の `22000` と、式を持つ CTE・派生表の受け渡しの拒否は、普通の名前の列でも同じ。

### 残る誤読

次は PostgreSQL 17 が `42601` で拒否し、本 DB が裸の予約語として実行する（どれも本変更の前から。受け皿は #4620）。

- 列の既定値の句の `"default"`（`CREATE TABLE t (a int "default" 1)`・`ADD COLUMN`）。型名の後だと決めるには列定義の構造の解析が要り、字句段の隣の語だけでは型の名前と区別できない。書いた既定値がそのまま付く
- `CREATE FUNCTION` の属性の `"null"`（`CALLED ON "null" INPUT`・`RETURNS NULL ON "null" INPUT`）
- 引用の印を持たない語（`"set"`・`"using"`・`"values"`・`"on"`・`"only"`・`"as"`・`"with"`・`"not"` など）。`UPDATE t "set" n = 1`・`DELETE FROM t "using" p WHERE ...`・`INSERT INTO t (id) "values" (2)`・`TRUNCATE "only" t`・`UPDATE ... "using" OPERATION_ID 'x'` は書き込みが実行される。直すには、すべての語の引用の有無をトークンに持たせる必要がある

裸の `null`・`true`・`false` を、同名の列がある表で列として読む形がある（`SELECT null FROM t` など）。列名の後方互換のための従来の扱いで、本変更では変えていない。

## 対象外（out-of-scope-tracking）

- 単純 CASE の被演算子に比較・論理式を書く形（`CASE a > 1 WHEN true …`）: 値式の文法外で `42601`。
- 単純 CASE の WHEN 値の `IN` 列挙（`WHEN 1, 2`）: PostgreSQL の SQL 式でも書けないため対応しない。
- 単純 CASE の被演算子・比較値への `$n`（拡張クエリ）: パラメータ位置の許可リストの拡張が必要で、
  検索形の式内 `$n` と同じ別課題。
- `WHEN` 条件内の `AND`/`OR`/`NOT`/`IS NULL`/`<>`/`IN`/`BETWEEN`: `BoundExpr`
  に論理演算ノードが無く、別 Issue（#913 等）に依存する。
- スカラー列（INTEGER/REAL/NUMERIC/TEXT 等）の式参照（レーン A）: 現状
  `COALESCE` の実用性は `NULLIF`/`CASE` の出力に限られる。
- SQL-26 が求める「組み込み関数名と同名の UDF 登録は `42723`」: Issue #1186
  で解消した。
- 既存の式層の型不一致（`bind_binary`/`bind_call`）の `42804` 統一: Issue
  #1186 で解消した。
- `ORDER BY` 位置での `CASE` 等の式。
- `VECTOR` 列が NULL の行を `VectorRef` で `ExprValue::Null` に写す意味論
  （既存の `dim == 0` ガードを維持）。
- 裸の `NULL` を任意位置で受理するための型推論（`id + NULL` 等。現状
  `0A000`）。
