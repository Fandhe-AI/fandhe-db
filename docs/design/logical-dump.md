# 論理ダンプのスキーマ側（DDL の書き出し）

- ステータス: スキーマ側は実装済み（Issue #2160）、表データ側は実装済み（Issue #2161。本書 §11）。CLI は実装済み（Issue #2162。本書 §12）、往復試験（#2163）は後続
- 対応: Issue #2160（親 #2159）。関連ビヘイビア: RECOVER-16 (1)。ポインタ: `docs/spec/04-behavior/recovery.md`。本文は転記しない（[spec-confidentiality](../../.claude/rules/spec-confidentiality.md)）
- 関連コード: `crates/engine/src/catalog/ddl_export.rs` と配下（`quote.rs`・`table.rs`・`object.rs`・`access.rs`・`data.rs`）、入口は `Storage::export_schema_ddl`・`EngineCore::export_schema_ddl`、表データは `export_table_data`、両者を単一スナップショットで出すのは `export_logical_dump`
- 関連 doc: [backup-snapshot.md](backup-snapshot.md)（一貫性の取得点の方式）

## 1. 役割と API

カタログを読み取りトランザクション 1 本の上で走査し、本リポの SQL 表層がそのまま受理する DDL 文を依存順に 1 文ずつシンクへ渡す。書き込みを止めず、全文が単一の commit 点に対応する。

```rust
Storage::export_schema_ddl<E>(
    &self,
    scope: &SchemaDdlScope,
    sink: impl FnMut(&DdlStatement<'_>) -> Result<(), E>,
) -> Result<SchemaDdlSummary, SchemaDdlError<E>>
```

- `DdlStatement { section, kind, sql }`: `sql` は 1 文（`;` なし）。`section` は `PreData`／`PostData`、`kind` は作る・設定するオブジェクトの種別
- 出力は `PreData` をすべて、続けて `PostData` をすべて渡す。呼び出し側（#2161・#2162）は `PreData` → データ → `PostData` の順に組み合わせる
- `SchemaDdlError`: `Unsupported`（書き出せないものがあった）・`Catalog`（読み取り失敗）・`Sink`（シンクの失敗）。`Unsupported` の文言は固定文字列で、オブジェクト名・テナント名・内部 ID を含めない（名前が原因のときは、固定の一覧にある SQL の語だけを示す。§5.1）
- 失敗時にそれまで渡した文は有効だが、呼び出し側は失敗として扱い出力を破棄する（ダンプ全体を失敗させる契約）

## 2. 区分（PreData／PostData）

| 区分 | 内容 |
| ---- | ---- |
| `PreData` | スキーマ・ロール・ENUM・SEQUENCE（共有・SCHEMA 配下）・表（列・既定値・PRIMARY KEY・UNIQUE・CHECK）・VIEW・マテリアライズド VIEW（`WITH NO DATA`。§14）・関数 |
| `PostData` | 外部キー・索引（表・マテリアライズド VIEW 上）・SEQUENCE の現在値（`setval`）・トリガ・ポリシー・行セキュリティ。論理ダンプ（`export_logical_dump`）だけは末尾にマテリアライズド VIEW の再計算（`REFRESH MATERIALIZED VIEW`。§14）を足す |

データを入れる前に制約・トリガ・ポリシーが効くと流し込み自体が阻害されるため、`pg_dump` と同じくそれらはデータの後ろに置く。表の PRIMARY KEY・UNIQUE・CHECK は表の定義に含める。

## 3. テナントの扱い（調査結果）

カタログのキーを調べた結果、オブジェクトは 2 群に分かれる。

| 群 | オブジェクト | 根拠 |
| -- | ------------ | ---- |
| DB 全体で共有 | `public` の表・VIEW・索引・ENUM・SEQUENCE の定義 | キーが裸の名前 |
| テナントごと | SCHEMA・その配下の表・VIEW・索引・SEQUENCE・関数（キー先頭が `tenant_id`、または `#<schema_id>.` でテナント別カウンタ由来）、ロール、トリガ、ポリシー、行セキュリティの状態、SEQUENCE の現在値 | キー先頭が `tenant_id` |

このため `SchemaDdlScope` は「共有分を出すか」と「どのテナント分を出すか」を取る（`shared_only`・`shared_and_tenant`・`tenant_only`）。1 テナントのダンプは `shared_and_tenant`、複数テナントは共有分を 1 回出したうえで各テナントを `tenant_only` で続ける。

- 他テナントの SCHEMA 配下の relation は、存在を示す出力もエラーも作らず黙って対象外にする（内部 ID から所属テナントは引けないため、選択したテナントの SCHEMA 一覧に無い `#` 付きキーは他テナント扱い）
- 共有の表に対するトリガ・ポリシー・行セキュリティもテナントごとに別々に持つため、選択したテナント分だけを出す
- `public` の表はテナント間で共有されるため、テナント A と B を別々の空 DB へ復元すると同名の共有表が重なる。同じ空 DB へ両方を復元する場合は、共有分を 1 回だけ出す（#2162 が扱う）

## 4. 書き出せないものは省かず失敗させる（fail-closed）

DDL へ戻す手段が無い種別・属性があれば `Unsupported` でダンプ全体を失敗させる。

- 未知の redb 表: スナップショット内のすべての表を `classify_redb_table` で「書き出す種別のカタログ表」か「DDL の対象外（行データ・台帳・世代・カウンタ・導出表）」に分類し、どちらでもない表（新しいカタログ表の追加）と multimap 表があれば、最初の文を出す前に失敗させる。単体テストが分類の網羅を担保する
- 列型・既定値・索引種別・関数言語・トリガ/ポリシーの各列挙は `match` を網羅形で書き、ワイルドカード腕を置かない（variant 追加時にコンパイルエラーで対応漏れを検出する）

現時点で `Unsupported` にするもの（理由は SQL 表層側の制約）:

| 対象 | 理由 |
| ---- | ---- |
| 暗黙 `id` を持つ表（旧方式・移行済み方式） | SQL の `CREATE TABLE` は暗黙 `id` を持たない採番方式の表しか作らない |
| SCHEMA 配下のマテリアライズド VIEW | `CREATE MATERIALIZED VIEW` が修飾名を受理せず、共有（`public`）にしか作れない（通常は存在しない。カタログに現れたら失敗させる） |
| ロールが参照する他テナントのロール・SCHEMA・関数、SCHEMA 配下の SEQUENCE への権限 | 復元先の自テナントに戻せない（§14.4）。メンバーシップ・ACL・所有者・既定権限・初期権限そのものは第 14 節の復元指示で戻す |
| 名前が既定の暗黙 SEQUENCE（`<表>_<列>_seq`）と異なる所有 SEQUENCE、既定でない SERIAL の定義 | 再実行で付く名前・定義が変わる |
| `SECURITY DEFINER` の関数・標準形の本体（`RETURN`・`BEGIN ATOMIC`）の関数・宣言的関数 | SQL で再現できない |
| `WHEN` 付きトリガ | 構文を受理しない |
| 字句解析器が読み戻せない識別子（引用しても受理しない予約語・記号入り） | 復元で同じ名前にならない |
| 復元の文が名前として受理しない SQL の語（§5.1） | 復元できないダンプになる |

## 5. クォートと注入対策

- 識別子は常にダブルクォートで囲み、内部の `"` を二重化する。書き出す前に、引用付きの形を字句解析器が同じ名前 1 個として読むかを検査し（`check_name`）、読めない名前は連結せず `Unsupported` にする。SCHEMA 修飾名（`schema.name`）と `nextval('...')`・`setval('...')` の文字列内の名前は引用符付きを受理しないため素の名前で書く（同じ検査を通した名前だけ。修飾名は `schema.name` の形で読めることも確かめる）
- 文字列リテラルは `'` を二重化する（字句解析器はバックスラッシュをエスケープとして扱わない）。NUL を含む値は拒否する
- 数値の既定値は数字・符号・小数点・指数の文字だけで構成されることを確かめてから連結する
- 保存済みの正規化 SQL（VIEW 本文・CHECK・式索引・部分索引・ポリシー式）は、書き出し時に文字列リテラルの外にある内部 relation キー（`"#<id>.<name>"`）だけを `schema.name` へ戻す。選択したテナントの SCHEMA に解決できないキーを含む本文は `Unsupported`
- 関数本体はドル引用で囲み、タグは本体に現れない値を選ぶ

### 5.1 SQL の語と同じ名前（Issue #4620）

- `true`・`false`・`null`・`default`・`array`（大小の違う綴りを含む）の名前は、ほかの名前と同じく引用付きで書く。復元側は引用付きの語を名前として読む。以前は、この名前の表・列・ロールなどが 1 つでもあると、テナントのダンプ全体が失敗した
- 次の名前は、復元の文が引用付きでも受理しない。以前はダンプが成功し、復元で失敗した。いまはダンプの時点で、語を示して拒否する（`--data-only` も同じ）。直してからダンプし直す

| 名前 | 作れる理由 | 直し方 |
| ---- | ---------- | ------ |
| SCHEMA の中の表・SEQUENCE の、構文の語（`copy`・`index`・`values`・`null`・`default` など。`sql::relation_name` の `SYNTAX_WORDS`） | `CREATE` は拒否するが、`ALTER ... RENAME TO "copy"` は受理する | `SET search_path TO <SCHEMA>` のあと `ALTER TABLE "copy" RENAME TO <新しい名前>`（SEQUENCE は `ALTER SEQUENCE`）。修飾名（`app.copy`）では指せない |
| SCHEMA の中の表 `only` | 同上 | 上の文も `ONLY` 句と読まれて使えない。`SET search_path TO <SCHEMA>` のあと別の表へ行を写し、SCHEMA ごと消す |
| SCHEMA `authorization` | `CREATE SCHEMA` は `AUTHORIZATION` 句と読むが、改名は受理する | `ALTER SCHEMA "authorization" RENAME TO <新しい名前>` |
| 実体のあるマテリアライズド VIEW `concurrently` | `CREATE` は受理するが、`REFRESH` はオプションと読む | 消して別の名前で作り直す |

- 理由に載せるのは固定の一覧にある SQL の語だけで、利用者が書いた文字列は載せない（§2 の契約のまま）
- 以前の版（PR #4649 より前）は、保存する本文の行値の比較などで列 `"true"`・`"false"` の引用を落とした。いまの版は開いた DB のその語を列と読むが、裸のまま書き出すと復元先では真偽の定数になり、ポリシーでは所有者でない利用者に見える行が増える。そこで、いまの版が列と読む裸の語だけを引用して書く（`quote_legacy_bool_columns`。判定は読み直しと同じ関数）。対象はビュー・マテリアライズド VIEW・ポリシー・CHECK・生成列。索引の本文は読み込むときにいまの綴りへ直り、トリガーの `WHEN` は裸の列を受理しないので、書き出しでは直さない
  - 引用しても同じ意味に戻せない本文は `stored definition cannot be restored with the same meaning` で拒否する（種別を示す。実測では該当する本文は無かった）。その種別の定義を、列を引用付きで書いて作り直してからダンプする
  - 以前の版で `WHERE (true, a) = (true, 1)` と書いたビューは、裸の `true` が列と読まれ、作った版でも `42703` で読めなかった。いまの版でも、ダンプして復元した後も同じ。定数のつもりなら、いまの版でビューを作り直す
- ダンプの形式は `v3` のまま変えない。`v2` までしか読まない版は `v3` を拒否する。`v3` を読み、かつ引用付きの `"true"` を定数と読むのは、#4678 から #4649 までの main のビルドだけで、公開した版（crates.io の 0.2.0）にはダンプの機能が無い。**その区間のビルドで復元しない**: `USING ("true")` のようなポリシーが真の定数になり、所有者でない利用者に全行が見える状態で復元が成功する
- 試験: `wire_cli/dump_word_names.rs`、`ddl_export/tests.rs` の `literal_words_are_exported_as_names`・`legacy_bool_columns_are_quoted_and_literals_are_kept`、`core/bool_word_stored_body_tests.rs` の `legacy_columns_are_quoted_in_logical_dumps`

## 6. SEQUENCE の扱い

- 所有者のない SEQUENCE は `CREATE SEQUENCE`（SCHEMA 配下は引用符なしの `schema.name`。Issue #3097）（START・INCREMENT・MINVALUE・MAXVALUE・CYCLE）で出す。`RESTART` 値が START と異なれば `ALTER SEQUENCE ... RESTART WITH` を足す
- 所有される SEQUENCE（SERIAL・IDENTITY）は表の列定義が作り直すので単独では出さない。SERIAL 系は列型の既定の定義と一致するときだけ `SERIAL` 等で、IDENTITY は SEQUENCE のオプションを明示した `GENERATED ... AS IDENTITY (...)` で出す
- 現在値は選択したテナントの状態行（`last_value`・`is_called`）から `SELECT setval(...)` を `PostData` に出す。状態行が無い SEQUENCE は出さない（まだ採番していない）

## 7. 「同一カタログ」の確かめ方

生成した DDL を空 DB で再実行し、再度書き出した DDL の列が元と一致することを確かめる（`tests/table_rls/logical_dump_schema.rs`）。`TableSchema` の等価比較は使わない。物理スロットの墓標（削除済み列）や読み出し時補完値（`ALTER COLUMN SET DEFAULT` で既定値と食い違うもの）は、データを再投入する論理ダンプでは意味を持たないため再現しない。

## 8. 出力順

出力順は SCHEMA の内部 ID に依存させない。内部 ID はカウンタで払い出され、復元先で付け直されるため、内部キーの並び（`#<id>.<名前>`）で出すと再生成した DDL 列が元と食い違う。表・VIEW（依存を満たす順のうち）・索引・関数・トリガ・ポリシー・行セキュリティは `(SCHEMA 名, 名前)`（共有分は SCHEMA 名が空で先）で並べ（単独の SEQUENCE とその現在値〔`setval`〕も同じ。Issue #3097）、SCHEMA とロールは名前順で出す。

## 9. 運用上の制約（#2162・#2163 への申し送り）

- 所有者・メンバーシップ・権限（ACL）・既定権限・ブートストラップ権限は SQL では戻せないため、第 14 節の復元指示として書き出す（Issue #3096）
- ダンプにはロールの SCRAM 検証子（`CREATE ROLE ... PASSWORD 'SCRAM-SHA-256$...'`）が含まれる（平文は持たない）。出力ファイルの権限（`0o600` 相当）は CLI（#2162）が守る
- 復元は、ロールを作った後の文を束縛なしの運用者権限で実行できることが前提（現行の `CREATE TABLE`・`CREATE FUNCTION`・`CREATE POLICY` などは束縛なしで通る）

- 未分類の redb 表の検査（`ensure_all_tables_classified`）は、利用者の名前から作られる表名（`user_rows/<名前>` など）が `SCHEMA_CATALOG_TABLES` の完全一致名と衝突しないことを前提にする。利用者の表名は `validate_identifier` が `/` を含ませないため、接頭辞付きの動的表名は固定名と重ならない
- `DdlStatement.sql` には文字列リテラルとして `;` や改行を含みうる（既定値・ラベル・関数本体）。#2162 が `;` と改行で区切って書く場合、復元側は字句解析器を考慮した分割（`sql::statement_splitter` 相当）が必須で、単純な文字列分割は使えない
- `DdlStatement` にはロールの SCRAM 検証子が入るため、ログへ出さない（`Debug` は `sql` を伏せる）

## 10. 残課題

- 権限の書き出しは第 14 節で対応済み（Issue #3096）
- 外部キー: 親が採番方式の `id` 参照（Issue #3178 で受理）は通常の列参照としてダンプへ書き出す。従来方式の親の `id` 疑似列への参照は戻せないため `Unsupported`。SQL 経由の往復を第 13 節の試験が確かめる
- マテリアライズド VIEW・SCHEMA 配下の SEQUENCE は §15 で対応済み（既知の制約も §15）

## 11. 表データの書き出し（Issue #2161）

RECOVER-16 (1)(2)(3) のデータ側（ポインタ: `docs/spec/04-behavior/recovery.md`）。値のテキスト表現は WIRE-13 に揃える。本節は実装判断の記録で、spec 本文は転記しない。

### 11.1 API

```rust
Storage::export_table_data<E>(
    &self,
    scope: &SchemaDdlScope,
    format: TableDataFormat,            // Copy | Insert
    sink: impl FnMut(&TableDataItem<'_>) -> Result<(), E>,
) -> Result<TableDataSummary, SchemaDdlError<E>>

Storage::export_logical_dump<E>(scope, format, sink: impl FnMut(&LogicalDumpItem<'_>) -> ...)
```

- スコープ・`Summary`・`Error<E>`（`SchemaDdlError` を共用）は §1 と同じ形。`TableDataItem { tenant, part, text }` は 1 断片で、`part` は `CopyHeader`（`COPY <表> (<列>, ...) FROM STDIN`）・`CopyRow`（エスケープ済みの 1 行）・`CopyEnd`（`\.`）・`Insert`（1 文）。`text` に `;` と改行は含まない（書き手が足す）。`Debug` は本文を伏せる
- `export_logical_dump` は `PreData` → データ → `PostData` を読み取り Tx 1 本の上で渡す（`LogicalDumpItem::{Schema, Data}`）。`export_schema_ddl` と `export_table_data` を別々に呼ぶと取得点が 2 つになり、その間の commit で定義とデータが食い違いうるため、CLI（#2162）は `export_logical_dump` を使う
- 全テナントのダンプは §3 と同様、`shared_only`（行は出ない）に続けてテナントごとに `tenant_only` で呼ぶ。`tenant_only` でも共有の表の「自テナントの行」は出る（行はすべてテナント所有で、共有なのは定義だけのため）

### 11.2 走査とストリーミング

- 行ストア `user_rows/<表>` の物理キーは `(tenant_id, id)` で、指定テナントの行は 1 本の連続範囲になる。この範囲だけを redb のカーソルで読み、他テナントの行は読み出しもしない（構造的な絞り込み）。範囲内でも復号した行のテナントがキーと食い違えば失敗する
- 1 行を復号し、使い回す 1 本のバッファへ描画してシンクへ渡す。表全体・結果集合をためない（メモリは 1 行ぶんで、表の大きさに比例しない）。行数の上限は設けない（COPY TO 用の `--max-result-rows` の上限は通らない）
- 表の順は DDL 側と同じ `(SCHEMA 名, 名前)`。行は物理キー昇順（挿入順）。外部キー・索引は `PostData` なので表の順を依存順にする必要はない
- 行を 1 件も持たない表は何も出さない（COPY のヘッダも出さない）

### 11.3 形式（COPY と INSERT の使い分け）

- 既定は `Copy`（text 形式）。COPY が受理しない列型（`HALFVEC`・`INT8VEC`・`SPARSEVEC`）を持つ表だけ、その表を `INSERT` で出す（省かず、形式だけ落とす）
- `Insert` は 1 行 1 文。`GENERATED ALWAYS AS IDENTITY` の列を持つ表は、`INSERT` が `OVERRIDING` を受理せず明示値を書けないため `Unsupported`（COPY は明示値で書ける）
- COPY text のエスケープは本リポの COPY 復号器が受理する集合に限る（`\\`・タブ・LF・CR・`\b`・`\f`・`\v`）。NULL は `\N`。値が文字どおり `\N` の文字列は `\\N` になり NULL と混同しない。復号器が受理しない 8 進・16 進エスケープは使わない
- `INSERT` のリテラルは、整数・浮動小数・NUMERIC が裸、真偽値が `TRUE`／`FALSE`、NULL が `NULL`、それ以外は `'...'`（`'` を二重化。§5 と同じ `push_literal`）。本リポの `INSERT` は数値列に文字列を受理しない
- 識別子は §5 の `Namer`／`push_ident` を共用する。SCHEMA 配下の表は `schema.name` で書く

### 11.4 値の表現（WIRE-13 に揃える）

| 型 | 表現 |
| -- | ---- |
| ベクトル | `[1.5,-2,0.25]`（`f32` の最短表現）。`HALFVEC` は `f32` へ広げて同形、`INT8VEC` は整数、`SPARSEVEC` は `{idx:val,...}/N` |
| 配列 | `ArrayValue::to_pg_text`（`{a,"b c",NULL}`。引用・NULL 要素・多次元は同所の規則） |
| JSON／JSONB | 保存済みテキストをそのまま出す（再整形しない） |
| 浮動小数 | `format_real`／`format_double`（`REAL` は `f32` の最短表現で往復する） |
| 日付時刻 | `format_date`／`format_timestamp`／`format_time`／`format_interval`。`TIMESTAMPTZ` はセッションの TimeZone に依存させず UTC の壁時計と `+00` で出す（読み戻しは offset を解釈するので復元先のセッション設定に依存しない） |
| BYTEA | `\x` ＋小文字 16 進。COPY ではバックスラッシュが `\\x...` に二重化される |
| BIT・UUID・NUMERIC・ENUM | 既存の `format_text`／`Display`／ラベル文字列 |

- `NUL` 文字を含む値は COPY・文字列リテラルのどちらでも運べないため `Unsupported`
- `VECTOR` 列は行の embedding から取り、空は NULL（nullable な VECTOR 列の NULL の保存形）。`ALTER TABLE ADD COLUMN` 前に書いた行の欠落列は、行 codec の読み出し時補完と同じ値で出る
- 値の描画は `Value` の網羅 `match` で、ワイルドカード腕を置かない。型が増えるとコンパイルエラーで対応漏れを検出する

### 11.5 暗号化列の扱い（設計判断）

現行の列型に暗号化列は存在しない（`ColumnType` に該当 variant が無い）。判断は次のとおり。

- 現時点で書き出し対象の暗号化列は無いので、特別な出力経路は作らない
- 将来、暗号化列の型が足された場合は、`value_text` の網羅 `match` がコンパイルエラーで対応を迫る。その時点では **平文を出さない**（既定は `Unsupported` でダンプ全体を失敗させる）。暗号文をそのまま運ぶ場合も、復元先で同じ鍵で読める保証が要るため、鍵管理を含む設計を別途決めてから足す
- 理由: ダンプは平文のファイルとして残るため、暗号化の意図を黙って外す（fail-open）より、書き出せないと明示して止める方が安全

### 11.6 失敗させるもの（fail-closed）

| 対象 | 理由 |
| ---- | ---- |
| 暗黙 `id` の表（旧方式・移行済み方式） | DDL 側と同じ。SQL で再作成できない表の行だけを出さない |
| 可視性が `Private` 以外の行 | SQL の `INSERT`／`COPY` が書く行は常に `Private`。再投入で可視性を黙って変えない（SQL だけで作った表では起きない） |
| `GENERATED ALWAYS` 列を持つ表（`Insert` 形式のみ） | `INSERT` が明示値を書けない |
| `NUL` を含む値 | 運べない |
| 行の復号失敗・キーとテナントの不一致 | 破損として全体を失敗させる（`Catalog`） |

`Unsupported` の文言は固定文字列で、表名・テナント名・行の内容を含まない。

### 11.7 運用上の制約（#2162・#2163 への申し送り）

- 復元側は、断片の `tenant` の文脈で実行する（行の帰属を保って戻すため）。`COPY ... FROM STDIN` は `OPERATION_ID` が要る構成（`Ledgered`）では付けて実行するか、台帳なしの構成で復元する（論理ダンプは台帳を出力せず、復元側でも台帳を作らない）
- `COPY` のデータ行は NULL・タブ・改行を含むため、CLI は `CopyHeader` から `CopyEnd` までを 1 つの COPY として書き、行を再分割・再整形しない
- 途中で失敗したとき、それまでに渡した断片は不完全である。CLI（#2162）は一時ファイルへ書き、成功したときだけ公開する
- `INSERT` 形式でも、TEXT 中の LF・CR は文字列リテラルの中にそのまま出る。行単位で再整形・再分割しない
- 採番列（`SERIAL`・`IDENTITY`）の値は表データの明示値で戻り、次回の採番値は `PostData` の `setval` が戻す（§6）。SCHEMA 配下の SEQUENCE（SCHEMA 配下の表の SERIAL・IDENTITY を含む）の現在値も、SCHEMA 修飾名の `setval` で戻る（§14）

### 11.8 残課題

- 一括 `INSERT`（複数行 `VALUES`）形式、COPY の CSV／バイナリ形式
- 可視性が `Public` の行を持つ表（SQL 経由では作れない）の扱い
- テナント一覧の取得 API（全テナントのダンプを CLI が組み立てるときに行を持つテナントを列挙する手段。現状は呼び出し側がテナントを知っている前提）

## 12. 運用者向け CLI（Issue #2162）

RECOVER-16 (1)(2)(3) の運用入口（ポインタ: `docs/spec/04-behavior/recovery.md`）。本節は実装判断の記録で、spec 本文は転記しない。実装は `crates/wire-server/src/dump_{opt,file,run,restore,tmp}.rs`、試験は `tests/wire_cli/dump_cli.rs`。

### 12.1 サブコマンドと終了コード

```text
wire-server dump --db <停止中の DB> --out <新規ファイル> (--tenant <id> | --shared-only)
                 [--schema-only | --data-only] [--format copy|insert]
wire-server dump-restore --from <ダンプ> --db <新規パス> [--expect-tenant <id>]
```

- 既存のサブコマンド（`backup`・`restore`・`verify`・`backup-incremental`）と名前が重ならない `dump`・`dump-restore` とした。引数の解釈は `*_opt.rs` の流儀（未知の引数・値の欠落・重複・排他違反・必須欠落を DB を開く前に終了コード 2 で拒否。エラー文は固定の英語でパス・テナント名を含まない）
- `dump` は `backup` と同じく**停止中**の DB を開く（稼働中は `backup_opt` と同じ「already open」判定で終了コード 1）。`--schema-only`／`--data-only` は排他、`--format` は `--schema-only` と併用できない
- 終了コード: 0=成功、1=実行時の失敗（DB を開けない・書き出せないオブジェクト・適用中の失敗）、2=引数／パスの拒否（復元先が既存を含む）、3=公開済みだが後始末（一時名の削除・親の fsync）を確かめられなかった、4=ダンプファイルの拒否（`dump-restore` のみ）、5=復元結果の整合検査の失敗（同）、6=公開済みだが中身なしで戻したマテリアライズド VIEW がある（同。§15.7）。標準出力は成功時の要約 1 行だけ（6 では末尾に `matviews_not_populated=<件数>` が付く）。失敗の報告は標準エラーへ固定の英語で出し、DDL・行の値・オブジェクト名・テナント名は含めない（適用の失敗は枠の通し番号と SQLSTATE のみ。例外は §15.7 の警告で、マテリアライズド VIEW の名前を出す）

### 12.2 テナント境界（全テナントのダンプは対象外）

- `--tenant <id>` は `SchemaDdlScope::shared_and_tenant`、`--shared-only` は `SchemaDdlScope::shared_only` にそのまま写す。どちらかの指定が必須で、**全テナントを暗黙に書き出す経路は無い**
- 全テナントのダンプは対象外: engine にテナントを列挙する API が無く（§11.8）、テナントごとに別々のスナップショットで書き出すと定義とデータの取得点が食い違うため。必要になったら engine 側でテナント列挙と単一スナップショットの複数テナント版を足してから CLI を広げる（別 Issue）
- 指定テナントの行だけが読み出され（§11.2）、他テナントの行・SCHEMA・ロールは出力に現れない。共有の定義（`public` の表・VIEW など）は設計上すべてのテナントに共通なので出る。テナント名は `is_header_safe_tenant`（印字可能な ASCII のみ＋engine の長さ検査）を満たすものだけを受理する
- **`--users` 起動のサーバーが作った DB**: ロール・権限・初期権限・旧形式ハッシュも復元指示として書き出し、`dump` → `dump-restore` で往復する（第 14 節。Issue #3096）

### 12.3 ファイル形式（版 3）

SQL スクリプトとして読める形で、先頭に版を含むヘッダを置く。

```text
-- fandhe-db logical dump v3
-- scope: tenant=<id>        （または shared）
-- parts: all                （schema | data）
-- format: copy              （insert）
-- restore-generation: <10 進整数>   （復元元の復元の世代番号。#2451）
-- body
-- @stmt <kind> <バイト数>
<本文>;
-- @copy <バイト数>
COPY <表> (<列>, ...) FROM STDIN;
<COPY text の行>
\.
-- end
```

- **版**: 書き手は常に `v3` を出す。`dump-restore` は `v3` と `v2` を読み、ほかは終了コード 4 で拒否する。`v3` は、式を持つ定義の計算の版を運ぶ（§16。Issue #4647）
- **世代行（#2451・RECOVER-17）**: `restore-generation` は必須の 1 行で、書き出し元 DB の復元の世代番号を運ぶ。10 進の数字だけ（符号・空白・先頭ゼロ・空は不可。`0` 単独は可）で、`bigint` の範囲に収まらない値は終了コード 4 で拒否する。**版 1 のファイルは拒否する**（終了コード 4）。版 1 は復元元の世代を持たず、受け入れると「復元先の世代が復元元より大きい」を保証できないため、世代 0 とみなして受け入れる案は採らない。旧ファイルは新しいバイナリで元の DB から取り直す
- 枠の見出しは `--` コメントなので、復元専用の指示（`RESTORE ...`。§14.2・§16）を含まないファイルは、全体を `psql` 等へ流しても読める。COPY は `;` の後にデータ行と `\.` が続く標準の形で、`CopyHeader` から `CopyEnd` までを 1 つの COPY として書き、行は再分割・再整形しない（§11.7）
- **復元側は `;` や改行で分割しない**。`@stmt`／`@copy` の見出しの長さに従って本文を切り出す。本文は文字列リテラル・ドル引用・コメントの中に `;`・改行・`--`・`$$` を含みうる（§9）ので、字句を再解析せずに済む長さ付きの枠にした。切り出した本文は復元側が `engine::sql::statement_splitter::split_statements` で 1 文（`Single`）と判定したものだけを実行する。見出しの長さを書き換える改ざんは、1 文でなくなる・次の見出しが壊れる・終端行が無くなるのいずれかで拒否される
- COPY のデータ行だけは長さでなく行で区切る。COPY text 形式は行内の LF・CR・タブをエスケープする（§11.3）ので、生の LF は行境界だけである。終端行（`\.` の 1 行）は値としては出現しない（値 `\.` は `\\.` になる）
- 末尾の `-- end` が無いファイル（枠の境界での切り詰めを含む）は読み切れても拒否する。終端行の後ろに何かが続くファイルも拒否する
- 上限（書き手も同じ上限を課し、復元できないファイルを作らない）: ヘッダ 1 行 512 バイト、見出し 128 バイト、1 文の本文 64 MiB、COPY のデータ 1 行 64 MiB。確保は読み出したバイト数に比例させ、申告した長さだけで確保しない。NUL を含む本文・長さ 0 の本文・UTF-8 でない本文は拒否する
- `kind` は `DdlObjectKind` に 1 対 1（`insert` はデータの `INSERT`。マテリアライズド VIEW は `materialized-view`・`materialized-view-refresh`）。復元側は種別ごとの許可表（先頭の語句。`CREATE TABLE`・`INSERT INTO`・`SELECT setval(` など。語句の後ろには空白が続く形だけを受け付ける）に合う本文だけを実行する

### 12.4 書き出し

- 一時名（親ディレクトリの `.fandhe-dump-<pid>-<n>.tmp`）を `create_new`・0600 で作り、fd を保持して書く。成功したときだけ fsync して `hard_link` で `--out` へ公開し、一時名を消す（既存の `--out` は上書きしない）。公開前に保持 fd と (dev, ino)・長さを確かめ、食い違えば公開を取り消す。失敗時は一時名を消す（消せなければパスを通知して終了コードは失敗のまま）
- 異常終了で残った一時名は、次の `dump` が `--out` の親で掃除する（Issue #3136。掃除の条件は [change-log-pitr.md](change-log-pitr.md) の「残骸の掃除」）。一時名を作る前に親へ共有 lock を取って後始末の後まで持ち、取れなければ何も作らず終了コード 1 で失敗する（lock を使えない FS では dump できない。fail-closed）
- 出力にはロールの SCRAM 検証子が含まれうる（§9）。0600 は一時名の作成時から公開後まで保たれる。受け渡し先の権限は運用者が管理する
- 一時名を作る前に、停止中の DB（排他で開いている）から復元の世代番号を読んでヘッダに書く（`--shared-only`・`--schema-only`・`--data-only` でも同じ）。世代の値が壊れている・欠けている場合は終了コード 1 で、何も作らない（#2451）
- `--schema-only` は `export_schema_ddl`、`--data-only` は `export_table_data`、両方なし（全部）は `export_logical_dump`（単一の読み取り Tx）を呼ぶ。`--shared-only` と `--data-only` の併用は、共有の範囲に行が無いため拒否する

### 12.5 復元

- 復元先は**既定で新規パスだけ**を受け付ける（既存のパスは空の DB を含めて終了コード 2 で拒否。上書きのフラグは設けない）。`dump-restore` は復元先の親に一時名の新規 DB を作り、engine の通常の実行経路（`execute_sql_in_session`・`begin_copy`／`commit_copy_in`。第 2 の書き込み経路は作らない）で枠を順に流し込み、流し込み後に `verify_integrity` で整合を確かめ、通ったときだけ `hard_link` で公開する。**整合検査の後・公開の前に、ヘッダの世代を下限にして復元先の復元の世代番号を進める**（`Storage::advance_restore_generation_from_source`。RECOVER-17・#2451）。進められない場合（上限到達など）は終了コード 1 で何も公開しない。世代は DB 全体で 1 つの値でテナント情報を含まず、エラー文は固定の英語
- **ロールバック**: 途中のどの失敗（ファイルの拒否・文の実行失敗・整合検査の失敗）でも何も公開せず一時名を消すので、復元は全体として成功か不成功かのどちらかになる。公開前の一時名は復元先と別の名前なので、失敗した復元が復元先を占有しない
- **一時 DB の置き場（差し替え対策）**: `Storage::open` は DB をパスで開く（無ければ作る）ため、復元先の親に他者が書き込めると、検査から開くまでの間に一時名を既存 DB へのシンボリックリンクへ差し替えられ、復元 SQL が既存 DB に適用されうる。次の 2 段で塞ぐ
  - **復元先の親は、グループ・その他が書き込めないこと（sticky bit があっても例外にしない。#2167 のアーカイブ先と同じ基準）**。DB を開く・何かを作る前に、親を開いた fd の `fstat` で確かめ、共有ディレクトリは終了コード 2 で拒否する。競合の前提（他者が親の名前空間を変えられること）そのものを無くす。親の所有者は、そこへ作る作業ディレクトリの所有者（＝自分。`geteuid` を使わず、作成直後のディレクトリの uid と比べる）と一致することも求める（所有者は名前を差し替えられるため）
  - 親の中に **0700 の作業ディレクトリを `mkdir`（既存名は使わない）で新規に作り、その中に一時 DB を置く**。作成直後に開いた fd と実パスの (dev, ino)・所有者・権限・親の権限を照合する `check` を、DB を開く前・整合検査で開き直す前・公開前に行う。Linux では `/proc/self/fd/<n>` 経由で fd のディレクトリを指す。`/proc/self/fd` が使えない環境や Linux 以外では実パスで開くが、親の名前空間を変えられるのは親の所有者（自分）だけなので、確認から open までの窓は他者に悪用できない
  - 公開は従来どおり `hard_link` で、作業ディレクトリは復元先の親の中なので同じファイルシステムで完結する。成功・失敗とも作業ディレクトリと一時名を消す。作業ディレクトリは削除前に実パスの (dev, ino) を照合し、差し替えなら消さずに実パスを通知する（Issue #3137）。消せなかった残骸は、`/proc` のパスでなく実パス（親 + 作業ディレクトリ名 + 一時名）を標準エラーに出す
  - 以前の「共有の親でも復元できる」という説明は取り下げた。共有ディレクトリ（`/tmp` 直下など）へは復元できない。専用ディレクトリ（0755 や 0700）を使うこと
- **残骸の掃除（Issue #3136）**: 異常終了で残った作業ディレクトリ（`.fandhe-dump-restore-<pid>-<seq>.d`。中は `.db-…tmp`）は、次の `dump-restore` が復元先の親で中身ごと掃除する。作業ディレクトリを作る前に親へ共有 lock を取り、後始末の後まで持つ。取れなければ何も作らず終了コード 1 で失敗する（fail-closed）。`--from` が予約名なら掃除ごと見送る
- **COPY のバッチ分割**: 1 バッチの上限は engine の実際の上限（行数〔`--max-insert-rows` 指定時のみ。INDEX-4 ① は掛からない〕・チャンク数④〔1 行 1 チャンク〕・合計バイト③）の最小値と 8 MiB で決め、次の行を足すと超える場合は足す前に commit して新しいバッチを始める。1 行だけで上限を超えるダンプは `feed` が拒否し、何も公開しない
- 実行の文脈: ヘッダのテナントの文脈（認証済みセッションと同じ可視性集合）で、文ごとに実行する。`--shared-only` のダンプは固定の内部テナント名で実行する（共有の定義は実行テナントに依存せず、行は無い）。DDL 実行権限はこの一時 DB 上のセッションにだけ与える。`COPY` は engine のバッチ上限（行数）に収まる単位に分けて commit する（一時 DB は公開されるまで誰にも見えないため、分割 commit でも原子性は変わらない）。台帳（`OPERATION_ID`）は使わず、復元後の DB にも作らない（§11.7）
- `--data-only` のダンプは、表が無い新規 DB へは復元できないため終了コード 4 で拒否する（既存 DB への流し込みは §12.7）
- **ダンプファイルは untrusted 入力**: ヘッダは完全一致、枠は上限と長さの検証、本文は 1 文の検証と、種別ごとの形（先頭の語句。`setval` は `SELECT setval('<名前>', <整数>, TRUE|FALSE)`、外部キーは `ADD CONSTRAINT ... FOREIGN KEY`、行セキュリティは `ENABLE`／`FORCE` だけ、`materialized-view` は末尾が `WITH NO DATA`（直前に空白）の `CREATE MATERIALIZED VIEW`、`materialized-view-refresh` は `REFRESH MATERIALIZED VIEW "<識別子>"`（または SCHEMA 修飾名）の厳密形で `parts: all` のヘッダのときだけ、COPY は `COPY <表> (<列>, ...) FROM STDIN` だけ）で絞る。
  - **枠の順序を強制する**: 作成系（`Pre`）→ 行の投入（`INSERT`・`COPY`）→ 後段（`Post`: 外部キー・索引・採番値・トリガ・行セキュリティ・ポリシー・権限）の順にしか並べられず、逆行は終了コード 4 で拒否する。トリガなどデータ投入中に効くものは後段でしか受け付けないので、投入中にダンプ由来のトリガ関数は走らない。engine の出力（トリガ・ポリシー・行セキュリティは `PostData`）と一致しており、変更なしで往復が成り立つ（`tests/wire_cli/dump_cli.rs`）。データの枠は DDL 実行権限を持たない別セッションで実行する
  - **ヘッダと枠の整合**: `scope: shared` のファイルにデータ枠、`parts: schema` にデータ枠、`format: insert` に COPY 枠があれば拒否する（`format: copy` でも COPY が受理しない列型の表は `INSERT` で出る〔§11.3〕ので `INSERT` 枠は許す）。ヘッダのテナントは信用される。取り違えを防ぐには `--expect-tenant <id>` を使う（一致しなければ終了コード 4。省略時は従来どおりヘッダのテナントで復元する）
  - **残るリスク**: それでもダンプファイルは書き込み SQL を運ぶ経路で、許可された種別の範囲で任意の `CREATE FUNCTION`・`INSERT`・`CREATE ROLE`（任意のパスワード検証子）・VIEW・CHECK 式・列の既定値の式などを新規 DB に作れる。作成系の段階では DDL 権限つきのセッションで実行され、列の既定値・CHECK 式・外部キーなど表に紐づく式はデータ投入中に評価される（関数を呼ぶ既定値でも、関数本体の SQL はデータ用の DDL 権限なしセッションの権限で走る）。復元結果は運用者が選んだ新規 DB に閉じる（既存の DB・ファイルには触れず、ファイルの読み書きに類する文は許可表に無い）が、**信頼できる出典のダンプだけを復元する**こと。ヘッダの世代を書き換えたダンプは復元先の世代を過大にしうる（上限に近づけて以後の復元を失敗させうる）が、ヘッダのテナント行と同じ信頼モデルの範囲として扱い、新たな緩和は設けない

### 12.6 試験（`tests/wire_cli/dump_cli.rs`）

枠の順序・`setval`／`ALTER TABLE` の形・ヘッダと枠の整合・`--expect-tenant` の拒否、往復（COPY・INSERT。特殊文字・NULL・多バイト文字・バッチ上限を超える行数。復元結果の再ダンプがバイト単位で一致）、全オブジェクト種別の往復、スキーマのみ・データのみ・共有のみ、テナント指定が境界を越えないこと（他テナントの行・値・SCHEMA 名が出力に無い、復元先から他テナントに何も見えない）、既存パスへの復元の拒否、途中で失敗したときの非公開と一時名の不在、改ざん（版・ヘッダ・長さ・種別・終端・追記・切り詰め・許可外の文・複数文）の拒否、出力の 0600、不正な引数。世代の進行（#2451）は `tests/wire_cli/dump_restore_generation_cli.rs`（ダンプ経由の単調増加、時計より先を進む復元元、ヘッダ改ざん・旧版の拒否、壊れた世代のダンプ、範囲指定のダンプの世代行）。往復の再ダンプは世代行以外がバイト一致し、世代は厳密に大きい。ファイル形式の単体試験は `dump_file.rs`（任意位置での切り詰めがすべて拒否されること含む）。

### 12.7 残課題

- 全テナントのダンプ（テナント列挙 API と単一スナップショットの複数テナント版が前提。§12.2）
- 既存（空でない）DB へのデータのみの流し込み（`--into` 相当の opt-in）。新規パスだけを受け付ける現行の方針と原子性の方式（一時名＋公開）が合わないため、別途設計する
- ダンプの圧縮・暗号化、`INSERT` の複数行まとめ（§11.8）

## 13. 往復試験（Issue #2163）

定義とデータが書き出しと復元で完全に戻ることを、網羅 fixture 1 つで確かめる（RECOVER-16 ポインタ）。fixture の SQL は `crates/engine/src/test_util/dump_fixture.rs` に置き、engine と wire-server の結合テストが同じ定義を取り込む。

### 13.1 試験の置き場と判定

| 試験 | 場所 | 判定 |
| ---- | ---- | ---- |
| engine の API での往復（COPY・INSERT の両形式） | `crates/engine/tests/table_rls/logical_dump_roundtrip.rs` | `export_logical_dump` の出力を空 DB へ流し、再出力が元とバイト単位で一致すること。全表・VIEW の値が一致すること。往復後の最初の採番（SERIAL・IDENTITY・SEQUENCE）が元と同じ値になること。制約（主キー・UNIQUE・CHECK・外部キー）の違反が元と同じ `wire_code` で拒否されること |
| CLI での往復（COPY・INSERT の両形式） | `crates/wire-server/tests/wire_cli/dump_roundtrip_cli.rs` | `dump` → `dump-restore` → 再 `dump` がバイト一致し、全表・VIEW の値が一致すること |
| 壊れた入力の拒否 | 同上 | 同じ fixture のダンプについて、次のいずれも終了コード 1 または 4 で拒否し、何も公開せず一時名を残さないこと。(a) 各枠の境界と境界の 1 バイト手前での切り詰め (b) ヘッダの各行・枠の見出し・長さ・種別語・本文の終端・COPY の終端・終端行の 1 バイト反転 (c) 枠の入れ替え（索引・VIEW・外部キー・COPY・トリガ・ポリシーを表より前へ、後段をデータより前へ、トリガを関数より前へ） (d) 枠の重複（種別ごとの先頭の枠・COPY／INSERT のデータ・ヘッダ・ダンプ全体の連結）。`sequence-value`（`setval`）と `row-security`（`ENABLE`／`FORCE`）は再実行しても同じ状態になる文なので重複の試験から外している。拒否ごとに終了コード（枠・ヘッダ・終端・順序の違反は 4、文の実行失敗は 1）と標準エラーの識別語・SQLSTATE を 1 組に固定する |

### 13.2 fixture の網羅範囲

- 型: 全列型（文字列・整数・浮動小数・BOOLEAN・日付時刻・INTERVAL・BIT・BYTEA・JSON/JSONB・UUID・NUMERIC・ENUM・配列・VECTOR）の列を持つ表。値は特殊文字（タブ・改行・CR・バックスラッシュ・引用符・COPY の NULL 表記そのもの・制御文字・多バイト文字）・全列 NULL・境界値を含む
- 制約: PRIMARY KEY（単一・複合）、UNIQUE（単一・複合・名前付き）、CHECK、NOT NULL、DEFAULT（リテラル・関数呼び出し・`nextval`）、COLLATE
- 外部キー: 列制約・表制約・`ALTER TABLE ... ADD CONSTRAINT`、複合、自己参照、SCHEMA 配下の表どうし、`ON DELETE`／`ON UPDATE` の各動作、`MATCH FULL`、`DEFERRABLE INITIALLY DEFERRED`
- 索引: 通常・部分・式・複合 UNIQUE・HNSW・GIN、SCHEMA 配下の索引
- VIEW: 表を読むもの、VIEW を読む VIEW、列名指定つき、SCHEMA 配下
- 採番: SEQUENCE（開始値・増分つき）、SERIAL、`GENERATED BY DEFAULT AS IDENTITY`（開始値・増分つき）
- マテリアライズド VIEW: 列別名つき、VIEW を読むもの、マテリアライズド VIEW を読むもの、実体化前（`WITH NO DATA`）のまま残るもの、UNIQUE・通常の索引つき。SCHEMA 配下の SEQUENCE（開始値・増分・RESTART つき）と、それを既定値にする列・SERIAL を持つ SCHEMA 配下の表（Issue #3097）
- その他: ENUM、SCHEMA、SQL／PL/pgSQL 関数、トリガ、ポリシー（PERMISSIVE・RESTRICTIVE）、行セキュリティ（ENABLE・FORCE）、ロール（SCRAM 検証子）

### 13.3 fixture に含めない（書き出せない）要素と、それを固定する試験

| 要素 | 現状 | 固定する試験 |
| ---- | ---- | ------------ |
| 参照先の列名が `id` の外部キー | 親が採番方式なら通常の列参照として往復する。疑似列を持つ親への参照は `Unsupported`（`ddl_export/tests.rs` の単体試験）。データ入りの往復は #3182 で固定した | `foreign_key_to_a_column_named_id_round_trips_through_the_dump` |
| 従来方式（暗黙 id）の表が持つ外部キー | 暗黙 id の表そのものが `Unsupported`（外部キーだけを落として戻すことはしない） | `dump_fails_closed_when_a_legacy_table_carries_a_foreign_key` |
| `GENERATED ALWAYS` の IDENTITY | INSERT 形式では `Unsupported`、COPY 形式では往復する（§11.6） | `logical_dump_data.rs` の `identity_columns_round_trip_through_copy_and_fail_closed_for_insert`。fixture の IDENTITY は `BY DEFAULT` |
| 暗黙 id の表 | `Unsupported`（§4） | `logical_dump_schema.rs` の既存試験（`table_with_implicit_id_row_identity_fails_the_whole_dump`） |

### 13.4 試験で見つかった不具合

- 外部キー（一意キー索引）を持つ表に行があると、逆引き索引の物理表（`key_index_rev/<表>/<名前>`）が「未分類の表」として扱われ、`export_schema_ddl`・`export_logical_dump` が全体を失敗させていた。分類の接頭辞に `key_index_rev/` を加えて直した（分類の単体試験にも追加）。

## 14. ロールと権限の書き出し（Issue #3096。RECOVER-16・SQL-39・SQL-40・RLS-12 のポインタ）

### 14.1 判断: 復元指示（`RESTORE ...`）で状態を直接戻す

- 戻す対象: ロールのメンバーシップ（付与者・所有者相当を根拠とした付与かの別を含む）・所有者・ACL（表・列・SCHEMA・SEQUENCE・関数。付与者と GRANT OPTION を含む）・関数 ACL の実体化印・既定権限（`IN SCHEMA` の有無・関数の実体化印を含む）・ロールの初期権限（`--users` 由来の全権限・DDL）・旧形式ハッシュ・ブートストラップ済みマーカー
- **採らなかった案 1: `GRANT` 文＋ロールを束縛した復元セッション**。付与者を元のロールとして記録するには、付与者ごとに別のロールとしてセッションを束縛し直す必要がある。所有者の再現も `ALTER ... OWNER TO` が表・VIEW・SCHEMA にしか無く、関数・既定権限を表せない。メンバーシップは付与の根拠（所有者相当・ADMIN）ごとに別の経路が要り、依存順の並べ替えと「付与者なし」の行の扱いが別に必要になる
- **採らなかった案 2: SQL の `GRANTED BY` を解禁する**。稼働中のサーバーで運用者が任意の付与者を名乗れるようになる（なりすましの経路が増え、`0A000` の既存契約も変わる）
- **採った案**: 状態を 1 件 1 文の指示（SQL ではない）として `PostData` の最後に書き出し、復元は engine の復元用入口（`EngineCore::apply_restore_directive`）が保存層の検証つき書き込み関数で 1 件ずつ単一 txn・1 回の commit で戻す。付与者・所有者・実体化印・メンバーシップの版をそのまま再現でき、「付与者なし」の古い行も戻せる
- 復元を実行する主体: 復元 CLI（`dump-restore`）だけ。空の一時 DB 上で engine を直接呼ぶ。SQL・NoSQL・認証済みセッションからは到達できず、`GRANTED BY` の `0A000` は変わらない。付与者の表し方: 指示に付与者のロール名を明記する（復元側が自テナントのロール表で ID へ解決する）
- SQL ではない指示なので、ダンプファイルを `psql` 等へ流すと `RESTORE` 行は構文エラーになる。第 12.3 節の「SQL スクリプトとしても読める」は、この種別の枠を除く。`psql` は既定ではエラーの後も次の文を実行するので、最初のエラーで止めるには `-v ON_ERROR_STOP=1` を付ける

### 14.2 指示の文法（`catalog/ddl_export/restore_directive.rs` が唯一の定義）

| 種別（枠の語） | 先頭 | 内容 |
| -------------- | ---- | ---- |
| `role-bootstrap` | `RESTORE ROLE`／`RESTORE BOOTSTRAP MARKER` | 旧形式ハッシュ・初期権限・マーカー |
| `role-membership` | `RESTORE MEMBERSHIP` | 付与されたロール・メンバー・付与者（なし可）・根拠の別・ADMIN／INHERIT／SET |
| `owner` | `RESTORE OWNER` | 表・VIEW・マテリアライズド VIEW・SCHEMA・関数の所有者（SEQUENCE は所有者を持てない） |
| `privilege` | `RESTORE ACL` | ACL の 1 行、または関数 ACL の実体化印（`RESTORE ACL INIT FUNCTION`） |
| `default-privilege` | `RESTORE DEFAULT ACL` | 既定権限の 1 行、または関数の実体化印 |

- 識別子は引用符つき（`""` の二重化）、関数は署名（`名前(型, ...)`。書き出しと復元が同じ関数で描画して照合する。内部 ID は復元先で変わるため使わない）、権限は語（網羅表の単体試験で全ビットを固定）。解析は完全一致の厳格な文法で、余分な語・未知の語・重複・NUL・閉じていない引用を拒否する
- 出力順は描画した文字列の昇順（内部 ID に依存しない）。種別の順は `role-bootstrap` → `role-membership` → `owner` → `privilege` → `default-privilege`。`PostData` の最後に置くので、復元中に作るオブジェクトへ既定権限が効かない
- 書き出しは `catalog/ddl_export/privilege.rs`、適用は `restore_apply.rs`

### 14.3 復元側の検査

- wire-server は 5 種別を後段（`Post`）の枠としてだけ受け付け、データの前には置けない。`scope: shared` のダンプに現れたら終了コード 4 で拒否する。種別ごとの許可表（先頭の語句）に合わない本文も 4
- 名前の解決（ロール・SCHEMA・relation・関数・SEQUENCE）はヘッダのテナントの中だけ。不在は他テナントにだけ在る場合を含め区別なく `42704`（終了コード 1）。文法違反は `42601`、保存形式の契約に反する値・旧形式ハッシュの上書きは `22023`。いずれも何も公開しない
- エラー文言は固定で、名前・パスワードハッシュ・テナントを含まない。指示の型の `Debug` は伏せる

### 14.4 テナント境界（AC2）と fail-closed

- 読む表はすべて先頭が `tenant_id` のキー範囲（所有者表だけは全件走査してテナントで絞る）。ロール ID → 名前の写像は自テナントのロール表だけから作り、写像に無い ID（他テナントのロールを指す破損を含む）は固定文言の `Unsupported` で全体を失敗させる。SCHEMA・SEQUENCE・関数の ID も自テナントの一覧に無ければ同様
- `--shared-only` は権限系を何も出さない
- SCHEMA 配下の SEQUENCE への権限は `Unsupported`（SEQUENCE 自体を戻せない §4 と同じ理由）
- マーカーは自テナントのキーだけを読み、DB 単位の番兵（移行済みの印）は書き出さない（復元先は新規 DB）。ログイン名の対応表は `CREATE ROLE ... LOGIN` が同じ txn で登録し直すため書き出さない

### 14.5 残るリスクと残課題

- 指示は初期権限（全権限）やメンバーシップを与えうるため、§12.5 の「信頼できる出典のダンプだけを復元する」に含まれる。影響は運用者が選んだ新規 DB に閉じる。復元側は ACL の列名の存在までは確かめない（書き出した出典のダンプが前提）
- 全テナントのダンプ（§12.7）、既存（空でない）DB への権限の流し込みは対象外。マテリアライズド VIEW の所有者・ACL は往復する（§15.6）

### 14.6 試験

- engine（`tests/table_rls/logical_dump_schema.rs`）: ロール・権限の往復（再ダンプのバイト一致、旧形式ハッシュ・初期権限・マーカーの復元）、他テナントの混入なし、不在の名前・文法違反・上書きの拒否と固定文言。単体試験は `restore_directive.rs`（描画と解析の往復・拒否・伏せ字・権限語の網羅）
- wire-server（`tests/wire_cli/dump_users_cli.rs`）: `--users` で起動したサーバーが作った DB の `dump` → `dump-restore` → 再ダンプの一致と、復元先を同じ users ファイルで起動した認証・権限の観測の一致、出力が 0600 でハッシュが標準出力・標準エラーに出ないこと、指示の改ざん（許可外・段階違い・shared・存在しない名前）の拒否

## 15. マテリアライズド VIEW と SCHEMA 配下の SEQUENCE（Issue #3097）

- 対応: Issue #3097（親 #2159）。ビヘイビアのポインタ: RECOVER-16（`docs/spec/04-behavior/recovery.md`）。#2160 が `Unsupported` にしていた 2 種を、ダンプ→復元で往復できるようにした

### 15.1 マテリアライズド VIEW は実体を運ばず、復元後に再計算する

- 実体（文脈ごとの行）の書き込み経路は SQL 表層に無く、第 2 の書き込み経路は作らない（§12.5）。`pg_dump` と同じく定義だけを出し、復元後に再計算する
- `PreData` に `CREATE MATERIALIZED VIEW "<名前>" [("<別名>", ...)] AS <本文> WITH NO DATA`（種別 `MaterializedView`）を出す。VIEW と 1 つの依存グラフで並べ（VIEW が読む relation・マテリアライズド VIEW が読む表・VIEW・マテリアライズド VIEW を先に出す。準備できたものは描画名順。循環は `Unsupported`）、共有分を出す範囲でだけ出す
- マテリアライズド VIEW 上の索引（スカラーのみ。HNSW・GIN は SQL 表層が拒否する）は、表の索引と同じく `PostData` の `Index` として出す
- **再計算（`REFRESH MATERIALIZED VIEW "<名前>"`。種別 `MaterializedViewRefresh`）は論理ダンプ（`export_logical_dump`）の末尾（`PostData` の後）だけに出す**。スキーマだけの書き出し（`export_schema_ddl`・`--schema-only`）は出さない。表が空のまま再計算すると「空で実体化済み」になり、元の「未実体化（`55000`）」より緩くなるため（fail-open を避ける。`pg_dump --schema-only` もマテリアライズド VIEW を未実体化のまま残す）
- **再計算を出す条件は、選択したテナント自身の実体があること**。定義の `populated` は共有の 1 フラグで、どのテナントの `REFRESH` でも変わるため判定に使わない。他テナントの操作が自テナントのダンプ内容を変えないためで、`setval` が自テナントの状態行があるときだけ出るのと同じ扱いである。判定は自テナントの文脈キー（可視性集合の 4 通り）への点 `get` だけで行い、他テナントの実体のキーにも行にも触れない。`--shared-only`（テナント無し）では出さない
  - `REFRESH` は全文脈の旧実体を消して実行者の文脈だけを再評価する。このため、別のテナントが `REFRESH` すると自テナントの実体は無くなり、自テナントのダンプからは再計算が消える（ダンプは自テナントの現在の状態を表す）。逆に、自テナントが実体を持たないうちは、他テナントが実体化してもダンプは変わらない
- 実体の行（`matview_entities`・`matview_generation_entities`・`matview_rows/*`・`matview_unique_validity`）は読まない（Issue #3937 で、メタの表と行表のキーへ世代を組み込んだ）。他の文脈の値がダンプへ漏れる経路は無い

### 15.2 SCHEMA 配下の SEQUENCE

- SCHEMA 修飾名の SEQUENCE は SQL 表層が受理済み（#1717。`CREATE SEQUENCE s.q`・`ALTER SEQUENCE s.q RESTART`・`nextval('s.q')`・`setval('s.q', ..)`）。単独の SEQUENCE は `CREATE SEQUENCE <schema>.<name> ...`（引用符なしの修飾名）と、RESTART 値が START と異なるときの `ALTER SEQUENCE`、現在値は `SELECT setval('<schema>.<name>', n, TRUE|FALSE)`、既定値は `DEFAULT nextval('<schema>.<name>')` で出す。SCHEMA 配下の表の SERIAL・IDENTITY の現在値も同じ経路で戻る
- 出力順は `(SCHEMA 名, 名前)`（§8）。単独 SEQUENCE と `setval` も内部キーの順ではなく描画名で並べる
- 他テナントの SCHEMA 配下の SEQUENCE は従来どおり黙って対象外にし、現在値の状態行はテナント指定で引くので他テナントの値は読まない

### 15.3 復元側（wire-server）

- 種別語 `materialized-view`（`Pre`。本文の末尾が `WITH NO DATA`（直前に空白）のものだけ受理し、`Pre` の段で本文を評価させない）と `materialized-view-refresh`（`Post`。厳密形だけ受理し、`CONCURRENTLY`・`WITH [NO] DATA`・複数名・後続の語は拒否）を足した。`materialized-view-refresh` の枠は `parts: all` のヘッダ以外では拒否する（終了コード 4）
- `setval` の名前は、素の識別子または `schema.name`（`.` は 1 個まで・両側は空でなく、各部は英数字と `_` だけ）を受理する

### 15.4 既知の制約

- 復元時の再計算は、復元セッションの文脈（CLI は認証済みセッションと同じ可視性集合）の実体だけを作る。元の DB で別の可視性集合の文脈にあった実体は、運用者が `REFRESH` するまで未実体化のまま
- 復元時の再計算は、復元専用の入口（`EngineCore::restore_refresh_materialized_view`）で、復元済みの所有者として評価する（Issue #4665。所有者の `SELECT` の検査だけを省き、行ポリシーは所有者として適用する。詳細は [role-privilege-model.md](role-privilege-model.md)「matview の REFRESH」）。所有者の記録が無いものは、従来どおりロール無しで評価し、評価のロールが決まらないものは中身なしで戻す（§15.7）
- 最後の `REFRESH` 以降に基表が変わった実体は、そのまま運ばない。復元時点のデータで再計算される（`pg_dump` と同じ）
- 再計算は全文脈の実体を作り直すので、同じ DB へ複数テナントを順に復元する用途には向かない（現行の CLI は単一テナントの新規 DB だけなので影響しない。全テナントのダンプ・復元の設計 §12.7 と合わせて扱う）
- `SELECT *` の本文で、作成後に基表へ列を足したマテリアライズド VIEW は、復元すると列構成が変わりうる（元の DB では `REFRESH` が `0A000` になる状態）。この不一致は検出して拒否する: `EngineCore` の書き出し入口（CLI が通る経路）は、保存済みの列と本文から再導出した列が一致しなければ固定文言の `Unsupported` で全体を失敗させる。`Storage` の公開入口は再導出の手段を持たないため、範囲内にマテリアライズド VIEW があれば（列の一致を確かめられないので）拒否する
- 出力順: `WITH NO DATA` は本文を解析して列型を保存するため、マテリアライズド VIEW とそれを（推移的に）読む VIEW は関数の後ろに出し、それ以外の VIEW は関数の前に置く（現行の SQL 表層は VIEW 本文での関数呼び出しを受理しないが、受理された場合に復元が壊れないよう順序を固定する。試験: `materialized_views_are_dumped_after_functions`）

### 15.5 試験

- engine: `logical_dump_schema.rs`（`schema_scoped_sequences_round_trip_with_current_values`・`other_tenants_schema_scoped_sequences_do_not_affect_the_dump`・`materialized_views_round_trip_as_no_data_in_the_schema_dump`・`logical_dump_refreshes_only_materialized_views_with_the_tenants_own_entity`・`other_tenants_materialized_view_state_does_not_affect_the_dump`）、`logical_dump_roundtrip.rs`（fixture にマテリアライズド VIEW・SCHEMA 配下の SEQUENCE を追加。値・次の採番値・未実体化のままの `55000` が往復する）
- wire-server: `dump_cli.rs` の `restore_accepts_matview_frames_and_rejects_loose_shapes`、`dump_roundtrip_cli.rs` の改ざん試験（枠の入れ替え・重複・種別語）

### 15.6 所有者・権限の指示（Issue #4656）

- ロールを束縛した接続で作ったマテリアライズド VIEW には所有者の行が残り、ダンプに `RESTORE OWNER TABLE` が出る。復元側の relation の解決は表と VIEW だけを見ていたため、書き出しは成功するのに復元が `42704` で全体失敗していた
- 復元側の relation の解決は、`GRANT`・`ALTER ... OWNER TO` と同じ種別の判定（`catalog::privilege` の `relation_kind`。表・VIEW・マテリアライズド VIEW。索引・SEQUENCE・不在は `42704`）を使う。ダンプの形式は変えていないので、修正前に書き出したダンプもそのまま復元できる

| relation を対象にする状態 | マテリアライズド VIEW での扱い |
| ------------------------- | ------------------------------ |
| 所有者（`RESTORE OWNER TABLE`） | 出力し、往復する |
| 表の権限（`RESTORE ACL TABLE`。再付与・PUBLIC・既定権限由来を含む） | 出力し、往復する |
| 列の権限（`RESTORE ACL COLUMN`） | 出力されない（`GRANT` が `0A000`）。指示が来ても `42704` で拒否する |
| コメント | `COMMENT` 文が無い（全 relation 共通） |
| 行セキュリティ・ポリシー・トリガ（指示ではなく SQL の枠） | 出力されない（作成が `42809`） |
| 外部キーの参照先（SQL の枠） | 出力されない（作成が `42809`） |
| 索引（SQL の枠） | 出力し、往復する（§15.1） |

- `REFRESH` できるロール（所有者・`MAINTAIN` の保持者・初期ロール）は、所有者と権限の往復により復元の前後で変わらない（Issue #4665。[role-privilege-model.md](role-privilege-model.md)「matview の REFRESH」）
- `TO <ロール>` のポリシーがある表を読むマテリアライズド VIEW は、所有者の記録があれば所有者として再計算して往復する。記録が無いものの扱いは §15.7
- マテリアライズド VIEW を読む VIEW は作れない（`CREATE VIEW` が `42P01`。[create-view.md](create-view.md)「Issue #1668 追記」の対象外）ため、往復の対象にならない。マテリアライズド VIEW を読むマテリアライズド VIEW と、VIEW を読むマテリアライズド VIEW は往復する
- 試験: `dump_users_cli.rs` の `matviews_created_by_bound_roles_round_trip_with_owners_and_privileges`、`logical_dump_schema.rs` の `restore_directives_accept_matviews_but_not_columns_or_foreign_names`

### 15.7 評価のロールが決まらないマテリアライズド VIEW（Issue #4666）

- 対象: ダンプするテナントに所有者の記録が無く（ロールに束縛しない運用者が作ったもの、ほかのテナントが作った共有のもの）、本文が直接または VIEW 経由で、`TO <ロール>` のポリシーがある表を読むもの。どのロールに見える行を入れるべきかが、ダンプからは分からない
- 動作: 復元全体は止めず、そのマテリアライズド VIEW を定義・索引・権限だけ戻し、中身なし（`WITH NO DATA` と同じ。読むと `55000`）で残す。それを読むマテリアライズド VIEW も評価できないので、同じく中身なしにする。元の DB で、中身の無いマテリアライズド VIEW を読むものだけが実体を持つ状態は、`dump` が終了コード 1 で拒否するので、ダンプには現れない
- 推測した主体（全行・復元の実行者・実在するロールの 1 つ）では評価しない。行の漏えいになるため
- 知らせ方: 標準エラーに 1 件 1 行の `WARNING`（名前と、下の「直し方」の要約）、標準出力の要約に件数、終了コード 6。名前は、復元側が英数字と `_` に絞った `REFRESH` の対象だけを出す
- 直し方:
  1. DDL 権限のあるロールで `ALTER MATERIALIZED VIEW <名前> OWNER TO <ロール>` を実行する。所有者は、そのロールに見える行を中身にしてよいものを選ぶ
  2. 所有者にしたロールに、本文が読む表・VIEW の `SELECT` を付与する。足りないと、`OWNER TO` は成功しても `REFRESH` が `42501` になる
  3. `REFRESH MATERIALIZED VIEW <名前>` を実行する。所有者を記録した後は DDL 権限だけでは足りず、所有者・`MAINTAIN` の保持者・初期ロールのどれかで実行する（[role-privilege-model.md](role-privilege-model.md)「matview の REFRESH」）。SCHEMA 配下のマテリアライズド VIEW を DDL 権限の無い所有者本人が実行するなら、名前を解決するためにその SCHEMA の `USAGE` も要る。ほかの実行者のときは、所有者の `USAGE` は検査しない（保存済みの本文の参照。同文書の K11 と同じ）
  4. それを読むマテリアライズド VIEW を、読まれる側から順に `REFRESH` する
- 直さずに取り直したダンプでは、中身なしのものは `WITH NO DATA` で作ったものと区別されない。次の復元は終了コード 0 になり、警告は出ない（中身なしのまま戻る）
- 終了コードを 0 にしない理由: 自動化が警告を見落とすと、読み取りが `55000` になって初めて気づく。公開は済んでいるが運用者の確認が要る場合に 0 以外を返すのは、終了コード 3 と同じ流儀である。3 とは直し方が違うので値を分けた。3 と重なったときは 3 を返し、警告は出す
- 復元全体を失敗させ続けない理由: 1 つのマテリアライズド VIEW のために、バックアップとしてのダンプが使えなくなる。書き出しの時点で拒否する案は、すでに書き出したダンプを救えないので採らない
- すでに中身があるマテリアライズド VIEW で同じ状態になったとき（再計算の枠がポリシーより前にもある改ざんなど）は、「中身なし」と報告できないので、従来どおり `0A000` で全体を失敗させる
- ダンプの形式には依らない（この Issue では変えていない）。見出しが `v2`（修正前に書き出したもの）でも `v3` でも、所有者の記録があるものは中身ごと、無いものは上の扱いで復元できる
- 試験: `dump_users_cli.rs` の `ownerless_matviews_over_role_policies_are_restored_without_data`・`dumps_written_before_the_owner_evaluation_are_restored`、engine の `restore_leaves_matviews_without_a_known_role_unpopulated`

### 15.8 本文の印と引用（Issue #4620）

- 保存した本文の先頭には、真偽の定数を列と区別する内部の印（コメント）が付くことがある。復元側はコメントを含む文を拒否するので、マテリアライズド VIEW のダンプには印を書かない。印を外した文を作り直しても同じ意味になると確かめられなければ、ダンプ全体を `Unsupported` で失敗させる
- この確認は、語へ引用を付けた後の文面で行う。保存した本文では列名の `user`・`current_user`・`session_user`・`current_role`・`current_catalog` に引用が付いておらず、そのまま `CREATE` すると列ではなくセッションの値になる。ダンプは語へ引用を付けて書くので、引用を付ける前の文面で確かめると必ず食い違う
- 以前の版は、日時の語（`current_date` など）の列名も引用を付けずに保存した。裸のままで同じ意味になる位置なら裸で書き、ならなければ引用して書く。裸で書いたダンプを復元した DB は引用を付けて保存するので、取り直したダンプとは引用符だけ文面が違うことがある（行は同じ）
- 試験: `dump_cli.rs` の `dump_round_trip_restores_matviews_with_boolean_literals`・`dump_round_trip_restores_matviews_with_session_value_names`、`ddl_export/tests.rs` の `marked_matview_bodies_quote_names_that_would_become_values`

## 16. 式を持つ定義の計算の版（Issue #4647）

- 対応: Issue #4647。計算の版そのものは [stored-definition-arithmetic.md](stored-definition-arithmetic.md)。ポインタ: RECOVER-16・TABLE-16・INDEX-10・INDEX-11・RLS-13

保存される定義の式は、定義ごとの版（倍精度か型付き）で計算する。`CREATE` 文だけを流し直すと版が失われるので、`v3` のダンプは定義 1 件ごとに版を運ぶ。

### 16.1 対象

式を持つ定義は次の 3 種。書き手と復元側は同じ基準で数える。

| 定義 | 数え方 |
| --- | --- |
| `CHECK` | すべて。書き手は必ず名前を付ける |
| 索引 | 式の要素か述語（`WHERE`）を持つもの。索引 1 本で 1 件 |
| ポリシー | `USING` か `WITH CHECK` を持つもの。両方あっても 1 件で、版は必ず同じ |

- 列だけの索引・`UNIQUE`・生成列・`DEFAULT`・ビューは版を持たない。
- 関数には指示を付けない。版が効く宣言的な関数は、これまでどおり書き出しのエラー（`Unsupported`）になる。

### 16.2 倍精度の定義

対象の文の直前に、定義 1 件につき 1 つの枠を置く。種別語は `arithmetic`（`DdlObjectKind::Arithmetic`）で、段階（`PreData`・`PostData`）は対象の文と同じ。

```text
-- @stmt arithmetic 59
RESTORE ARITHMETIC FLOAT FOR CHECK "ck_a" ON TABLE "s"."ck";
-- @stmt table <バイト数>
CREATE TABLE s.ck (... CONSTRAINT "ck_a" CHECK (a / 2 = 1));
```

- 索引は `FOR INDEX "<名前>"`、ポリシーは `FOR POLICY "<名前>" ON TABLE <表>`。SCHEMA 配下の表は `"<SCHEMA>"."<表>"`。
- 版の語は `FLOAT` だけ。ほかの語（`TYPED` を含む）は文法違反として拒否する。
- 1 つの文に付けられる指示は 32 件（1 つの表の `CHECK` の上限と同じ）、1 件は 1,024 バイトまで。

### 16.3 型付きの定義の印

型付きの計算は PostgreSQL 17 と同じ意味で、新しく作る定義の既定でもある。そのため `RESTORE` を付けない。式を持つ定義がすべて型付きのダンプは、`psql` へ流しても意味が変わらない。代わりに、対象の枠の直前へコメント行を定義 1 件につき 1 行置く。

```text
-- @stmt arithmetic <バイト数>
RESTORE ARITHMETIC FLOAT FOR CHECK "ck_old" ON TABLE "t";
-- @typed CHECK "ck_new" ON TABLE "t"
-- @stmt table <バイト数>
CREATE TABLE "t" (... 2 つの CHECK ...);
```

- 行は `-- @typed` で始まり、対象の書き方は `RESTORE ARITHMETIC FLOAT FOR` の後ろと同じ。1 行は 1,024 バイトまでで、長さ付きの枠ではない。
- 1 つの表に両方の `CHECK` があれば、指示の枠・印の行の順に並べる。印の後ろの指示は拒否する。
- 照合の規則は指示と同じ（§16.4）。文が作る式つきの定義の全部が、指示か印の**どちらかちょうど 1 つ**で覆われていなければ拒否する。印はコメントの形をしているが、読み飛ばさない。印も指示も無い定義を既定の計算で作ると、印の行を消しただけのファイルが黙って通るため。
- 1 つの文に付けられる指示と印は、合わせて 32 件まで。
- 印だけに対応した前の版（`v3` を読めるが型付きの定義を作れない版）は、印のあるファイルを終了コード 4（`dump file contains a definition that this version cannot restore`）で拒否する。

### 16.4 復元

- 表・索引・ポリシーの枠は、必ず `EngineCore::restore_definition` を通す。受け付けるのは `CREATE TABLE`・`CREATE INDEX`・`CREATE POLICY` の 1 文だけ（`CREATE TABLE ... AS` は拒否）。
- 指示と印は次の対象の文まで溜め、文が作る式つきの定義の集合と過不足なく一致したときだけ実行する。名前・種類・表の不一致、欠け、余り、重複、名前の無い `CHECK`、対象の文が続かない指示・印は、終了コード 4 で拒否する。照合は実行より前なので、その文は何も書かない。復元全体も何も公開しない。
- 式を持つ定義を作らないはずの枠は、実行するのと同じ解析済みの文の形で受理を決める（`EngineCore::restore_statement`）。文の綴りだけを見ると、コメントを挟んだ `ADD CONSTRAINT ... CHECK` や要素つきの `CREATE SCHEMA` が、指示も印も無しに式つきの定義を作れてしまう。どれも終了コード 4 で拒否し、何も公開しない。
  - `schema`: `CREATE SCHEMA <名前>` だけ。スキーマ要素・`IF NOT EXISTS`・`AUTHORIZATION` は不可。
  - `foreign-key`: `ALTER TABLE` による外部キーの追加 1 つだけ。
  - `row-security`: `ALTER TABLE` の `ENABLE`・`FORCE ROW LEVEL SECURITY` だけ。
- 版は解析済みの文に付ける。セッション・DB には印を残さない。
- `v2` のファイルの定義は、すべて倍精度で作る（`v2` の頃の定義はすべて倍精度だった）。`v2` のファイルの中の `arithmetic` の枠と印は、未知の枠として拒否する。
- `scope: shared` のファイルにも `CHECK`・索引の指示と印が現れる。ロール・権限の指示（§14）と違い、共有の定義の一部のため。

### 16.5 通常の接続から使えないこと

`RESTORE ARITHMETIC` は SQL の文法に無いので、簡易クエリ・拡張クエリ・`COPY`・関数の本体・`DO` のどれからも `42601` になる。ロール・権限の指示の入口（`apply_restore_directive`）も受け付けない。`restore_definition` を呼ぶのは `dump-restore` だけで、版を渡す引数は SQL の表層に無い。

### 16.6 テナント境界

- ポリシーの指示と印は、書き出すテナントのポリシーにだけ付く。SCHEMA 配下の表・索引も同じ。
- 指示と印の SCHEMA 名は復元先のテナントの中だけで引く。引けない名前は、ほかの不一致と同じ結果になる。
- 拒否の文言は枠の通し番号だけを含み、定義の名前・テナント・余りか欠けかの別を含まない。

### 16.7 互換

- 以前の版のバイナリは `v3` のファイルを読めない。見出しが合わず、終了コード 4（`dump file header is invalid or unsupported`）で拒否し、何も公開しない（コミット `83f5b019c` のバイナリで確認）。見出しだけを `v2` に書き換えても、`arithmetic` の枠が未知の種別として拒否される（`dump file is malformed`）。
- `v2` のファイルは、これまでどおり復元できる。
- 倍精度の定義を持つダンプを `psql` へ流すと、指示の行が構文エラーになる。`--shared-only` のダンプも、これまで `RESTORE` を含まなかったが、倍精度の定義があれば同じになる。`psql` は既定ではエラーの後も続けて対象の `CREATE` を実行し、その定義は流し込んだ先の計算（整数の除算は整数）になる。最初のエラーで止めるには `-v ON_ERROR_STOP=1` を付ける。
- 列だけの索引と `CHECK` の無い表だけのダンプは、指示も印も含まない。

### 16.8 試験

- `crates/engine/src/core/restore_definition.rs`: 指示と印の版が定義の種類ごとにカタログへ保存されること、照合、受け付ける文の種類、式を作らない枠の受理。
- `crates/engine/src/catalog/ddl_export/restore_directive.rs`: 指示と印の描画と解析、拒否、件数と長さの上限。
- `crates/wire-server/src/dump_file.rs`: 見出しの版、版 2 の中の指示と印の拒否、印の行の書式と上限。
- `crates/wire-server/tests/wire_cli/dump_cli.rs`: 外部キー・行セキュリティ・スキーマの枠に隠した定義の拒否。
- `crates/wire-server/tests/wire_cli/dump_arithmetic_cli.rs`: 往復、両方の版が並ぶダンプ、`v2` の復元、範囲ごとのダンプ、改ざんの拒否、別テナントの定義が現れないこと、通常の接続からの拒否。
