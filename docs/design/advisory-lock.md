# アドバイザリロック（`pg_advisory_lock` ほか）

- ステータス: Accepted（Issue #4531。親 #3562 の前提 P7）
- 関連: [system-catalog-tenant-boundary.md](system-catalog-tenant-boundary.md)（§3.4 の P7）

## 背景

Prisma の migrate は初期化で `SELECT pg_advisory_lock(72707369)` を送る。PostgreSQL ではキーがデータベース全体で共有されるが、本 DB はテナントが同居するため、ロックの鍵を「認証済みテナントとキーの組」にして、テナント間の競合と観測を構造的に無くす。

## 決定

### D1 受理する形

- 投影が呼び出し 1 項目だけで、`WHERE`・`HAVING`・`LIMIT`・`OFFSET` と、出力項目に無い式キーを持たない `FROM` なし `SELECT`（専用形）だけを、最上位の実行入口が解釈する（`set_config` と同じ方式）。別名と `pg_catalog.` 修飾は可
- それ以外の位置は、束縛段が固定文言の `0A000` にする（FROM のある文・複数項目・式の内側・CTAS・再帰 CTE・`DO`・ルーチンの呼び出し）。関数呼び出しを文法として受けない位置（`NOT f()`・`EXPLAIN`・`COPY`・ビュー本文・`CHECK`・`DEFAULT`）は構文の段の `42601`。`LANGUAGE sql` の関数の定義は通るが、呼び出しが `0A000` になる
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

### 待ちを伴う形の実測

照合ドライバは待ちが起きる形を書けないため、同じイメージへ psql を複数つないで確かめた。

| SQL（別セッションが同じキーを保持） | PostgreSQL 17.11 |
| ---- | ---- |
| `select pg_try_advisory_lock(40)` | `f` |
| `set statement_timeout=300` の後の `select pg_advisory_lock(40)` | `57014` |
| `set lock_timeout=300` の後の `select pg_advisory_lock(40)` | `55P03` |
| 保持セッションを終了した後の `select pg_try_advisory_lock(40)` | `t` |
| 2 セッションがキー 51・52 を交差して取得 | 先に待ったセッションが `40P01` |

## 運用上の注意

- 無通信の接続は読み取りタイムアウト（既定 30 秒）で切れ、ロックも解放される。ロック専用の接続を長く保持する場合は `--read-timeout-secs` を調整する
- テナントをまたいでは直列化しない。共有の `public` への別テナントからのマイグレーションは守れない
- クライアントからの取り消し（CancelRequest）は未対応（[statement-interrupt.md](statement-interrupt.md)）。engine の取り消し理由で待ちを抜ける経路だけを持つ
