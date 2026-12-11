# 剰余演算子 `%` の拒否の根拠（Issue #3528）

- ステータス: **Accepted**（設計記録。production コード・スクリプト・CI は無変更）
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
- 小数リテラルの剰余で残る未対応は fail-closed で、受け皿は Issue #3534。剰余の結果をさらに算術・`CASE`・`COALESCE`・関数引数へ渡す形、numeric 型との組、`parse_literal_exact` の範囲を超えるリテラルは `0A000`。38 桁を超える中間値と 2^53 を超える整数被演算子は `22003`（PostgreSQL は値を返すが近似しない）。結果列のメタは既存の約束 numeric(38,16) で、PostgreSQL の typmod（-1）とは異なる。テストは `sql42_remainder_numeric_literal.rs`。
- 上の表以外の形（numeric・BIGINT の範囲検査など）の SQLSTATE は本書では断定しない。
