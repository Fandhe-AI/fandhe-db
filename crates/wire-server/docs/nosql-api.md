# NoSQL API

`wire-server --surface nosql` が公開する 3 エンドポイント（`POST /v1/session`・
`POST /v1/session/close`・`POST /v1/query`）と、`POST /v1/query` の `op` 14 値
（`search`／`scan`／`aggregate`／`insert`／`upsert`／`update`／`delete`／`create_table`／
`alter_table`／`drop_table`／`create_index`／`drop_index`／`show_partitioned_dml`／`cancel_partitioned_dml`）の JSON
スキーマを利用者向けに整理する。
`update`／`delete` は `where`（単一行・PRIMARY KEY 列〔複合可〕または従来方式の表の `id`）・`filter`（述語形）の
いずれも束縛・実行結線済み（後述の各節参照）で、期待値の条件 `if` を付けられる。`create_table`／`alter_table`／
`drop_table`（DDL 3 op）は
`--ddl-allowed-users` に列挙したユーザーのみ実行できる（後述の各節参照）。

**この文書の情報源はコードとテストのみ**であり、`docs/spec`（private submodule）
の本文は転記しない。参照が必要な箇所は TASK-nn・ビヘイビア ID のポインタ表記に
限る（詳細は同 ID を持つ spec 側ファイルを、アクセス権のある人が別途参照する）。
本文中の数値・上限・応答コードは実装既定値であり、将来の変更で上書きされうる
（規範文書ではない）。

## 目次

- [概要・位置づけ](#概要位置づけ)
- [転送路の共通規則](#転送路の共通規則)
- [セッション認証](#セッション認証)
- [`POST /v1/query` 共通規則](#post-v1query-共通規則)
- [op 別スキーマ](#op-別スキーマ)
- [`filter` 配列](#filter-配列)
- [`explain`](#explain)
- [応答スキーマ](#応答スキーマ)
- [SQL ↔ NoSQL 対応表](#sql--nosql-対応表)
- [エラー応答](#エラー応答)
- [curl 例](#curl-例)
- [検証コード索引](#検証コード索引)
- [spec 側への申し送り候補](#spec-側への申し送り候補)

## 概要・位置づけ

NoSQL 表層は `wire-server --surface nosql` で SQL wire（pg wire v3 互換実装）と
排他選択する、HTTP/1.1 最小サブセット上の転送路である（TASK-171・HTTP-1・
HTTP-9）。`AGENTS.md` がスコープ外とする汎用「Web API」フレームワークとは別物で、
spec で規範化された内部転送プロトコルの実装にすぎない。

エラー契約は SQL 表層と完全共有する。NoSQL 表層は新規 `wire_code` を追加せず、
`engine::error_format::ErrorClass` を HTTP 応答（ステータス・本文）へ写像するのみ
（ERR-4）。

spec ポインタ一覧: TASK-184（基盤）・HTTP-1〜15・NOSQL-1〜11・ERR-4・SQL-1〜15・
RLS-7・RLS-9・TABLE-12。

他製品（PostgREST・Elasticsearch `_bulk`・MySQL X DevAPI）との比較は
`docs/design/nosql-http-surface-comparison.md` を参照。

## 転送路の共通規則

`wire-server --users <path> --db <path> --surface nosql [--bind <addr:port>]
[--tls-cert <pem> --tls-key <pem> [--tls-mode require|allow]]` で起動する。
`--users`・`--db` は必須（fail-closed。省略時は起動しない）。`--bind` の既定値は
`127.0.0.1:5432`。TLS 未構成時は非ループバックアドレスへの bind を起動時に
拒否する（loopback 限定）。

`--tls-cert`／`--tls-key`／`--tls-mode` は SQL 表層（pg wire）と同じ意味で
NoSQL 表層にも適用される（Issue #968）。HTTP には `SSLRequest` のような明示
ネゴシエーションが無いため、接続受理直後の先頭バイトで TLS レコード
（`0x16`）か平文 HTTP かを判定し、TLS と判定した接続だけをハンドシェイクへ
進める。`--tls-mode require`（既定）の下では平文 HTTP 接続へ要求を解釈せず
応答なしで切断し、`allow` の下では平文・TLS の双方を受理する。TLS 構成時は
非ループバックアドレスへの bind が許可される（WIRE-9）。

要求の受理条件（いずれも接続ハンドラ層で判定し、違反はすべて `08P01`）:

- メソッドは `POST` のみ（例外は `GET /v1/openapi.json`。ターゲットがバイト厳密一致のときだけ受理し、それ以外の `GET` は `08P01`）、バージョンは `HTTP/1.1` のみ
- 要求行は 4 KiB 以下
- ヘッダ部は合計 8 KiB 以下・32 個以下
- `Content-Length` は必須・一意（欠落・重複・非数字は `08P01`。`GET /v1/openapi.json` だけは省略可で、省略は `0` と同じ）
- `Transfer-Encoding` は拒否
- `Content-Type` は `application/json`（パラメータなし、または
  `charset=utf-8` 1 個のみ）。不一致・欠落は `08P01`（本文を持たない `GET /v1/openapi.json` では検査しない）
- 本文長は 1 MiB 以下（超過は `54000`）。UTF-8 として不正な本文は `42601`
- 要求読み取りには 30 秒のタイムアウトがある

同時接続数の上限は 64（`MAX_CONNECTIONS`）。超過接続はメインの接続枠を消費しない
拒否専用ワーカースレッドへ委譲され、通常は `503`／`53300` を返してから切断する。
ただしこの拒否ワーカー自体にも別枠の上限（`MAX_REJECT_WORKERS`＝16）があり、
拒否ワーカーの枠まで枯渇している場合はスレッドを生成せず応答を書かずに
即座に切断する（fail-closed 優先の縮退。運用上は稀）。

応答は常に `Content-Type: application/json; charset=utf-8`・`Content-Length`・
`Connection: close`・`Date` を付け、1 要求ごとに接続を閉じる。`401` 応答のみ
`WWW-Authenticate: Bearer` を追加で付ける（RFC 9110 §11.6.1 準拠）。

検証コード: `crates/wire-server/tests/http2_framing.rs`・`http3_content_type.rs`・
`http11_limits.rs`・`http12_fail_closed.rs`・`http_limits.rs`。

## セッション認証

### `POST /v1/session`

要求本文は `user`・`password` の 2 つの必須文字列フィールドと、任意の `scope`
（HTTP-15。後述「セッションのスコープ」節）。それ以外の未知キーは `42601`。

```json
{"user": "alice", "password": "pw-alice"}
```

スコープ付きの要求例:

```json
{"user": "alice", "password": "pw-alice", "scope": {"ops": ["search", "scan"], "tables": ["docs"], "read_only": true}}
```

成功時（`200`）:

```json
{"token": "<43文字の base64url 文字列>", "expires_in": 3600}
```

- トークンは 256bit（32 バイト）の CSPRNG 出力をパディングなし base64url
  （RFC 4648 §5）で符号化した固定 43 文字
- TTL は発行時刻から 3600 秒固定（スライドしない）
- 同時有効セッション数の上限は 256（超過は `53300`）
- 資格情報の照合失敗・未知ユーザーはいずれも区別せず `28P01`（`401`）で拒否し、
  Argon2id の固定遅延・ダミー KDF による対称性を維持する（存在オラクルを与えない）

### `POST /v1/session/close`

`Authorization: Bearer <token>` ヘッダが必須。本文は空、または `{}`（それ以外の
キーを持つ本文は `42601`）。

成功時（`200`）:

```json
{"closed": true}
```

ワンタイム失効のため、二重 `close`・未知トークン・期限切れトークンはいずれも
区別せず `28000`（`401`）になる。

### `Authorization: Bearer` の扱い（`/v1/query` 共通）

`Authorization: Bearer` ヘッダの欠落・スキーム不一致（例: `Basic`）・トークン
不正・未知・期限切れ・close 済みは、すべて同一の `28000`（`401`）・固定文言へ
収束する（存在オラクルを与えない設計）。

テナント文脈はセッションに束縛された内部状態からのみ導出する。要求側が
JSON キー・ヘッダ（`tenant`／`tenant-id`／`tenantid` 相当。`x-` 接頭辞・
`_`/`-` の揺れを正規化してから判定）でテナントを自己申告しても無視されず、
`42601` で拒否される。

検証コード: `crates/wire-server/tests/http4_session.rs`・`http5_query_bearer.rs`・
`http6_auth_failure.rs`・`http8_session_close.rs`。

### `GET /v1/openapi.json`

NoSQL 表層の要求スキーマを記述した OpenAPI 3.1 文書を返す（NOSQL-20 (3) ポインタ）。
本文はビルド時に埋め込んだ [`openapi.json`](openapi.json) と同一のバイト列で、認証主体・
テナントによらず同一。表名・列名などテナントのデータは含まない。

- `Authorization: Bearer <token>` が必須。欠落・不正・期限切れ・close 済みは `/v1/query` と同じ
  `28000`（`401`）で、認証前に文書は返さない
- 要求は本文を持たない。`Content-Length` は省略または `0` のみで、`Content-Type` は不要。
  本文があれば `08P01`
- このパスへの `GET` 以外のメソッド（`POST` を含む）と、他のパスへの `GET` は認証より前に
  `08P01`（セッションを消費しない）
- スコープ付きセッションでも取得できる
- 応答は `200`・`Content-Type: application/json; charset=utf-8`・`Content-Length`（本文長と一致）・
  `Cache-Control: no-store`

```text
curl -H "Authorization: Bearer <token>" http://127.0.0.1:5432/v1/openapi.json
```

検証コード: `crates/wire-server/tests/http_nosql/nosql20_openapi_endpoint.rs`・
`nosql20_openapi_golden.rs`（埋め込み文書とゴールデン・生成器の一致）。

### セッションのスコープ（HTTP-15）

`POST /v1/session` の `scope`（`ops`: op 名の配列、`tables`: 表名の配列、
`read_only`: 真偽値。各キー任意）は、そのトークンで実行できる範囲を認証主体の権限より
狭める。省略時は認証主体の全権限。スコープはトークンとともにプロセス内メモリにのみ
保持され、close・期限で消える。

- 形の不正（未知の op 名・識別子でない表名・未知キー・`null`）は `42601`、`tables` の
  件数上限 64 超過は `54000`。存在しない表・他テナントの表を含めても発行の応答は変わらない
  （存在の秘匿）
- 要求ごとの強制: スコープ外の op・表・`read_only` 違反は実行前に `42501`（`403`）・
  固定文言（op 名・表名・違反した軸を含まない）。副作用はなく、`Idempotency-Key`／
  `operation_id` の台帳も消費しない
- スコープ外の表は存在の有無に依らず同一応答。スコープ内の存在しない表はスコープなしと
  同じ `42P01`
- `read_only` で受理する op は `search`・`scan`・`aggregate`・`show_partitioned_dml`
  （`explain` を含む）のみで、それ以外は `42501`
- スコープは権限を狭める方向にだけ働く。スコープに含めても権限の無い op は engine 側の
  `42501`

**上書き・昇格の拒否**: 発行後のスコープを要求側から広げる手段は無い。

- `POST /v1/query` の本文に `scope` 等のスコープ相当キーを含めた要求は無視されず、
  未知キーとして `42601`（`tenant_id` の自己申告と同じ扱い）。形の不正の判定がスコープ検査
  より先のため、スコープ外の op に広げる `scope` を添えても `42601` になる
- ヘッダ（`Scope`・`X-Scope` 等）はサーバーが読まないため、スコープに影響しない
- パス・クエリ文字列（`/v1/query?scope=...` 等）は厳密一致違反で `08P01`
- `POST /v1/session/close` はスコープを変える入口を持たない（`scope` キーは `42601`）。
  新しいスコープはユーザー・パスワードによる再発行でのみ得られる

<!-- expect: reject -->
```json
{"op": "scan", "table": "docs", "limit": 1, "scope": {"read_only": false}}
```

検証コード: `crates/wire-server/tests/http_nosql/http15_session_scope.rs`。

## `POST /v1/query` 共通規則

3 パスとも要求ターゲットのバイト厳密一致でのみ受理する（クエリ文字列付き・
末尾スラッシュ・大文字小文字違いはすべて `08P01`）。

判定順序（fail-closed。この順が契約）:

1. パス上の `tenant_id` 相当マーカー（`/v1/query?tenant_id=...`・
   `/v1/query/tenant-id/...` 等）の拒否（`42601`。認証より前）
2. `Authorization: Bearer` 認証（`28000`）
3. ヘッダの `tenant_id` 相当拒否（`42601`）
4. 本文の UTF-8／JSON 構文／`op` フィールドの形（`42601`）
5. `op` 許可リスト判定（14 値の厳密一致。語彙外は `0A000`。DDL・UDF 呼び出し・
   トランザクション制御を含む）
6. op 別スキーマ検証（必須キー欠落・未知キー・型不一致・`null` は `42601`。`scope` 相当キーもここで未知キーになる）
7. `Idempotency-Key` ヘッダの解決（重複は `08P01`、空・256 バイト超・制御文字は `42601`。
   `insert`／`upsert`／`update`／`delete` 以外の op に付いていれば `42601`。engine 呼び出し前に返る）
8. セッションのスコープ検査（`42501`。カタログ・engine に触れる前）
9. op 別の意味検証・実行（`search` は `explain: true` を通常実行より先に判定）

`Idempotency-Key` ヘッダは書き込み op（`insert`／`upsert`／`update`／`delete`。単一行形・述語形・分割実行を
含む）の `operation_id` の供給元になる。本文の `operation_id` とヘッダのどちらか一方の指定で足り
（`--require-operation-id` の構成でも同じ）、両方ある場合は値の完全一致が必要で、不一致は `42601`
（副作用なし）。応答にヘッダは返さず、解決した値を本文の `operation_id`（成功本文と分割実行 409 の
`error.data.operation_id`）で返す。同じ値で内容が異なる再送の `22023` は従来どおり台帳が判定する

ヘッダ値は SQL 表層の `USING OPERATION_ID '<id>'` および本文の `operation_id` と同じ台帳へ
記録される。同一テナント・同一表で表層や指定方法（ヘッダ・本文・SQL）を跨いだ再送は、内容一致が
`23505`（HTTP `409`）、内容違いが `22023`（HTTP `400`）になる。分割実行の中断ジョブも、
ヘッダだけで SQL 側が開始したジョブを再開でき、その逆もできる。キーのスコープはテナント内で、
台帳キーは（テナント・表・`operation_id`）である。テナントはサーバー側の認証結果から導出し、
クライアントの申告は使わない。他テナントが同じ値を使っていても衝突せず、その使用有無は応答の
ステータス・ヘッダ・本文に現れない（RLS-9）。

Stripe 等の HTTP API の冪等キーとの違い: 再送時に最初の成功応答を保存・再生しない。同内容の
再送は `23505` で、HTTP クライアントは `error.code`=`DUPLICATE_OPERATION_ID` を確認したときだけ
「既に適用済み」として扱う（通常の `UNIQUE_VIOLATION` も同じ `23505`／`409` のため、`23505` や
`409` だけで適用済みと判断しない。`UNIQUE_VIOLATION` は未適用のまま失敗した可能性があり、適用済み扱いにしない）。保存期限（TTL）は無く、
台帳エントリは自動では削除されない（比較は `docs/design/idempotent-resend-comparison.md`）。
ヘッダ付き要求の例は「curl 例」節を参照。

`op` は完全一致のみで判定する（大文字小文字の読み替え・前後空白のトリムは
しない）。`"SEARCH"`・`" search"`・`"select"`・`"explain"`・`"begin"` 等はいずれも
`0A000`。

JSON 本文の構文受理規則は `engine::json`（NOSQL-8）に従う: ネスト深さ 16 まで・
文字列 1 個あたり 1 MiB まで・配列/オブジェクトの要素数 65,536 まで、オブジェクト
の重複キーは拒否（後勝ちで無警告に上書きしない）、数値リテラルは RFC 8259 準拠
（先頭ゼロ・小数部/指数部の数字欠落は拒否）。いずれの違反も `42601`。

検証コード: `crates/wire-server/tests/nosql1_endpoint_routing.rs`・
`nosql9_op_allowlist.rs`・`nosql1_op_vocabulary.rs`・`nosql8_schema_validation.rs`。

## op 別スキーマ

以下、各 op のトップレベルフィールドと `wire_code` を表にする。値の**語彙・範囲**
（`filter[].op` の語彙、`aggregates[].fn`／`having[].op` の語彙等）は別途本節の
説明文で扱う。

本節の要求本文スキーマは、`OP_SCHEMAS` から機械生成した OpenAPI 3.1 文書
[`crates/wire-server/docs/openapi.json`](openapi.json)（`docs/openapi.json`）としても
参照できる（NOSQL-20・Issue #2105）。手で編集しない。`OP_SCHEMAS` かクレート版
（`info.version`）を変えたら
`cargo run -q -p fandhe-db-wire-server --example openapi_dump > crates/wire-server/docs/openapi.json`
で再生成する（一致は `nosql20_openapi_golden.rs` が CI で検査する）。対象は要求本文のみで、
応答スキーマ・他パスは #2103 で扱う。

### `search`

| キー | 必須 | 型 | 備考 |
| --- | --- | --- | --- |
| `op` | ○ | string | `"search"` |
| `table` | ○ | string | 識別子形状（後述） |
| `limit` | ○ | number | `1..=10000`。非整数・負値・`u32` 超過等の形状不正は `42601`、`0` または `10001` 以上の範囲外は `22000` |
| `vector` | △ | number[] | `plan` と排他かつどちらか必須 |
| `plan` | △ | string | `vector` と排他かつどちらか必須。LLM クエリ展開 |
| `hybrid` | △ | `{"text": string, "k1"?: number, "b"?: number, "rrf_k"?: number, "window"?: integer, "weights"?: {"dense": number, "sparse": number}, "explain_score"?: bool}` | `vector` とのみ併用可（`plan` と併用は `42601`）。疎側テキスト列は固定で `body` 列。調整キーは SQL の `HYBRID(..., k1 => ...)` 名前付き引数と同じ意味・同じ結果。`explain_score: true` のときだけ応答の末尾へ `hybrid_dense_rank`・`hybrid_sparse_rank`（int8。その系統の候補に入っていなければ null）・`hybrid_score`（float8）の 3 列を足す（SQL の同名の引数なし関数と同じ値。表に同名の列があれば `42601`。省略・`false` は従来の応答） |
| `mode` | △ | string | `"recall"`（`vector` 検索の既定）／`"precision"`。`plan` 検索で省略時は下記参照 |
| `columns` | △ | string[]（非空） | 省略時は `id`＋全実列 |
| `filter` | △ | object[] | [`filter` 配列](#filter-配列)参照 |
| `explain` | △ | bool | [`explain`](#explain)参照 |
| `metric` | △ | string | `"cosine"`／`"l2"`／`"ip"`／`"l1"`（`vector` 検索のみ。`plan`・`hybrid` と併用は `42601`）。省略時は対象表の HNSW 索引の opclass に従い、索引が無ければ `"cosine"`。語彙外は `22023`。[距離の意味](#距離の意味vector-検索sql-33nosql-2)参照 |

要求例（ベクトル検索）:

```json
{"op": "search", "table": "docs", "vector": [0.1, 0.2, 0.3, 0.4], "limit": 10,
 "columns": ["id", "lang"]}
```

要求例（ハイブリッド検索）:

```json
{"op": "search", "table": "docs", "vector": [1.0, 0.0], "limit": 3,
 "columns": ["id"], "hybrid": {"text": "alpha"}}
```

要求例（ハイブリッド検索・系統別順位と融合スコアを返す）:

```json
{"op": "search", "table": "docs", "vector": [1.0, 0.0], "limit": 3,
 "columns": ["id"], "hybrid": {"text": "alpha", "explain_score": true}}
```

要求例（ハイブリッド検索の調整キー付き）:

```json
{"op": "search", "table": "docs", "vector": [1.0, 0.0], "limit": 3,
 "columns": ["id"],
 "hybrid": {"text": "alpha", "k1": 1.5, "b": 0.5, "rrf_k": 30, "window": 10,
            "weights": {"dense": 0.5, "sparse": 2}}}
```

要求例（クエリ展開検索）:

```json
{"op": "search", "table": "docs", "plan": "find content", "limit": 10}
```

`mode` の解決（`resolve_mode_with_planner`。優先順位: 要求の `mode` フィールド
＞ セッション変数（`SET` 相当。NoSQL 表層には対応する構文が無く、`/v1/query` は
要求ごとに既定の `SessionState` で実行されるため常に未設定）＞ プランナー推定
＞ 既定 `recall`）:

- `vector` 検索: `mode` 省略時は常に既定 `recall`（プランナーを経由しないため
  推定ヒントが存在しない）
- `plan` 検索: `mode` 省略時はクエリ展開（LLM プランナー）の推定結果
  `mode_hint`（TASK-164・PLAN-11）が採用されうる。`mode_hint` が
  `"precision"` と推定されれば `mode` を明示指定しなくても `precision`
  モードで実行される（確信度ゲート・`explain` での `mode_source` 確認は
  SQL 表層の `USING PLAN` と同一契約）

応答例は [応答スキーマ](#応答スキーマ)を参照。

#### 距離の意味（`vector` 検索。SQL-33・NOSQL-2）

- `vector` 検索の順位は SQL の `ORDER BY <列> <=> q` と同じ**コサイン距離**
  （`1 - cos`）の昇順で、同点は id 昇順で決まる。内積スコアの降順ではない
- ゼロノルムの行（またはクエリ）は距離が NaN になり、昇順の末尾に並ぶ。
  末尾に並ぶ行も `limit` の枠を消費する（枠が足りなければ返らない）
- 応答に距離値の列は含まれず、観測できるのは順位だけである
- `metric`（Issue #2243）で距離種別を選ぶ。`"cosine"`／`"l2"`／`"ip"`／`"l1"` は
  SQL の `<=>`／`<->`／`<#>`／`<+>` と同じ距離・同じ順序（昇順、同点は id 昇順）。
  小文字の完全一致のみ受理し、それ以外（大文字混じり・空文字・未知語）は `22023`
  （エラー文言に入力値は含まれない）。型が string でない場合は `42601`
- `metric` を省略した場合は、対象表の HNSW 索引の opclass に従う（HNSW opt-in の構成で、
  `Declared` スコープの宣言があるときのみ。宣言が複数あり `cosine` を含むなら `cosine`、
  含まないなら宣言の最小の opclass）。索引が無い場合・HNSW opt-in でない場合は `cosine`。
  索引の opclass と `metric` が合わないときは、SQL と同じく厳密全走査に縮退する
- `"l2"`／`"l1"` の実行は SQL 表層でも未対応のため、現時点では SQL と同じ
  `0A000` になる。非 `cosine` と `mode: "precision"` の併用も SQL と同じ `0A000`
- `metric` は `plan`・`hybrid` と併用できない（値によらず `42601`。`hybrid` の密側は
  `cosine` 固定）
- `hybrid` の密側も同じコサイン距離に従う（HNSW opt-in の密側を除く）

主な `wire_code`:

- `vector`／`plan` 両方指定・両方欠落・`plan`＋`hybrid` 併用・`columns: []`・
  識別子形状不正・`metric` の型不一致または `plan`／`hybrid` との併用 → `42601`
- `metric` の語彙外 → `22023`
- `hybrid` の調整キーの値が範囲外（`k1 < 0`・`b` が 0〜1 外・`rrf_k <= 0`・`window = 0` や上限超え・
  重みが負または両方 0）、`window` が `limit` 未満、`k1` が数値安全上限超え → `22000`。
  `window` と `mode: "precision"` の併用 → `0A000`
- `hybrid` の未知キー・調整キーの型不一致（`window` が整数でない場合を含む）・`weights` の形の不正 →
  `42601`（NoSQL の型不一致は `42601` とする規約に従う。SQL の名前付き引数は型不一致も `22000`
  とするため、型・形の不正の分類だけが SQL と異なる）
- 未知テーブル → `42P01`
- 未知列・`VECTOR` 列でない列への `ORDER BY` 相当・非有限ベクトル要素等 → `22000`

`sort`（`scan`・`aggregate` op が持つ、決定的な並べ替え指定。後述）は
本スキーマに宣言していないため、指定すると未知キー `42601` になる（ベクトル
順位付けとの相互排他。NOSQL-15・SQL-25 (a)・Issue #946）。

### `scan`

順序保証なしの広域取得（SQL-15 の bare 形 `SELECT ... [WHERE ...] LIMIT n` と
同一実行意味論。`limit` 件到達で早期終了・取得モード非適用）。`sort` を指定
すると SQL 表層のスカラー `ORDER BY`（SQL-25 (a)）と同一の決定的な順序になる
（Issue #946・NOSQL-15・TASK-224）。

| キー | 必須 | 型 | 備考 |
| --- | --- | --- | --- |
| `op` | ○ | string | `"scan"` |
| `table` | ○ | string | |
| `limit` | ○ | number | `1..=10000`。非整数・負値・`u32` 超過等の形状不正は `42601`、`0` または `10001` 以上の範囲外は `22000` |
| `offset` | △ | number | `0..=10000`。非整数・負値・`u32` 超過等の形状不正は `42601`、`10001` 以上の範囲外は `22000`。省略時の既定値は `0`（`0` を明示指定した場合と等価） |
| `filter` | △ | object[] | |
| `columns` | △ | string[]（非空） | 省略時は `id`＋全実列 |
| `explain` | △ | bool | [`explain`](#explain)参照。`true` は `QUERY PLAN` を返す。`false`／省略時は通常実行 |
| `sort` | △ | object[]（`{"column","dir"}`。非空、上限 8 要素） | `dir` は `"asc"`／`"desc"`（小文字完全一致）。省略時は順序保証なし |
| `after` | △ | string または `null` | キーセットページング（[後述](#キーセットページングafternext_cursor)）。キーを付けるとキーセットモード。`null` は 1 ページ目、文字列は前ページの `next_cursor`。文字列・`null` 以外は `42601`。`offset` との併用は `42601` |

`vector`／`plan`／`mode`／`hybrid` はスキーマが宣言しないフィールドのため、
未知キーとして `42601` になる（`scan` への付与自体を個別に判定するロジックは
持たない）。`offset` も同じ理由で `search` へ付与すると `42601` になる
（Issue #947・NOSQL-15）。`aggregate` の `offset` は `group_by` 付きに限り別途
受理する（[`aggregate`](#aggregate) 参照。Issue #1198）。

要求例:

```json
{"op": "scan", "table": "docs", "limit": 10, "offset": 20, "columns": ["id", "lang"],
 "filter": [{"column": "lang", "op": "eq", "value": "ja"}]}
```

要求例（`sort` 指定）:

```json
{"op": "scan", "table": "docs", "limit": 10, "columns": ["id", "lang"],
 "sort": [{"column": "lang", "dir": "desc"}, {"column": "id", "dir": "asc"}]}
```

応答には `score` 列相当が一切含まれない（`ORDER BY`／`hybrid` を経由しないため
合成スコア列が構造上存在しない。`sort` 指定〔スカラー `ORDER BY`〕でも同様）。

#### `offset`（ページング）と `sort` 未指定時の意味論

`offset`（Issue #947・NOSQL-15・TASK-224）は SQL 表層の広域取得
`LIMIT n OFFSET m`（SQL-25 (b)）と同一の実行計画へ写像する（第 2 の実行器は
作らない）。`sort`（NOSQL-15。Issue #946）を指定していない場合でも `offset`
は拒否されない——SQL 表層が `ORDER BY` なしの `LIMIT n OFFSET m` を受理する
契約とパリティを保つためで、この場合の `offset` は物理走査順の上で適用され、
値による意味的な順序ではない。同一スナップショット内では決定的だが、
ページ取得の合間に書き込みがあると行の重複や欠落が起こりうる。安定した
ページングが必要な場合は `sort`（`id` をキーにする）の導入後に組み合わせる
ことを推奨する。詳細は `docs/design/sql-offset-paging.md`「`ORDER BY` なし
`OFFSET` の意味論」節を参照（本節はその要約のみで内容を重複しない）。

`explain: true`（[`explain`](#explain) 参照。Issue #948・NOSQL-16）は `sort`・
`offset` を指定した場合も同じ束縛（`PreparedScan::bind`）を経由するため
併用できる。

#### キーセットページング（`after`／`next_cursor`）

Issue #2094・NOSQL-23・TASK-253。`offset` のページングはページ取得の合間の書き込みで
重複・欠落が起こり、深いページほど走査が増える。`after` を付けた要求は、前ページの最終行から
作った不透明なカーソルより後ろだけを返す。

- **opt-in**: `after` キーを付けた要求だけがキーセットモード。キーが無い要求は従来どおり
  （応答に `next_cursor` を付けず、`sort` 付きの並びも変えない）
- 1 ページ目は `"after": null`、続きは直前の応答の `next_cursor` を `after` へそのまま渡す
- 応答はキーセット要求のときだけ、`row_count` の後ろに `next_cursor` を持つ。続きがあれば
  不透明な文字列、最後のページでは `null`。**`null` を受け取ったら終了**する（`null` を
  `after` に戻すと 1 ページ目に戻る）
- 順序は `sort`（省略可）に続けて主キー（無い表は物理行 ID）の昇順で全順序になる。
  `after` だけで `sort` が無い要求は主キー昇順
- カーソルはサーバーの秘密鍵で封緘（暗号化＋改ざん検知）され、テナント・認証主体（ログイン
  ユーザー）・表・`sort` に束縛される。`filter`／`columns`／`limit` はページ間で変えてよい
- 封緘鍵はプロセス内だけで保持し永続化しない。サーバーを再起動すると既発行のカーソルは
  `22000` になる（鍵の永続化・ローテーション・複数インスタンス共有は対象外）
- `explain: true` と併用でき、カーソルは通常実行と同じ手順で検証される（応答に `next_cursor`
  は付かず、プランへキーセット専用の表示は足さない）

要求例（1 ページ目と続き）:

```json
{"op": "scan", "table": "docs", "limit": 100, "sort": [{"column": "lang", "dir": "asc"}],
 "after": null}
```

```json
{"op": "scan", "table": "docs", "limit": 100, "sort": [{"column": "lang", "dir": "asc"}],
 "after": "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSYnKCkqKywtLi8wMTIzNDU2Nzg5Ojs8PT4/QEFC"}
```

##### 利用手順・ページ間の書き込み・RLS・SQL との対応

Issue #2095・NOSQL-23・RLS-7。

- **利用手順**: 1 ページ目は `"after": null`、応答の `next_cursor` をそのまま次の要求の `after` へ
  渡し、`null` が返ったら終了する。表と `sort` はページ間で変えない（変えると `22000`）。
  `filter`・`columns`・`limit` は変えてよい。`offset` は併用しない。`22000` を受け取った場合
  （サーバーの再起動・改ざんなど）は `after: null` からやり直す
- **ページ間の書き込み**: 各ページはその時点のスナップショットで、位置より後ろを返す。
  位置より後ろへ挿入された行は返り、前へ挿入された行は返らない。削除された行は返らず、位置の行が
  削除されてもカーソルは有効のまま。並べ替え値が変わった行は位置をまたいで移動しうる
  （返らなくなる、または再び返る）。書き込まれなかった行は 1 回ずつ返り、重複も欠落もしない。
  全ページを通した単一スナップショットではない。同一テナントの別主体・SQL 表層・pg wire からの
  書き込みも同じ規則に従う
- **RLS**: 返るのは認証主体から見える行だけで、他テナントの不可視行は件数・ページ境界・位置に
  影響しない。従来方式の表では他テナントの `Public` 行も可視集合に入り、順序と位置に含まれる。
  カーソルは発行したテナント・主体に束縛され、他テナントが提示しても（その表に行を持たない
  テナントでも）改ざんカーソルと同じ `22000` になる
- **SQL 表層との対応**: 全ページの連結は `ORDER BY <sort 列>, <PK 列>`（PK の無い採番方式の表は
  物理行 ID 順、従来方式の表は `id`）の一括取得と同じになる。1 ページは `WHERE` の比較と
  `ORDER BY ... LIMIT` で表せる。`ORDER BY g` だけでは同点順が行の物理順のままで、末尾キーの
  PK と一致しない点に注意する

```sql
-- sort: g 昇順、直前ページの最終行が (g = 'b', k = 20) のときの次ページ（limit 2）
SELECT k, g FROM docs
 WHERE g > 'b' OR (g = 'b' AND k > 20)
 ORDER BY g ASC, k ASC LIMIT 2;
```

`after` の主な `wire_code`:

- `after` が文字列・`null` 以外、`offset` との併用（`offset: 0` を含む） → `42601`
- カーソルの復号・検証失敗（改ざん・切り詰め・不正な base64・別ユーザー・別テナント・別 `sort`・
  別表・別サーバー鍵・版違い）→ `22000`。失敗理由は区別されず、固定文言 `invalid keyset position`
- 封緘鍵の生成失敗など内部の前提欠落 → `XX000`

`sort` の主な `wire_code`:

- `sort` が空配列・非オブジェクト要素・`column`／`dir` 欠落・`dir` が
  `"asc"`／`"desc"` 以外（大文字混じりを含む）・`column` の識別子形状不正
  → `42601`
- `sort[].column` が未知列、または `VECTOR`／`ARRAY`／`BYTEA`／`JSON`／
  `JSONB` 列（並べ替え不能な型） → `22000`
- `sort` の要素数が 8 を超える → `54000`（HTTP `413`）

### `aggregate`

単一行集計（`GROUP BY` なし）と `GROUP BY`／`HAVING` 集計の両方を、SQL テキストを
一切組み立てずに束縛・実行する（SQL-13・SQL-14 と同一の実行計画）。

| キー | 必須 | 型 | 備考 |
| --- | --- | --- | --- |
| `op` | ○ | string | `"aggregate"` |
| `table` | ○ | string | |
| `aggregates` | ○ | object[]（`{"fn","column"}`。1〜32 要素） | `fn` は `count`／`sum`／`avg`／`min`／`max`（小文字完全一致）。`column` は列名、または `count` 専用の `"*"` |
| `filter` | △ | object[] | |
| `group_by` | △ | string \| string[]（配列は 1〜8 要素。`engine::sql::allowlist::MAX_GROUP_BY_COLUMNS`） | 単一文字列形 `"lang"` は 1 要素配列 `["lang"]` と完全に同じ扱い（NOSQL-16 (b)。Issue #1198）。`TEXT`・`INTEGER`／`BIGINT`／`REAL`／`DOUBLE PRECISION` 列（Issue #1183。数値キーは昇順・NULL 末尾・`-0.0` と `0.0` は同一グループ） |
| `having` | △ | object[]（`{"fn","column","op","value"}`） | `group_by` 必須。`op` は `=`／`<`／`<=`／`>`／`>=` の完全一致 |
| `sort` | △ | object[]（`{"column","dir"}`。非空、上限 8 要素） | `group_by` 必須。`column` は集計結果の出力列名（`group_by` 列名、または集計項目の既定エイリアス `count`／`sum`／`avg`／`min`／`max`）。`dir` は `"asc"`／`"desc"`（小文字完全一致）。同値はグループキー順。SQL の `GROUP BY ... ORDER BY` と同一結果（Issue #1198・NOSQL-15） |
| `offset` | △ | number | `group_by` 必須。`0..=10000`。ソート後の結果から先頭 `offset` グループを読み飛ばす（RLS 適用後の可視グループのみが対象）。`sort` 省略時はグループキー昇順の上で適用（Issue #1198・NOSQL-15） |
| `explain` | △ | bool | [`explain`](#explain)参照。`true` は `QUERY PLAN` を返す（`group_by`／`having`／`sort`／`offset` 付きでも受理）。`false`／省略時は通常実行 |

要求例（単一行集計）:

```json
{"op": "aggregate", "table": "docs",
 "aggregates": [{"fn": "count", "column": "*"}, {"fn": "sum", "column": "id"}]}
```

要求例（`GROUP BY`／`HAVING`）:

```json
{"op": "aggregate", "table": "docs",
 "aggregates": [{"fn": "count", "column": "*"}],
 "group_by": ["lang"],
 "having": [{"fn": "count", "column": "*", "op": ">=", "value": 2}]}
```

要求例（単一文字列形 `group_by`＋`sort`＋`offset`）:

```json
{"op": "aggregate", "table": "docs",
 "aggregates": [{"fn": "count", "column": "*"}],
 "group_by": "lang",
 "sort": [{"column": "count", "dir": "desc"}],
 "offset": 1}
```

主な `wire_code`:

- `aggregates` が空配列 → `group_by`／`having` の有無を問わず一律 `42601`
  （`having` の参照解決より必ず先に検査する）
- `group_by` 要素数が 0・`group_by` なしの `having`／`sort`／`offset`
  （`offset: 0` の明示を含む。SQL 表層に単一行集計への `ORDER BY`／`OFFSET` の
  受理形がなく、黙って無視すると fail-open になるため）・
  `fn`／`op` が語彙外・識別子形状不正（`group_by` の空文字列を含む）→ `42601`
- `sort` が空配列・非オブジェクト要素・`column`／`dir` 欠落・`dir` が語彙外・
  `column` が識別子形状不正（`"*"` を含む）→ `42601`。要素数が 8 超過 → `54000`
  （HTTP `413`）。`column` が出力列名に存在しない → `22000`（複数の出力列に一致して
  曖昧な場合は `42702`。下記参照）
- `offset` が非整数・負値・`u32` 超過 → `42601`、`10001` 以上 → `22000`
- `group_by` 要素数が 8（`MAX_GROUP_BY_COLUMNS`）超過・グループ数上限
  （10,000）・グループキー累計バイト・`having` 述語数上限超過 → `54000`
- `group_by` 列が `TEXT`／数値列（INTEGER／BIGINT／REAL／DOUBLE）でない・`having` が `MIN`/`MAX(<TEXT列>)` を参照・
  参照先が `aggregates` に存在しない／曖昧（`(fn, column)` の重複照合） → `22000`
- `sort[].column` が集計結果の出力名に存在しない → `22000`、複数一致で曖昧（例: `count(*)` と
  `count(<列>)` を併記した既定名 `count`） → `42702`（Issue #1270。SQL の `ORDER BY` と同じ分類。
  候補は列挙せず参照名のみを返す）
- `VECTOR` 列の集計: `count` は列の裸の列参照を受理し非 `NULL` 行数を数える
  （`resolve_aggregate_input` の `AggregateInput::VectorColumnPresence`）。
  `sum`／`avg`／`min`／`max` は同じ `VECTOR` 列参照を一律 `22000` で拒否
- `sum` オーバーフロー → `22003`

`sort`／`offset` は engine の `BoundAggregate::with_group_order_by`／
`with_group_offset`（SQL テキスト経由の `GROUP BY ... ORDER BY ... LIMIT ...
OFFSET ...` と同じ対象名解決・実行器を共有。第 2 の実行器は持たない）へ写像する。
`limit` 相当のキーは持たない（SQL の `OFFSET` 単独が受理されないため、`offset`
のみの要求と SQL の一致は `LIMIT 10000 OFFSET m` で確認する）。

### `insert`

| キー | 必須 | 型 | 備考 |
| --- | --- | --- | --- |
| `op` | ○ | string | `"insert"` |
| `table` | ○ | string | |
| `rows` | ○ | object[] | 各行はスキーマ列名をキーとする値。疑似列 `id` を持つ表（従来方式・NoSQL `create_table` で作った表）は `id`（非負整数）が必須。SQL の `CREATE TABLE` で作った表（暗黙の `id` を持たない採番方式。TABLE-23・NOSQL-23。Issue #2201）は `id` を要求せず、宣言した `id` 列は通常の列として扱い、宣言のない `id` キーは `22000`。PRIMARY KEY 列の省略は `23502`（`DEFAULT` があれば適用）、PK 重複は `23505`。行の識別子（rowid）は応答に出ない |
| `operation_id` | △ | string | 既定では省略可（欠落・`null`・空文字は台帳に記録しない通常の書き込み。成功応答に `operation_id` キーなし。`Idempotency-Key` ヘッダでも指定でき、両方あれば一致必須で不一致は `42601`）。`--require-operation-id` の構成では欠落・`null`・空文字はいずれも `23502` |
| `returning` | △ | string `"*"` または string[] | 返す列の指定（NOSQL-22）。`"*"` か非空の列名配列のみ受理し、それ以外（`null`・数値・空配列・`"*"` を含む配列・識別子でない要素・列名 1 つの文字列形）は `42601`。実行は SQL の `RETURNING` と同じ実行器で、成功応答は件数キーに続けて `columns`・`rows` を返す（下記「`returning` 付きの応答」。件数キーは `inserted`）。返却には書き込み権限に加えて `SELECT` 権限が要る（SQL-40。SQL より厳しい側の全列要求） |

要求例:

```json
{"op": "insert", "table": "docs",
 "rows": [{"id": 1, "embedding": [0.1, 0.2, 0.3], "lang": "ja"}],
 "operation_id": "op-1"}
```

成功時（`200`）:

```json
{"inserted": 1, "operation_id": "op-1"}
```

`operation_id` を省略した場合（既定構成）の成功応答は `operation_id` キーを含まない `{"inserted": 1}`。
再送の検出は行わないため、冪等な再送保護が必要な運用は `--require-operation-id` で必須化する。

- `VECTOR` 列は数値配列。`nullable` が true（`create_table` の既定。`NOT NULL` 相当は
  `"nullable": false`）の列は、省略・`null` のどちらも NULL として保存される
  （TABLE-26 (1)〜(3)、Issue #2042。検索対象からの除外は #2043）。`nullable = false` の
  列は省略・`null` とも SQL 表層と同じ `23502`（`NOT_NULL_VIOLATION`）で拒否される
  （従来 `nullable = true` の列で返していた `22000` は廃止）。`update` op の `set` の `null` は
  従来どおり列型を問わず拒否する
- 列型ごとの JSON 表現（Issue #896・NOSQL-17。`docs/design/
  nosql-typed-json-binding.md` 参照）: `INTEGER`／`BIGINT` は JSON 整数
  （小数・指数表記は `22P02`、非数値は `42601`。範囲外は `22003`）、`REAL`／`DOUBLE PRECISION`
  は JSON 数値（指数表記を受理。範囲外は `22003`）、`NUMERIC` は JSON 数値または数値文字列
  （指数表記を受理しシフト後に列の scale へ丸める。桁あふれは `22003`。Issue #1358）、`BOOLEAN` は JSON 真偽値、`DATE`／`TIMESTAMP`／
  `UUID` は JSON 文字列（書式違反は `22007`、範囲外・暦上不正は `22008`、`UUID` の形式不正は `22P02`）、
  `TEXT[]`／`BOOLEAN[]` は JSON 配列（要素種別不一致は `42601`、要素数
  超過は `54000`）。`TEXT`／`VECTOR`（旧来型）の型不一致のみ引き続き
  `22000` を維持する（新型は `42601`。表層内の非対称は既知の制約）
- `BIT(n)` 列（SQL DDL で作成。TABLE-48・Issue #2021）への `insert`／`update` は JSON 文字列（`0`・`1` の
  並び）を束縛する。`0`・`1` 以外の文字は `22P02`、ビット数が宣言長 `n` と異なる値は `22026`
  （`STRING_DATA_LENGTH_MISMATCH`、HTTP `400`）で文全体を拒否し副作用を残さない。応答の列型名は
  `"bit"`。`filter` に BIT 列を使うことは対象外で engine の非対応列判定により拒否される。
  bit 距離は SQL の `<~>`／`<%>`・`hamming_distance`・`jaccard_distance` でだけ扱い、`search` の対象にできない
  （VECTOR 列を持たず BIT 列だけを持つ表への `search` は `0A000`。TABLE-48 (5)・Issue #2970）
- `HALFVEC(N)` 列（SQL DDL で作成。TABLE-46・Issue #2014）への `insert`／`update` は `VECTOR` と同じ JSON 数値配列を
  束縛し、engine が IEEE 754 binary16 へ丸めて保存する（`scan` では丸めた値が返る）。次元不一致・非数値要素・
  非有限は `22000`、f16 の範囲外は `22003`（HTTP `400`）で文全体を拒否し副作用を残さない。応答の列型名は
  `"halfvec"`。`VECTOR` と異なり NULL・省略を許す列（`nullable`）として扱える。`filter` に HALFVEC 列を使う
  ことは対象外で engine の非対応列判定により拒否される
- `INT8VEC(N)` 列（SQL DDL で作成。TABLE-49・Issue #2018）への `insert`／`update` は JSON 整数配列を束縛する
  （要素は −128〜127）。範囲外は `22003`、小数点・指数部を含む数値（`1.0`・`1e2` 等）は `22P02`、次元不一致・
  非数値要素・配列でない値は `22000`（HTTP `400`）で文全体を拒否し副作用を残さない。応答の列型名は
  `"int8vec"`。`filter` に INT8VEC 列を使うことは対象外で engine の非対応列判定により拒否される。
  `search`（`vector` 指定）の対象にもできず `0A000` で拒否される（TABLE-49 (4)・Issue #2953。SQL の距離演算子
  `<->`／`<#>`／`<=>` は INT8VEC 列で動くが、NoSQL `search` への接続は別 Issue）
- `SPARSEVEC(N)` 列（SQL DDL で作成。TABLE-47・Issue #2025）への `insert`／`update` は
  `{idx:val,...}/N` 形式の JSON 文字列を束縛する（位置は 1 始まり・順不同可。値が 0 の要素は保存しない）。
  形式不正は `22P02`、位置範囲外・重複・非有限・次元不一致・文字列でない値（配列を含む）は `22000`、
  リテラル長・次元・非ゼロ数の上限超過は `54000`（HTTP `400`）で文全体を拒否し副作用を
  残さない。`scan` の応答は同じ形式の JSON 文字列で、列型名は `"sparsevec"`。`filter` および `search` の
  対象に SPARSEVEC 列を使うことは対象外で engine の非対応列判定により拒否される（kNN は #2026）
- 全型共通（`VECTOR` 列を除く。上記参照）: 「省略」（キー自体を持たない）と
  「明示的な JSON `null`」を区別する（TABLE-16・TASK-204、Issue #904。
  `DEFAULT` は省略にのみ適用し、明示 `null` には適用しない）。省略時は
  `DEFAULT` 句を持つ列なら既定値を補い、持たない列は nullable なら
  `NULL`・非 nullable なら `23502`（`NOT_NULL_VIOLATION`）。明示 `null` は
  `DEFAULT` の有無に関わらず、nullable なら `NULL`・非 nullable なら
  `23502`（`NOT_NULL_VIOLATION`。旧 `22000` から契約変更）
- `VARCHAR(n)` 列（SQL DDL で作成）への `insert`／`update` で文字数（UTF-8 コードポイント数）が
  n を超える値は `22001`（`code`=`STRING_DATA_RIGHT_TRUNCATION`、HTTP `400`。TABLE-31・Issue #1564）で
  文全体を拒否し副作用を残さない。超過部分が半角空白（U+0020）のみなら n 文字へ切り詰めて受理する
  （タブ・全角空白は対象外）。エラー文言は型と n だけで値を含まない
- 未知キー・次元不一致・型不一致は `22000`（新型の型不一致は `42601`。上記参照）
- 同一 `operation_id` の再送: 内容が一致すれば `23505`（`code`=`DUPLICATE_OPERATION_ID`）、不一致なら `22023`
  （台帳照合。TASK-101・RECOVER-10 の再送判定を透過する）
- 同一テナント内の `id` 重複は `23505`（`code`=`UNIQUE_VIOLATION`。他テナントの同 `id` とは衝突せず、
  応答は「不在時」と同一——TABLE-12・RLS-9）
- `rows` の行数に既定の上限は無い（Issue #3308。INDEX-4 ①〔`--batch-max-files`・`FANDHE_DB_BATCH_MAX_FILES`〕は
  行の形には掛からない）。起動時 CLI `--max-insert-rows` を指定した場合だけ、その値を超える行数を
  `54000` で拒否する。INDEX-4 ④（1 行 = 1 チャンクとして `rows.len()` を `max_batch_chunks`〔既定 4096〕と
  比較。束縛前に判定）が実効上限になり、超過は `54000`
- 行・バッチ単位のバイト上限（INDEX-4 ②③。`batch_limits::validate_batch_shape`）:
  各行のバイト量を `Σ TEXT 列.len() + VECTOR 列.len() × 4`（`Null` は 0）として
  積算し、1 行あたり `chunking::MAX_INPUT_BYTES`（固定）、またはバッチ合計
  `FANDHE_DB_BATCH_MAX_TOTAL_BYTES`（未設定時は
  `incremental::MAX_INDEX_TOTAL_BYTES`）を超えると `54000`
- 行数は上記の件数上限（①）とは別枠でチャンク数上限（④。
  `batch_limits::validate_chunk_total`。1 行＝1 チャンク換算。既定は
  `incremental::MAX_CHUNKS_PER_FILE`、環境変数 `FANDHE_DB_BATCH_MAX_CHUNKS` で
  上書き可能）でも判定され、超過は同じく `54000`

#### `returning` 付きの応答（`insert`／`update`／`delete` 共通。NOSQL-22）

`returning` を指定した要求の成功応答は、件数キー（`inserted`／`updated`／`deleted`。`operation_id` は指定時のみ）に
続けて `columns`・`rows` を返す。`rows` の内容と行数は、同じ状態に対する SQL の `... RETURNING <同じ列>` と一致する
（`insert`／`update` は書き込み後の値、`delete` は削除前の値）。`"*"` は `VECTOR` 列を含む全列を返す。
件数キーは実際に変更した行数で、RLS の再判定で書き込み本人にも見えない行は `rows` から除かれるため
`rows` の行数が件数を下回ることがある。他テナントの行・可視集合の外の行は、件数にも `rows` にも現れない
（0 件の応答は他テナントの行の有無に依存しない）。`returning` 未指定の応答は従来と同一。

要求例:

```json
{"op": "insert", "table": "docs",
 "rows": [{"id": 1, "embedding": [1, 0, 0, 0], "lang": "ja"}],
 "operation_id": "op-ret-1", "returning": ["id", "lang"]}
```

成功時（`200`）:

```json
{"inserted": 1, "operation_id": "op-ret-1", "columns": [{"name": "id", "type": "numeric"}, {"name": "lang", "type": "text"}], "rows": [[1, "ja"]]}
```

実際の本文は空白を含まないコンパクト形で、列メタの形は `scan` の応答と同じ。応答本文の組み立て中に失敗した場合は、
書き込みが確定済みのため `data.state` 付きの緊急応答（「緊急応答の `data`」節）を返す。
分割実行（`mode`／`chunk`）との併用は `42601`、`upsert` は `returning` を宣言しない（未知キーとして `42601`）。

検証コード: `crates/wire-server/tests/nosql2_search.rs`・
`nosql2_search_binding.rs`・`nosql3_scan_mapping.rs`・`nosql3_scan_wire_parity.rs`・
`nosql4_aggregate.rs`・`nosql5_group_by.rs`・`nosql4_5_aggregate_wire_parity.rs`・
`nosql6_insert.rs`・`nosql6_tenant_row_id_scope.rs`・
`http_insert_response_boundary.rs`・`wire_insert_operation_id.rs`。

### `upsert`

`insert` に衝突時の動作（`on_conflict`）を加えた op（NOSQL-1・NOSQL-21。Issue #2086・#2087・#2088）。
SQL 表層の `INSERT ... ON CONFLICT`（SQL-20・SQL-49）と同じ束縛関数・同じ実行器を通る（第 2 の実行器・
独自の衝突判定は無く、SQL テキストも生成しない）。`operation_id` の供給・台帳照合は `insert` と同じ
（RECOVER-11）で、`Idempotency-Key` ヘッダも受け付ける（HTTP-14）。テナントはセッションからのみ導出し、
JSON・ヘッダでの自己申告は `42601`。

| キー | 必須 | 型 | 備考 |
| --- | --- | --- | --- |
| `op` | ○ | string | `"upsert"` |
| `table` | ○ | string | |
| `rows` | ○ | object[] | `insert` と同じ形で、各値の型の規則も同じ。全行のキー集合（`id` を含む）が一致すること（不一致と空配列は `22000`） |
| `on_conflict` | ○ | object | `columns`（○）・`do`（○）・`set`（△）の 3 キーのみ。未知キー（制約名・式・`WHERE` 相当を含む）は `42601` |
| `on_conflict.columns` | ○ | string[] | 衝突対象。非空・重複なし（空・重複は `42601`）。主キーまたは UNIQUE 制約のいずれかと一致すること。疑似列 `id` の表は `(id)` のみ。一致しない対象は `42P10` |
| `on_conflict.do` | ○ | string | `"nothing"`／`"update"` の完全一致のみ。大文字や語彙外は `42601` |
| `on_conflict.set` | △ | string[] | `do: "update"` で更新する列名。各列を `EXCLUDED.<col>` で更新する。`"nothing"` との併用と空配列は `42601`。省略時は「`rows` のキー − `columns` − `id`」を更新し、結果が空なら `42601`。表の全列を採らないのは、要求に含めていない列を既定値や NULL で上書きしないため |
| `operation_id` | △ | string | `insert` と同じ扱い（欠落・`null` 可）。`Idempotency-Key` ヘッダでも指定できる |

`mode`／`chunk`／`returning` は宣言していないため未知キーとして `42601`。型不一致（`null` を含む）・必須キー欠落も `42601`。

要求例（衝突した行は何もしない）:

```json
{"op": "upsert", "table": "docs",
 "rows": [{"id": 1, "lang": "en"}, {"id": 2, "lang": "ja"}],
 "on_conflict": {"columns": ["id"], "do": "nothing"}}
```

要求例（`set` を省略。`lang` だけが `EXCLUDED.lang` で更新される）:

```json
{"op": "upsert", "table": "docs",
 "rows": [{"id": 1, "lang": "en"}],
 "on_conflict": {"columns": ["id"], "do": "update"}}
```

要求例（`set` を明示し、`operation_id` を付ける）:

```json
{"op": "upsert", "table": "docs",
 "rows": [{"id": 1, "lang": "en"}],
 "on_conflict": {"columns": ["id"], "do": "update", "set": ["lang"]},
 "operation_id": "upsert-1"}
```

成功応答は `{"upserted": n}`。`operation_id` を指定したときだけ `"operation_id"` キーが付く（キーはこの 2 つのみ）。
`n` は SQL の `INSERT 0 n` と同じ値で、挿入した行数と更新した行数の合計。`DO NOTHING` で飛ばした行は数えない。

```json
{"upserted": 1, "operation_id": "upsert-1"}
```

エラー（エラー文言は固定で、列名・値を含まない。副作用を残さない）:

| `wire_code` | 発生条件 |
| --- | --- |
| `42601` | スキーマ違反（未知キー〔`returning`・`mode`・`chunk`・`on_conflict` 内の未知キーを含む〕・型不一致・必須キー欠落）。`do` の語彙外。`set`／`columns` の不正。既定の `set` が空になる場合 |
| `22000` | 行間でキー集合が異なる。`rows` が空。バッチ内の `id` や衝突対象キーの重複。値の型・次元の不一致（`insert` と同じ） |
| `42P10` | `on_conflict.columns` が主キー・UNIQUE 制約のどれとも一致しない |
| `23505` | 2 分類ある。`DUPLICATE_OPERATION_ID` は台帳が内容一致と判定した `operation_id` の再送。`UNIQUE_VIOLATION` は衝突対象以外の主キー／UNIQUE 制約の違反（`DO UPDATE` の結果によるものを含む）。衝突対象の衝突は `23505` にならず、`DO NOTHING` または `DO UPDATE` として扱われる |
| `22023` | 同じ `operation_id` で内容が異なる再送。台帳照合は行の衝突判定より先に行う |
| `23502` | `--require-operation-id` の構成での `operation_id` 欠落。`NOT NULL` 違反 |
| `54000` | `rows` の件数・バイト量・チャンク数が INDEX-4 の上限を超えた（`insert` と同じ上限） |
| `42501` | 行セキュリティポリシーの `WITH CHECK` 違反など（後述「行セキュリティポリシーの適用」） |
| `55P03` | 書き込みゲートの待機上限超過（射影表参照） |

SQL 表層と HTTP 表層は台帳を共有し、どちらの方向の再送も `23505`（内容一致）／`22023`（内容違い）になる。

テナント境界（RLS-9）: 衝突判定はテナント名前空間のキーで行う。他テナントの同じ `id` や UNIQUE キーとは衝突せず、
新規挿入として扱う。応答は他テナントの行が無い場合とバイト単位で同じになる。

検証コード: `crates/wire-server/tests/http_nosql/nosql21_upsert.rs`・`nosql9_op_allowlist.rs`・
`nosql1_op_vocabulary.rs`、`crates/wire-server/src/http/query/upsert.rs`（単体テスト）、
層 B の `three_client_http_e2e.rs` の `DML_STEPS`（`up-*`）。

### `update`

`where`（単一行・`id` 完全一致形）は束縛・実行結線済み（Issue #876・
TASK-186・NOSQL-6・NOSQL-12）で、SQL 表層 `UPDATE ... WHERE id = <n>
USING OPERATION_ID`（SQL-17）と同一の実行器
（`engine::sql::exec::execute_update_with_schema`）・同一の台帳キー空間
（`(tenant, table, operation_id)`）へ到達する。`filter`（述語形。非空）も
束縛・実行結線済み（Issue #1062・TASK-186・NOSQL-12）で、SQL 表層の述語形
`UPDATE ... WHERE <述語> USING OPERATION_ID`（SQL-19）と同一の実行器
（`engine::sql::exec::execute_predicate_update`）・同一の台帳キー空間へ
到達する。`filter: []`（空配列）のみ `42601` で拒否する（engine を呼ばない。
SQL の `WHERE` 句省略とのパリティ）。

| キー | 必須 | 型 | 備考 |
| --- | --- | --- | --- |
| `op` | ○ | string | `"update"` |
| `table` | ○ | string | |
| `set` | ○ | object（任意キー・非空） | 列名をキーに持つ部分更新。`id`／`tenant_id`／`visibility` は `42601`。`TEXT` 列は JSON 文字列、`VECTOR` 列は数値配列（**文字列形のベクトルリテラルは受理しない**）のみ受理。他の列型は `insert` と同じ JSON 表現（Issue #896・NOSQL-17。上記参照）。`null` は列型を問わず nullable 判定込みで `bind_update` へ委譲する（非 nullable 列への `null` は `22000`）。型不一致・未知列・次元不一致は `22000`（新型の型不一致は `42601`） |
| `where` | △ | object | 単一行アドレス（Issue #2201・TABLE-23・NOSQL-23）。キー集合が表の PRIMARY KEY の列集合と完全一致（複合可。値は `filter` の `eq` と同じ型規則）、または疑似列 `id` を持つ表で `{"id": number}`（小数は `22000`、負数は `42601`。SQL 表層とのパリティ）。PK なし表・キーの過不足・未知列・`null` 値・空オブジェクトは `42601`（副作用なし。述語形 `filter` は使える）。`filter` との排他（両方・双方欠落はいずれも `42601`） |
| `filter` | △ | object[] | [`filter` 配列](#filter-配列)参照。空配列は `42601`。非空は述語形 `UPDATE` として実行される（影響行数上限 `MAX_DML_AFFECTED_ROWS` 超過は `54000`。副作用ゼロ） |
| `if` | | object[] | 期待値の条件（NOSQL-18・Issue #2098）。[`filter` 配列](#filter-配列)と同じ形・語彙で、`where`／`filter` の対象指定に AND で加わる。空配列・`null`・非配列は `42601`。`mode: "partitioned"` との併用は `42601`。詳細は[条件付き更新・削除（`if`）](#条件付き更新削除if)参照 |
| `operation_id` | △ | string | 既定では省略可（成功応答に `operation_id` キーなし。`Idempotency-Key` ヘッダでも指定でき、両方あれば一致必須で不一致は `42601`）。`--require-operation-id` の構成では欠落・`null`・空文字は `23502`（分割実行は構成によらず `23502`）。同一値への再送は台帳照合により内容一致 `23505`（`DUPLICATE_OPERATION_ID`）・不一致 `22023`（SQL 表層と共有） |
| `mode` | | string | 分割実行の修飾（Issue #1130・NOSQL-12）。受理値は `"partitioned"` のみで、それ以外の文字列・非文字列は `42601`（黙って原子実行へ切り替えない）。`filter`（述語形）とだけ組み合わせられ、`where` との併用は `42601`。詳細は[分割実行](#分割実行-dml)参照 |
| `chunk` | | number | 1 チャンクの行数（`mode` 指定時のみ有効。`mode` なしは `42601`）。`0`・小数・`usize` 超過は `22000`、負数は `42601`、サーバー設定のチャンク幅超過は `22000`（SQL の `CHUNK n` と同じ規則） |
| `returning` | △ | string `"*"` または string[] | 返す列の指定（NOSQL-22）。`"*"` か非空の列名配列のみ受理し、それ以外（`null`・数値・空配列・`"*"` を含む配列・識別子でない要素・列名 1 つの文字列形）は `42601`。`mode`／`chunk` との併用も `42601`。実行は SQL の `RETURNING` と同じ実行器で、成功応答は件数キーに続けて `columns`・`rows` を返す（下記「`returning` 付きの応答」。件数キーは `updated`）。返却には書き込み権限に加えて `SELECT` 権限が要る（SQL-40。SQL より厳しい側の全列要求） |

成功応答: `{"updated":<n>,"operation_id":"<echo>"}`（`operation_id` を省略した場合は `{"updated":<n>}`）。`where` 形（単一行）は
`n` が `0` または `1`（他テナント所有 id・未存在 id はいずれも `updated:0`・
`200` で応答バイト列が完全一致する。RLS-9）。`filter`（述語形）は `n` が
`0` 以上 `MAX_DML_AFFECTED_ROWS` 以下（一致した自テナント所有行数。上限超過は
`54000` で応答が返らない）。

複数列 `set` は JSON パース時点でキーのアルファベット順へ正規化される一方、
SQL 表層の `UPDATE ... SET col1 = .., col2 = ..` はクライアントが記述した
宣言順をそのまま保持する。台帳の内容照合ハッシュはこの列の記述順に依存
しないようスキーマの列定義順へ正規化済み（PR #992）のため、SQL 表層が
アルファベット順でない宣言順で書いた `UPDATE` と同一値の NoSQL `update`
は、同一 `operation_id` への再送であれば内容一致の再送（`23505`）として
正しく判定される（詳細は `docs/design/nosql-update-delete-mapping.md`
「複数列 `set` の宣言順と `content_hash`」節参照）。`VECTOR` 列の値
（SQL 表層のベクトルリテラル文字列と NoSQL 表層の数値配列）は、この
`where` 形（単一行）では元々同一の内容照合ハッシュに一致しており、
Issue #1061 では層 A の固定テスト（`nosql12_update_delete.rs::
cross_surface_vector_value_*`）を追加した（詳細は
`docs/design/nosql-update-delete-mapping.md`「述語形 VECTOR 割当の表現
統一と既存台帳エントリの互換性」節参照）。述語形（`filter`。`WHERE` 対象列
は `VECTOR` 以外だが、`SET` 側に `VECTOR` 列を含めることは単一行形と同様に
可能）自体の跨表層一致・台帳照合は Issue #1062・`nosql12_update_delete.rs::
cross_surface_predicate_*`（`SET` に `VECTOR` 列を含むケースを含む）で
固定する。

要求例（`where` 形）:

```json
{"op": "update", "table": "docs", "set": {"lang": "en"}, "where": {"id": 1},
 "operation_id": "op-1"}
```

### 条件付き更新・削除（`if`）

`update`／`delete` に `if`（期待値の条件）を付けると、対象行の指定（`where` の PRIMARY KEY 形・従来方式の
`id` 形、または `filter`）に **AND で条件を加えた行だけ**を更新・削除する。楽観的並行制御（読んだ時点の値が
まだ残っている場合だけ書く）に使う（NOSQL-18・Issue #2098。設計: `docs/design/conditional-update-existence-hiding.md`）。

- `if` は `filter` と同じ形・語彙・型規則（未知列 `42703`、型不一致 `42601`、範囲比較できない列 `22000`、
  予約述語名 `visible` は `42601`、葉数の上限超過は `54000`）。`filter` と `if` の葉数は合算で上限を判定する
- `if` だけで `where`／`filter` が無い要求は `42601`（対象行の指定は必須のまま）
- `if: []` は `42601`（`filter: []` と同じ。engine を呼ばず副作用ゼロ）
- `mode: "partitioned"` との併用は `42601`（判定と変更を 1 トランザクションで行えないため）
- 条件の不一致・行が存在しない・他テナントの行・RLS で不可視の行は、**すべて `200` で `n=0`**。応答本文は
  `operation_id` の有無を含めて同じバイト列で、`if` が存在確認の手段にならない（RLS-9・RLS-10。新しい
  `wire_code` は無い）。不一致の原因（競合か不存在か）は応答から分からないため、必要なら行を読み直して判断する
- `n=0` でも `operation_id` は台帳に記録される。同じ `operation_id` で同じ内容を再送すると `23505`、`if` を
  変えて再送すると `22023`。再試行するときは試行ごとに新しい `operation_id` を発行する
- SQL 表層の `WHERE <対象> AND <条件> USING OPERATION_ID` と同じ内容照合ハッシュになる（表層を跨いだ再送判定が一致する）

要求例（読んだ `lang` が `ja` のままなら `en` へ更新する）:

```json
{"op": "update", "table": "docs", "set": {"lang": "en"}, "where": {"id": 1},
 "if": [{"column": "lang", "op": "eq", "value": "ja"}], "operation_id": "op-2"}
```

### `delete`

`where`（単一行・`id` 完全一致形）は束縛・実行結線済み（Issue #876・
TASK-186・NOSQL-6・NOSQL-12）で、SQL 表層 `DELETE FROM ... WHERE id = <n>
USING OPERATION_ID`（SQL-18）と同一の実行器（`engine::sql::exec::
execute_delete`）・同一の台帳キー空間を共有する。`filter`（述語形。非空）も
束縛・実行結線済み（Issue #1062・TASK-186・NOSQL-12）で、SQL 表層の述語形
`DELETE FROM ... WHERE <述語> USING OPERATION_ID`（SQL-19）と同一の実行器
（`engine::sql::exec::execute_predicate_delete`）へ到達する。`filter: []`
（空配列）のみ `42601` で拒否する（engine を呼ばない）。

| キー | 必須 | 型 | 備考 |
| --- | --- | --- | --- |
| `op` | ○ | string | `"delete"` |
| `table` | ○ | string | |
| `where` | △ | object | 単一行アドレス（Issue #2201・TABLE-23・NOSQL-23）。キー集合が表の PRIMARY KEY の列集合と完全一致（複合可。値は `filter` の `eq` と同じ型規則）、または疑似列 `id` を持つ表で `{"id": number}`（小数は `22000`、負数は `42601`。SQL 表層とのパリティ）。PK なし表・キーの過不足・未知列・`null` 値・空オブジェクトは `42601`（副作用なし。述語形 `filter` は使える）。`filter` との排他（両方・双方欠落はいずれも `42601`） |
| `filter` | △ | object[] | [`filter` 配列](#filter-配列)参照。空配列は `42601`。非空は述語形 `DELETE` として実行される（影響行数上限 `MAX_DML_AFFECTED_ROWS` 超過は `54000`。副作用ゼロ） |
| `if` | | object[] | 期待値の条件（NOSQL-18・Issue #2098）。[`filter` 配列](#filter-配列)と同じ形・語彙で、`where`／`filter` の対象指定に AND で加わる。空配列・`null`・非配列は `42601`。`mode: "partitioned"` との併用は `42601`。詳細は[条件付き更新・削除（`if`）](#条件付き更新削除if)参照 |
| `operation_id` | △ | string | 既定では省略可（成功応答に `operation_id` キーなし。`Idempotency-Key` ヘッダでも指定でき、両方あれば一致必須で不一致は `42601`）。`--require-operation-id` の構成では欠落・`null`・空文字は `23502`（分割実行は構成によらず `23502`）。同一値への再送は台帳照合により `23505`（`DUPLICATE_OPERATION_ID`。内容一致。`DELETE` は行の有無に関わらず同一内容） |
| `mode` | | string | 分割実行の修飾（Issue #1130・NOSQL-12）。受理値は `"partitioned"` のみで、それ以外の文字列・非文字列は `42601`（黙って原子実行へ切り替えない）。`filter`（述語形）とだけ組み合わせられ、`where` との併用は `42601`。詳細は[分割実行](#分割実行-dml)参照 |
| `chunk` | | number | 1 チャンクの行数（`mode` 指定時のみ有効。`mode` なしは `42601`）。`0`・小数・`usize` 超過は `22000`、負数は `42601`、サーバー設定のチャンク幅超過は `22000`（SQL の `CHUNK n` と同じ規則） |
| `returning` | △ | string `"*"` または string[] | 返す列の指定（NOSQL-22）。`"*"` か非空の列名配列のみ受理し、それ以外（`null`・数値・空配列・`"*"` を含む配列・識別子でない要素・列名 1 つの文字列形）は `42601`。`mode`／`chunk` との併用も `42601`。実行は SQL の `RETURNING` と同じ実行器で、成功応答は件数キーに続けて `columns`・`rows` を返す（下記「`returning` 付きの応答」。件数キーは `deleted`）。返却には書き込み権限に加えて `SELECT` 権限が要る（SQL-40。SQL より厳しい側の全列要求） |

成功応答: `{"deleted":<n>,"operation_id":"<echo>"}`（`operation_id` を省略した場合は `{"deleted":<n>}`）。`where` 形（単一行）は
`n` が `0` または `1`（他テナント所有 id・未存在 id はいずれも `deleted:0`・
`200` で応答バイト列が完全一致する。RLS-9）。`filter`（述語形）は `n` が
`0` 以上 `MAX_DML_AFFECTED_ROWS` 以下（一致した自テナント所有行数。上限超過は
`54000` で応答が返らない）。

要求例:

```json
{"op": "delete", "table": "docs", "where": {"id": 1}, "operation_id": "op-1"}
```

検証コード: `crates/wire-server/src/http/query/op.rs`・`schema.rs`・
`dml_target.rs`・`update.rs`・`delete.rs`・`gate.rs`（単体テスト）・
`crates/wire-server/tests/nosql9_op_allowlist.rs`・`nosql1_op_vocabulary.rs`・
`nosql12_update_delete.rs`・
`crates/engine/tests/sql_update_delete_session_public_api.rs`。
実バイナリ・無改造クライアント（psql・curl・urllib・fetch）経由での
SQL 表層とのパリティ・RLS-9 応答同一性・台帳のプロセス・表層横断永続は
層 B `three_client_http_e2e.rs::run_sql_nosql_dml_parity_scenario`
（Issue #877）が検証する。

### 分割実行 DML

`update`／`delete` の `filter`（述語形）に `"mode": "partitioned"` を付けると、SQL 表層の
`... USING OPERATION_ID '<id>' PARTITIONED [CHUNK n]`（SQL-19）と**同一の実行器・上限・
部分完了の意味論**で、一致行をチャンク単位に commit しながら処理する（Issue #1130・
NOSQL-12・RECOVER-11。設計判断は `docs/design/partitioned-dml.md` 10 節）。

- 述語の語彙は、既存の述語形 `update`／`delete` の `filter` と同じ（`search` と同じ語彙。
  Issue #1197 の `ne`・`like`・`between`・`is_null`・`not_null`・`not`、Issue #1356 の
  範囲比較・`in`・`or`・数値列の各語彙を含む）
- `operation_id` は構成によらず必須（欠落は `23502`。`Idempotency-Key` ヘッダだけの指定でも満たす）。内容照合ハッシュのドメインは SQL 表層の分割実行と
  共有するため、表層を跨いだ同一 `operation_id` の再送で、中断ジョブの再開・完了済みへの
  `23505`・内容不一致の `22023` が SQL 表層と一致する。原子的な述語形（`mode` なし）とは
  ハッシュを共有しない（同じ `operation_id` は互いに `22023`）
- 完了時の応答本文は原子実行と同じ形（`{"updated":<n>,"operation_id":"..."}`・
  `{"deleted":<n>,"operation_id":"..."}`。`n` は累計件数）
- 1 チャンク以上 commit した後に止まると `409`・`VD001`（`PARTIAL_COMPLETION`）、取り消し済み
  ジョブへの再送・取り消しで止まった文は `409`・`VD002`（`PARTITIONED_DML_CANCELLED`）を返す。
  本文の `error.data` に `committed`（自テナントで commit 済みの件数）と `operation_id`
  （クライアントが指定した値）が入る（[エラー応答](#エラー応答)参照）。同じ要求を再送すると
  カーソルから再開する
- `explain: true` は引き続き未知キーとして `42601`（`EXPLAIN ... PARTITIONED` の NoSQL 版は
  未対応）
- 多列 `set` は JSON パース時点でキーがアルファベット順へ正規化される。分割実行の内容照合
  ハッシュは SQL の記述順に依存するため、SQL 表層が非アルファベット順で書いた多列 `SET`
  と同一内容でも表層を跨ぐと `22023` になる（原子的な述語形にもある非対称。単一列、または
  アルファベット順で書けば一致する）
- 長時間要求の注意: 分割実行は 1 つの HTTP 要求の中でチャンクを最後まで進める。クライアントが
  切断してもサーバー側のジョブは止まらない。実行中のジョブへの再送は `55P03`（503）、
  中断（`VD001`）後の再送で再開する。クライアント側のタイムアウトは余裕を持って設定すること

```json
{"op": "update", "table": "docs", "set": {"lang": "en"},
 "filter": [{"column": "lang", "op": "not_null"}],
 "mode": "partitioned", "chunk": 100, "operation_id": "op-1"}
```

#### `show_partitioned_dml`／`cancel_partitioned_dml`

SQL 表層の `SHOW`／`CANCEL PARTITIONED DML '<id>' ON <table>` に対応する op。要求は
`table`（必須。識別子検査は `42601`）と `operation_id`（構成によらず必須。欠落・`null`・空文字は `23502`）だけを
持つ。それ以外のキー（`tenant_id` 自己申告を含む）は未知キーとして `42601`。

応答は SQL 表層と同じ結果セット形（`status`・`rows` の 2 列。`status` は `running`・
`interrupted`・`completed`・`cancelled`、`cancel` のみ `cancelling` を返しうる。`rows` は commit 済みの件数
〔`completed` は累計〕）。ジョブなし・他テナントのジョブ・テーブルなし・見えない
テーブルは、いずれも 0 行の同一応答になる（RLS-9。バイト一致をテストで固定）。`cancel` は
中断ジョブを `cancelled` にし、完了済みジョブは `completed` のまま変えない。実行中のジョブには
取り消しを要求して `cancelling` を返し、実行器は次のチャンク境界で止まる（実行中の要求は `VD002` で
終わる）。以後の `show` は `cancelled` を返す。commit 済みのチャンクは戻さない。

```json
{"op": "show_partitioned_dml", "table": "docs", "operation_id": "op-1"}
```

```json
{"op": "cancel_partitioned_dml", "table": "docs", "operation_id": "op-1"}
```

検証コード: `crates/wire-server/tests/nosql12_partitioned_dml.rs`・
`crates/engine/tests/partitioned_dml_bound_session.rs`。

### `create_table`／`alter_table`／`drop_table`（DDL）

NOSQL-13・TASK-207（Issue #910）で `op` 語彙へ加わった DDL 3 op。SQL 表層の
`CREATE TABLE`／`ALTER TABLE ... ADD COLUMN`／`DROP TABLE`（SQL-23）と
**同一の実行器**（`engine::core::EngineCore::execute_parsed_in_session`）へ、
JSON の各フィールドを SQL 表層と同じ字句トークン列へ写像したうえで到達させる
（第 2 の DDL 実行器・第 2 の権限判定は存在しない。写像の実装は
`crates/wire-server/src/http/query/ddl.rs`）。

**DDL 実行権限**: `--ddl-allowed-users` に列挙したユーザーのみ実行できる
（`POST /v1/session` のログイン成功直後に確定し、以後そのセッションの寿命中
固定される）。権限の無いセッションは、対象テーブルの有無にかかわらず常に
`42501`（`403`）のみを返す（存在オラクル非公開。テナント境界とは別軸の判定）。

`create_table.columns[].type` と `alter_table.add_column.type` は、SQL 表層の
`CREATE TABLE`／`ALTER TABLE ADD COLUMN` と同じ型集合を受け付ける（Issue #1409）。
`text`／`integer`／`bigint`／`real`／`double`（`DOUBLE PRECISION`）／
`boolean`／`date`／`timestamp`／`bytea`／`json`／`jsonb`／`uuid`／
`numeric`（`precision`／`scale` 必須）／`vector`（`dim` 必須。`add_column` では構文は通るが
実行段で `0A000`）／`enum`（`enum_type` 必須）／`array`。大文字小文字は区別しない。

配列は `{"type":"array","element_type":"<要素型>","max_len":N}` で宣言する
（SQL の `<要素型>[N]`。`max_len` 省略は `[]`）。`element_type` は上記のうち
`array` 以外の型名で、要素型のパラメータ（`precision`／`scale`／`enum_type`）は
通常の型と同じキーで渡す。`max_len` が 0・1024 超、要素型が `vector`、
入れ子配列といった配列の構造エラーは引き続き `42601`。`42704` に変わるのは
未登録の ENUM 型名だけである（SQL と同じ分類。Issue #2306）。型と無関係な
パラメータ（配列でない型への `element_type`／`max_len` 等）も黙って無視せず `42601`。
配列要素数の上限超過の書き込みは `54000`（HTTP 413）。

| キー | 必須 | 型 | 備考 |
| --- | --- | --- | --- |
| `op` | ○ | string | `"create_table"`／`"alter_table"`／`"drop_table"` |
| `table` | ○ | string | |
| `columns`（`create_table`） | ○ | object[] | `{"name","type","dim"?,"precision"?,"scale"?,"enum_type"?,"element_type"?,"max_len"?,"nullable"?,"default"?}`。`default` は文字列・数値・真偽値（配列の既定値は文字列 `"{1,2}"` 形）。予約列名（`id`／`tenant_id`／`visibility`／`check`／`constraint`）は `42601` |
| `constraints`（`create_table`） | △ | object[] | `{"kind":"primary_key"｜"unique"｜"foreign_key"｜"check","columns"?,"references"?,"name"?,"predicate"?}`。`references`＝`{"table","columns"?,"on_delete"?,"on_update"?}`。`check` は `name`（任意）と `predicate`（`filter` と同じ語彙の配列。AND 結合。葉は `eq`／`ne`／`prefix`／`like`／範囲／`in`／`between`／`is_null`／`not_null`、群は `{"or":[...]}`・`{"not":{...}}`。Issue #3246）を取り、SQL 表層と同じ DDL 入口へ合流する（Issue #1199・NOSQL-13・TABLE-16）。`primary_key` も `name`（任意）を取り、SQL の `CONSTRAINT <name> PRIMARY KEY (...)` と同じカタログ表現になる（`ALTER TABLE ... DROP CONSTRAINT <name>` の対象。Issue #1437・NOSQL-13・TABLE-22）。名前付きの `["id"]` 単独・主キー名と `check` 名の衝突・不正な識別子は `42601`、主キーの重複宣言は名前の有無に関わらず `42P16`。`unique`／`foreign_key` への `name` は引き続き `42601`。違反した `insert`／`update` は `23514`。`kind` と矛盾するフィールド・語彙外の `op`・RLS 述語名の列（`or`／`not` の内側を含む）・形の不正（空の `in`・`between` の要素数違反等）は `42601`、TEXT 列の `between` と数値列への文字列要素の `in` は `22000`（SQL 表層と同じ）、葉数・`in` 要素数の上限超過は `54000`（写像表と拒否条件の詳細は `docs/design/nosql-ddl-mapping.md`「CHECK 制約」節）。`foreign_key` の `on_delete`／`on_update` は `"no_action"｜"restrict"｜"cascade"｜"set_null"｜"set_default"` の固定語彙（小文字 snake_case・完全一致。Issue #1148）で `ON DELETE`／`ON UPDATE` 参照アクション（TABLE-17・TASK-205、Issue #907）を宣言できる。省略時・`"no_action"` は `NO ACTION`、`"restrict"` は `RESTRICT` として保存される（SQL 表層と同じ。`RESTRICT` は親側の検査を常に文単位にする。遅延属性の指定は NoSQL 表層では露出しない）。語彙外・大文字混じり・非文字列値は `42601`（副作用ゼロ）。参照元列が `NOT NULL` の状態で `"set_null"` を付ける・DEFAULT の無い `NOT NULL` 列に `"set_default"` を付けるなど宣言時に常に失敗する組み合わせは `42830`。宣言済みテーブルへの `update`／`delete` op は SQL 表層と同一の単一検査点を通るため連鎖が発火し、連鎖の深さ・行数の上限超過は `54000`（HTTP `413`。副作用ゼロ）として到達する |
| `add_column`（`alter_table`） | △ | object | `{"name","type","dim"?,"precision"?,"scale"?,"enum_type"?,"element_type"?,"max_len"?,"not_null"?,"default"?}`。`drop_column` と排他必須（両方・双方欠落は `42601`）。`not_null` は bool（`true` のとき `default` が必須で、無ければ engine が `42601`。`false`・省略は nullable 列）、`default` は文字列・数値・真偽値（Issue #1338。SQL の `NOT NULL`／`DEFAULT <literal>` と同じ実行器・エラー契約）。DATE／TIMESTAMP／UUID／JSON／JSONB／ENUM の DEFAULT は文字列で渡す。`default` の `null`・配列・オブジェクト、`not_null` の非 bool、`nullable` などの未知キーは `42601`。`create_table` の `nullable` に対し `add_column` は `not_null` を使う（`nullable` は受け付けない） |
| `drop_column`（`alter_table`） | ○ | object | `{"name"}`。SQL 表層の `ALTER TABLE ... DROP COLUMN` と同じ入口へ結線（Issue #1167。エラー契約は SQL 表層と同一）。`add_column` と排他必須 |

成功応答は 3 op 共通で `{"ok":true}`（行数・件数を返さない）。

要求例（`create_table`）:

```json
{"op": "create_table", "table": "docs", "columns": [
  {"name": "embedding", "type": "vector", "dim": 3},
  {"name": "lang", "type": "text", "nullable": true}
]}
```

要求例（`create_table`。`FOREIGN KEY` の参照アクション。Issue #1148）:

```json
{"op": "create_table", "table": "children", "columns": [
  {"name": "parent_id", "type": "integer", "nullable": true},
  {"name": "note", "type": "text"}
], "constraints": [
  {"kind": "foreign_key", "columns": ["parent_id"],
   "references": {"table": "parents", "columns": ["id"],
   "on_delete": "cascade", "on_update": "set_null"}}
]}
```

要求例（`alter_table`）:

```json
{"op": "alter_table", "table": "docs",
 "add_column": {"name": "note", "type": "text"}}
```

配列・ENUM 列の例（Issue #1409）:

```json
{"op": "create_table", "table": "posts", "columns": [
  {"name": "tags", "type": "array", "element_type": "text", "max_len": 8},
  {"name": "prices", "type": "array", "element_type": "numeric", "precision": 10, "scale": 2},
  {"name": "mood", "type": "enum", "enum_type": "mood"}
]}
```

`NOT NULL`／`DEFAULT` を伴う例（Issue #1338）:

```json
{"op": "alter_table", "table": "docs",
 "add_column": {"name": "n", "type": "integer", "not_null": true, "default": 0}}
```

意図した差分: 制御文字（改行など）を含む文字列の `default` は、`create_table` と同じく NoSQL では `42601` で拒否する（SQL 表層では受理される）。また数値の `default` は指数表記（`1e5`・`1E-3` 等。JSON としては有効）を `42601` で拒否する（SQL 表層の数値リテラルも指数表記を受理しないため SQL との差分ではなく、`create_table` の `default` と同じ受理形式）。`100000`・`0.001` のように通常の十進表記で渡す。

要求例（`drop_table`）:

```json
{"op": "drop_table", "table": "docs"}
```

`create_view`／`drop_view` は NOSQL-13 の対象外のまま語彙外（`0A000`）に据え置く。
`create_index`／`drop_index` は次の小節（Issue #2108 で結線済み）で扱う。

検証コード: `crates/wire-server/src/http/query/op.rs`・`schema.rs`・
`ddl.rs`（単体テスト）・`gate.rs`・
`crates/wire-server/tests/nosql13_ddl.rs`・`nosql1_op_vocabulary.rs`・
`nosql8_schema_validation.rs`・`nosql9_op_allowlist.rs`・
`crates/engine/tests/sql_ddl_tokens_public_api.rs`・
`crates/wire-server/tests/http_nosql/nosql19_index_ddl.rs`（索引 DDL）。

### create_index／drop_index（索引 DDL）

op 形は Issue #2107 で確定し、Issue #2108 で実行まで結線済み（SQL 表層の
`CREATE INDEX`／`DROP INDEX` と同じ構造検証・実行器・権限ゲートを通る）。写像・権限・エラー分類の詳細は
[nosql-index-ddl-mapping.md](../../../docs/design/nosql-index-ddl-mapping.md)（NOSQL-19・INDEX-7・INDEX-8）。

| op | キー | 必須 | 型 |
| -- | ---- | ---- | -- |
| `create_index` | `name`・`table` | ○ | string |
| | `columns` | ○ | string[]（1 件以上） |
| | `method` | 任意 | `"btree"`／`"hnsw"`／`"gin"` |
| | `opclass` | 任意 | `vector_{cosine,l2,ip,l1}_ops`／`jsonb_ops`／`jsonb_path_ops`（`columns` が 1 件のときのみ） |
| | `with` | 任意 | `{"m"?, "ef_construction"?}`（非負整数。範囲は engine が検査し `22023`） |
| `drop_index` | `name` | ○ | string |

要求例（1 フェンスにつき 1 つの JSON 値）:

```json
{"op": "create_index", "name": "docs_title_idx", "table": "docs", "columns": ["title"]}
```

```json
{"op": "create_index", "name": "docs_emb_idx", "table": "docs", "columns": ["emb"],
 "method": "hnsw", "opclass": "vector_cosine_ops", "with": {"m": 16, "ef_construction": 64}}
```

```json
{"op": "create_index", "name": "docs_meta_idx", "table": "docs", "columns": ["meta"],
 "method": "gin", "opclass": "jsonb_path_ops"}
```

```json
{"op": "drop_index", "name": "docs_title_idx"}
```

- 成功応答は `{"ok":true}`。実行は DDL を許された主体に限り、権限の無い主体には存否にかかわらず
  同一の `42501`（403）
- 未知キー・型不一致・識別子不正・語彙外の `opclass`（`halfvec_*_ops` を含む）・`with: {}` は `42601`。
  UNIQUE・`IF [NOT] EXISTS`・`COLLATE`・式索引・部分索引は対応キーが無く未知キーとして `42601`
- 方式と opclass の不一致は `42704`、複数列の `hnsw`／`gin` や `hnsw` 以外の `with` は `0A000`、
  表・列・索引の不在や衝突は `42P01`／`42703`／`42704`／`42P07`（engine の判定。SQL 表層と同じ）

## `filter` 配列

`search`／`scan`／`aggregate` 共通で使える事前フィルタ配列。要素は「葉」
（`column`／`op`／`value`）または「グループ」（`or`）のいずれかの形を取り、
配列自体・グループ内の分岐はいずれも暗黙に `AND` 結合として扱う（Issue #945・
NOSQL-14 で範囲比較・`IN`・`OR` へ拡張。それ以前は `eq`／`prefix` の 2 語彙・
`AND` のみだった。Issue #1197 で `ne`・`between`・`like`・`is_null`／
`not_null`・`not` グループを追加）。`update`／`delete` の述語形（Issue #1062）でも
同じ配列表現を使い、Issue #1356 以降は `search` と同じ語彙を受理する
（`ARRAY`／`JSON`／`JSONB` 列の `eq`／`ne`／`in` も Issue #1410 以降は受理する。`WHERE <述語> USING OPERATION_ID` の意味論〔影響行数上限 `54000`・
台帳照合 `23505`／`22023`〕は各 op の節を参照）。

```json
[
  {"column": "lang", "op": "eq", "value": "ja"},
  {"column": "price", "op": "gte", "value": "10"}
]
```

（`price` は `NUMERIC` 列を想定。`lt`／`le`／`lte`／`gt`／`ge`／`gte` は
`DATE`・`TIMESTAMP`・`UUID`・`NUMERIC`・`BYTEA`・`TEXT`（バイト順）列と、
`INTEGER`／`BIGINT`／`REAL`／`DOUBLE PRECISION` 列（JSON 数値のみ。Issue #1183）
を受理する。数値列・`TEXT` の範囲比較は式レーンで束縛され、同じ条件の SQL
`WHERE` と結果集合が一致する——後述「葉（leaf）」節参照）

```json
[{"or": [
  {"column": "lang", "op": "eq", "value": "ja"},
  {"column": "lang", "op": "in", "value": ["en", "fr"]}
]}]
```

追加語彙の例（Issue #1197。SQL の `NOT`・`BETWEEN`・`LIKE`・`IS [NOT] NULL` と
同じ結果集合を返す）:

```json
[
  {"column": "lang", "op": "ne", "value": "ja"},
  {"column": "created", "op": "between", "value": ["2024-01-01", "2024-12-31"]},
  {"column": "path", "op": "like", "value": "%/docs/_%"},
  {"column": "note", "op": "not_null"},
  {"not": {"or": [
    {"column": "lang", "op": "eq", "value": "en"},
    {"column": "note", "op": "is_null"}
  ]}}
]
```

### 葉（leaf）

- `column`（文字列）・`op`（文字列）・`value`（文字列・数値・真偽値、`in`／
  `between` の配列、ARRAY／JSON 列への `eq`／`ne` の配列・オブジェクト、`in` の要素としての
  配列・オブジェクト）の 3 つの
  フィールドのみ。`is_null`／`not_null` は `value` を**持たない**（`null` を含め
  付いていれば `42601`）
- `op` は次の 14 語彙（完全一致。大文字小文字の読み替えなし。`"op":"not"` は
  語彙外で `42601`）:
  - `eq`（一致）・`prefix`（前方一致。従来どおり）
  - `ne`（`NOT col = <値>` と同じ。値のレーンは `eq` と同じ。NULL 行は除外）
  - `like`（`TEXT` 列。文字列のみ。`%`・`_`・`\` をワイルドカード・エスケープと
    して解釈する。列型違反は `22000`、パターン長超過は `54000`、末尾の単独 `\` は `22025`）
  - `between`（`[low, high]` の要素ちょうど 2 個のスカラー配列。違反は `42601`。
    `DATE`／`TIMESTAMP`／`UUID`／`BYTEA`／`NUMERIC` と `INTEGER`／`BIGINT`／`REAL`／
    `DOUBLE PRECISION`（JSON 数値のみ。`>= low AND <= high` の式レーン）。
    `TEXT` 等は SQL の `BETWEEN` と同じく `22000`）
  - `is_null`／`not_null`（`IS NULL`／`IS NOT NULL`。`VECTOR` 列は `22000`）
  - `lt`／`le`／`lte`／`gt`／`ge`／`gte`（範囲比較。`le`/`lte`・`ge`/`gte` は
    それぞれ完全一致の同義語として両方受理する——Issue の受け入れ条件と
    対象ビヘイビア NOSQL-14 とで表記が食い違うため安全側に倒した判断。
    どちらに一本化するかは spec 側のオーナー判断事項）
  - `in`（配列の要素のいずれかと一致。空配列は `42601`、256 要素超は
    `54000`）
- `column` にサーバー側 RLS 述語名相当（`visible`／`visible()`。大文字小文字
  非区別）を指定する経路は `42601`（`or` 分岐の内側を含め再帰的に検査する。
  RLS はサーバー側暗黙適用のみで、クライアントは述語を書けない）
- `eq` は対象列の型に応じたレーンへ振り分ける（Issue #896・NOSQL-17。詳細は
  `docs/design/nosql-typed-json-binding.md`「filter（`eq` の型別レーン）」節
  参照）: `TEXT`（旧来型。値・型不一致は `42601`。insert/update の「TEXT は旧来型
  = `22000`」非対称は filter には適用しない）／`ENUM`（`42601`。語彙外は
  `22P02`）／`BOOLEAN`（`42601`）／`DATE`・`TIMESTAMP`・`UUID`（`42601`。形式・
  範囲は engine 側で検証）／`BYTEA`（base64 の JSON string。`42601`／`54000`。
  復号後 4 MiB 超で `54000`）／`NUMERIC`（数値または数値文字列。`42601`）
- `lt`／`le`／`lte`／`gt`／`ge`／`gte` は `DATE`・`TIMESTAMP`・`UUID`（文字列）・
  `NUMERIC`（数値または数値文字列）・`BYTEA`（base64 の JSON string）・`TEXT`
  （文字列。バイト順の式レーン比較。Issue #1183）・`INTEGER`／`BIGINT`／`REAL`／
  `DOUBLE PRECISION`（JSON 数値。下記）を受理する。`ENUM`／`BOOLEAN`／`VECTOR`／
  `ARRAY`／`JSON`／`JSONB` 列は engine 側の「範囲比較非対応列」判定（`22000`）へ
  委譲する
- `in` は `TEXT`／`ENUM`（文字列配列）・`DATE`／`TIMESTAMP`／`UUID`（文字列配列）・
  `NUMERIC`（数値または数値文字列の配列）・`BYTEA`（base64 の JSON string の
  配列）・`INTEGER`／`BIGINT`／`REAL`／`DOUBLE PRECISION`（JSON 数値の配列。
  非数値要素は `42601`。SQL の数値リテラル `col IN (1, 2)` と同じく
  `col = 1 OR col = 2` の式レーンへ展開し、要素 1 個は平坦化する。Issue #1356）・
  `ARRAY`（JSON 配列の配列。正規直列化して配列等価で照合）・`JSON`／`JSONB`（JSON
  オブジェクトか配列の配列。Issue #1429）のみ受理する。ARRAY／JSON 列へのスカラー要素は
  `42601`、要素数 256 超・配列要素数の上限超過は `54000`。他の列型（`BOOLEAN`／`VECTOR`）は engine 側の「IN 非対応列」判定
  （`22000`）へ委譲する
- `INTEGER`／`BIGINT`／`REAL`／`DOUBLE PRECISION` 列への `eq`・範囲比較は
  JSON 数値のみ受理し（文字列・真偽値は型不一致）、式レーン
  （`udf_call::bind_expr`）で束縛する（Issue #1183）。`BIGINT` の |値| が
  2^53 を超える場合（JSON リテラル・格納値とも）は `22003`（`NumericOutOfRange`。HTTP は `400`）。`TEXT` の範囲比較も
  式レーン（バイト順）で受理する
- `prefix` は従来どおり `TEXT` 列限定（他の列型は `22000`）
- `in` は列型に関わらず対応する場合のみ受理する（対象外の列型は `22000`）
- 未知列、および範囲比較・`prefix` に対する `VECTOR`／`ARRAY`／`JSON`／`JSONB` 列拒否
  （`22000`）は `engine::declarative_filter` の既存契約をそのまま透過する

### グループ（`not`）

- `{"not": <要素>}` の形のみ許可する（キーは `not` 1 つ、値はオブジェクトで、
  葉・`or` グループ・入れ子の `not` のいずれか）。違反は `42601`
- 否定は**葉まで押し下げて**束縛する（De Morgan。`or` 群の上に否定を置くと
  NULL 行が UNKNOWN から真へ反転する fail-open になるため）。結果は SQL の
  `NOT ( ... )` と一致する。内側の葉の RLS 述語名検査も `not` を貫通する
- ネスト深さは `or` と共有して数える（上限 32。超過は `54000`）
- JSON 上の葉の数で事前検査するため、数値列の `between`／`ne`／`not eq` のように
  展開で 1 葉が 2 葉になる場合、JSON 上で 256 葉ちょうどのとき engine の事後検査
  だけが `54000` になりうる（拒否側に倒れる既知の差分）

### グループ（`or`）

- `{"or": [<要素>, ...]}` の形のみ許可する。`or` 以外のキーが混在する・`or`
  の値が配列でない・空配列はいずれも `42601`
- 各分岐は葉または入れ子の `or` グループ 1 つ。分岐が 1 つだけの場合は
  親の `AND` 列へ平坦化する（`{"or": [X]}` は `X` と等価）
- ネスト深さの上限は 32（超過は `54000`）。HTTP 経由では JSON 自体の深さ上限
  16（NOSQL-8）が先に効くため、実際に 32 段の `or` へ届くのは engine の
  `sql::declarative_predicate` API を直接呼び出す経路に限られる

### 上限（`Vec` 確保より前に検査する）

- 葉（`Leaf`）の総数: 256 個まで（超過は `54000`）
- `or` のネスト深さ: 32 段まで（超過は `54000`）
- `in` の要素数: 256 個まで（超過は `54000`。空配列は `42601`）

検証コード: `crates/wire-server/tests/nosql7_filter_mapping.rs`（`eq`／`prefix`・
`AND` のみの既存回帰）・`crates/wire-server/tests/nosql14_filter_operators.rs`
（範囲比較・`IN`・`OR`。Issue #945）。

**`update`／`delete` の `filter`（述語形）における対応範囲**: `search`／`scan`／
`aggregate` と同じ語彙（`eq`／`ne`／`prefix`／`like`／範囲比較 6 語彙／`in`／
`between`／`is_null`／`not_null`、それらを包む `not`・`or` グループ、`AND` 結合）を
受理する（Issue #1356。数値列〔`INTEGER`／`BIGINT`／`REAL`／`DOUBLE PRECISION`〕の
`eq`／`ne`／`between`／範囲比較／`in` を含む）。SQL の述語形 `UPDATE`／`DELETE`
（SQL-19）と同一の構文形（`WherePredicate`）へ写像するため、同じ述語は同じ結果集合・
同じ `wire_code` になり、SQL⇄NoSQL の台帳照合（`23505`／`22023`）も成立する。
`ARRAY`／`JSON`／`JSONB` 列の `eq`／`ne`／`in` も同じ構文形で受理する（Issue #1410）。
`in` の要素は、ARRAY 列では JSON 配列、JSON／JSONB 列では JSON オブジェクトか配列
（それ以外の要素は `42601`、要素数 256 超・配列要素数の上限超過は `54000`）。値は
サーバーの正規直列化（text[] は `{"a","b"}`、JSON はキー昇順・空白なし）でリテラル化
するため、SQL 側のリテラルが同じ綴りのときに台帳照合が `23505` になり、綴りが違えば
`22023`（拒否側）になる。`search`／`scan`／`aggregate` の `filter` も ARRAY／JSON 列の `in` を
同じ写像で受理し、SQL の `SELECT ... WHERE col IN (...)` と同じ結果集合になる
（Issue #1429。検証は `nosql14_query_composite_in_filter.rs`）。述語の葉の上限（256。超過は `54000`）は変わらない。
数値列の `in` は JSON 上で 1 葉として事前検査されるが engine の事後検査は展開後の
式を 1 個ずつ数えるため、他に葉があり `in` が 256 要素ちょうどのとき NoSQL だけが
`54000` になりうる（拒否側に倒れる既知の差分）。実装は
[`filter::bind_filter_where_predicates`](../src/http/query/filter.rs)、検証コードは
`crates/wire-server/tests/nosql12_predicate_dml_numeric_filter.rs`・
`nosql12_predicate_dml_composite_filter.rs`・`nosql14_query_composite_in_filter.rs`・
`nosql12_update_delete.rs`。

## `explain`

`explain: true` は `search`（`vector`・`plan` いずれも）・`scan`・`aggregate`
（`group_by`／`having` の有無を問わない）で受理し、検索・走査・集計の本体を
実行せず SQL 表層の対応する `EXPLAIN` 文と同一内容の `QUERY PLAN` を返す
（`vector` 指定 `search`・`scan`・`aggregate` は Issue #948・NOSQL-16・SQL-27、
`plan` 指定 `search` は TASK-186・NOSQL-10・Issue #765）。索引の構築・
ルックアップ・キャッシュ消費・行走査・書き込みはいずれの op でも一切行わない。

要求例（`plan` 指定 `search`）:

```json
{"op": "search", "table": "docs", "plan": "find content", "limit": 10,
 "explain": true}
```

要求例（`vector` 指定 `search`）:

```json
{"op": "search", "table": "docs", "vector": [0.1, 0.2, 0.3, 0.4], "limit": 10,
 "explain": true}
```

要求例（`scan`）:

```json
{"op": "scan", "table": "docs", "limit": 10, "explain": true}
```

要求例（`aggregate`）:

```json
{"op": "aggregate", "table": "docs",
 "aggregates": [{"fn": "count", "column": "*"}], "explain": true}
```

応答例（`200`）:

```json
{"explain": ["<QUERY PLAN の行>", "..."]}
```

- `vector`・`plan` 同時指定＋`explain: true` → `42601`
- `vector`・`plan` 両方欠落＋`explain: true` → `42601`
- `insert`／`update`／`delete` への `explain` はいずれもスキーマが宣言しない
  未知キーとして `42601`
- `explain` が非 bool → `42601`

検証コード: `crates/wire-server/tests/nosql10_explain.rs`（`plan` 指定
`search` の網羅的カバレッジ）・`crates/wire-server/tests/
nosql16_explain_targets.rs`（`vector` 指定 `search`・`scan`・`aggregate` の
網羅的カバレッジ）・`wire_explain.rs`。

## 応答スキーマ

`search`（`explain` なし）／`scan`／`aggregate` 成功時は共通形:

```json
{"columns": [{"name": "id", "type": "numeric"}, {"name": "lang", "type": "text"}],
 "rows": [[1, "ja"], [2, "en"]],
 "row_count": 2}
```

- キー順固定（`columns` → `rows` → `row_count`）・空白なし
- `scan` のキーセット要求（`after` 指定）だけ、`row_count` の後ろに `next_cursor`
  （文字列または `null`）が付く（[キーセットページング](#キーセットページングafternext_cursor)）
- `row_count` は常に `rows` の長さ
- `columns[].type` は列型ごとの名前を返す（Issue #896・NOSQL-17。SQL 表層
  `RowDescription`（Issue #895）の OID 写像とは**独立**の対応表——SQL wire
  側は後方互換のため多くの新型を `text`（OID 25）へ丸めるが、NoSQL の JSON
  API は型情報をそのまま伝える）: 疑似列 `id`／式項目は `"numeric"`／
  `"text"`（wire 側と一致）、それ以外は `"text"`／`"vector"`／`"integer"`／
  `"bigint"`／`"real"`／`"double precision"`／`"boolean"`／`"date"`／
  `"timestamp"`／`"numeric"`／`"uuid"`／`"bytea"`／`"json"`／`"jsonb"`／
  `"enum"`／`"text[]"`／`"boolean[]"`（列型に対応）。値そのものは常に
  native JSON（配列・数値・真偽値・文字列）で返し、値表現を型名に合わせて
  文字列化してはいない
- `BIGINT` の値（`Cell::SignedInteger`）は `±(2^53-1)` を超える場合のみ
  JSON 文字列で送出する（Issue #896。JS 系クライアントの `JSON.parse` に
  よる精度誤解を防ぐ。`id`／`COUNT` の値表現は不変のまま TASK-185 の担当）
- `Cell::Vector` は `[1,2.5]` のような JSON 数値配列として返る
- 非有限（`NaN`／`±Infinity`）な浮動小数は `null` に丸めず内部エラーとして
  fail-closed に拒否する（通常は engine 側の評価時点で `22000` になり到達しない）

`insert`・`upsert`・`explain: true` の応答形は前節の専用形（`{"inserted",...}`／`{"upserted",...}`／
`{"explain":[...]}`）を参照。

検証コード: `crates/wire-server/tests/nosql11_response_schema.rs`。

## SQL ↔ NoSQL 対応表

| SQL | NoSQL |
| --- | --- |
| `SELECT id, lang FROM docs ORDER BY embedding <=> '[0.1,0.2,0.3,0.4]' LIMIT 10` | `search` + `vector` + `columns` |
| `SELECT id FROM docs ORDER BY HYBRID(embedding, '[1.0,0.0]', body, 'alpha') LIMIT 3` | `search` + `vector` + `hybrid.text`（疎側列は `body` 固定） |
| `SELECT id FROM docs ORDER BY HYBRID(embedding, '[1.0,0.0]', body, 'alpha', k1 => 1.5, window => 10) LIMIT 3` | `search` + `vector` + `hybrid.text` + `hybrid.k1`／`hybrid.window`（`b`・`rrf_k`・`weights` も同様） |
| `SELECT id FROM docs ORDER BY embedding <#> '[0.1,0.2,0.3,0.4]' LIMIT 10` | `search` + `vector` + `"metric":"ip"` |
| `SELECT id FROM docs USING PLAN('find content') LIMIT 10` | `search` + `plan` |
| `... LIMIT n USING MODE 'recall'` | `"mode":"recall"` |
| `WHERE lang = 'ja'` | `filter` 要素 `{"op":"eq",...}` |
| `WHERE lang LIKE 'j%'` | `filter` 要素 `{"op":"prefix",...}` |
| `EXPLAIN SELECT id FROM docs USING PLAN('find content') LIMIT 10` | `search` + `plan` + `"explain":true` |
| `EXPLAIN SELECT id FROM docs ORDER BY embedding <=> '[0.1,0.2,0.3,0.4]' LIMIT 10` | `search` + `vector` + `"explain":true`（Issue #948） |
| `SELECT id, lang FROM docs WHERE lang = 'ja' LIMIT 10`（広域取得 SQL-15） | `scan` |
| `EXPLAIN SELECT id FROM docs LIMIT 10` | `scan` + `"explain":true`（Issue #948） |
| `SELECT id, lang FROM docs ORDER BY lang DESC LIMIT 10`（スカラー `ORDER BY`。SQL-25 (a)） | `scan` + `sort`（Issue #946・NOSQL-15） |
| `SELECT id, lang FROM docs LIMIT 10 OFFSET 20`（広域取得 `OFFSET`。SQL-25 (b)） | `scan` + `offset`（Issue #947・NOSQL-15） |
| `SELECT COUNT(*), SUM(id) FROM docs` | `aggregate` |
| `SELECT lang, COUNT(*) FROM docs GROUP BY lang HAVING count >= 2` | `aggregate` + `group_by` + `having` |
| `SELECT lang, COUNT(*) FROM docs GROUP BY lang ORDER BY count DESC LIMIT 10000 OFFSET 1`（SQL-25 (a)(b)） | `aggregate` + `group_by` + `sort` + `offset`（Issue #1198・NOSQL-15。`limit` 相当のキーは無く、`LIMIT` は SQL 側のグループ数上限と同値で対応） |
| `EXPLAIN SELECT COUNT(*) FROM docs` | `aggregate` + `"explain":true`（Issue #948） |
| `INSERT INTO docs (id, embedding, lang) VALUES (1, '[0.1,0.2,0.3]', 'ja') USING OPERATION_ID 'op-1'` | `insert` + `operation_id` |
| `INSERT INTO docs (id, lang) VALUES (1, 'en') ON CONFLICT (id) DO UPDATE SET lang = EXCLUDED.lang USING OPERATION_ID 'op-1'` | `upsert` + `on_conflict: {"columns":["id"],"do":"update","set":["lang"]}` + `operation_id`（同一実行器・同一台帳キー空間。Issue #2087） |
| `INSERT INTO docs (id, lang) VALUES (1, 'en') ON CONFLICT (id) DO NOTHING` | `upsert` + `on_conflict: {"columns":["id"],"do":"nothing"}` |
| `UPDATE docs SET lang = 'en' WHERE id = 1 USING OPERATION_ID 'op-1'` | `update` + `where.id` + `operation_id`（結線済み。同一実行器・同一台帳キー空間） |
| `UPDATE t SET v = 'x' WHERE a = 'k' AND b = 1 USING OPERATION_ID 'op-1'`（複合 PRIMARY KEY `(a, b)`） | `update` + `where: {"a": "k", "b": 1}` + `operation_id`（PK の等価述語。同一実行器・同一台帳キー空間。Issue #2201） |
| `UPDATE docs SET lang = 'en' WHERE lang = 'ja' USING OPERATION_ID 'op-1'` | `update` + `filter` + `operation_id`（結線済み。同一実行器・同一台帳キー空間。Issue #1062） |
| `DELETE FROM docs WHERE id = 1 USING OPERATION_ID 'op-1'` | `delete` + `where.id` + `operation_id`（結線済み。同一実行器・同一台帳キー空間） |
| `DELETE FROM t WHERE a = 'k' AND b = 1 USING OPERATION_ID 'op-1'`（複合 PRIMARY KEY `(a, b)`） | `delete` + `where: {"a": "k", "b": 1}` + `operation_id`（Issue #2201） |
| `DELETE FROM docs WHERE lang = 'ja' USING OPERATION_ID 'op-1'` | `delete` + `filter` + `operation_id`（結線済み。同一実行器・同一台帳キー空間。Issue #1062） |
| `CREATE TABLE docs (embedding VECTOR(3), lang TEXT)` | `create_table` + `columns`（Issue #910。同一実行器） |
| `CREATE TABLE posts (tags TEXT[8], price NUMERIC(10,2), mood mood)` | `create_table` + `columns`（`type:"array"`＋`element_type`／`max_len`、`numeric`、`enum`。Issue #1409。同一実行器・同一カタログ表現） |
| `FOREIGN KEY (parent_id) REFERENCES parents (id) ON DELETE CASCADE ON UPDATE SET NULL` | `constraints[kind=foreign_key].references.on_delete`／`on_update`（Issue #1148。同一実行器） |
| `CHECK (price > 0)` | `constraints[kind=check].predicate`（Issue #1199。同一実行器） |
| `ALTER TABLE docs ADD COLUMN note TEXT` | `alter_table` + `add_column`（Issue #910。同一実行器） |
| `ALTER TABLE docs ADD COLUMN n INTEGER NOT NULL DEFAULT 0` | `alter_table` + `add_column`（`not_null`／`default`。Issue #1338。同一実行器） |
| `DROP TABLE docs` | `drop_table`（Issue #910。同一実行器） |

対応の無いもの（NoSQL 側に受理形が存在しない。実際の応答は語彙外 `op` として
`0A000`、または未知キーとして `42601`）:

- `HINT ORDER(...)` によるソフトブースト
- UDF 呼び出し・`CREATE FUNCTION`
- `SET`（`search_mode` 等のセッション変数設定）
- 定数のみの `SELECT`
- `aggregate` への `limit`（`GROUP BY ... LIMIT n` 相当。`sort`／`offset` は
  Issue #1198 で対応済みだが、`limit` 相当のキーは未対応）
- `ON CONFLICT ON CONSTRAINT`、`DO UPDATE ... WHERE`、`EXCLUDED.<col>` 以外の式を使う `SET`（加算式・定数・`DEFAULT` 等）、
  対象を省略した `ON CONFLICT DO NOTHING`、`upsert` の `RETURNING`（NoSQL に対応するキーが無く、未知キーとして `42601`）
- `INSERT` のファイル形（`path`／`body` 列指定の増分インデックス投入）
- `GROUP BY` への `LIMIT` の付与（`ORDER BY` は `aggregate` の `sort` で対応済み）
- `ALTER TABLE ... ALTER COLUMN TYPE` 相当の op（`alter_table` に語彙なし。別論点）
- `alter_table` での `CHECK` の追加・削除、算術式を含む `CHECK` 述語、列制約形の既定名（Issue #1199 の対象外）
- `CREATE VIEW`／`DROP VIEW`（NOSQL-13 の対象外）
- `FOREIGN KEY` の `MATCH {SIMPLE|FULL}`／`[NOT] DEFERRABLE`／
  `INITIALLY {DEFERRED|IMMEDIATE}` 句（NoSQL `references` に対応キーが無い。
  Issue #1148 の対象外。列リスト形の `SET NULL (col, ...)`／
  `SET DEFAULT (col, ...)` も同様に SQL 表層でも未実装）

逆方向（NoSQL にあって SQL に対応形がないもの）は無い。

検証コード: `crates/wire-server/tests/nosql3_scan_wire_parity.rs`・
`nosql4_5_aggregate_wire_parity.rs`・`wire_using_plan.rs`・
`wire_insert_operation_id.rs`・`crates/engine/tests/default_preset.rs`。
本対応表の 10 ケース（search-1〜5・scan-1・agg-1〜4）は無改造 `psql`（SQL
表層）と無改造 HTTP クライアント（NoSQL 表層）の双方を実バイナリ経由で
実行して列名・型・行集合の一致を検証する層 B `three_client_http_e2e.rs`
（Issue #779。`make e2e-three-client-http`）でも固定している。

### 行セキュリティポリシーの適用

SQL の `CREATE POLICY` で定義した利用者ポリシー（RLS-13）は、NoSQL の各 op にも SQL と同じ規則で効く
（同じ実行器を共有し、第 2 の評価器は無い。テナント境界が常に先で、ポリシーはその内側で行を狭めるだけ）。

- 読み取り（`scan`・`search`〔`vector`〕・`aggregate`。主キー等値の点取得を含む）: `SELECT` の `USING`
  を通る行だけが対象。除外された行は存在しない行と区別できない（件数・集計・`explain` にも含めない）
- 書き込み（`insert`・`upsert`・`update`・`delete`。単一行形・述語形・`mode: "partitioned"`）: `USING` で対象行を
  選び、書く行は `WITH CHECK` を満たす必要がある。違反は `42501`（403）。`where` 単一行形で隠れた行を
  指すと、存在しない `id` を指したときと同じ応答（`updated: 0`／`deleted: 0`）になる
- 適用表への `search` + `plan` は、SQL の `USING PLAN` と同じく辞書構築を拒否する（fail-closed。
  現状は内部エラー分類の `XX000`・500。表名・ポリシー名は応答に含めない）
- NoSQL からポリシーを定義・変更する手段は無い（`create_policy` は語彙外の `0A000`、`alter_table` の
  行セキュリティ用キーは閉じたスキーマで `42601`）。`row_security` は常に on で、HTTP の主体は
  ロール未束縛（所有者除外・`BYPASSRLS` は効かない）
- `upsert` の `ON CONFLICT` も SQL と同じ実行器・同じ規則で評価する（規則の詳細は
  `docs/design/row-security-policy-composition.md` 参照）。提案行には `INSERT` 側の `WITH CHECK` が、
  `DO UPDATE` の既存行には `UPDATE`／`SELECT` 側の `USING` が、更新後の行には `WITH CHECK` がかかり、
  違反は `42501`。HTTP の `upsert` とポリシーを組み合わせた結合テストは現状無い
- 一意性はテナント内で判定するため、ポリシーで見えない同テナントの行と `id` が衝突する `insert` は
  `23505` になる（他テナントの行とは衝突しない）。`upsert` では衝突対象以外の制約で同じ扱いになる

検証コード: `crates/wire-server/tests/http_nosql/rls13_nosql_policy.rs`。

## エラー応答

本節の数値・文言は spec 由来の閾値ではなく、`crates/wire-server/src/http/
status.rs`（`wire_code` → HTTP ステータスの射影）・`error_body.rs`（JSON 本文
エンコーダ）・`response.rs`（ステータス行・ヘッダ）を単一情報源とする実装
既定値である（ERR-4・ERR-5 ポインタ）。表とコードの一致は
`tests/nosql_api_doc.rs` が機械検証する。

### 本文仕様

通常応答の本文形（`http::error_body::encode`）:

```json
{"wire_code": "XX000", "code": "INTERNAL_ERROR", "message": "internal error"}
```

- 実際にはトップレベルが `{"error": { ... }}` で包まれる。上の例はキー順・値の
  固定を示すための `error` オブジェクトの中身のみの抜粋であり、下記の
  golden 例が実際のトップレベル形を示す
- キー順は `wire_code` → `code` → `message` →（緊急応答時のみ）`data` に固定。
  空白を含まないコンパクト形・改行を含まない 1 行（0x20 未満のバイトを一切
  含まない）
- `code` は `ErrorClass::label()`（`SCREAMING_SNAKE_CASE`。人間可読な補助
  ラベルであり、契約として確定しているのは `wire_code` のみ）
- エスケープ規則: `"`・`\`・U+0000〜U+001F のみをエスケープする。
  `\b`／`\t`／`\n`／`\f`／`\r` はよく使う短縮形、それ以外の一般制御文字は
  小文字 `\u00xx`。非 ASCII（日本語・補助面文字を含む）・U+007F は
  エスケープせず UTF-8 のまま透過する
- `message` の契約: 固定の英語文言、または内部エラー時に固定文言へ
  差し替えられた `WireError` 由来の値のみ（長さ上限あり）。他テナントの
  データ・存在情報・内部詳細を含まない（存在オラクルを提供しない）。
  利用者は `message` の具体的な文言そのものを契約として依存しないこと
- 通常応答は `data` キーを**決して**含まない。緊急応答専用の
  `encode_may_be_committed` と本文組み立てが構造的に分離されている
  （[緊急応答の `data`](#緊急応答の-data) を参照）。例外は分割実行 DML の `VD001`・`VD002`
  （専用の `encode_partitioned`）で、`data` は `{"committed": <n>, "operation_id": "<id>"}`
  の 2 キーだけを持つ（自テナントで commit 済みの件数と、クライアントが指定した
  `operation_id`。他テナントの情報・テーブル名・内側のメッセージは載せない）

golden 例（`ErrorClass::InternalError`・`message="internal error"` から
`error_body::encode`／`encode_may_be_committed` が実際に返す本文。
バイト単位で一致することをテストが固定する）:

```json
{"error":{"wire_code":"XX000","code":"INTERNAL_ERROR","message":"internal error"}}
```

```json
{"error":{"wire_code":"XX000","code":"INTERNAL_ERROR","message":"internal error","data":{"state":"may_be_committed"}}}
```

### ステータス行・ヘッダ

```text
HTTP/1.1 400 Bad Request
Content-Type: application/json; charset=utf-8
Content-Length: <本文バイト長>
Connection: close
Date: <IMF-fixdate>
```

- `Content-Type` は常に `application/json; charset=utf-8`
- `Content-Length` は本文の実バイト長（`Content-Type` と同じく必須固定ヘッダ）
- `Connection: close` を常に付ける（1 応答ごとに接続を閉じる。
  [転送路の共通規則](#転送路の共通規則)参照）
- `Date` は RFC 9110 IMF-fixdate。システムクロックが `UNIX_EPOCH` より前の
  異常値を指す場合でも応答送出自体は止めず、`UNIX_EPOCH` 相当へ fail-closed
  に縮退する（可用性を優先し `Date` の正確性を犠牲にする設計判断）
- `401`（`AuthRequired`／`AuthInvalid`）応答のみ、RFC 9110 §11.6.1 が要求する
  認証チャレンジとして `WWW-Authenticate: Bearer` を追加する。他のステータス
  では付与しない
- 射影表の値域（`{400, 401, 403, 404, 409, 413, 500, 501, 503}`）外のステータス
  が渡された場合、理由句を捏造せず `500`＋`XX000` 固定本文へ fail-closed に
  縮退する。`ErrorClass` の値域は `#[deny(clippy::wildcard_enum_match_arm)]`
  で網羅性が強制されるため、現状はこの縮退経路自体が到達不能な防波堤

### `wire_code` → HTTP ステータス射影表

「1 つの `wire_code` → 常に 1 つの HTTP ステータス」の方向にのみ 1:1 の射影
であり、逆方向（ステータス → `wire_code`）は 1:1 ではない（例えば `400` は
27 分類が共有する）。

| `wire_code` | `code` | HTTP ステータス | 理由句 | NoSQL 表層での主な発生源 |
| --- | --- | --- | --- | --- |
| `08P01` | `PROTOCOL_VIOLATION` | 400 | Bad Request | 要求行・ヘッダ形状違反、未知ターゲットへのアクセス |
| `0LP01` | `INVALID_GRANT_OPERATION` | 400 | Bad Request | NoSQL 表層の実要求からは到達不能（`GRANT`／`REVOKE` は SQL 表層専用。SQL-40） |
| `20000` | `CASE_NOT_FOUND` | 400 | Bad Request | PL/pgSQL の `ELSE` の無い `CASE` 文が不一致（SQL 表層の PL/pgSQL 専用。NoSQL の `op` 語彙からは到達しない）。Issue #2225・SQL-68 |
| `21000` | `CARDINALITY_VIOLATION` | 400 | Bad Request | NoSQL 表層の実要求からは到達不能（スカラーサブクエリは SQL 表層専用。後述） |
| `22000` | `INVALID_INPUT` | 400 | Bad Request | `op` 別スキーマ検証での値の型・形状不正 |
| `22001` | `STRING_DATA_RIGHT_TRUNCATION` | 400 | Bad Request | `VARCHAR(n)` 列への書き込みで文字数が n を超過（Issue #1564。超過部分が半角空白のみなら切り詰めて受理） |
| `22003` | `NUMERIC_OUT_OF_RANGE` | 400 | Bad Request | 集計（`aggregate`）でのオーバーフロー、`CHECK` 制約式の数値あふれ、`BIGINT` が `f64` で正確に表せない値（絶対値が 2^53 超）の拒否 |
| `22004` | `NULL_VALUE_NOT_ALLOWED` | 400 | Bad Request | SQL 表層の `jsonb_build_object` のキーが NULL。NoSQL の `op` 語彙からは到達しない。Issue #1599 |
| `22007` | `INVALID_DATETIME_FORMAT` | 400 | Bad Request | `DATE`／`TIMESTAMP` リテラルの書式違反（`insert`／`update`／`filter`。Issue #1187） |
| `22008` | `DATETIME_FIELD_OVERFLOW` | 400 | Bad Request | `DATE`／`TIMESTAMP` リテラルの範囲外・暦上不正（`update` の `set` 経由） |
| `2200H` | `SEQUENCE_GENERATOR_LIMIT_EXCEEDED` | 400 | Bad Request | `DEFAULT nextval('<SEQUENCE>')` を持つ列を省略した `insert` で、NO CYCLE の SEQUENCE が上限・下限に達した（TABLE-24・Issue #1690。副作用ゼロ。値・SEQUENCE 名は含めない） |
| `22011` | `SUBSTRING_ERROR` | 400 | Bad Request | `insert`／`update` が書き込む行の `CHECK` 制約（TABLE-16・TASK-204）の式評価での `substring`／`substr` の負の長さ（SQL-65） |
| `22012` | `DIVISION_BY_ZERO` | 400 | Bad Request | `insert`／`update` が書き込む行の `CHECK` 制約（TABLE-16・TASK-204）の式評価での 0 除算 |
| `22013` | `INVALID_PRECEDING_OR_FOLLOWING_SIZE` | 400 | Bad Request | ウィンドウのフレーム句のオフセットが負（SQL 表層専用。NoSQL の `op` 語彙からは到達しない）。Issue #1889 |
| `22014` | `INVALID_ARGUMENT_FOR_NTILE_FUNCTION` | 400 | Bad Request | `ntile` の引数が 0 以下（SQL 表層専用。NoSQL の `op` 語彙からは到達しない）。Issue #1884 |
| `22015` | `INTERVAL_FIELD_OVERFLOW` | 400 | Bad Request | `INTERVAL` リテラルのフィールド値が範囲外（数値が `i64` に収まらない・単位換算や累積があふれる）。SQL 表層に加え、NoSQL の INTERVAL 列への `insert`／`update`／`filter` の文字列束縛からも到達する（型束縛は #1583 で対応）。Issue #1579 |
| `22016` | `INVALID_ARGUMENT_FOR_NTH_VALUE` | 400 | Bad Request | `nth_value` の第 2 引数が 0 以下（SQL 表層専用。NoSQL の `op` 語彙からは到達しない）。Issue #1883 |
| `2201B` | `INVALID_REGULAR_EXPRESSION` | 400 | Bad Request | 正規表現パターンの構文誤り（括弧の不整合・量指定の対象不在・回数の範囲外など）。SQL 表層（`~`／`~*`・`SIMILAR TO`）専用で、NoSQL の `op` 語彙からは到達しない。Issue #1786 |
| `2201E` | `INVALID_ARGUMENT_FOR_LOGARITHM` | 400 | Bad Request | `insert`／`update` が書き込む行の `CHECK` 制約の式評価での `ln`／`log` の 0・負の引数（SQL-65） |
| `22023` | `OPERATION_ID_CONTENT_MISMATCH` | 400 | Bad Request | `insert`／`upsert` の `operation_id` 再送時の内容不一致 |
| `22023` | `INVALID_PARAMETER_VALUE` | 400 | Bad Request | 型名の引数が範囲外（`FLOAT(p)` の精度。SQL 表層の DDL では発生し、NoSQL では `search` の `metric` の語彙外でも発生する。Issue #2304・#2243） |
| `22025` | `INVALID_ESCAPE_SEQUENCE` | 400 | Bad Request | `like` op のパターンが末尾の単独 `\`（エスケープの次の文字が無い）で終わる。SQL 表層の `LIKE ... ESCAPE` の不正な ESCAPE 値・末尾エスケープも同じ分類。NoSQL の `like` から到達する。Issue #1779 |
| `22026` | `STRING_DATA_LENGTH_MISMATCH` | 400 | Bad Request | `BIT(n)` 列へ入れる文字列のビット数が宣言長 `n` と異なる。NoSQL の BIT 列への `insert`／`update` の文字列束縛から到達する（文字種の不正は `22P02`）。TABLE-48・Issue #2021 |
| `22033` | `JSON_SUBSCRIPT_INVALID` | 400 | Bad Request | jsonpath の配列添字が不正（strict）。engine の jsonpath 評価器の分類で、SQL 表層へは `jsonb_path_*`（#2185）・`@?`／`@@`（#2186）・`JSON_EXISTS` 等（#2187）で配線済み。NoSQL の `op` 語彙からは到達しない。Issue #2184 |
| `22034` | `MORE_THAN_ONE_SQL_JSON_ITEM` | 400 | Bad Request | SQL/JSON 問い合わせ関数（`JSON_VALUE`・ラッパーなしの `JSON_QUERY`）が単一項目を要する位置で 2 件以上を得た。SQL 表層専用で、NoSQL の `op` 語彙からは到達しない。Issue #2187 |
| `22035` | `NO_SQL_JSON_ITEM` | 400 | Bad Request | `ERROR ON EMPTY` 指定で path の結果が空だった。SQL 表層専用で、NoSQL の `op` 語彙からは到達しない。Issue #2187 |
| `22036` | `NON_NUMERIC_JSON_ITEM` | 400 | Bad Request | jsonpath の項目メソッドが数値・文字列以外に適用された、または変換が範囲外。engine の jsonpath 評価器の分類で、SQL 表層へは `jsonb_path_*`（#2185）・`@?`／`@@`（#2186）・`JSON_EXISTS` 等（#2187）で配線済み。NoSQL の `op` 語彙からは到達しない。Issue #2184 |
| `22038` | `SINGLETON_JSON_ITEM_REQUIRED` | 400 | Bad Request | jsonpath の算術オペランドが単一の数値でない。engine の jsonpath 評価器の分類で、SQL 表層へは `jsonb_path_*`（#2185）・`@?`／`@@`（#2186）・`JSON_EXISTS` 等（#2187）で配線済み。NoSQL の `op` 語彙からは到達しない。Issue #2184 |
| `22039` | `JSON_ARRAY_NOT_FOUND` | 400 | Bad Request | jsonpath の配列アクセサ・`.size()` が配列以外に適用された（strict）。engine の jsonpath 評価器の分類で、SQL 表層へは `jsonb_path_*`（#2185）・`@?`／`@@`（#2186）・`JSON_EXISTS` 等（#2187）で配線済み。NoSQL の `op` 語彙からは到達しない。Issue #2184 |
| `2203A` | `JSON_MEMBER_NOT_FOUND` | 400 | Bad Request | jsonpath のメンバーアクセサがキー欠落（strict）。engine の jsonpath 評価器の分類で、SQL 表層へは `jsonb_path_*`（#2185）・`@?`／`@@`（#2186）・`JSON_EXISTS` 等（#2187）で配線済み。NoSQL の `op` 語彙からは到達しない。Issue #2184 |
| `2203B` | `JSON_NUMBER_NOT_FOUND` | 400 | Bad Request | jsonpath の単項算術・`.abs()` 等が数値以外に適用された。engine の jsonpath 評価器の分類で、SQL 表層へは `jsonb_path_*`（#2185）・`@?`／`@@`（#2186）・`JSON_EXISTS` 等（#2187）で配線済み。NoSQL の `op` 語彙からは到達しない。Issue #2184 |
| `2203C` | `JSON_OBJECT_NOT_FOUND` | 400 | Bad Request | jsonpath のメンバーアクセサ・`.keyvalue()` がオブジェクト以外に適用された（strict）。engine の jsonpath 評価器の分類で、SQL 表層へは `jsonb_path_*`（#2185）・`@?`／`@@`（#2186）・`JSON_EXISTS` 等（#2187）で配線済み。NoSQL の `op` 語彙からは到達しない。Issue #2184 |
| `2203F` | `SQL_JSON_SCALAR_REQUIRED` | 400 | Bad Request | `JSON_VALUE` の結果がスカラーでない（配列・オブジェクト）。SQL 表層専用で、NoSQL の `op` 語彙からは到達しない。Issue #2187 |
| `22P02` | `INVALID_TEXT_REPRESENTATION` | 400 | Bad Request | 値の形式不正: ENUM 列の語彙外ラベル・INTEGER／BIGINT 列への小数／指数表記・BYTEA の不正 base64・NUMERIC／配列／JSON 列の形式不正（`insert`／`update`／`filter`。Issue #1187） |
| `22P03` | `INVALID_BINARY_REPRESENTATION` | 400 | Bad Request | numeric パラメータのバイナリ受信で外部表現（符号・`dscale`・桁群）が不正。SQL 表層（拡張クエリの Bind）専用で、NoSQL の `op` 語彙からは到達しない。Issue #2443 |
| `22P04` | `BAD_COPY_FILE_FORMAT` | 400 | Bad Request | COPY binary 形式（`COPY ... FROM STDIN WITH (FORMAT binary)`）のフレーム不正（署名・フィールド数・フィールド長の不正、入力の途中終了）。SQL 表層（COPY）専用で、NoSQL の `op` 語彙からは到達しない。Issue #1769 |
| `22P05` | `UNTRANSLATABLE_CHARACTER` | 400 | Bad Request | jsonpath リテラルに NUL 文字（`\u0000`・`\x00`）が含まれる。SQL 表層（`jsonb_path_*`）専用で、NoSQL の `op` 語彙からは到達しない。Issue #2185 |
| `23502` | `MISSING_OPERATION_ID` | 400 | Bad Request | `--require-operation-id` の構成での書き込み op の `operation_id` 欠落、または分割実行・`show`／`cancel_partitioned_dml` の `operation_id` 欠落 |
| `23502` | `NOT_NULL_VIOLATION` | 400 | Bad Request | `NOT NULL` 列（TABLE-16・TASK-204）への `insert`／`update` での省略・明示 `null` |
| `25000` | `INVALID_TRANSACTION_STATE` | 400 | Bad Request | NoSQL 表層の実要求からは到達不能（明示トランザクション制御が op 語彙に無い。後述） |
| `25001` | `ACTIVE_SQL_TRANSACTION` | 400 | Bad Request | NoSQL 表層の実要求からは到達不能（同上） |
| `25P01` | `NO_ACTIVE_SQL_TRANSACTION` | 400 | Bad Request | NoSQL 表層の実要求からは到達不能（同上） |
| `25P02` | `IN_FAILED_SQL_TRANSACTION` | 400 | Bad Request | NoSQL 表層の実要求からは到達不能（同上） |
| `2BP01` | `DEPENDENT_OBJECTS_STILL_EXIST` | 400 | Bad Request | NoSQL 表層の実要求からは到達不能（`DROP TABLE`／`DROP VIEW` は SQL 表層専用の DDL。後述） |
| `2F005` | `FUNCTION_EXECUTED_NO_RETURN_STATEMENT` | 400 | Bad Request | PL/pgSQL のスカラー関数が `RETURN` に達せず終わりに到達（SQL 表層の PL/pgSQL 専用。NoSQL の `op` 語彙からは到達しない）。Issue #2225・SQL-68 |
| `3B001` | `INVALID_SAVEPOINT_SPECIFICATION` | 400 | Bad Request | `RELEASE`／`ROLLBACK TO` が存在しない savepoint 名を指した（SQL 表層専用。NoSQL にはトランザクション制御が無く到達不能。Issue #1942・SQL-69） |
| `42601` | `UNSUPPORTED_SQL_SYNTAX` | 400 | Bad Request | JSON 構文エラー、`op` 別スキーマ違反、`tenant_id` 相当値の自己申告 |
| `42701` | `DUPLICATE_COLUMN` | 400 | Bad Request | NoSQL 表層の実要求からは到達不能（`CREATE TABLE`・`ALTER TABLE ADD COLUMN` は op 許可リスト外。後述） |
| `42702` | `AMBIGUOUS_COLUMN` | 400 | Bad Request | `aggregate.sort` が複数一致する出力名を参照したとき到達可能（Issue #1270）。`INNER JOIN`〔SQL-28・RLS-10、Issue #925〕は NoSQL 表層の op 語彙に無い。後述 |
| `42703` | `UNDEFINED_COLUMN` | 400 | Bad Request | NoSQL 表層の実要求からは到達不能（`CREATE INDEX` は op 許可リスト外。後述） |
| `42704` | `UNDEFINED_OBJECT` | 400 | Bad Request | 未登録の ENUM 型名（`create_table`／`alter_table`。Issue #2306）で到達可能。`DROP INDEX` 由来は op 許可リスト外 |
| `42710` | `DUPLICATE_OBJECT` | 400 | Bad Request | NoSQL 表層の実要求からは到達不能（`ALTER TABLE ... ADD CONSTRAINT` は SQL 表層専用。後述） |
| `42712` | `DUPLICATE_ALIAS` | 400 | Bad Request | 結合 DML（`UPDATE ... FROM`／`DELETE ... USING`。SQL-53 (b)・Issue #3297）の公開名重複。NoSQL 表層に該当する op が無く到達しない（網羅性のための射影規則） |
| `42723` | `DUPLICATE_FUNCTION` | 400 | Bad Request | NoSQL 表層の実要求からは到達不能（`CREATE FUNCTION` は SQL 表層専用。後述） |
| `42725` | `AMBIGUOUS_FUNCTION` | 400 | Bad Request | NoSQL 表層の実要求からは到達不能（名前だけの `DROP FUNCTION` の候補曖昧は SQL 表層専用。Issue #1917） |
| `42803` | `GROUPING_ERROR` | 400 | Bad Request | 式索引の式に集計関数がある（SQL 表層専用。NoSQL の `op` 語彙からは到達しない）。Issue #1647 |
| `42804` | `DATATYPE_MISMATCH` | 400 | Bad Request | NoSQL 表層の実要求からは到達不能（`CASE`／`COALESCE`／`NULLIF`・集合演算・`INNER JOIN` の結合キー型不一致〔SQL-28・RLS-10、Issue #925〕・式層の演算子／関数引数の型不一致〔Issue #1186〕のいずれも SQL 表層専用。後述） |
| `42809` | `WRONG_OBJECT_TYPE` | 400 | Bad Request | NoSQL 表層の実要求からは到達不能（`DROP TABLE`／`DROP VIEW`・ビューへの書き込みは SQL 表層専用の DDL。後述） |
| `42830` | `INVALID_FOREIGN_KEY` | 400 | Bad Request | `create_table.constraints[kind=foreign_key].references.on_delete`／`on_update`（Issue #1148）が宣言時に常に失敗する組み合わせ（`NOT NULL` 列への `set_null`・DEFAULT の無い `NOT NULL` 列への `set_default` 等） |
| `42846` | `CANNOT_COERCE` | 400 | Bad Request | 明示の `CAST` で型の組に変換の対応が無い（SQL 表層専用。NoSQL の `op` 語彙からは到達しない）。Issue #1590 |
| `42883` | `UNDEFINED_FUNCTION` | 400 | Bad Request | `aggregate` の `sum`／`avg` を `DATE`／`TIMESTAMP` 列に指定した場合（SQL-26、Issue #1186）、または `sum`／`avg`（TEXT 以外は `min`／`max` も）を非数値型（TEXT・BOOLEAN・BYTEA・JSON・ARRAY・UUID・ENUM・VECTOR）の列に指定した場合（Issue #1349。未知関数・非決定的関数の呼び出しは SQL 表層専用で到達しない） |
| `428C9` | `GENERATED_ALWAYS` | 400 | Bad Request | `GENERATED ALWAYS AS IDENTITY` 列へ値を書こうとした（TABLE-24・Issue #1695） |
| `42939` | `RESERVED_NAME` | 400 | Bad Request | 予約名（`pg_` 接頭辞）の SCHEMA 名を指定した（TABLE-27・Issue #1713。NoSQL 表層からは到達しない） |
| `42P02` | `UNDEFINED_PARAMETER` | 400 | Bad Request | 拡張クエリプロトコル（SQL 表層）の Parse で COPY 文に `$n` を置いた。NoSQL の `op` 語彙からは到達しない。Issue #1759 |
| `42P10` | `INVALID_COLUMN_REFERENCE` | 400 | Bad Request | `upsert` の `on_conflict.columns` が主キー・UNIQUE 制約のどれとも一致しない（`ON CONFLICT` 衝突対象の束縛は SQL 表層と共通。`insert` は `on_conflict` を持たない） |
| `42P13` | `INVALID_FUNCTION_DEFINITION` | 400 | Bad Request | NoSQL 表層の実要求からは到達不能（`CREATE FUNCTION ... RETURNS` の型検査は SQL 表層専用。後述） |
| `42P15` | `INVALID_SCHEMA_DEFINITION` | 400 | Bad Request | 要素つき `CREATE SCHEMA` の要素が、作成中の SCHEMA とは別の SCHEMA で修飾された名前を作ろうとした（TABLE-27・Issue #3286。NoSQL 表層からは到達しない） |
| `42P16` | `INVALID_TABLE_DEFINITION` | 400 | Bad Request | `create_table.constraints` に `primary_key` を 2 個以上指定した場合（名前付きを含む。TABLE-22 (d)、Issue #1412・#1437。`ALTER TABLE ... ADD PRIMARY KEY` の重複宣言は SQL 表層専用。後述） |
| `42P17` | `INVALID_OBJECT_DEFINITION` | 400 | Bad Request | 式索引の式が IMMUTABLE 相当でない（SQL 表層専用。NoSQL の `op` 語彙からは到達しない）。Issue #1647 |
| `42P18` | `INDETERMINATE_DATATYPE` | 400 | Bad Request | 拡張クエリプロトコル（SQL 表層）の Parse で `$n` の型を決められない。NoSQL の `op` 語彙からは到達しない。Issue #1546 |
| `42P19` | `INVALID_RECURSION` | 400 | Bad Request | `WITH RECURSIVE` の再帰構造の違反（SQL 表層専用。NoSQL の `op` 語彙からは到達しない）。SQL-35、Issue #1869 |
| `42P20` | `WINDOWING_ERROR` | 400 | Bad Request | 式索引の式にウィンドウ関数がある（SQL 表層専用。NoSQL の `op` 語彙からは到達しない）。Issue #1647 |
| `42P21` | `COLLATION_MISMATCH` | 400 | Bad Request | 式の明示的な `COLLATE` 同士の食い違い（SQL 表層専用。NoSQL の `op` 語彙からは到達しない）。Issue #2190 |
| `42P22` | `INDETERMINATE_COLLATION` | 400 | Bad Request | 暗黙の照合の衝突を照合が必要な演算が消費した（SQL 表層専用。NoSQL の `op` 語彙からは到達しない）。Issue #2190 |
| `44000` | `WITH_CHECK_OPTION_VIOLATION` | 400 | Bad Request | NoSQL 表層の実要求からは到達不能（ビューへの書き込みは SQL 表層のみ。ビューの `WITH CHECK OPTION`〔TABLE-43〕違反。後述） |
| `54001` | `STATEMENT_TOO_COMPLEX` | 400 | Bad Request | `GROUP BY` のグルーピングセットの展開後セット数・入れ子の上限超過（SQL 表層専用。NoSQL の `op` 語彙からは到達しない）。Issue #1821・SQL-59 |
| `54011` | `TOO_MANY_COLUMNS` | 400 | Bad Request | `CUBE` の要素数の上限超過（SQL 表層専用。NoSQL の `op` 語彙からは到達しない）。Issue #1821・SQL-59 |
| `54023` | `TOO_MANY_ARGUMENTS` | 400 | Bad Request | `GROUPING()` の引数が 31 個、または関数呼び出しの引数が 100 個を超えた（SQL 表層専用。NoSQL の `op` 語彙からは到達しない）。Issue #1823・SQL-59、Issue #1910・SQL-65 |
| `P0001` | `RAISED_EXCEPTION` | 400 | Bad Request | PL/pgSQL の `RAISE EXCEPTION`（SQL 表層の PL/pgSQL 専用。NoSQL の `op` 語彙からは直接到達しない。利用者が `ERRCODE` で指定した SQLSTATE は SQL の wire でだけ `C` に出る）。Issue #2227・SQL-70 |
| `P0003` | `TOO_MANY_ROWS` | 400 | Bad Request | PL/pgSQL の `INTO STRICT`（および DML の `RETURNING INTO`）が 2 行以上（SQL 表層の PL/pgSQL 専用。NoSQL の `op` 語彙からは到達しない）。Issue #2225・SQL-68 |
| `28000` | `AUTH_REQUIRED` | 401 | Unauthorized | `Authorization` ヘッダ欠落 |
| `28P01` | `AUTH_INVALID` | 401 | Unauthorized | トークン形式不正・失効・セッション未存在 |
| `25006` | `READ_ONLY_SQL_TRANSACTION` | 403 | Forbidden | 読み取り専用トランザクション内で書き込み系の文を実行した（SQL 表層専用。NoSQL にはトランザクション制御が無く到達不能。Issue #1934・ERR-6） |
| `42501` | `FORBIDDEN_TENANT_MISMATCH` | 403 | Forbidden | DDL 実行権限の不足、または `insert`／`upsert`／`update` が行セキュリティポリシーの `WITH CHECK` に違反した（RLS-13。`code` は補助ラベルで、ポリシー違反も同じ値。応答に行の値・テナント ID・ポリシーの内容は含めない。後述「行セキュリティポリシーの適用」） |
| `34000` | `INVALID_CURSOR_NAME` | 404 | Not Found | NoSQL 表層の実要求からは到達不能（カーソル〔`DECLARE`／`FETCH`／`CLOSE`〕は SQL 表層専用で op 許可リストに無い。後述） |
| `3F000` | `INVALID_SCHEMA_NAME` | 404 | Not Found | 呼び出し元テナントに存在しない SCHEMA を指した（TABLE-27・Issue #1713。他テナントの名前も同じ応答。NoSQL 表層からは到達しない） |
| `42P01` | `TABLE_NOT_FOUND` | 404 | Not Found | 未定義テーブルへの `search`／`scan`／`aggregate`／`insert` |
| `P0002` | `ROW_NOT_FOUND` | 404 | Not Found | NoSQL 表層の実要求からは到達不能（対応する op が許可リストに無い。後述） |
| `P0002` | `NO_DATA_FOUND` | 404 | Not Found | PL/pgSQL の `INTO STRICT` が 0 行（`wire_code` は `ROW_NOT_FOUND` と共有。SQL 表層の PL/pgSQL 専用で NoSQL の `op` 語彙からは到達しない）。Issue #2225・SQL-68 |
| `23503` | `FOREIGN_KEY_VIOLATION` | 409 | Conflict | `FOREIGN KEY`（TABLE-17・TASK-205）を宣言したテーブルへの `insert`／`update` で参照先の値が同一テナント内に無い、または参照先の `update`／`delete` で参照元の行が残る |
| `23505` | `UNIQUE_VIOLATION` | 409 | Conflict | 行 `id` の重複、`PRIMARY KEY`／UNIQUE 制約のテナント内一意性違反（`insert`／`upsert`／`update`。`upsert` では衝突対象以外の制約。行セキュリティポリシーで見えない同テナントの行との衝突でも起きる。一意性はテナント内で判定する）。行制約由来のため commit 済みの根拠にならない |
| `23505` | `DUPLICATE_OPERATION_ID` | 409 | Conflict | 台帳照合で内容一致と判定された `operation_id` の再送（`insert`／`upsert`／`update`／`delete`。`wire_code` は `UNIQUE_VIOLATION` と共有し `code` で区別。commit 済み確定の根拠。Issue #1180） |
| `23514` | `CHECK_VIOLATION` | 409 | Conflict | `insert`／`update` が書き込む行が `CHECK` 制約（TABLE-16・TASK-204）を満たさない |
| `40001` | `SERIALIZATION_FAILURE` | 409 | Conflict | 明示トランザクションの writer 取得時に直列化の失敗を検出した（`ROLLBACK` の後に最初から再試行してよい。NoSQL の 1 要求は開始時に writer を取る暗黙トランザクションのため到達不能。TASK-333・Issue #2398・ERR-7） |
| `40P01` | `DEADLOCK_DETECTED` | 409 | Conflict | アドバイザリロックの待ちが循環になる（NoSQL 表層にはロック関数が無いため到達不能） |
| `42P06` | `DUPLICATE_SCHEMA` | 409 | Conflict | SCHEMA 名が同一テナント内の既存 SCHEMA または組み込み SCHEMA と衝突した（TABLE-27・Issue #1713。NoSQL 表層からは到達しない） |
| `42P07` | `DUPLICATE_TABLE` | 409 | Conflict | NoSQL 表層の実要求からは到達不能（`CREATE TABLE`／`CREATE VIEW`／`CREATE INDEX` は op 許可リスト外。後述） |
| `55000` | `OBJECT_NOT_IN_PREREQUISITE_STATE` | 409 | Conflict | NoSQL 表層の実要求からは到達不能（未実体化の MATERIALIZED VIEW〔TABLE-42〕の読み取りは SQL 表層のみ。後述） |
| `55006` | `OBJECT_IN_USE` | 409 | Conflict | NoSQL 表層の実要求からは到達不能（実行中のロールの `DROP ROLE` は SQL 表層専用。SQL-39） |
| `VD001` | `PARTIAL_COMPLETION` | 409 | Conflict | 分割実行 DML（`update`／`delete` の `mode: "partitioned"`。SQL 表層は `... PARTITIONED`）が 1 チャンク以上 commit した後に止まった（Issue #1130。本文に `data` が付く。後述） |
| `VD002` | `PARTITIONED_DML_CANCELLED` | 409 | Conflict | `cancel_partitioned_dml`（SQL 表層は `CANCEL PARTITIONED DML`）で取り消された分割実行 DML、または取り消し済みジョブへの再送（Issue #1130。本文に `data` が付く。後述） |
| `54000` | `PAYLOAD_TOO_LARGE` | 413 | Content Too Large | 要求本文サイズ超過、`filter` 件数超過、INDEX-4 バッチ上限超過、`FOREIGN KEY` 参照アクション連鎖（`ON DELETE CASCADE` 等。宣言が SQL／NoSQL いずれでも。Issue #1148）の深さ・行数上限超過（副作用ゼロ） |
| `XX000` | `INTERNAL_ERROR` | 500 | Internal Server Error | 内部エラー（詳細は非開示。`message` は固定文言へ差し替え） |
| `0A000` | `FEATURE_NOT_SUPPORTED` | 501 | Not Implemented | 語彙外の `op` 指定 |
| `53300` | `CONNECTION_LIMIT_EXCEEDED` | 503 | Service Unavailable | 接続数上限（64）超過、同時有効セッション数上限（256）超過 |
| `55P03` | `LOCK_NOT_AVAILABLE` | 503 | Service Unavailable | SQL 表層の明示トランザクション（SQL-31・TASK-221）が単一ライタを保持している間に、書き込み op（`insert`／`upsert`／`update`／`delete`）が書き込みゲートの待機上限を超えた |
| `57014` | `QUERY_CANCELED` | 503 | Service Unavailable | 実行中の文を協調的に打ち切った（クライアント切断の検出。Issue #1798）。SQL 表層の接続スレッドが起点で、現状 NoSQL の `op` からは到達しない |

到達不能な 26 分類（`40001`・`25006`・`20000`・`2F005`・`P0003`・`21000`・`34000`・`P0002`（`ROW_NOT_FOUND`・`NO_DATA_FOUND`）・`42701`・`42P07`・`2BP01`・
`42809`・`42703`・`42804`・`42710`・`42723`・`42P13`・`25000`・`25001`・`25P01`・`25P02`・`55000`・`55006`・`44000`・`3B001`）の理由: NoSQL 表層はテナントをセッション
（`SessionPrincipal::policy_context()`）からのみ導出し、クライアント自己申告の
`tenant_id` 相当値は JSON／ヘッダ／パスいずれの位置でも `42601` で先に拒否する
ため、`ForbiddenTenantMismatch` を実要求から誘発する経路が構造的に存在しない。
`RowNotFound` に対応する op（更新・削除系）も NoSQL 表層の許可リストに無い。
`InvalidCursorName`（`34000`。WIRE-15・TASK-218）はカーソル（`DECLARE`／
`FETCH`／`CLOSE`）専用の分類だが、NoSQL 表層の `op` 許可リストにカーソル
操作は無いため実要求からは到達しない。
`DuplicateColumn`（`42701`）・`DuplicateTable`（`42P07`）は `CREATE TABLE`
（SQL-23・TASK-202・Issue #899）・`ALTER TABLE ADD COLUMN`（`42701` のみ。
Issue #900）が誘発する分類だが、NoSQL 表層の `op` 許可リストに DDL 相当が
無いため実要求からは到達しない（`docs/design/sql-create-table.md`・
`docs/design/sql-alter-table-add-column.md` 参照）。`AmbiguousColumn`（`42702`。
SQL-28・RLS-10）は複数テーブル参照スコープの束縛基盤（`sql::relation`）が
新設した分類で、`INNER JOIN`（Issue #925）により SQL 表層からは到達可能に
なった（`docs/design/inner-join.md` 参照）。NoSQL 表層には JOIN 相当が無いが、
`aggregate.sort` の出力名が複数一致で曖昧なときは engine の共有リゾルバから
`42702` が実要求（HTTP API 経由）で到達する（Issue #1270。到達不能の一覧からは
外した）。`DuplicateObject`（`42710`。TABLE-22、Issue #1195）は
`ALTER TABLE ... ADD CONSTRAINT`（CHECK・FOREIGN KEY）の制約名衝突で、NoSQL
`alter_table` は `add_column`／`drop_column` のみのため到達しない。
`CREATE TYPE` の型名重複（Issue #1405）も同じ `42710` だが、型 DDL は SQL 表層専用のため到達しない。
`InvalidTableDefinition`（`42P16`。TABLE-22 (d)、Issue #1364・#1412）の
`ALTER TABLE ... ADD PRIMARY KEY` の主キー重複宣言は SQL 表層専用で到達しないが、
`create_table.constraints` に `primary_key` を 2 個以上並べた要求は engine の構文段で
`42P16`（400）になる（Issue #1412。到達不能の一覧からは外した）。名前付き主キー
（`primary_key` の `name`）は Issue #1437 で受け付けるようになった（SQL の
`CONSTRAINT <name> PRIMARY KEY` と同じカタログ表現・同じ `wire_code`）。
`ObjectNotInPrerequisiteState`（`55000`。TABLE-42、Issue #1664）は未実体化の MATERIALIZED VIEW を
読んだときの分類で、NoSQL 表層は matview を表として解決しない（実要求は表の不在として拒否される）ため到達しない。
`ObjectInUse`（`55006`。SQL-39）は実行中のロールの `DROP ROLE` を拒否する分類で、NoSQL 表層の `op` 許可リストに
ロール DDL が無いため到達しない。
`WithCheckOptionViolation`（`44000`。TABLE-43、Issue #1673）はビュー経由の書き込みが `WITH CHECK OPTION` の
条件を満たさないときの分類で、NoSQL 表層はビューを表として解決しない（実要求は表の不在として拒否される）ため到達しない。
`CardinalityViolation`（`21000`。SQL-29、Issue #1404）はスカラーサブクエリの
2 行以上返却で、NoSQL 表層にサブクエリ構文が無いため到達しない。
`PartialCompletion`（`VD001`）・`PartitionedDmlCancelled`（`VD002`。SQL-19・
RECOVER-11、Issue #1129）は SQL 表層の分割実行 DML と `CANCEL PARTITIONED DML`
が送出する分類で、NoSQL 表層からも Issue #1130 で `update`／`delete` の
`mode: "partitioned"` と `cancel_partitioned_dml` から実要求で到達できる
（到達不能の一覧からは外した）。射影は部分完了・取り消しとも 409 とする。
`DuplicateFunction`（`42723`。SQL-26、Issue #1186）は
`CREATE FUNCTION`／WASM UDF 登録の名前衝突で、NoSQL `op` 許可リストに関数
登録が無いため到達しない。`InvalidFunctionDefinition`（`42P13`。SQL-66、Issue #1916）も
`CREATE FUNCTION ... RETURNS` の型検査で、同じ理由で到達しない。`AmbiguousFunction`（`42725`。
SQL-66、Issue #1917）も `DROP FUNCTION` の候補曖昧で、同じ理由で到達しない。`CREATE VIEW`／`DROP VIEW`（TABLE-18・SQL-23・
TASK-205、Issue #909）は SQL 表層専用の DDL で、NoSQL `op` 許可リストに
`view` 相当の語彙が無いため `42P07`（名前衝突を `CREATE TABLE` と共有）・
`2BP01`・`42809` も同様に到達不能。`CREATE INDEX`／`DROP INDEX`（INDEX-7・
SQL-23・TASK-206、Issue #908）も SQL 表層専用の DDL で、`42P07`（名前衝突を
共有）・`42703` は同様に到達不能（`42704` は未登録 ENUM 型名から到達可能。Issue #2306）。`FOREIGN KEY`（TABLE-17・TASK-205、
Issue #907）は SQL 表層の `CREATE TABLE` に加え、NoSQL `create_table` からも
参照アクション込みで宣言できる（Issue #1148）ため、宣言時検査の `42830`・
連鎖適用後の `23503`・連鎖上限超過の `54000` のいずれも到達する（上表。
`crates/wire-server/tests/nosql13_ddl.rs`・`crates/wire-server/tests/
err4_http_projection.rs` の `err4_f_foreign_key_violation_reachable_via_*`・
`err4_f_invalid_foreign_key_reachable_via_nosql_create_table`・
`err4_f_referential_action_limit_reachable_via_nosql_delete`）。
集合演算（`UNION`／`UNION ALL`／`INTERSECT`／`EXCEPT`。SQL-29 (c)・
RLS-10 (b)・TASK-213、Issue #929）も SQL 表層専用で、NoSQL `op` 許可リストに
対応する語彙が無いため `42804` は到達しない。
参照先が他テナントにだけ存在する場合と、どのテナントにも存在しない場合の
応答は区別できない（RLS-9・RLS-10）。`CASE`／`COALESCE`／`NULLIF`
（対象ビヘイビア: SQL-26、Issue #921）は SQL 表層の式レーン専用の構文で、
NoSQL 表層の式レーンの入口（`plan`／`filter`）にこれらの構文は無いため
`42804` は到達しない。明示トランザクション（SQL-31・TASK-221）の
`BEGIN`／`COMMIT`／`ROLLBACK` は SQL 表層専用の機構で、NoSQL 表層の `op`
許可リストにトランザクション制御に対応する語彙が無いため、その状態エラー
（`25xxx`）は到達しない（一方、ロック待ちの `55P03` は SQL 表層のトランザク
ションがライタを保持している間の NoSQL 書き込みで発生しうる。上表参照）。
テナント境界の検査を緩める・バイパスする production 経路をこれらの分類のために
新設することはせず（`.claude/rules/security.md` P0）、射影表としての一致のみを
production の応答エンコーダ経由で固定する。

本節の各 op スキーマ節（[op 別スキーマ](#op-別スキーマ)・
[`filter` 配列](#filter-配列)・[`explain`](#explain)）では引き続き
`wire_code` のみを示す。HTTP ステータスを引く際は本表を参照すること。

### 緊急応答の `data`

`data` キーは緊急応答（ERR-5・`RECOVER-5` (3) ポインタ。commit 成功境界を
跨いだ panic 時に「commit は成功しているかもしれない」ことを伝える契約）
にのみ付き、通常応答の直後の 3 キーに加えて
`"data":{"state":"may_be_committed"}` を追加する（golden 例は
[本文仕様](#本文仕様)を参照）。SQL 表層側（`ErrorResponse` の `D` フィールド
`state=may_be_committed`）と状態語を共有しており、両表層で乖離しないことを
テストで固定している。

**現状の到達性**: `http::response::encode_error_may_be_committed` を呼び出す
production 経路は本リポジトリの `http/` 配下にまだ存在せず、commit 成功境界を
跨いだ panic は RECOVER-8 の panic hook が既にプロセス abort へ倒すため、
NoSQL 表層の実要求からは `data` 付き応答は現時点で観測できない。エンコーダの
契約としては予約済みであり、production 経路が接続された場合に備えてここに
記載する。

利用者向け指針（接続され次第有効になる契約。現時点では観測不能）:
`data.state == "may_be_committed"` を受け取った場合、同一 `operation_id` で
`insert` を再送し、台帳照合の結果（内容一致なら `23505`・不一致なら
`22023`）で確定させる。これは `insert` の既存の再送契約をそのまま使うもので
あり、`data` 付き応答専用の新たな再送契約を追加するものではない。

## curl 例

```sh
# 1) セッション発行
TOKEN=$(curl -s -X POST http://127.0.0.1:5432/v1/session \
  -H 'Content-Type: application/json' \
  -d '{"user":"alice","password":"pw-alice"}' | \
  sed -n 's/.*"token":"\([^"]*\)".*/\1/p')

# 2) 検索
curl -s -X POST http://127.0.0.1:5432/v1/query \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"op":"search","table":"docs","vector":[0.1,0.2,0.3,0.4],"limit":10}'

# 3) 書き込み（Idempotency-Key ヘッダで operation_id を渡す。再送は 23505）
curl -s -X POST http://127.0.0.1:5432/v1/query \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: op-1' \
  -d '{"op":"delete","table":"docs","where":{"id":1}}'

# 4) セッション終了
curl -s -X POST http://127.0.0.1:5432/v1/session/close \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' -d '{}'
```

（`alice`／`pw-alice` は既存テストと同じダミー資格情報の一例。実運用では
`--users` で構成したストアの実クレデンシャルを使う。）

## 検証コード索引

- 転送路: `crates/wire-server/tests/http1_surface_select.rs`・
  `http2_framing.rs`・`http3_content_type.rs`・`http11_limits.rs`・
  `http12_fail_closed.rs`・`http_limits.rs`
- セッション: `http4_session.rs`・`http4_session_issue.rs`・
  `http5_query_bearer.rs`・`http6_auth_failure.rs`・`http8_session_close.rs`・
  `http15_session_scope.rs`（HTTP-15。Issue #2101・#2102）
- ルーティング・op 許可リスト・スキーマ: `nosql1_endpoint_routing.rs`・
  `nosql1_op_vocabulary.rs`・`nosql9_op_allowlist.rs`・`nosql8_schema_validation.rs`
- OpenAPI 文書（`docs/openapi.json`）とのゴールデン一致・配信: `nosql20_openapi_golden.rs`・`nosql20_openapi_endpoint.rs`
- `search`: `nosql2_search.rs`・`nosql2_search_binding.rs`・
  `nosql2_search_metric.rs`（`metric`。Issue #2243）・`nosql10_explain.rs`・
  `wire_using_plan.rs`・`wire_explain.rs`。距離の意味（コサイン距離の昇順）は
  `nosql2_search.rs`（`vector_search_follows_cosine_distance_not_inner_product`）・
  `nosql2_search_binding.rs`・`wire_sql33_cosine_order.rs`（pg wire 側）で固定
- `scan`: `nosql3_scan_mapping.rs`・`nosql3_scan_wire_parity.rs`・
  `nosql15_scan_sort.rs`（`sort`。Issue #946・NOSQL-15）・
  `nosql15_offset.rs`（`offset`。Issue #947・NOSQL-15）・
  `nosql23_scan_keyset.rs`（`after`／`next_cursor`。Issue #2094・NOSQL-23）・
  `nosql23_scan_keyset_rls_concurrency.rs`（RLS・ページ間の並行変更・SQL パリティ。
  Issue #2095・NOSQL-23・RLS-7）
- `aggregate`: `nosql4_aggregate.rs`・`nosql5_group_by.rs`・
  `nosql4_5_aggregate_wire_parity.rs`・`nosql16_multi_group_by.rs`・
  `nosql15_aggregate_sort_offset.rs`（`sort`／`offset`・単一文字列形 `group_by`。
  Issue #1198・NOSQL-15）
- `explain`（`vector` 指定 `search`・`scan`・`aggregate` への対象拡大。
  Issue #948・NOSQL-16・SQL-27）: `nosql16_explain_targets.rs`
- `Idempotency-Key`（HTTP-14）: `http14_idempotency_key.rs`（Issue #2064）・
  `http14_idempotency_key_cross_surface.rs`（SQL との相互再送・テナント境界。
  Issue #2065）・`idempotency_key.rs`（単体）
- `insert`: `nosql6_insert.rs`・`nosql6_tenant_row_id_scope.rs`・
  `http_insert_response_boundary.rs`・`wire_insert_operation_id.rs`
- `upsert`: `nosql21_upsert.rs`・`upsert.rs`（単体）・層 B `three_client_http_e2e.rs` の `DML_STEPS`（`up-*`）
- `filter`: `nosql7_filter_mapping.rs`
- 応答形: `nosql11_response_schema.rs`
- エラー射影: `err4_http_projection.rs`・`nosql_api_doc.rs`
- 層 B（無改造の外部 HTTP クライアント。SQL 経路〔`psql`〕との search／
  scan／aggregate 結果一致比較を含む・Issue #779）: `three_client_http_e2e.rs`・
  `tests/three_client_http/{urllib_client.py,fetch_client.js}`
  （`make e2e-three-client-http`。opt-in・`ci` 非包含）。実行記録の様式は
  `docs/design/three-client-e2e-harness.md` 参照
- 層 B パリティ総合検証（Phase 7 機能・insert・DDL 3 op を含む `Op::ALL`
  全網羅・Issue #950）: 同じ `three_client_http_e2e.rs` の
  `PARITY_CASES`（範囲比較・`IN`・`OR`・`sort`・`offset`・複数列
  `group_by`）・`REJECTION_CASES`・`run_phase7_write_parity_scenario`
  （insert／DDL／述語形 `delete`）・`parity_matrix_covers_every_nosql_op`
  （op カバレッジガード。`#[ignore]` なし・常時 `make ci`）。詳細は
  `docs/design/three-client-e2e-harness.md`「パリティ総合検証（Issue
  #950）」節参照

## spec 側への申し送り候補

以下は既存モジュールコメントが「spec 判断」として明示している事項の一覧で
あり、本文書執筆にあたって新たな判断は行っていない:

- `hybrid.text` の疎側テキスト列を JSON で選択可能にするか（現状は `body`
  固定）
- `/v1/session/close` 成功応答のキー名（`{"closed":true}`。実装既定値）
- スコープ相当の**ヘッダ**を `tenant` 相当ヘッダと同様に `42601` で拒否するか（現状は
  サーバーが読まないため影響しないが、拒否もしない。Issue #2102）
- `/v1/query` 配下のパス上 `tenant_id` マーカーと未知ターゲットの優先順位
  （本リポの実装判断であり spec 側での明文化は未定）
- 集計 `id` 列等の巨大整数（`u64`。2^53 超）を JSON number としてそのまま返す
  ことの是非（文字列化への変更は spec 側判断に委ねられている）
- `aggregate` への `sort` は Issue #1198 で解消済み（`group_by` 必須・複数キー
  〔上限 8〕対応。`group_by` なしの単一行集計への `sort`／`offset` は SQL 表層に
  受理形がないため `42601` を維持しており、spec 側で扱いを明文化するかは
  申し送り候補）
- `sort[].dir` を必須・小文字完全一致（`"asc"`／`"desc"`）とした実装既定
  （Issue #946。`filter[].op`・`having[].op` と同じ厳格な語彙判断を踏襲）
- `create_index` で式索引・部分索引・UNIQUE・`IF [NOT] EXISTS` を NoSQL で表すか（Issue #2107。
  現状は未知キーとして `42601`）
- `create_index.opclass` の語彙外を `42601` とし、SQL 表層の `42704` と分けた判断（Issue #2107。
  固定語彙の外という NoSQL の厳格方針による）
