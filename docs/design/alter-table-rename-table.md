# ALTER TABLE RENAME TO（表名変更・行ストアとカタログ名の付け替え）

Issue #1623（親 #1622、TABLE-38 のポインタ）。仕様本文は転記せず、実装上の判断だけを記録する。後続の #1624・#1625 は本ファイルに追記する。

## 範囲

| 項目 | 本 Issue | 担当 |
| ---- | -------- | ---- |
| 構文 `RENAME TO <new>`、カタログ・行ストア・世代の単一 txn での付け替え、原子性 | 実装 | #1623 |
| PK・UNIQUE・CHECK・FK（参照元・参照先）・索引宣言を持つ表の改名 | 実装（追随。「Issue #1624 追記」参照） | #1624 |
| 単純形ビューの定義、`operation_id` 台帳・`last_op`・分割実行ジョブの追随 | 実装（「Issue #1625 追記」参照。評価後射影形ビューが読む表の改名は `0A000` のまま） | #1625 |
| `ALTER TABLE IF EXISTS ... RENAME TO`、NoSQL（HTTP）表層の rename op | 未対応（現状維持） | 別 Issue |

## 設計判断

- **コピーしない**: 依存の redb には `WriteTransaction::rename_table` がある。マスターツリーのエントリを付け替えるだけの O(1) 操作で、行テーブル `user_rows/{table}` は物理キー `(tenant_id, id)` をバイト単位で保ったまま新しい名前へ移る。
- **テナント境界**: RLS 相当の境界は行ストアの物理キーと `PolicyContext` で決まり、テーブル名をキーに持つ RLS 設定表は存在しない。行テーブルを丸ごと改名すればテナント境界もそのまま移る（結合テストで他テナントから見えないことを固定）。
- **原子性**: カタログのエントリ・行ストア・世代の更新を `Storage::alter_table_rename` の単一 write txn で行い、`commit_boundary` で commit する。commit 前の失敗は txn ごと破棄され、クラッシュ後に見えるのは旧名か新名の一方だけ（SIGKILL 結合テストで確認）。
- **判定順序**: 構文段（識別子。カタログを見ない）→ 権限ゲート → 表の存在（`42P01`／`42809`）→ 改名先の衝突（表・ビュー・索引と同じ名前空間。同名を含む。`42P07`）→ 依存オブジェクトの暫定拒否（`0A000`）→ 付け替え。権限のない主体に存在オラクルを与えない。依存の判定はカタログ情報だけで行い、テナントの行や台帳の有無で成否を変えない。
- **マテビューの依存での `RENAME TO` と `SET SCHEMA` の違い（意図した差）**: マテビューが読む表の `RENAME TO` は、追随が入るまでの暫定拒否として `0A000`（自動コミットも共有 Tx も同じ。以前は `XX000` に落ちていたのを直した）。`SET SCHEMA` は `schema-tenant-namespace.md` の定義どおり、関数・マテビューの依存を `2BP01` で拒否する。前者は「いずれ受理に変える」拒否、後者は「依存が在るので移せない」という確定した拒否で、SQLSTATE を分けている。
- **孤児の fail-closed**: 改名先の名前に行テーブルが既に在る場合は統合も削除もせず拒否する。行テーブルは遅延作成のため、改名元に行テーブルが無い（一度も書かれていない）場合も、改名先に孤児の行テーブルがあれば同様に拒否し、無ければ成功扱い。
- **派生データの掃除**: `user_uniq/{table}`・`key_index` は旧名・新名の両方を同一 txn で削除する。遅延再構築される派生データなので安全で、残留が同名の再作成後に「構築済み」と誤認される fail-open を防ぐ。
- **世代**: 旧名・新名の両方の `table_generation` を進める。旧名のキャッシュを失効させ、新名で過去にキャッシュされたエントリとの衝突を避ける。
- **差し込み点**: 依存の暫定拒否は `catalog::refuse_rename_table_with_dependents_in_txn` に分離した。#1624・#1625 は項目ごとにここから外していく。主キー制約名は `<table>_pkey` から遅延導出されるため、PK を持つ表の改名は #1624 で制約名を維持する対応が要る。
- **エラー型**: 依存による拒否は crate 内部の `AlterCheckError::Sql` で返し、公開の `CatalogError` を増やさない。

## 破壊的変更

`ValidatedAlterTable::RenameTable`・`ValidatedAlterTableRenameTable`・`AlterTableAction::RenameTable` を追加した。これらを網羅 `match` するコードは追随が必要。

## 既知の制約

- `operation_id` 台帳・分割実行ジョブ表は表名キーのため、改名と同じ write txn で旧名・新名分を削除する（旧名の再作成で旧記録に当たる誤った冪等判定を防ぐ安全側の掃除）。台帳の削除は `last_op` も対象のため、改名後は直前の操作情報も失われ、改名前の `operation_id` の再送は新しい名前でも判定されない。（#1625 で解消。下記「Issue #1625 追記」参照）

## Issue #1624 追記（制約・FK・索引宣言の追随）

- **ゲート**: `refuse_rename_table_with_dependents_in_txn` はビュー依存（`0A000`、#1625 で解除予定）だけを見る。PK・UNIQUE・CHECK・FK・索引宣言の拒否は外した。
- **制約名は変えない**（PostgreSQL と同じ）。UNIQUE・FK・CHECK は実名をカタログに保持し、encode は実名と新しい表名から導出した名前が食い違えば名前を明示する版を自動で選ぶため、書き換え不要。PK は無名のとき `<table>_pkey` を遅延導出するので、`TableSchema::rename_table_references` が改名前の実効名を明示名へ固定し、`with_primary_key_name` を通す（往復改名で導出名に戻れば `None` へ正規化され、カタログ値のバイト列も元に戻る）。
- **FK**: 自己参照 FK の `parent_table` は自表の書き換えで付け替える。他表から参照される FK は `referencing_foreign_keys_in_txn` で子を列挙し、`parent_table` を付け替えて再 encode し、子の `table_generation` を進める（`id` 参照の FK を含む。参照アクション・制約名は不変）。自表のカタログを書く前に、`CATALOG_TABLE` のハンドルを持たない状態で列挙する。
- **索引宣言**: `rename_index_def_table_in_txn` が所有テーブル名だけを書き換え、1 件でも書けば索引カタログ世代を進める（HNSW 判定キャッシュの失効）。索引名・種別・列・照合は不変。
- **CHECK**: 述語テキストは列参照のみで表名修飾を含まないため書き換えない。
- **原子性**: すべて既存の単一 write txn 内。失敗すれば子・索引宣言・各世代とも変わらない（単体テストで固定）。
- **既知の制約**: 制約名の名前空間は表単位のため、改名後に旧名で表を作り直しても導出名の重複で衝突しない（PostgreSQL は索引名がスキーマ単位で衝突する）。この差は許容する。

## Issue #1625 追記（ビュー定義・台帳・ジョブ記録の追随）

- **ビュー**: `catalog::rewrite_views_for_renamed_table_in_txn` が、改名元を直接読む単純形ビューの `base_relation` と保存本文の `FROM` を新名へ付け替える。本文は AST（`parse_view_body`）で書き換えて `render_stored_simple_view_body` で再描画し、`validate_view_body_matches_base_relation` で往復検証する（文字列置換はしない）。ビュー名は不変で、ビューを読むビューは親ビューの名前を参照するため触れない。`refuse_rename_table_with_dependents_in_txn` は削除した。
- **fail-closed**: 評価後射影形（集計・JOIN・CTE・`ORDER BY`・`LIMIT`・集合演算・式）が改名元を読む場合と、再検証できない本文は `0A000`。追随後の本文が上限を超えれば `54000`。計画を確定してから書くため、拒否時はビュー・カタログ・台帳とも変わらない。評価後射影形の追随は対象外（列改名の #1621 と同じ線）。
- **台帳の移送**: `recovery::ledger::rename_table_in_txn`（`op_ledger`・`last_op`）と `recovery::partitioned_job::rename_table_in_txn`（ジョブ記録・active 索引）が、同一 txn で旧名のキーを新名へ移す。値は無加工でコピーし、有界バッチ（1024 件）で前方一方向に走査する。新名側の孤児は移送前に掃除し、移送先にキーが残っていれば `Codec` エラーで拒否する。テナント部分は変えない。
- **再送の判定**: 表名を内容ハッシュに含まない操作（INSERT・UPSERT・id 指定の UPDATE/DELETE・単表の TRUNCATE）は、新名での同内容の再送が重複（`23505`）、内容違いが `22023`。表名を含む操作（述語つき UPDATE/DELETE・分割実行・複数表の TRUNCATE）は新名での再送がハッシュ不一致で `22023`（fail-closed。二重適用は起きない）。旧名への文は `42P01`。`EngineCore::last_operation_id` は新名で改名前の最後の `operation_id` を返し、旧名では `NotFound`。
- **中断ジョブ**: 移送後は新名で `SHOW／CANCEL PARTITIONED DML` が働く。再開はハッシュ不一致で `22023`。
- **既知の制約**: 表名を含むハッシュの改名後の同一文再送を `23505` にすることは対象外（旧名を legacy ハッシュとして受理する案）。宣言的 UDF はセッション保持で永続化しないため追随対象なし。

## Issue #2193 追記（rowid 関連状態の移送）

`Storage::alter_table_rename` は、台帳・分割実行ジョブの移送と並べて `catalog::rowid_alloc::rename_table_in_txn` を
同一 txn で呼ぶ（ポインタ: TABLE-23）。契約の詳細は spec を正とし、本書には記載しない。

## 明示トランザクション内（Issue #3552）

`ALTER TABLE ... RENAME TO` は明示・暗黙 Tx で受理する。本体は自動コミットと同じ `alter_table_rename_in_txn` で、ROLLBACK で改名は残らない。改名後の同じ Tx の後続の読み取り・DML などの非 DDL 文は `0A000` で拒否する（受け皿 #3533）。トランザクション制御・`SET TRANSACTION`・セッション変数の `SET`／`SHOW`・表・索引などの DDL は許可する。

## Issue #3638 追記

- マテビューが読む表の `RENAME TO` の拒否は、自動コミットも共有 Tx も `0A000`（固定文言）。理由は上の「`RENAME TO` と `SET SCHEMA` の違い」のとおり、定義の追随が入るまでの暫定拒否であり、確定した依存拒否の `2BP01`（`SET SCHEMA`）と分けている。`XX000` への落ち込みは `map_alter_shared_user_errors` を導入した #3597 で解消済みで、本 Issue では次を足した。
  - 拒否の文言に依存オブジェクトの名前を含めないことのテスト固定（`sql3552_txn_matview_interplay` と `ddl.rs` の写像の単体テスト）。
  - `DependentViewsExist` の経路の棚卸し。`ALTER TABLE` 系の写像（`map_drop_alter_column_error`・`map_alter_constraint_error`・`map_rename_column_error`）は先頭で共通部を通り `0A000`。`DROP`・`CREATE VIEW` 系は専用の写像で `2BP01` 系。`table_lookup_error`・`CREATE TABLE`・`ADD COLUMN` の `Internal` 腕は、発生元が `DependentViewsExist` を返さないため到達しない。
- 対象外: マテビュー定義を改名へ追随させること（受け皿の open Issue は未確定）。
