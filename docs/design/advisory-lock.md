# アドバイザリロック（`pg_advisory_lock` ほか）

- ステータス: Accepted（Issue #4531。親 #3562 の前提 P7）
- 関連: [system-catalog-tenant-boundary.md](system-catalog-tenant-boundary.md)（§3.4 の P7）

## 背景

Prisma の migrate は初期化で `SELECT pg_advisory_lock(72707369)` を送る。PostgreSQL ではキーがデータベース全体で共有されるが、本 DB はテナントが同居するため、ロックの鍵を「認証済みテナントとキーの組」にして、テナント間の競合と観測を構造的に無くす。

## 決定

### D1 受理する形

- 投影が呼び出し 1 項目だけで、`WHERE`・`HAVING`・`LIMIT`・`OFFSET` と、出力項目に無い式キーを持たない `FROM` なし `SELECT`（専用形）だけを、最上位の実行入口が解釈する（`set_config` と同じ方式）。別名と `pg_catalog.` 修飾は可
- それ以外の位置は、束縛段が固定文言の `0A000` にする（FROM のある文・複数項目・式の内側・CTAS・再帰 CTE・`DO`・ルーチンの呼び出し）。関数呼び出しを文法として受けない位置（`NOT f()`・`EXPLAIN`・`COPY`・ビュー本文・`CHECK`・`DEFAULT`）は構文の段の `42601`。`LANGUAGE sql` の関数の定義は通るが、呼び出しが `0A000` になる。索引式と生成列は PostgreSQL 17 と同じ `42P17`
- Parse・Bind・Describe はロックを取らない

### D2 関数・引数・結果

| 関数 | 引数 | 結果 |
| ---- | ---- | ---- |
| `pg_advisory_lock` | `bigint` 1 個／`integer` 2 個 | 空文字列の `text` |
| `pg_try_advisory_lock` | 同上 | `boolean` |
| `pg_advisory_unlock` | 同上 | `boolean`。未保持は `false` と `WARNING`（`01000`） |
| `pg_advisory_unlock_all` | なし | 空文字列の `text` |

- 1 引数と 2 引数の鍵は別の空間
- 引数は定数式だけ。2^53 を超える `bigint` も丸めない。文字列リテラルは引数の整数型の入力文法（`0x`・`0o`・`0b` と数字の間の `_` を含む。`text` から整数へのキャストと同じ）で読む（文法外は `22P02`、範囲外は `22003`）。`NULL` は `NULL` を返しロックに触れない
- 個数・型の不一致は `42883`
- `$n` は受理しない（`42601`）
- `*_shared`・`*_xact_*` の 7 名は提供せず `0A000`

### D3 ロック表

- エンジンごとのプロセス内の表で、永続化しない。テナントごとに表・`Condvar`・上限を分ける
- 排他・再入可能（取得回数だけ解放が要る）。待ち行列は FIFO で、解放時は先頭の待機者へ直接引き渡す

### D4 所有者と寿命

- 所有者はセッション。`ROLLBACK`・`ROLLBACK TO` では解放しない。切断・読み取りタイムアウト・セッションの drop で全解放する
- `DISCARD ALL` は全解放し、`RESET ALL`・`DEALLOCATE ALL` は解放しない
- トリガ関数の本体へは引き継がない

### D5 待ち

- 100 ms ごとに切断・取り消し・`statement_timeout` を確かめ、`57014` で抜ける。抜ける待機者は行列から外れ、同時に引き渡された場合は次へ渡す
- 待ち上限は 30 秒と Tx の残り時間の短い方で、超過は `55P03`。30 秒は wire の読み取りタイムアウトの既定と同じ固定値
- 単一 writer を保持している Tx は待たない（即 `55P03`）。持ったまま待つと全テナントの書き込みが止まるため。これにより writer 待ちとの循環も生じない

### D6 上限

- 1 セッション 16 キー、1 テナント 256 キー。超過は `54000`（`pg_try_advisory_lock` も同じ）。プロセス全体の枠は持たない
- 根拠: マイグレーションツールは 1 接続 1 キー。256 は同時接続数のハード上限と同じで、全接続が 1 キーずつ持てる
- 待機者は 1 接続 1 件なので接続数で有界

### D7 デッドロック

待ちに入る前に保持者と待ちの連なりをたどり、自分に戻る場合は待たずに `40P01` にする。循環を閉じた側が失敗する。

### D8 Tx・レプリカ

- ロックは非トランザクション的。READ ONLY・DDL 済みの Tx と読み取りレプリカでも受理する。失敗した Tx では `25P02`
- レプリカのロックはそのプロセス内だけで効き、primary とは競合しない（PostgreSQL のスタンバイと同じ）

#### ロックの後の読み取りの起点

占有を持たない暗黙 Tx（Issue #4675）は、文ごとに読み直す。ロックの取得の直後にも、登録を持たないまま開き直す。

明示 Tx の読み取りは `BEGIN` 時点のスナップショットを使う。そのままでは、ロックを待って取得した Tx が保持者の commit を読めず、「ロックを取ってから読んで更新する」使い方が直列化にならない（古い値を読むか `40001`）。そこで、`pg_advisory_lock`・`pg_try_advisory_lock` が取得に成功した直後に、次の条件をすべて満たす Tx はスナップショットと commit 記録の登録を開き直す（`SET TRANSACTION` で `READ WRITE` へ変える経路と同じ手順）。

- 分離レベルが `READ COMMITTED`・`READ UNCOMMITTED`・指定なし
- writer・読み取り集合・書き込み・一時表がいずれも無い

- `READ WRITE` の Tx が表を読んだ後（`DECLARE` を含む）は開き直さない。読み取り集合の衝突判定の起点を後ろへ動かすと、読んだ後の commit を見落とすため
- `READ ONLY` の Tx は読み取り集合を記録せず `40001` の判定も無いので、読んだ後でも開き直す（PostgreSQL の `READ COMMITTED` と同じく、後続の読み取りは新しい状態になる）
- `REPEATABLE READ`・`SERIALIZABLE` は開き直さない。PostgreSQL 17 はロックの文が待つ前にスナップショットを取るので、待っている間の commit はどちらでも読めず、読んだ行の更新は `40001` になる
- 取得しなかった場合（`pg_try_advisory_lock` が `false`・`NULL`・`unlock`）は開き直さない
- 開き直しても Tx の持続時間の起点は変えない。開き直しの失敗は復帰不可の `XX000`（ロックはセッション所有なので残る）

### D9 予約名

提供する 4 名と提供しない 7 名を予約する。同名の関数は作れず、保存済みの同名の関数は読み込まない（互換性変更）。

## PostgreSQL 17 との差

照合: `postgres:17.11`（`sha256:ff87138949ad9a46f32ff23bd6852b52ce024a13dffe9b4087be98292cdd3b4f`）。`scripts/pg17_compare/advisory_lock/*.scn`。戻り値・`NULL`・再取得の回数・`ROLLBACK` 後の保持・`DISCARD ALL`・`statement_timeout`・エラーの SQLSTATE（下表を除く）は一致した。

| 項目 | PostgreSQL 17 | 本実装 | 理由 |
| ---- | ------------- | ------ | ---- |
| `void` の列の型 OID | 2278 | 25（`text`） | 列型の追加が広い範囲に及び、クライアントは値を読まない |
| 実行時エラー（`statement_timeout` で抜けた待ち）の前の応答 | `RowDescription` の後に `ErrorResponse` | `ErrorResponse` だけ | 実行の失敗は行の記述を送る前に返す既存の契約 |
| `WARNING` の位置 | `RowDescription` の後 | 前 | 通知を文の応答の前に送る既存の契約 |
| 専用形以外の位置・`*_shared`・`*_xact_*` | 受理 | `0A000`／`42601` | 未対応（#3562） |
| `$n` の引数 | 受理 | `42601` | 未対応（#3562） |
| 待ち上限 | なし（`lock_timeout` 既定 0） | 30 秒で `55P03` | 接続枠の占有を有界にする |
| writer を保持する Tx の競合 | 待つ | 即 `55P03` | 単一 writer |
| 保持数の超過 | `53200`（共有メモリ） | `54000` | テナントごとの固定上限 |
| デッドロック | `deadlock_timeout` の後に検出 | 待ちに入る前に検出 | 待ちを残さない |
| `READ COMMITTED` で、表を読むか一時表を使った Tx がロックを取った後の読み取り | ロックの後の文は最新の commit を読む | `BEGIN` 時点のまま。読んだ表が書き換わっていれば、続く書き込みは `40001` | D8。衝突判定の起点を動かせない。ロックは Tx で表を読む前に取る |
| `REPEATABLE READ`・`SERIALIZABLE` で、`BEGIN` とロックの文の間の commit | 読める（最初の文がスナップショットを取る） | 読めない（`BEGIN` 時点） | ロックに限らない既存の差（[explicit-transaction.md](explicit-transaction.md) の 1a-2） |

### 待ちを伴う形の実測

照合ドライバは待ちが起きる形を書けないため、同じイメージへ psql を複数つないで確かめた。

| SQL（別セッションが同じキーを保持） | PostgreSQL 17.11 |
| ---- | ---- |
| `select pg_try_advisory_lock(40)` | `f` |
| `set statement_timeout=300` の後の `select pg_advisory_lock(40)` | `57014` |
| `set lock_timeout=300` の後の `select pg_advisory_lock(40)` | `55P03` |
| 保持セッションを終了した後の `select pg_try_advisory_lock(40)` | `t` |
| 2 セッションがキー 51・52 を交差して取得 | 先に待ったセッションが `40P01` |

明示 Tx の読み取りは、表 `t(id, v)`（1 行）へ、保持者が 1 行の更新と 1 行の挿入を autocommit で行ってから解放する手順で確かめた（`postgres:17.11`）。待つ側は `BEGIN` の後に `pg_advisory_lock(1)` → `SELECT count(*), sum(v) FROM t` → `UPDATE t SET v = v + 1 WHERE id = 1` を送った。

| 待つ側の分離レベル | ロックの前の文 | ロックの後の読み取り | 続く `UPDATE` |
| ---- | ---- | ---- | ---- |
| `READ COMMITTED` | なし・`SELECT`・`SET LOCAL` | 保持者の commit を読む | 成功 |
| `READ COMMITTED READ ONLY` | なし・`SELECT` | 保持者の commit を読む | `25006` |
| `REPEATABLE READ`・`SERIALIZABLE` | なし・`SELECT`・`SET LOCAL` | 読まない | `40001` |
| `REPEATABLE READ READ ONLY` | なし | 読まない | `25006` |

ロックが競合せず、`BEGIN` とロックの文の間に別セッションが commit した場合は、3 つの分離レベルのどれでもその行を読めた。ロックの後の `SET TRANSACTION ISOLATION LEVEL`・`READ WRITE` への変更は `25001` だった（本実装も同じ）。

## 運用上の注意

- 無通信の接続は読み取りタイムアウト（既定 30 秒）で切れ、ロックも解放される。ロック専用の接続を長く保持する場合は `--read-timeout-secs` を調整する
- テナントをまたいでは直列化しない。共有の `public` への別テナントからのマイグレーションは守れない
- クライアントからの取り消し（CancelRequest）は未対応（[statement-interrupt.md](statement-interrupt.md)）。engine の取り消し理由で待ちを抜ける経路だけを持つ
