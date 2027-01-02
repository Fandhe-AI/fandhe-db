# 日時スカラー関数群（Issue #920・SQL-26・TASK-210）

## ステータス

Accepted。数値スカラー関数群は先行 PR（#1107）で実装済み（
`docs/design/numeric-scalar-functions.md` 参照）。本 ADR は Issue #920 の
残りの部分（日時関数群・型付きリテラル・`DATE`／`TIMESTAMP` 列の式内参照・
`DATE` 算術）を扱う。

対応ポインタ: `docs/spec/04-behavior/sql-surface.md` SQL-26・
`docs/spec/05-tasks.md` TASK-210・TASK-79（SQL-9、宣言的 UDF の名前空間を
共有）・`docs/spec/04-behavior/error-format.md` ERR-6・TABLE-13・TASK-197
（`DATE`／`TIMESTAMP` 列型、Issue #884）。

## 背景

`DATE`／`TIMESTAMP` 列（Issue #884）はカタログ・行コーデック・投影テキスト
整形には対応済みだったが、式（`SELECT`／`WHERE`）の中から参照する経路が
存在しなかった（`udf_call::bind_expr_in` が `22000` で拒否）。日時スカラー
関数（`date_part`／`date_trunc`）・型付きリテラル（`DATE '…'`／
`TIMESTAMP '…'`）・`DATE` 算術も未実装だった。

## 対象機能

| 区分 | 対象 |
| ---- | ---- |
| 関数 | `date_part(field, src)`・`date_trunc(unit, src)` |
| リテラル | `DATE 'YYYY-MM-DD'`・`TIMESTAMP 'YYYY-MM-DD HH:MM:SS[.f]'`（`crate::datetime::parse_date`／`parse_timestamp` と同一の閉じた文法） |
| 列参照 | `DATE`／`TIMESTAMP` 列を式中で参照可能にする |
| 算術 | `DATE + n`・`n + DATE`・`DATE - n`・`DATE - DATE` |
| 比較 | `DATE`⋈`DATE`・`TIMESTAMP`⋈`TIMESTAMP`・`DATE`⋈`TIMESTAMP`（`DATE` 側を深夜 0 時の `TIMESTAMP` へ暗黙昇格） |
| CASE/COALESCE/NULLIF | 分岐・引数が同じ日時型どうしなら受理 |

`EXTRACT(field FROM src)` 構文は Issue #1188 で追加した（構文段で
`date_part('field', src)` へ脱糖するため、値・NULL 伝播・エラー分類は
`date_part` と同一。詳細は `docs/design/order-by-having-expressions.md`）。

## 型規約とエラー写像

| 式 | 戻り型 | エラー |
| -- | ------ | ------ |
| `date_part(f, DATE\|TIMESTAMP)` | Scalar（f64） | 未知の field: `22000`（束縛時） |
| `date_trunc(u, DATE\|TIMESTAMP)` | TIMESTAMP | 未知の unit: `22000`（束縛時）。結果が範囲外（1〜9 年の `decade` 切り捨て等）: `22008` |
| `DATE ± n` / `n + DATE` | DATE | `n` が非整数: `42804`（Issue #1274）。`n` が `i32` 範囲外: `22003`（`NumericOutOfRange`）。結果が `DATE` 受理範囲外: `22008` |
| `DATE - DATE` | Scalar（日数） | なし（範囲内の差は必ず表現できる） |
| `TIMESTAMP ± n`・`DATE * / n` | — | `42804`（`bind_binary` の型不一致経路。INTERVAL を伴わない組は従来どおり） |
| `TIMESTAMP(TZ) ± INTERVAL`・`INTERVAL + TIMESTAMP(TZ)` | TIMESTAMP(TZ) | 結果・中間値が範囲外: `22008`。`TIMESTAMPTZ` はセッション TZ に依存する（CHECK では `0A000`）。Issue #1581 |
| `DATE ± INTERVAL`・`INTERVAL + DATE` | TIMESTAMP | DATE を深夜 0 時の TIMESTAMP へ昇格する（PG の `date_pl_interval`）。Issue #1581 |
| `TIMESTAMP(TZ) - TIMESTAMP(TZ)`・DATE との混在 | INTERVAL | 日数と日内マイクロ秒（符号を揃える）。範囲外: `22008`。Issue #1581 |
| `INTERVAL ± INTERVAL`・`INTERVAL * n`・`n * INTERVAL`・`INTERVAL / n` | INTERVAL | 範囲外・NaN: `22008`、0 除算: `22012`。Issue #1581 |
| INTERVAL が絡む上記以外の組（`INTERVAL - TIMESTAMP`・`INTERVAL + n`・`TIME ± INTERVAL` 等） | — | `42883`（`operator does not exist`） |
| 型付きリテラルの書式違反 / 範囲外 | — | `22007` / `22008`（Issue #1187。`datetime-column.md` と同じ写像） |
| 引数の型不一致 | — | `42804`（Issue #1186） |
| arity 違反 | — | `42883`（Issue #1349） |
| NULL 入力 | NULL | すべて strict（いずれかの引数が NULL なら NULL） |

## 意味論（PostgreSQL 互換）

`sql::datetime_fn` が独立オラクル（PostgreSQL の公開済み挙動）で固定した
値レベル計算（`crates/engine/src/sql/datetime_fn.rs` の単体テスト参照）:

- `date_part` の field は大小無視・単数形/複数形の双方を受理する:
  `microseconds`／`milliseconds`／`second`／`minute`／`hour`／`day`／
  `week`／`month`／`quarter`／`year`／`decade`／`century`／`millennium`／
  `dow`／`isodow`／`doy`／`isoyear`／`epoch`。`timezone*`・`julian`・
  略記形は `22000`。
- `week`／`isoyear` は ISO 8601 基準（年境界をまたぐ週は所属する ISO 暦年が
  西暦年と食い違いうる）。`dow` は日曜 = 0、`isodow` は月曜 = 1〜日曜 = 7。
- `century` = `(年+99)/100`、`millennium` = `(年+999)/1000`、`decade` =
  `年/10`（いずれも整数除算）。
- `epoch` は 1970-01-01 からの秒数（小数秒を含む）。
- `DATE` を入力に取る場合は深夜 0 時の `TIMESTAMP` へ暗黙昇格する
  （`BuiltinFn::DateToTimestamp`。`bind_call`／`bind_binary` が挿入する）。

### 既知の PostgreSQL との差分

- (a) PG14+ の `EXTRACT(hour FROM date)` はエラーになるが、本実装は
  `date_part` と同じく `DATE` を昇格して 0 を返す。
- (b) PG は `DATE` を入力にした `date_trunc` で `timestamptz` を返すが、
  本実装は naive `TIMESTAMP` を返す（`TIMESTAMPTZ` は未対応）。
- (c) （解消）`EXTRACT` 構文は Issue #1188 で実装済み。既定の結果列名は PG 互換の `extract`（明示の `date_part(...)` は `date_part` のまま）。
- (d) `EXTRACT`/`date_part` の戻り値は PG では `numeric` だが、本実装は
  `Scalar`（`f64`）。

## 設計判断

### field / unit を束縛時に解決する

`BuiltinFn::DatePart(DatePartField)` と `BuiltinFn::DateTrunc(DateTruncUnit)`
のペイロードに field / unit を持たせ、束縛後の第 1 引数が
`BoundExpr::Text` リテラルでなければエラーにする（`udf_call::
bind_date_part_or_trunc`）。第 1 引数がテキスト型でない場合は `42804`、
テキスト型だがリテラルでない（列参照・式）場合は `22000` とする。
実行時の引数は `src` 1 個だけになり、行ごとに
文字列を解析しない。`date_part`／`date_trunc` は名前だけでは variant が
決まらないため `builtin_from_name` には入れず、`is_variadic_or_overloaded_
builtin_name` に追加する（`round` と同じ流儀）。

未知の field/unit は可視行が 0 件でも束縛時エラーになる（**束縛時の検証**。
`try_fold_scalar` の defer-on-error 契約とは別物）。定数算術の失敗（例:
`DATE '9999-12-31' + 1`）は畳み込まずに実行時へ遅延させる。

### 定数畳み込みの対象外

`sql::expr_program::FoldedConst` は `Scalar`／`Bool` のみを表現できる型
（文字列組み込みと同じ制約。`docs/design/numeric-scalar-functions.md`
参照）。`DATE`／`TIMESTAMP` リテラル・列参照・`DatePart`／`DateTrunc`／
`DateToTimestamp` はいずれも `is_foldable_builtin` の対象外とし、常に
`ConstDate`／`ConstTimestamp`／`PushDateColumn`／`PushTimestampColumn`
ステップへ平坦化するだけに留める。正しさには影響しない（defer-on-error は
`Case`/`Coalesce` のジャンプ命令コンパイルで別途成立する）。

### NOW() と決定性

現在時刻関数は Issue #1586（SQL-37）で読み取り文に実装した（従来は未知の関数として `42883`。
Issue #1186）。設計は [now-evaluated-value-ledger.md](now-evaluated-value-ledger.md)。

- 受理する形: `now()`・`transaction_timestamp()`・`statement_timestamp()`・`clock_timestamp()`・
  `CURRENT_TIMESTAMP[(p)]`・`LOCALTIMESTAMP[(p)]`・`CURRENT_DATE`。戻り値型は暫定で
  `TIMESTAMP`／`DATE`（UTC マイクロ秒。TIMESTAMPTZ 実装時に切り替える）。
- 評価時点: `now()`・`transaction_timestamp()`・`CURRENT_*`・`LOCALTIMESTAMP` はトランザクション開始時刻
  （autocommit では文の開始時刻）、`statement_timestamp()` は文の開始時刻で、いずれも**束縛時の定数**に
  する。`clock_timestamp()` だけは定数化・畳み込みをせず、評価のたびに壁時計を読む。
- 予約名（BREAKING）: `now`・`transaction_timestamp`・`statement_timestamp`・`clock_timestamp` は組み込み
  として予約し、同名 UDF の定義は `42723`。`random` 等の未実装の非決定的関数名は予約しない。
- 受理範囲: 時計を確定するのは読み取り文（SELECT・集計・FROM なし SELECT・EXPLAIN・JOIN 等と Describe）と、
  書き込み文（INSERT・UPDATE・DELETE の原子版。Issue #2188）の入口だけ（許可リスト型）。書き込み文では
  INSERT の `VALUES` の単独形・UPDATE SET・WHERE を受理し、時刻関数を評価した文は台帳 v3 に評価時刻を残す。
  CHECK・CREATE VIEW 本文・カーソル・COPY のテキスト・NoSQL は拒否する（定数式・CHECK・VIEW は `42601`、
  束縛段は `0A000`）。
  例外（Issue #1587）: 列の `DEFAULT now()` 系（`CREATE TABLE`。INSERT・UPSERT・COPY の省略列へ適用）と、
  分割実行 DML の SET・WHERE（トランザクション固定の関数のみ）。`INSERT … VALUES` の合成式
  （`now() + …`）は引き続き `42601`。
- `LOCALTIME[(p)]` は `TIME`（UTC。Issue #2188）。`CURRENT_TIME` は timetz 未実装のため `0A000`。引用付き識別子（`"current_date"`）は
  常に名前（「実装記録（#4636）」）。

### UDF 予約名

`date_part`・`date_trunc` は `is_builtin_function_name` 経由で予約名になる。
`date`／`timestamp`／`extract` は予約しない（`EXTRACT` 構文は `extract` の直後の
括弧内が「識別子または文字列リテラル `FROM`」の並びのときだけ専用形として解析する先読み
方式のため、それ以外の `extract(...)` は通常の関数呼び出し・UDF 名として使える）。

### 行スカラービューの一般化

`sql::udf_call::eval_with_scalars`・`sql::expr_program::ExprProgram::eval`
の引数を `text_columns: &[Option<&str>]` から
`row_scalars: &[Option<crate::row_codec::ScalarRef>]` へ一般化した
（`ScalarRef` は既に `Date`／`Timestamp` variant を持つ既存型。Issue #884）。
`TextColumnRef` の解決は `ScalarRef::as_text()` 経由に変わり、新しい
`DateColumnRef`／`TimestampColumnRef` は同じ規則（`Some(Some(不一致型))` は
`Internal` で fail-closed）で解決する。呼び出し元（`sql::scan`／
`sql::aggregate`／`sql::group_by`／`sql::window`／`sql::exec`／
`sql::where_tree`／`sql::check_constraint`）は、既に `ScalarRef` を持って
いた箇所はそのまま渡すだけになり、`.as_text()` へ写す中間 `Vec` を削除
できた。`mark_referenced_scalar_columns`／`visit_referenced_scalar_columns`
は新しい列参照 variant も反映する（マスク外参照＝実 NULL の誤判定を防ぐ。
`sql26_datetime_functions.rs` の `coalesce_branch_only_datetime_reference_
is_not_masked_out` で分岐内参照のみの回帰を固定する）。

### content_hash タグ 10

`recovery::content_hash::push_dml_expr` にタグ 10（型バイト 0=DATE/
1=TIMESTAMP、続けて LE の内部表現バイト）を追加した。既存タグ 1〜9 は
不変。日付だけが異なる DML・同じ暦日を表す `DATE` と `TIMESTAMP` は
いずれも異なるハッシュになる。

## スコープ外・後続課題

- （解消: Issue #1188）`EXTRACT(field FROM src)` 構文。
- `INTERVAL`・`TIMESTAMPTZ`・`AT TIME ZONE`・`make_date` 系関数。
- `GROUP BY` キーの式化・`SELECT` 頂点の非関数式
  （`SELECT d + 1` 等。`sql::allowlist::Parser::parse_select_item` は
  `CASE`／関数呼び出し以外の識別子始まりの式を投影項目として受理しない
  既存の構造的制約。数値スカラー関数群 ADR と同じ既知の制約）。
  `ORDER BY`／`HAVING` の式位置は Issue #1188 で対応済み
  （`docs/design/order-by-having-expressions.md`）。
- `42804`/`42883` への移行（ERR-6・TASK-227 の横断課題）。
- NoSQL（HTTP）表層での日時関数対応。
- `DATE`／`TIMESTAMP` 列型の `CREATE TABLE` SQL DDL 経由の宣言（現状は
  Rust API 経由のみ。既存の Issue #884 のスコープ外事項がそのまま残る）。

## Issue #1570 追記: TIME 入力

`date_part`／`EXTRACT` は `TIME` 入力を `BuiltinFn::TimePart`（`datetime_fn::time_part`）で受理する。受理 field は `hour`・`minute`・`second`・`milliseconds`・`microseconds`・`epoch`。`24:00:00` は hour=24・minute=0・second=0・epoch=86400。日付由来の field（`year`・`month`・`day`・`dow`・`doy`・`week` 等）は束縛時に `0A000`、`date_trunc(text, time)` は `42883`、未知の field は従来どおり `22000`。NULL の strict 伝播は DATE／TIMESTAMP と同じ。

## Issue #1576 追記: TIMESTAMPTZ 入力

- `date_part`／`EXTRACT` は TIMESTAMPTZ 入力を `BuiltinFn::DatePartTz` で評価する。暦の field は評価時のセッション TZ の壁時計、`epoch` は UTC の絶対値、`timezone`・`timezone_hour`・`timezone_minute` は offset（秒・時・分。東が正）。`timezone*` field は TIMESTAMPTZ 専用で、TIMESTAMP／DATE／TIME に対しては `0A000`。
- `date_trunc(unit, timestamptz)` は `DateTruncTz`（セッション TZ）、`date_trunc(unit, timestamptz, zone)` は `DateTruncTzZone`（第 3 引数の TZ。不正な zone は `22023`）。day 以上の単位は切り捨て後の局所時刻を DST の gap／fold 規則で UTC へ再解決し、hour 以下の単位は元の offset を保つ（PG 17 の実測。[timestamptz-conversion.md](timestamptz-conversion.md)）。TIMESTAMP を第 3 引数付きで渡すと timestamptz へ暗黙変換して TIMESTAMPTZ を返す。
- いずれもセッション TZ に依存するため定数畳み込みの対象外で、CHECK 制約の本体では `0A000`。

## Issue #1582 追記: INTERVAL 入力と justify_*

対象ビヘイビア: TABLE-34（ポインタ）。純関数は `sql/datetime_fn.rs`（`interval_part`・`interval_trunc`）と
`sql/interval_arith.rs`（`justify_*`）。

- **分解**: PostgreSQL 17 の `interval2itm` と同じ。年 = `months / 12`、月 = `months % 12`、日はそのまま、時間以下は `micros` から切り出す（日へ繰り上げない。`'36 hours'` は day 0・hour 36）。符号付き除算は 0 方向への切り捨てで、TIMESTAMP 用の暦計算（`div_euclid`）は流用しない。
- **date_part／EXTRACT**: `microseconds`・`milliseconds`・`second`・`minute`・`hour`・`day`・`month`・`quarter`（`mon / 3 + 1`）・`year`・`decade`・`century`・`millennium`・`epoch`（1 年 = 365.25 日、1 か月 = 30 日、PG の float8 経路と同じ演算順）。`week`・`dow`・`isodow`・`doy`・`isoyear`・`timezone*` は `0A000`（束縛時）。未知の field は `22000`。
- **date_trunc**: 戻り型は INTERVAL。上位の単位から下位へ順に切り落とす（`decade` は 0 方向、`-15 years` → `-10 years`）。`week` は `0A000`。`date_trunc(unit, interval, zone)` は `42883`。あふれ・番兵衝突は `22008`。
- **justify_hours／justify_days／justify_interval**: PG17 の `interval_justify_*` の移植（引数 1 個）。同名の UDF は予約名として `42723`。あふれは `22008`。
- **NULL**: 第 1 引数が裸の NULL のときは strict に NULL。結果型は `date_part` が Scalar、`date_trunc` が INTERVAL。
- **CHECK**: セッション TZ に依存しないため CHECK 本体で使える。
- **既知差分・対象外**: EXTRACT の戻り型は f64（PG は numeric）、未知 field の SQLSTATE は `22000`（PG は `22023`）、`age()`、`make_interval`、infinity の interval、DecodeUnits の略記、`date_trunc` の INTERVAL 版の定数畳み込み、INTERVAL 式の比較・ORDER BY・GROUP BY・集計（列参照のみ #1580 で解禁済み）。

## 実装記録（#4636）: 引用付きの日時の語を名前として読む

対象は `current_date`・`current_time`・`current_timestamp`・`localtime`・`localtimestamp`（SQL-37 ポインタ）。

| 決定 | 内容 |
| ---- | ---- |
| D1 印の向き | 引用付きの語ではなく、値として読む裸の語を `Token::TimeValue` にする。引用付きの語と名前の位置の語は `Token::Ident`。印を知らない処理は拒否に倒れる |
| D2 分類 | 値か名前かは `sql/session_word.rs` の 1 か所で決める（裸のセッション値の語と同じ走査）。精度を持てる語は `( 数値 )` が続いても値 |
| D3 入口 | 文は先頭の 1 語を名前とする。保存式と `tokenize_rendered` は先頭も値。保存済みのビュー本文・`CHECK`・引数つきのビュー本文は値の位置の裸の語も名前（以前の版が引用なしで保存した列名） |
| D3a パーサ | 許可リストのパーサは値と分類した語を名前（`Ident`）として読み、値を読む位置だけが分類を見る。列名だけが入る位置（`GROUP BY`・`DISTINCT`・窓のキー・JOIN・`UPDATE ... FROM`・`DELETE ... USING`・`MERGE`）は同名の列を読み、列権限も要求する |
| D4 描画 | 名前は引用し、値は裸で描く |
| D5 内容ハッシュ | 値の語と引用付きの語は従来とバイト単位で同じ。名前の位置の裸の語だけ変わる（RECOVER-10 ポインタ） |

論理ダンプ（`catalog/ddl_export`）の書き分けは、保存本文を読み直すモード（D3）に合わせる。

| 保存物 | 裸の語の読み方 | 書き出し |
| ------ | -------------- | -------- |
| `CHECK` 本文 | 列名（値の語は保存できない） | 5 語を引用して出す |
| ビュー・matview の本文 | 列名 | 裸のままで `CREATE` が受理する本文は変えない。受理しない本文（以前の版が引用を落とした列名。#4662 の値の位置を含む）は 5 語を引用する |
| ポリシー・索引・生成列の式 | 値 | 変えない。同名の列は、引用を落とす形では保存できなかったか、引用して保存している |

定数式（`VALUES`・`DEFAULT` など。`sql/const_expr.rs`）は、日時の語を綴りで値と判定しない。値の語は
`Expr::ValueFunction` で届く。

## 実装記録（#4662）: 値の語を持つビュー本文と、定数式の引用付きの語

| 決定 | 内容 |
| ---- | ---- |
| D6 ビュー本文 | 裸の日時の語を値として読むビュー・matview の本文は、作成の時点で `42601` にする。保存した本文は語の分類を持たず、読み直すと列名になる |
| D7 判定 | 本文の語を名前にした写しも解析し、元の解析と構造が変われば拒否する（`sql/allowlist.rs` の `time_values_survive_storage`）。`WHERE` の副問い合わせは内側も両方の読みで解析し、`LATERAL` を保留した本文は、日時の語がすべて括弧の外にあるときだけ依存先列挙の解析で比べ、それ以外は拒否する（この解析は `LATERAL` 本文の外側参照を含む条件などを捨てるため、比較に現れない）。拒否の文言は、列名なら引用すればよいと分かる固定文言。保存済みの本文を読む経路には置かない |
| D8 定数式 | `current_user`・`session_user`・`user`・`current_role`・`current_catalog` を綴りで値と判定しない。引用付きは同名の列が無い名前で `42703` |

値を読めるようにする案は採らない。保存形に値の語の印を足す必要があり、以前の版が保存した裸の語（列名）と
区別したうえで、ダンプ・権限検査・依存検査など本文を読む経路すべてを合わせることになる。本文の `SELECT` の列や
`WHERE` に値の語を書くビューは、以前から作成できない。

PostgreSQL 17.11 との照合（`scripts/pg17_compare/time_word_views/`）の差は次の 3 つだけ。

| 形 | PostgreSQL 17 | 本実装 |
| -- | ------------- | ------ |
| `ORDER BY`・`FILTER` に値の語を持つ `CREATE VIEW` | 作成する | `42601`（D6） |
| `DEFAULT` の引用付きのセッション情報の語 | `0A000` | `42703` |
| 同名の列がある表の `GROUP BY x, current_date` を持つビュー | 値で分ける（1 行） | 列で分ける（2 行。tracked: #3534） |

解析で字句が捨てられて比較に現れない経路と、その扱い:

| 経路 | 扱い |
| ---- | ---- |
| `LATERAL` 本文の外側参照を含む条件（`lateral_bind::bind_lateral_body` が本文から外す。依存先列挙では解析しない） | 括弧の中。語があれば拒否 |
| `LATERAL` 本文の `WHERE`（`derived_table::without_relation_free_where`） | 括弧の中。同上 |
| `JOIN LATERAL ... ON true` の `ON true` と結合種別の語 | 定数と構文の語だけで、日時の語を含まない |

括弧の外の語が比較に現れることは、`LATERAL` の 20 本文で語を 1 つずつ別の名前に置き換えて確かめた（解析できた
16 本文はすべて AST が変わる。解析できない 4 本文は拒否になる）。

残る制限:

- `LATERAL` を含む本文で、括弧の中に裸の日時の語があるもの（`ON (...)`・`WHERE (...)` の括弧でくくった条件など）は、
  列名の位置でも `42601`。列名を引用すれば作れる。
- 集計の `FILTER` の中の副問い合わせの `GROUP BY current_date` は、列名の位置でも `42601`（内側まで読み比べるのは
  単独の `SELECT` の `WHERE` の副問い合わせだけ）。列名を引用すれば作れる。集合演算の枝の `WHERE` の副問い合わせは、
  語の有無によらず作成できない。
- `JOIN` の `ORDER BY` は列名だけが入る位置のため、値の語を持つ本文も作成できる。読むと直接の問い合わせと同じく
  `42703`（同名の列が両側にあれば `42702`）になる（tracked: #3534）。
- 定数式の引用付きの `"current_schema"`・`"default"` は、裸の語と同じ扱いのまま（`42601`）。字句が引用の有無を
  持たないため（#4620）。
- `FROM` の無い `SELECT` などの引用付きの `"current_schema"` は、値として読む（#4620）。

残る差（裸の語はいずれも #4636 より前と同じ扱い）:

- 列名だけが入る位置（D3a）の裸の語は同名の列を読み、列が無ければ `42703` などになる。PostgreSQL 17 は値を返す（tracked: #3534）。
- 集計と併用する窓のキーの裸の語は値。同じ語を引用付きと併記する形は `0A000`（AST では区別できないため）。
- `SELECT DISTINCT` の先頭の項目が裸の語だけのビュー・matview は作れない（`42601`）。ダンプは、そうした保存本文の列名を引用して出す。
- `current_time` は timetz が未実装のため `0A000`。
- 引用付きの修飾部（`"x".col`）は字句解析が受理しない（本件の対象外）。
- 引用付きの `"null"`・`"true"`（#4620）と、裸のセッション値の語の未対応の位置（#4609）は別の Issue。
