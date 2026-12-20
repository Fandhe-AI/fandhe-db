# 剰余演算子 `%` の拒否の根拠（Issue #3528）

- ステータス: **Accepted**（設計記録。§3 は Issue #4359 の実装記録で、production コードを含む）
- 対応: Issue #3528（拒否固定テストの棚卸し）。注記書式は [rejection-pin-annotation.md](rejection-pin-annotation.md)
- 本書は private spec の本文を転記しない。PostgreSQL 17 の挙動は公開の挙動だけを書く

## 1. 背景

`%` は `* /` と同じ優先度の二項演算子として実装されている（実装記録は `implementation-status.md` の
SQL-42 の項）。本書は、`sql42_remainder_operator.rs` のテストが固定する拒否のうち、注記（`intentional:`）の根拠になるものだけを残す。

## 2. 意図的な拒否

| 拒否する形 | SQLSTATE | 固定するテスト | 維持する理由 |
| ---------- | -------- | -------------- | ------------ |
| `real`・`double precision` を被演算子に含む `%`（`r % 2`・`d % 2`・`2 % d`・`1.5::float8 % 2`・`n + r % 2`）。`COALESCE`・`NULLIF`・`CASE` で包んだ `float8` も同じ | `42883` | `unsupported_operand_types_are_42883` | PostgreSQL に浮動小数点の `%` 演算子は無い（PostgreSQL 17 で `operator does not exist` を確認）。f64 の `fmod` へ流すと PostgreSQL に無い結果を返すため拒否する。包んだ式でも同じ |
| `text % integer`（`s % 2`） | `42883` | 同上 | PostgreSQL 17 でも `operator does not exist`。暗黙の型変換で受理しない |
| ベクトル型の列に対する `%`（`embedding % 2`） | `42883` | 同上 | `%` はベクトルに対する定義が無く、fail-closed のまま拒否する。PostgreSQL 17 との比較はしていない（根拠にしない） |

- PostgreSQL 17 の確認は、公式の `postgres:17` コンテナで同じ形の文を実行した（使い捨て・資格情報なし）。確認したのは real・double precision・integer・text に限る
- 小数リテラル（`7.5`・`1e3`・int8 を超える整数）を被演算子にした `%` は、PostgreSQL 17 と同じく numeric の剰余で評価する（Issue #3559。`7.5 % 2` は `1.5`、`0.3 % 0.1` は `0.0`、`10 % 3.00` は `1.00`。符号は被除数、scale は両辺の大きい方。f64 の fmod は経由しない）。ゼロ除算は `22012`。相手の被演算子は整数と証明できる式だけを通し、`r % 1.5`・`1.5 % d` は PostgreSQL 17 にも `numeric % float` が無いため `42883`（`intentional:`）。`WHERE`・`CHECK` の `= 0` 等の比較は `NumericCompare`（`cmp_exact`）で丸めなく行う。比較の相手は小数リテラルの剰余・数値リテラル・整数式に限る。
- 上の表以外の形（numeric・BIGINT の範囲検査など）の SQLSTATE は本書では断定しない。

## 3. 剰余の結果の合成と numeric 型との組（Issue #4359）

### 3.1 受理する形

- rem スコープ: 式木に「被演算子が小数リテラル・`CAST(... AS numeric)`・NUMERIC 列の `%`」を含む部分式（算術・`CASE`・`COALESCE`・関数呼び出し）だけが、numeric の値を被演算子・分岐・関数引数に使える（`contains_numeric_rem`）。スコープ外の NUMERIC 列・numeric の `CAST` の算術（`d + 1`）は従来どおり拒否する（TABLE-13 の範囲）
- 算術 `+ - * / %`・入れ子の `%`・`||`・`CASE`／`COALESCE` の分岐（小数リテラルの分岐は正確な `Decimal` へ寄せる）・`CASE WHEN` の比較・`WHERE`／`CHECK`（再解析後を含む）で、値・型（numeric）・scale は PG17 と一致する
- 関数引数: `abs`・`round(x[, n])`・`trunc(x[, n])`・`floor`・`ceil`／`ceiling`・`mod(x, y)`。丸めは half away from zero、結果の scale は PG17 と同じ（`round`／`trunc` は `max(n, 0)`、`floor`／`ceil` は 0）。`n` は整数と証明できる式だけ
- 38 桁を超える中間値の剰余は 256 bit の中間値で正確に計算し、結果が 38 桁に収まれば受理する（`99999999999999999999999999999999999999 % 0.5` は `0.0`）
- 結果列のメタは既存の約束（OID 1700）のまま

### 3.2 残す形（fail-closed。受け皿 Issue #3534）

| 形 | SQLSTATE | 理由 | PG17 との差 |
| --- | --- | --- | --- |
| scale 38 超のリテラル（`1e-50 % 1`）・38 桁超のリテラル（`1e309 % 1`） | `0A000` | `Decimal` は 38 桁・scale 38 まで。近似しない | PG17 は値を返す |
| 結果が 38 桁を超える算術・`round(x, n)` の `n > 38` | `22003` | 近似しない | PG17 は値を返す |
| rem スコープの numeric と `float8` の混在（`(7.5 % 2) + 1.5::float8`） | `0A000` | numeric を f64 へ落とさない | PG17 は double precision を返す |
| 上記以外の関数への numeric 引数（`sqrt`・`power` ほか） | `0A000` | f64 の経路へ落とさない | PG17 は受理する |
| `NULLIF` の numeric 引数 | `42804` | numeric の等値判定の束縛が無い | PG17 は受理する |
| 単項マイナス（`-(7.5 % 2)`） | `42601` | 式の構文が単項マイナスを持たない（`-` つきリテラルのみ） | PG17 は受理する |
| `INSERT` の `VALUES`・`DEFAULT` の定数畳み込み | `0A000` | 畳み込みは numeric の剰余を束縛しない（受け皿 #3534） | PG17 は受理する |
| スコープ外の NUMERIC 列の算術（`d + 1`） | `22000` | TABLE-13 の範囲（既存） | PG17 は受理する |

意図的な拒否（`intentional:`）への切り替えは、オーナーの #3534 での判断が必要なため行っていない。

### 3.3 PG17 照合

`scripts/pg17_compare.sh scripts/pg17_compare/modulo_numeric/`（`postgres:17.11`）で、受理した形は値・型 OID が全件一致する。差が出るのは 3.2 の形だけ（`7.5 % 2 = 1e309` の FROM なし投影は構文エラー `42601`、`WHERE` 内では `0A000`）。
