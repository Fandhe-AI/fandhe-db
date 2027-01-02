# COPY プロトコル（`COPY ... FROM STDIN`／`COPY (...) TO STDOUT`）

- Issue: #939
- ポインタ: TASK-220・WIRE-17・INDEX-4（`docs/spec/04-behavior/wire-protocol.md`・
  `docs/spec/05-tasks.md`。数値・受理形の詳細は spec 側 SSOT。本 doc は
  spec-confidentiality.md に従いポインタ表記・本リポ独自の実装既定値のみを記す）
- ステータス: 実装済み（簡易クエリプロトコル経由に限定。拡張クエリプロトコル
  経由の COPY は対象外）

## 背景・目的

一括取り込み・一括取り出しの標準的な手段として、psql の `\copy` が使う
`COPY` サブプロトコルを簡易クエリプロトコル（'Q'）経由で受理する。書き込み
本体は既存の複数行 `INSERT`（SQL-16・TASK-190）と同一の実行器
（`EngineCore::execute_bound_insert_in_session`）を共有し、第 2 の書き込み
経路を作らない。

## スコープ

- 対象: `COPY <table> (<cols>) FROM STDIN [WITH] [(FORMAT text|csv)]
  USING OPERATION_ID '<id>'`、`COPY (<SELECT>) TO STDOUT [[WITH]
  (FORMAT text|csv)]`。いずれも簡易クエリプロトコル（'Q'）経由のみ。
- 明示トランザクション中の COPY（Issue #1179）: `Idle`・`Active` のとき `copy::run` へ
  委譲する。`COPY FROM STDIN` は `EngineCore::commit_copy_in_txn` で共有書き込み
  トランザクションへ書き込み（commit は `COMMIT` 文のみ）、`COPY (...) TO STDOUT` は
  未 commit の変更を反映する。COPY 中のエラー（CopyFail・デコード失敗・上限超過）は
  トランザクションを `Failed`（ReadyForQuery `'E'`）へ遷移させ、成功時の状態バイトは
  `txn.status()` から導出する。`Failed` 中の COPY は `25P02`。受信中に
  トランザクションの時間の上限を過ぎたら、ライタを解放し、残りを 1 回の猶予の間だけ読む
  （`54000`。[explicit-transaction.md](explicit-transaction.md)「5. 上限」・「wire-server への結線」）。
- 対象外（起票済み・別 Issue／別タスクへ申し送り）:
  - 拡張クエリプロトコル（TASK-216）経由の COPY の、CopyFail 等の後の Sync までの
    同期回復の詳細（Issue #1761）。Parse／Bind／Describe は Issue #1759、Execute は
    Issue #1760 で対応済み（下の 2 節）。
  - binary 形式のうち COPY FROM（Issue #1769）、8 進・16 進エスケープ、`FORCE_*` オプション。
    （COPY オプションの構文解析は Issue #1763、`HEADER`／`DELIMITER`／`NULL`／`QUOTE`／
    `ESCAPE` の適用は FROM が Issue #1764、TO が Issue #1765 で実装済み。COPY TO の
    binary は Issue #1770、テーブル形 `COPY t [(cols)] TO STDOUT` は Issue #1771 で
    実装済み。下の「許可リスト」「FROM STDIN の逐次取り込み」「TO STDOUT」節。）

## 設計（決定事項）

### 責務分割

- **engine**（`crates/engine/src/sql/copy.rs`・`core.rs::begin_copy`／
  `commit_copy_in`）: COPY 構文の許可リスト（`sql/allowlist.rs::validate_copy`）、
  レコード分割・フィールドデコード・束縛、INDEX-4 の逐次判定、commit。
- **wire-server**（`crates/wire-server/src/copy.rs`）: CopyIn／CopyOut
  サブプロトコルのメッセージ層（フレーミング・状態遷移・行のエンコード）の
  みを担う。第 2 の実行器・第 2 の書き込み経路は作らない。

### 許可リスト（`sql::allowlist::validate_copy`）

- `FROM STDIN` 形の列リストは省略できる（Issue #3252・WIRE-17・WIRE-22・SQL-34 ポインタ）。省略時は
  束縛段（`CopyInSession::new`）が表のスキーマから全列を補い、並びは表形 `COPY t TO STDOUT` と同じ
  （従来方式・移行済み表は疑似列 `id` が先頭）。権限は全列扱い、`HEADER MATCH` の照合対象も補完後の列。
  列を持たない表は `0A000`、`()` は `42601`。列リストを書く場合は従来どおり（従来方式の表は `id` を含むこと）。`operation_id` 必須化ガード（`LedgerMode::require`）はカタログ
  照会より前（`validate_insert` と同じ順序）。
- `TO STDOUT` 形の内側 `SELECT` は、`validate_sql_tokens`（本 Issue で
  `validate_sql` から切り出した公開トークン列版。純粋なリファクタリング）が
  返す `Statement::Scan`（広域取得。SQL-15・Issue #454）のみを受理する
  （第 2 の SELECT パーサーを持たない）。順位付き `SELECT`（`ORDER BY`／
  `USING PLAN`）は `42601`。集計 `SELECT`（`Statement::Aggregate`）は Issue #3253 で受理する
  （下の「Issue #3253」節）。
- テーブル形 `COPY <table> [(<col>, ...)] TO STDOUT`（Issue #1771・WIRE-22 (5)・SQL-34 ポインタ）:
  括弧形と同じ `ValidatedCopyTo`（`table_form = true`）で表し、内側の `ValidatedScan` は
  `SELECT *`（列リスト付きなら列投影）相当を直接組み立てる（トークンの合成・第 2 の SELECT
  パーサーなし）。ビューは `42809`、不在（他テナントのスキーマ配下を含む）は `42P01`、
  列リスト内の重複は `42701`、存在しない列は束縛段の `42703`。オプションの解決・未適用拒否は
  括弧形と共有ヘルパー（`parse_copy_to_tail`）で、`USING OPERATION_ID` は文末検査で `42601`。
  行数上限は `--max-result-rows`（`ResultLimits`）で、`EngineCore::run_copy_to_scan` が
  `LIMIT` を上限 + 1 に差し替えて取得し、超過は黙って切り詰めず `54000`
  （`CopyOutResponse` より前に確定するため行は 1 件も送られない）。`begin_copy_validated`・
  明示 txn の dirty 経路・一時表経路の 3 経路はすべてこの単一ヘルパーを通る。
  プレースホルダの `limit: 0` は差し替え漏れ時に束縛の範囲検査で拒否される（fail-closed）。
- COPY オプションの構文（Issue #1763・WIRE-22 ポインタ。`sql/copy_options.rs`）: 新構文
  `[WITH] (opt [value], ...)` と旧構文（`CSV HEADER`・`DELIMITER [AS] 's'` 等。順序任意）を
  受理し、簡易クエリ・拡張クエリの Parse で共通の検証を行う。エラー分類は、構文エラー・
  オプションの重複・未知のオプション・値の欠落が `42601`、未知の形式名・不正な値・区切り文字
  等の制約違反が `22023`、モード不一致（text での `QUOTE`／`ESCAPE`）・1 バイトでない
  区切り文字・`HEADER MATCH` の `COPY TO` での使用・`FORCE_*` 等の未対応オプションが
  `0A000`。エラー文言には入力値を含めない。
- ゲート: 両方向とも撤去済み。`COPY FROM` は Issue #1764、`COPY TO` は Issue #1765 で
  データ経路がオプションを適用するため、適用前に設けていた「既定値と異なる指定は `0A000`」の
  ゲートは無い（解決済みの `CopyOptions` は `CopyPlan::To` の第 3 要素として出力経路へ渡る）。
- 既知の相違: `FORMAT binary` は `COPY FROM`（Issue #1769）・`COPY TO`（Issue #1770）の双方で受理する。
  `WITH` だけでオプションの
  無い指定も `42601`（PostgreSQL は受理）、エスケープ文字列 `E'...'` は字句解析が未対応のため
  `42601`。

### FROM STDIN の逐次取り込み（`sql::copy::CopyInSession`）

- レコード分割（`RecordSplitter`）: text 形式は生の LF を行終端とし、
  CRLF（`\r\n`）も行終端として受理する。ただし LF の続かない裸の `\r`
  （text 形式のエスケープされていないデータ中の CR）は `22000` で
  fail-closed に拒否する（PostgreSQL 本家が text 形式で出す `literal
  carriage return found in data` に相当。`pending_cr` フラグで直前バイトが
  裸の `\r` だった状態をチャンク境界をまたいで保持し、次バイトが `\n` なら
  CRLF として確定、それ以外は拒否する）。CSV 形式はレコード分割と
  フィールドデコードを `CsvRecordScanner` の 1 バイト単位の状態機械
  （`Start`／`Unquoted`／`Quoted`／`AfterQuote`／`AfterQuoteCr`／
  `UnquotedCr` の 6 状態）で同時に行う。`"` はフィールド先頭（`Start`）
  でのみ引用符開始として受理し、`Unquoted` 中の生 `"`・閉じ引用符直後
  （`AfterQuote`）の区切り／エスケープ／`\r`（CRLF 終端の一部）以外の
  バイトはいずれも不正な引用符配置として `22000` で fail-closed に拒否
  する。引用符なしフィールド中の裸の `\r`（`Start`／`Unquoted` から
  `UnquotedCr` へ遷移）・閉じ引用符直後の裸の `\r`（`AfterQuote` から
  `AfterQuoteCr` へ遷移）はいずれも、次バイトが `\n` のときのみ CRLF
  レコード終端として確定し、それ以外（LF が続かない場合。ストリームが
  そこで終わる場合を含む）は PostgreSQL 本家が CSV 形式で出す `unquoted
  carriage return found in data` に相当するエラーとして `22000` で
  fail-closed に拒否する。除去も保持もしない——「LF の無い CR は行終端の
  一部と確定できない」ため、無条件の除去は入力の無言改変になる
  （codex-review 指摘 PRRT_kwDOUAKASM6l0EjU。除去する旧実装は
  レビュー指摘 PRRT_kwDOUAKASM6lzwN7 が示した `value\r\n` と `value\r`
  の格納値不一致の原因でもあった）。引用符外の生 `\r\n`／`\n` は通常の
  行終端としてそのまま受理する。引用符付きフィールド内の生改行は区切り
  ではなくデータとして 1 レコードへ含める（この経路は変更していない）。
  CopyData のチャンク境界をまたぐ場合も、text 形式は `pending`（未確定の
  行バイト列）と `pending_cr`（直前バイトが裸の `\r` だったか）、CSV 形式
  はスキャナ自身の状態（現在の `CsvFieldState`・確定済み `fields`・構築中の
  `field` バイト列）をそのまま保持して次チャンクの継続として処理する。
- フィールドデコード: text は PostgreSQL 互換のバックスラッシュエスケープ
  （`\\`／`\t`／`\n`／`\r`／`\b`／`\f`／`\v` と `\<区切り文字>`。生バイト列が NULL 文字列
  〔既定 `\N`〕と全体一致するフィールドのみ NULL）、CSV は RFC4180 風（引用符なしで NULL 文字列
  〔既定は空欄〕と一致するフィールドが NULL、引用符ありは決して NULL にせず `""` は空文字列）。
  いずれも未対応のエスケープ・不正な UTF-8 は `22000` で fail-closed に拒否する。
- オプションの適用（Issue #1764・WIRE-22 (1)(3)(6) ポインタ。`CopyInSession::new` が解決済みの
  `CopyOptions` を受け取る）:
  - `DELIMITER`／`NULL`: text は 1 パスのバックスラッシュ認識分割（エスケープされた区切りでは
    分割しない。生バイト列で NULL 判定してからエスケープを解決する）。既定のタブ区切りでも
    `\<TAB>` がリテラルのタブとして受理される（PostgreSQL と同じ）。
  - `QUOTE`／`ESCAPE`（csv）: `CsvRecordScanner` が `quote`／`escape`／`delimiter` を保持する。
    `ESCAPE != QUOTE` では引用内で `QuotedEscape` 状態を持ち、`ESCAPE` の次が `QUOTE`／`ESCAPE`
    ならそのバイトをデータ、それ以外なら `ESCAPE` 自体をデータとして扱う（チャンク境界を
    またいでも状態で保持。`ESCAPE` で終わるストリームは未終端引用として `22000`）。引用外の
    `ESCAPE` はリテラル。
  - `HEADER`: 最初に確定した 1 レコードをヘッダ行として扱う（引用付き・チャンク境界をまたぐ
    ヘッダも同じ splitter で 1 レコードになる）。`true` は破棄、`MATCH` は列数と各列名
    （`id` 疑似列を含む COPY 列リスト。大小区別・NULL 不可）の一致を検査し、不一致は固定文言の
    `22000`（ヘッダの内容は含めない）。ヘッダ行は行数・チャンク数④・束縛の対象外で、生バイトは
    ③に従来どおり計上される（ヘッダ用の保持は 1 レコード分で③により有界）。
  - csv で `QUOTE`／`ESCAPE` が CR／LF の場合は、レコード終端と曖昧になるため CopyInResponse
    送出前に `0A000` で拒否する。
  - 行形式エラー（列数過不足・未終端引用・ヘッダ不一致）は従来どおり `22000` を維持する
    （WIRE-17 の改訂注記にある別コードへの切り替えは WIRE-22 確定時の扱い）。
- 束縛（`bind_copy_record`）: `sql::parser::bind_insert_row`（`INSERT ...
  VALUES` 専用）とは意図的に別実装。`InsertLiteral` は文字列／数値リテラル
  のみを表現でき明示的な NULL 値を持てない（`INSERT` の許可形状自体が
  `VALUES` 内の `NULL` キーワードを受理しない）のに対し、COPY のフィールドは
  `\N`／引用符なし空欄という独自の NULL 表現を持つため、共有すると
  `InsertLiteral` へ破壊的変更（`Null` variant 追加）を要する。列名解決・
  非 nullable 列欠落・型照合の検査内容は `bind_insert_row` と同じ規則に
  揃えている。
- INDEX-4 の 4 上限（`batch_limits.rs`）: 複数行 `INSERT` は行を全て集めて
  から一括判定するのに対し、COPY はストリーミングであるため CopyDone を
  待たずに超過を検出する。`check_running_total`（③生 CopyData バイト量）は
  `feed` の先頭で `pending` へ追加する前に判定し、`--max-insert-rows`（行数。指定時のみ）・④（生成チャンク
  数。1 行=1 チャンクと読み替える既存の単文 INSERT 経路と同じ読み替え）・
  ②（当該行のデコード後バイト量）は完了したレコードごとに判定する。いずれの
  超過も副作用ゼロ（`Vec<BoundInsert>` へ積む前に拒否）。
- commit（`EngineCore::commit_copy_in`）: `CopyInSession::finish` が確定させた
  `CopyInBatch` を `execute_bound_insert_in_session`（SQL-16 と同一の実行器）
  へ委譲する。`bind` closure は束縛時点（`begin_copy`）に取得したスキーマが
  commit 時点のスキーマと一致することを検証し、不一致は `22000` で
  fail-closed に拒否する（CopyData 受信中の DDL によるスキーマ食い違いを
  防ぐ）。

### TO STDOUT（`EngineCore::begin_copy` の `CopyPlan::To` 分岐）

- 広域取得（`sql::scan::execute_scan`。RLS 暗黙適用・`WHERE`／`LIMIT` 有界の
  早期終了走査）をそのまま呼ぶ（第 2 の SELECT 実行器を持たない）。
- 行の値表現は `result_encoder::cell_to_text`（通常の SELECT 応答と同じ）を
  土台に、text はバックスラッシュエスケープ、CSV は二重引用符エスケープへ
  再エンコードする。`COPY (...) TO STDOUT` の出力を同じテーブルへ
  `COPY ... FROM STDIN` で再投入すると元の値へ戻る対称性を持つ。
- オプションの適用（Issue #1765・WIRE-22）: 出力は PostgreSQL 17 と同じバイト列になるよう
  次の規則に従う。区切り文字は検証済みの ASCII 1 バイトで、行は区切りでつないで `\n` で終える。
  - text: `\b`／`\f`／`\n`／`\r`／`\t`／`\v` と `\`、区切り文字を `\` 付きで出す。NULL は
    `NULL` 指定の文字列をエスケープせず出す（NULL 文字列と同じ非 NULL 値が区別できなくなる
    曖昧さは PostgreSQL と同じ既知の挙動）。
  - csv: NULL 文字列と一致する値・区切り／`QUOTE`／改行を含む値・単一列で値が `\.` のものだけを
    引用し、引用内では `QUOTE` と `ESCAPE` の前に `ESCAPE` を付ける。NULL は引用せず出す。
  - `HEADER`: 最初の CopyData として列名行を出す（text でも csv でも。データと同じ
    エスケープ規則）。ヘッダ行は `COPY n` の n に含めない。`HEADER MATCH` は構文段で拒否済みで、
    到達した場合も出力経路は fail-closed（内部エラー）にする。

### エラー処理・PostgreSQL 本家との相違点

1. **`\.` 終端行**: protocol v3 の COPY は CopyDone（'c'）メッセージで終端を
   表現するため、protocol v2 由来の `\.` 終端行は本実装では受理・要求しない。
2. **COPY FROM STDIN 中のエラー応答タイミング**: PostgreSQL 本家は
   ErrorResponse を即座に送るが、クライアントはその後も CopyDone／CopyFail
   を送ってくることを許容し続ける必要があり、次の 'Q' が先に届く可能性の
   ある接続レベルの「読み捨て状態」を要求する（`docs` 化する前の設計検討では
   この接続レベル状態を `handshake::post_auth_loop` へ持たせる案を検討した）。
   本実装は COPY サブプロトコルの開始から終了までを **1 回の関数呼び出し
   （`wire-server::copy::run`）で完結させる単純化**を採用し、`feed` が失敗
   した時点では応答を送らず「以降の CopyData を読み捨てる」状態へ移り、
   CopyDone／CopyFail を受信してからまとめて ErrorResponse＋ReadyForQuery を
   送る。psql `\copy`・libpq は COPY サブプロトコルを開始したら必ず
   CopyDone／CopyFail のいずれかで終端させる（次のクエリへ先に進まない）ため、
   実用上の互換性は保たれる。読み捨てる総バイト数は
   `limits::COPY_DISCARD_MAX_BYTES`（16 MiB。フレームヘッダー分の固定
   オーバーヘッド `COPY_DISCARD_FRAME_OVERHEAD_BYTES` も含む）と、読み捨て
   フレーム件数の上限 `limits::COPY_DISCARD_MAX_MESSAGES` の両方で有界化し、
   いずれかを超過時は `08P01` で切断する（DoS 対策。body が空のフレームを
   連送してもバイト予算だけでは非現実的な件数が必要になるため、件数上限を
   独立に設けている）。`d`（CopyData）に加え、`H`（Flush）／`S`（Sync）も
   この読み捨て予算を共有する（後述）。
3. **`CopyFail` の `wire_code`**: PostgreSQL は `57014`
   （query_canceled）を返すが、本リポは既存の分類（`InvalidInput`／`22000`）へ
   写像した（ERR-6 ポインタ）。
4. **空の COPY（0 行）**: 既存の複数行 `INSERT` バッチ契約と同じく `22000`
   （空バッチ拒否）とする。PostgreSQL の `COPY 0`（成功）とは異なる。ヘッダ行のみで
   データ行が 0 のストリームも同じ扱い（Issue #1764）。

   Issue #1764 で追加した既知の相違: (a) `HEADER true` でもヘッダ行を他の行と同じ
   デコードに通すため、不正なエスケープ・不正 UTF-8 を含むヘッダは `22000`（PostgreSQL は
   読み飛ばす）。(b) csv の `ESCAPE != QUOTE` で閉じ引用符直後の引用符は引用の再開として
   受理せず `22000`（PostgreSQL は受理。COPY TO はこの形を出力しない）。(c) text の
   `\<LF>`（エスケープされた改行による行継続）は未対応で、生 LF は常に行終端。
5. **行数の上限（Issue #3309 で変更。旧「既定の①が 64 行」）**: INDEX-4 ①
   （`max_files_per_batch`）は COPY の行数に掛からない。既定構成でも 65 行以上の
   COPY FROM STDIN（text・CSV・binary）が成功する。行数の上限は `--max-insert-rows`
   指定時だけで（複数行 `VALUES` と同じ。超過は CopyData 受信中に `54000`）、未指定時の実効上限は
   ④（1 行 = 1 チャンクで `max_batch_chunks`。既定 4096）になる。②（1 行のデコード後バイト量）・
   ③（生 CopyData の累計）・④と 1 メッセージ上限（`framing::MAX_MESSAGE_LEN`）は従来どおり
   受信中に `54000` で判定し、原子性（全行巻き戻し）・`operation_id` 台帳は変えない。
6. **Flush（'H'）／Sync（'S'）の受理形状**: PostgreSQL wire v3 上この 2 種類は
   length=4（body 厳密に空）以外の形状を持たない。COPY サブプロトコル中に
   届いた場合は本文なしの no-op として無視するが、本文付き（宣言長が
   4 バイトを超える）ものは `c`（CopyDone）／`X`（Terminate）と同じ
   `read_length_prefixed_body(stream, 4, 4)` で検証し `08P01` として
   fail-closed に拒否する（CopyDone・Terminate に既に課していた形状検査を
   本 2 種類にも揃えた）。
7. **複数文メッセージ（WIRE-16・TASK-219）との関係（Issue #1175 で文単位へ変更）**:
   `COPY` の判定は文単位（`simple_query::run_copy_statement`。`handshake::
   post_auth_loop` は `'Q'` をすべて `simple_query::execute_and_respond` へ委譲する）。
   - `<読み取りの文>; COPY t FROM STDIN ...`（書き込みが最後の 1 文）→ 逐次実行され、
     前の文の応答、CopyIn、`COPY n`、`ReadyForQuery`（PostgreSQL と一致）。
   - `COPY (SELECT ...) TO STDOUT; <他の文>`（`TO` は読み取りに分類）→ CopyOut、
     `COPY n`、続きの文の応答、`ReadyForQuery`（PostgreSQL と一致。`copy::run` は
     `Finish` を受け取り、途中の COPY では `ReadyForQuery` を送らない）。
   - `COPY t FROM STDIN ...; <他の文>`・`<書き込み>; COPY t FROM STDIN ...` →
     書き込みが最後以外にあるためメッセージ全体が暗黙トランザクションになる。COPY の文で
     CopyIn／CopyOut へ入り、CopyDone の後に続きの文へ進む（Issue #1773・WIRE-20 ポインタ。
     詳細は「Issue #1773」節）。
   いずれの形でも接続はデシンクしない
   （`crates/wire-server/tests/wire17_copy.rs` の複数文相互作用テスト参照）。

## 対象ファイル

| パス | 変更概要 |
| ---- | -------- |
| `crates/engine/src/sql/allowlist.rs` | `validate_sql` → `validate_sql_tokens` への純粋な切り出し、`validate_copy`／`validate_copy_tokens`・`CopyStatement`・`ValidatedCopyFrom`／`ValidatedCopyTo`・`CopyFormat` |
| `crates/engine/src/sql/copy.rs`（新設） | `is_copy_statement`・`RecordSplitter`・text／CSV デコーダ・`bind_copy_record`・`CopyInSession`／`CopyInBatch` |
| `crates/engine/src/core.rs` | `CopyPlan`・`EngineCore::begin_copy`／`commit_copy_in` |
| `crates/engine/src/batch_limits.rs` | 逐次判定ヘルパー（`check_row_body_len`／`check_running_total`） |
| `crates/engine/tests/copy_from.rs`（新設） | engine API の層 A（原子性・INDEX-4・台帳共有・RLS・fail-closed） |
| `crates/wire-server/src/copy.rs`（新設） | CopyIn／CopyOut サブプロトコル・行エンコーダ |
| `crates/wire-server/src/handshake.rs` | 'Q' 分岐での COPY 委譲（`is_copy_statement` の覗き見） |
| `crates/wire-server/src/result_encoder.rs` | `cell_to_text` の `pub(crate)` 化（COPY TO の行エンコーダが共有） |
| `crates/wire-server/src/limits.rs` | `COPY_DISCARD_MAX_BYTES`・`COPY_DISCARD_FRAME_OVERHEAD_BYTES`・`COPY_DISCARD_MAX_MESSAGES` |
| `crates/wire-server/src/lib.rs` | `pub(crate) mod copy;` |

## セキュリティ考慮（OWASP Top 10・AGENTS.md P0）

- **インジェクション**: `TO STDOUT` の内側 `SELECT` はトークン列のまま
  既存の許可リスト（`validate_sql_tokens`）へ渡し、SQL 文字列を組み立て
  直したり連結したりしない。行データは値として束縛するのみ。
- **テナント境界**: 書き込みのテナントは `ctx.tenant_id()` と
  `Visibility::Private` に固定（既存の書き込み経路をそのまま使う）。
  `COPY TO STDOUT` は広域取得の RLS 暗黙適用をそのまま経由する。
- **DoS**: 生 CopyData バイト量（③）はバッファへ追加する前に判定する。
  読み捨て状態のバイト総量は `COPY_DISCARD_MAX_BYTES`、フレーム件数は
  `COPY_DISCARD_MAX_MESSAGES` でそれぞれ独立に有界化する（`d`／`H`／`S` の
  いずれも本文が空でもフレームヘッダー分のオーバーヘッドとして予算を
  消費するため、極小フレームの連送で予算を無限に回避できない）。
  Flush／Sync は本文付きを受理しない（本文付きは `08P01`）。
- **fail-closed**: 曖昧なものはすべて拒否する（未対応のエスケープ・
  オプション・想定外のメッセージ、スキーマの競合）。commit は CopyDone の
  後に 1 回だけ行い、それより前のどの失敗でも副作用はゼロ。
- **untrusted 入力の経路**: `unwrap`／`expect`／`[]` を使わず `get()`／
  `split_first`／イテレータで処理する。
- **spec の機密保持**: 本 doc・コード・コミットは TASK-220・WIRE-17・
  INDEX-4 のポインタのみを使い、spec 本文を転記しない。

## 移行済み表での `id` 列の省略（Issue #1700）

移行済み表（[migrated-id-identity.md](migrated-id-identity.md)）への `COPY FROM STDIN` は列リストから
`id` を省略でき、行順に所有 SEQUENCE から採番する（`\N` を渡した `id` 列は `22000`。従来方式の表は
`id` 必須のまま）。採番は session 付きの完了処理で INSERT と同じ文脈を張って行い、autocommit・
明示トランザクションの両方で動く。

## 拡張クエリの Parse／Bind／Describe（Issue #1759。親 #1758・WIRE-21 (1)・ERR-6 ポインタ）

- 受理: Parse で `COPY ... FROM STDIN`／`COPY (SELECT ...) TO STDOUT` を ParseComplete で受理する。
  Describe（statement）は ParameterDescription（0 個）＋ NoData、Describe（portal）は NoData、
  Bind はパラメータ 0 個で BindComplete。
- Parse 時検証: 他の文種と同じく Parse で許可リスト検証する（`EngineCore::parse_sql_prepared` が
  `validate_copy_tokens` を簡易クエリと共有。未定義表 `42P01`・許可外の形 `42601`・
  `operation_id` 必須化 `23502` の分類は簡易クエリの `begin_copy` と一致）。検証済みの文は
  `ParsedSql::Copy(ValidatedCopy)` で保持し、元の SQL テキストも持つ。`EngineCore::parse_sql`
  （簡易クエリ側の解析）は `COPY` を受理しない。
- `$n`: COPY に `$n` を置くと Parse で `42P02`（`ErrorClass::UndefinedParameter`・HTTP は 400）。
  位置検査（`42601`）より前、型宣言の過剰宣言（`08P01`）より前に判定する。文字列リテラル・
  コメント内の `$n` は字句解析で除外される。エラー後は既存の同期回復（Sync まで読み捨て）で
  接続を維持する。
- 一時表: 一時表を参照する COPY の Parse は `0A000`（fail-closed。一時表の経路〔`is_routable`〕が
  COPY を含まないため）。対応は Issue #1760 以降で判断する。
- Execute（#1760 で対応済み。次節参照。以下は #1759 時点の引き継ぎ契約の記録）: `execute_parsed_in_session`／`execute_in_active_txn` の
  `ParsedSql::Copy` の腕は `0A000` の fail-closed スタブ（行・台帳・世代に触れない。明示
  トランザクション中は Failed へ遷移）。#1760 は `ValidatedCopy::sql()` を `begin_copy`／
  `begin_copy_in_txn` へ渡す形でこの腕を置き換える。wire-server の `is_write_statement`
  判定（`extended_query.rs`）は `_` の腕で Copy を書き込み扱いにする点も #1760 で見直す。

## 拡張クエリの Execute（Issue #1760。親 #1758・WIRE-21 (2) ポインタ）

- 分岐位置: CopyIn／CopyOut は stream を要するため engine では実行できない。wire-server の
  `extended_query::execute_portal` が `ParsedSql::Copy` の portal を `execute_parsed_in_txn` へ渡さず
  横取りし、`handle_execute` が `simple_query::run_copy_statement`（`Finish::Continue`）経由で
  `copy.rs` へ委譲する。簡易クエリと同じ gating（`Failed` の `25P02`。拡張クエリは暗黙 Tx を持たない）と
  完了タグ・Tx 遷移を共有し、第 2 の COPY 実行器を作らない。engine の `ParsedSql::Copy` の
  `0A000` 腕は他の呼び出し元向けの防御的な fail-closed として残す。
- ReadyForQuery: Sync が送るため `copy.rs` は `CommandComplete` か ErrorResponse だけを書く。
  copy-in 中の Flush／Sync は既存どおり無視される（libpq 型の一括送信でも RFQ は完了後に 1 回）。
- portal 状態: 実行を試みる時点で `Failed` へ倒し、成功時のみ `Done { tag }` へ上書きする。
  再 Execute は既存の `Done` 契約どおりタグだけを再送する。失敗時は `copy.rs` が ErrorResponse を
  書き済みのため二重送出せず、`ignore_till_sync` だけを立てて Sync で回復する（`CopyStep::Failed`）。
  Terminate／早期 EOF は接続終了。
- TOCTOU: Parse 時の検証結果は信用せず、元 SQL を `begin_copy*` へ渡して実行時点で再検証する
  （Parse 後に表が DROP されていれば CopyInResponse の前に `42P01`）。
- `COPY (...) TO STDOUT` も同じ経路で処理する。`max_rows` は COPY には無関係で無視する。
- `is_write_statement`: COPY は計算より前に横取りされるため到達しない（明示の腕で明記）。
- 層 A: `crates/wire-server/tests/wire21_copy_execute.rs`（簡易クエリとのバイト同一性・
  テナント境界・libpq 型順序を含む）。実クライアント（psycopg の pipeline 等）での層 B 確認は
  未実施（親 #1758 で扱う）。#1761 への申し送り: エラー後の Flush／Sync 規則の詳細、
  ignore_till_sync 中に届いた CopyData／CopyDone／CopyFail の扱い。

## 拡張クエリの Sync 同期回復（Issue #1761。親 #1758・WIRE-21 (3) ポインタ）

COPY の Execute が失敗した後は、ErrorResponse を返して `ignore_till_sync` に入り、Sync で
ReadyForQuery を返して接続を継続する。層 A: `crates/wire-server/tests/wire21_copy_sync_recovery.rs`。

### 接続継続可否

| 事象 | 応答 | 接続 | RFQ 状態 |
| ---- | ---- | ---- | -------- |
| CopyFail・行デコード失敗・INDEX-4 上限超過・commit 時の制約違反 | ErrorResponse | 継続（Sync まで読み捨て） | 暗黙 `I`／明示 `E` |
| Execute 時の再検証失敗・gating（`25P02` 等） | ErrorResponse（CopyInResponse 前） | 継続 | 同上 |
| 受信中にトランザクションの時間の上限を過ぎ、猶予の内に CopyDone／CopyFail が届いた | `54000` | 継続 | 同上 |
| 同じく、猶予の内に届かない | FATAL `54000` | 切断 | - |
| フレーム TooLarge／Malformed | ErrorResponse | 切断 | - |
| 不正形 CopyFail・同期回復中の本文付き CopyDone | `08P01` | 切断 | - |
| 読み捨て予算超過 | `08P01` | 切断 | - |
| copy-in 中の非 COPY メッセージ（WIRE-21 (2)） | `08P01` | 切断 | - |
| Terminate／EOF | なし | 切断 | - |

### 規則

- Flush／Sync: copy-in 中（CopyDone／CopyFail 受信前）は既存どおり無視する。失敗後の Flush は
  何も返さず、Sync が ReadyForQuery を返す。ErrorResponse は Sync を待たず flush 済みで届く。
- 同期回復中の CopyData／CopyDone／CopyFail は、失敗の発生源を問わず応答なしで読み捨てる。
  本文はアロケートせず、`limits::COPY_DISCARD_MAX_BYTES`／`COPY_DISCARD_MAX_MESSAGES` の
  予算（`ExtendedQueryState` が保持し Sync で 0 へ戻す）で有界化する。
- 同期回復の外での CopyData／CopyDone／CopyFail は WIRE-8 の `0A000` + 切断のまま。
- 明示トランザクション中の失敗は `Failed`（後続は `25P02`）。暗黙トランザクションでは commit しない。

### 判断と対象外

- ErrorResponse は CopyDone／CopyFail 受信後にまとめて送る方式（簡易クエリ COPY と共有経路・
  WIRE-21 (5) のバイト同一性）を維持する。PostgreSQL 本家同等の即時送出は別課題。
- 実クライアント（psycopg 等）での層 B 確認は親 #1758 で扱う。

## Issue #1767: binary 形式のフレーム層（親 #1766・WIRE-23 (1)(2) ポインタ）

`crates/wire-server/src/copy_binary.rs` に、列の型を知らない binary COPY のフレームコーデックを新設した
（形式は PostgreSQL 公式ドキュメント「COPY — Binary Format」）。本番の呼び出し元はまだ無く、結線は
兄弟 Issue が担う（Issue #1769 で `COPY FROM` へ結線済み。writer だけ #1770 まで `dead_code` を許可）。

- 責務分割: parser（`BinaryCopyReader`）はヘッダ・タプル・トレーラをフィールド単位のバイト列へ分解するだけで、
  型変換は #1768、`CopyInSession` への結線と INDEX-4 上限との接続は #1769、`COPY TO STDOUT` は #1770。
  writer はヘッダ・タプル・トレーラを別関数にし、別 CopyData でも送れるようにした（`COPY TO` での実際の分割は
  Issue #1770 の節）。
- 状態機械: バイト単位で署名・flags・拡張長・タプルのフィールド数・フィールド長・本文を進め、
  CopyData の分割位置に依存しない。一度エラーになると以降の入力はすべて拒否する。
- 検証: 署名の完全一致、OID flag と critical flag の拒否、負のヘッダ拡張長の拒否（`22P04`）。
  フィールド数不一致・`-1` 未満の長さ・トレーラ後のデータ・途中終端も `22P04`。フィールド長と
  タプル合計の上限超過は確保前に `54000`。宣言長を確保量に使わず、ヘッダ拡張はカウンタで読み飛ばす。
- 終端: トレーラ済み、またはタプル境界での終端は成功。フィールド数の 1 バイト端数だけで終わる入力は
  PostgreSQL では EOF 扱いになりうるが、本実装は fail-closed で `22P04` とする（既知の相違）。
  0 タプルは parser では成功とし、空バッチの扱いは #1769 で engine の契約に接続する。
- 対象外・申し送り: `22P04` の `ErrorClass` variant と HTTP／nosql-api.md／err4 テストへの射影、
  `CopyFormat::Binary` の許可、`CopyResponse` の format 化は #1769／#1770（#1769 で FROM 側を実施。下の節）。

## Issue #1768: binary 形式の型コーデック（親 #1766・WIRE-23 (3) ポインタ）

`crates/wire-server/src/copy_binary_types.rs` に、列の型ごとの binary 値変換層を新設した。フレーム層
（`copy_binary.rs`）が切り出したフィールドを正規テキストへ復号し（COPY FROM）、結果セルを binary 値へ
符号化する（COPY TO）。本番の呼び出し元はまだ無く、結線は #1769（FROM）・#1770（TO）が担う。

- 対応型の単一情報源: `result_encoder::column_binary_support`（Bind・DataRow と同一集合）。新たに足したのは
  `WireType → BinaryParam` の網羅 `match`（`binary_param_for_wire_type`）のみで、`supports_binary()` との
  一致を単体テストで固定している。COPY binary はフィールドに OID を持たないため Bind の OID 照合は使わない。
- 対応型: 整数（int2/4/8）・float4/8・bool・text/varchar/bpchar・bytea・uuid・time・timestamptz・interval・
  numeric（`id` を含む）。DATE／TIMESTAMP／JSON／JSONB／配列／ENUM／VECTOR／型を持たない式列は
  `resolve_columns` が列集合ごと `0A000` で拒否する（CopyIn／CopyOutResponse の前に呼ぶ契約）。
- 方式: binary → 正規テキスト → engine の型付き束縛（Bind と同じ。binary ≡ text を構造的に保証）。
  符号化は DataRow と同じ `encode_binary_cell` を再利用し、長さ無しの `encode_binary_payload_into` で包む。
- エラー写像: 長さ不正・numeric 表現不正・不正 UTF-8・NUL は `22P03`、範囲外は `22008`、numeric 上限超過は
  `22003`、内部不整合は `XX000`。既存 `ErrorClass` で表せるため新 variant は無い。
- 既知の相違: 固定長型の長さ不足は PostgreSQL では `08P01`、本実装は `22P03`（WIRE-23 (3) ポインタに従う）。
  text の不正 UTF-8・NUL は PostgreSQL では `22021`、本実装は新 SQLSTATE を入れず `22P03`。
  非有限 float や CHAR(n) の詰め／切り詰め、`id` の扱いは engine の text 束縛と同じ結果になる。
- 対象外・申し送り: `copy.rs` への結線・`CopyFormat::Binary` の許可・`22P04` の `ErrorClass` は #1769／#1770。
  date／timestamp／json／jsonb／配列／enum／vector の binary 対応は WIRE-14 側の変更を伴う別課題。

## Issue #1769: binary 形式の COPY FROM 結線（親 #1766・WIRE-23 ポインタ）

`COPY <t> (<cols>) FROM STDIN WITH (FORMAT binary)` を受理し、binary タプルを既存の束縛経路
（`bind_copy_record` → `BoundInsert` → `commit_copy_in_txn_in_session`）へ流す。第 2 の書き込み経路は無い。

- 責務分割: フレーム解析（`BinaryCopyReader`）と型変換は wire-server、束縛・INDEX-4 上限・commit は engine。
  engine へは型変換済みの正規テキスト（`Vec<Option<String>>`）だけを `CopyInSession::feed_fields` で渡す。
  text/csv の `feed` と binary の `feed_fields` は、非公開の `RecordSink::push_record` を共有する
  （判定順序は フィールド数照合 → `--max-insert-rows`（指定時のみ）→ ④ チャンク数 → 束縛 → ② 行あたりのバイト量）。
  ③（生 CopyData 累計）は binary でも全 payload を `account_raw_bytes` で計上し、フレーム解析より前に判定する。
- 事前拒否: 列リストに非対応型（VECTOR・DATE・TIMESTAMP・JSON・JSONB・配列・ENUM）があれば、
  `copy_binary_types::resolve_columns`（Issue #1768）で `CopyInResponse` を送る前に `0A000` で拒否する。
  engine の列種別は結果側の列メタへ写して対応可否を決める（疑似列 `id` は numeric）。
- `CopyInResponse` は全体 format と各列 format を 1 で返す（`CopyOutResponse` の binary は #1770）。
- エラー: フレーム不正は新設の `22P04`（`ErrorClass::BadCopyFileFormat`。HTTP は 400、NoSQL からは到達しない）、
  フィールド長・フレーム上限は `54000`、値の変換失敗は `22P03`（長さ・表現）／`22008`／`22003`。Bind では
  長さ不正が `08P01` だが、COPY は接続を維持するデータエラーとして `22P03` に揃えた。既存契約どおり
  エラーは保持し、CopyDone／CopyFail を受けてから ErrorResponse を返す（以降の CopyData は discard 予算で読み捨て）。
  全体ロールバックと、明示トランザクション中の失敗での `Failed` 遷移は text/csv と同じ。
- オプションの併用: binary と DELIMITER／NULL／HEADER／QUOTE／ESCAPE の併用は `0A000` で拒否する。
- 既知の相違: 疑似列 `id` は結果側の公告に合わせて numeric で復号する（int8 で送ると `22P03`）。0 タプルは
  `COPY 0` ではなく空入力と同じ `22000`。不正な UTF-8 と NUL は PostgreSQL の `22021` ではなく
  `22P03`（#1768 の方針）。タプル境界で終わりトレーラが無い入力は成功（PostgreSQL と同じ）。
- 層 A: `crates/wire-server/tests/wire23_copy_binary_from.rs`（分割位置・上限・全体ロールバック・
  明示 Tx・テナント境界・拡張クエリ）、`crates/engine/tests/copy_from.rs`・`copy_options_parse.rs`。

## Issue #1770: COPY TO STDOUT の binary 出力（親 #1766・WIRE-23 ポインタ）

`COPY (SELECT ...) TO STDOUT` が `WITH (FORMAT binary)` と旧構文 `BINARY` を受理し、PostgreSQL の
binary COPY 形式で結果を返す。`COPY FROM` の binary は Issue #1769 で別途受理する。

- engine: `CopyFormat::Binary` を追加（公開 enum への variant 追加のため破壊的変更）。`copy_options::resolve` は
  方向を問わず binary を受理する（FROM は #1769）。`DELIMITER`／`NULL`／`HEADER`（`false` 以外）／`QUOTE`／`ESCAPE` との
  併用は PostgreSQL 17 に合わせて `0A000`（固定文言、値は含めない）。`HEADER false` と `ENCODING 'UTF8'` は受理。
  binary の既定値は text と同じで、オプション未指定なら `reject_unapplied_for_to` のゲートを通る。
  - CopyOutResponse: 全体・列ごとの format をすべて `1` にする（text／csv と CopyInResponse は `0` のまま）。
- 型: フィールドは `result_encoder::encode_binary_field_into` で書く。DataRow（result format 1）と同じ
  エンコーダを共有するため、対応型は WIRE-14 と共通で、#1768 の型拡充は COPY TO にも自動で反映される。
  tuple のバイト列は DataRow 本文（Int16 のフィールド数 + 各 Int32 長付きフィールド、NULL は `-1`）と同一。
- 非対応型: 列に WIRE-14 非対応の型（vector、配列、enum、json 系、date、timestamp 等）を含む場合、
  CopyOutResponse を 1 バイトも送る前に `0A000` で拒否する。明示トランザクション中なら `Failed` へ遷移する。
  文言は固定で列番号以外の情報を含めない。既知の相違: PostgreSQL は全型を出力できるが、本実装は拒否する。
- CopyData の分割: 先頭の CopyData にヘッダと最初の tuple、以降は 1 tuple ごとに 1 CopyData、トレーラは
  単独の CopyData、0 行のときはヘッダとトレーラを 1 個の CopyData にする。分割はクライアントにとって
  意味を持たず、PostgreSQL とバイト単位の一致までは断言しない。
- CopyOutResponse 後のエンコード失敗（float4 の縮小で精度が落ちる等）は text 経路と同じく `XX000`。
- 表形 `COPY t TO STDOUT` は Issue #1771。`run_copy_to` は `CopyPlan::To` の format に依存するだけなので、
  表形が同じ plan を返せば binary も引き継ぐ。
- 対象外: COPY FROM binary と TO→FROM の往復（#1769）、型の拡充（#1768）、TO 側のオプション適用（#1765）。

## Issue #1773: 複数文メッセージ内の COPY の分割実行（親 #1772・WIRE-20 ポインタ）

- 暗黙トランザクション内の COPY を受理する。`simple_query::run_implicit_statements` が COPY の文で
  `run_copy_statement_as` を呼び、`copy::run` が CopyIn／CopyOut を完結させてから次の添字の文へ進む。
  応答順は、先行文の応答、COPY のサブプロトコル、`COPY n`、後続文の応答、`ReadyForQuery`（1 回）。
- 後続文の「保留」は 'Q' 本文の借用スライス上の次の添字であり、新しいバッファは作らない。保留データの
  上限は `MAX_MESSAGE_LEN`（1 MiB）と `MAX_STATEMENTS_PER_QUERY`（16 文。超過は COPY に入る前に `54000`）で
  構造的に有界。CopyData は COPY ごとの `CopyInSession`（INDEX-4 の逐次判定）と読み捨て予算で有界。
- commit 位置: 最後の文が COPY のとき、通常の文の `ImplicitFinal` と同じく緊急応答の登録区間の内側で
  `commit_implicit` を行う。COPY FROM は `CommandComplete "COPY n"` の前、COPY TO は CopyOutResponse の前。
  commit 失敗時は `CommandComplete`／CopyOutResponse を送らず ErrorResponse を返す。途中の COPY は commit しない。
- 失敗経路（CopyFail・デコード失敗・上限超過・Terminate）は暗黙トランザクションを `Idle` へ戻して
  先行文の書き込みも破棄する（fail-closed）。暗黙トランザクションはライタゲートを保持したまま CopyData を
  待つが、保持時間はフレーム受信期限とトランザクションの `max_duration` で有界（明示トランザクションの COPY と同じ）。
- 既知の相違: COPY TO が最後の文のとき commit を CopyOut の前に行う（commit 失敗時の応答の形だけが
  PostgreSQL と異なりうる）。拡張クエリは暗黙トランザクションを持たないため本節の対象外。
- 網羅的なロールバックの組み合わせと `25P02` の整合は、次の「Issue #1774」節。

## Issue #1774: 複数文メッセージ中の COPY の原子性とエラー伝播（親 #1772・WIRE-20 ポインタ）

Issue #1773 の実装に対し、失敗要因と COPY の位置の組み合わせを層 A（`wire20_copy_atomicity.rs`）で固定した。
実装コードの変更は不要だった（各失敗経路が `fail()`／`abort_implicit()` を通り `Idle`／`Failed` へ収束する）。

暗黙トランザクション（`Idle` から開始。いずれも `ErrorResponse` の後に `ReadyForQuery('I')` が 1 回だけ来て、
以降の文は実行されず、先行文の行・`operation_id` 台帳・セッション状態が残らない）:

| 失敗要因 | COPY の位置 | SQLSTATE |
| -------- | ----------- | -------- |
| 後続文のエラー | 先頭／途中（COPY FROM・COPY TO） | 後続文の SQLSTATE |
| デコード失敗 | 途中 | `22000` |
| INDEX-4 超過 | 最後 | `54000` |
| commit 失敗（遅延 FK） | 最後（FROM は `COPY n` 前、TO は CopyOutResponse 前）／途中 | `23503` |
| COPY TO の binary 非対応型 | 途中 | `0A000` |
| 同一メッセージ内の `operation_id` 再利用 | 先頭 | `25000` |
| 読み捨て予算超過・早期 EOF | 最後 | `08P01` の後に切断／切断。ライタは解放される |

明示トランザクション（25P02 規則との整合）:

- COPY の失敗（CopyFail・デコード失敗・binary 非対応型）で `Failed`（`'E'`）へ遷移し、同じメッセージの
  後続文（`COMMIT` を含む）は実行されない。
- `Failed` 中の COPY は CopyIn へ入らず `25P02`（複数文でも先頭で停止）。`ROLLBACK` の後の COPY は通常どおり実行される。
- 既知の相違: `Failed` 中の `COMMIT` は `25P02` で `'E'` のまま（PostgreSQL は `ROLLBACK` タグを返す。
  既存の fail-closed 契約を維持）。
- 対象外: COPY 位置での commit 後 panic の緊急応答検査（新しい障害注入点が必要）。

## Issue #3253: COPY (集計 SELECT) TO STDOUT（SQL-34・WIRE-22 ポインタ）

- 構文段: `validate_copy_to_tokens` が `Statement::Aggregate` も受理する。`ValidatedCopyTo.inner` は
  `CopyToSource`（`Scan`／`Aggregate`）へ変わった（公開型の破壊的変更。テーブル形は常に `Scan`）。
- 実行段: `EngineCore::run_copy_to_scan` が集計を、通常の SELECT の集計アームから切り出した
  `run_validated_aggregate` へ渡す（サブクエリ解決・RLS・グループ数上限を共有し、第 2 の実行器を持たない）。
  結果列が HALFVEC／INT8VEC／SPARSEVEC なら `0A000`、結果件数が `--max-result-rows` を超えれば
  明示 `LIMIT` や単一行集計を含め無条件に `54000`（CopyOutResponse より前に確定。部分出力なし）。
- 権限ゲート: 括弧形は集計も通常の SELECT と同じ列走査規則（`ColumnSpec::Scan`）。
- 拒否の維持: 順位付き SELECT・`USING PLAN`・JOIN・集合演算・評価後射影が要る CTE・WHERE 中の
  サブクエリは従来どおり `42601`。評価後射影を要しない CTE は通常の SELECT と同じく集計へ畳まれて受理される。
- wire-server のコード変更なし（`QueryResult` 汎用の符号化をそのまま使う）。

## Issue #3310: 大量 COPY と ③ の計測（WIRE-17・INDEX-4 ポインタ）

行の形から ① を外したあとの COPY の資源上限は ②（1 行 16 MiB）・③（CopyData 累計 64 MiB。
デコード前の生バイトで数える）・④（行数 = チャンク数。既定 4096）・1 メッセージ 1 MiB である。
改行のない行は `pending` に溜まるが、③ が保持量の上限になる（試験で固定）。

### 計測

`make bench-copy-volume`（`crates/engine/benches/copy_volume_bench.rs`。手動・CI 非対象）。
表は `docs(embedding VECTOR(d), lang TEXT)`、text 形式、各要素は小数 6 桁。約 1 MiB の塊を `feed`
する。実行環境: Linux 7.0（x86_64）・Intel Core i7-13700K・release ビルド。値は 1 回の実測で参考値
（経過時間は行の文字列生成を含む。ピークメモリはプロセス単位の `VmHWM`）。

| d | 1 行（バイト） | ③ 内の最大行数 | 構成 A（④ 4096）で拒否 | 構成 B（④ 100 万）で拒否 | ③ 直下の COPY の経過時間 | ピークメモリ（生バイトに対する倍率） |
| -- | -------------- | -------------- | ---------------------- | ------------------------ | ------------------------ | ------------------------------------ |
| 128 | 1,159 | 57,902 | 3,616 行で `54000`（④） | 56,952 行で `54000`（③） | 786 ms（56,952 行） | 105 MiB（1.66） |
| 768 | 6,919 | 9,699 | 4,077 行で `54000`（④） | 9,664 行で `54000`（③） | 716 ms（9,664 行） | 96 MiB（1.51） |
| 1536 | 13,831 | 4,852 | 4,050 行で `54000`（④） | 4,800 行で `54000`（③） | 695 ms（4,800 行） | 91 MiB（1.44） |

構成 A の受理行数が 4096 未満なのは、拒否の判定が約 1 MiB の塊の単位だからである（塊を足すと
4096 を超える回で拒否される）。

### 結論

- 既定では、1 行が平均 16 KiB（64 MiB ÷ 4096）以下なら ④ が先に効き、これを超える行（d が約 1,800
  を超える text 形式）で ③ が先に効く。d = 1536 でも 4096 行（約 56 MB）までは ③ 内に収まる。
- ③ 直下（約 64 MiB）の COPY のピークメモリは生バイトの 1.4〜1.7 倍（約 90〜105 MiB）で、経過時間は
  0.7〜0.8 秒だった。
- 既定値（③ 64 MiB・④ 4096）は変えない。変更が要るかは別判断（受け皿 Issue は未起票）。
- 未検証: ピークメモリの他 OS での値、`--durability` が異なる構成、同時に複数接続が COPY する場合。

## Issue #3550: DDL を積んだ Tx の COPY（SQL-80・WIRE-17・WIRE-20 ポインタ）

- 簡易クエリの `COPY`（明示 Tx・複数文メッセージの暗黙 Tx）は、同じ Tx の `CREATE TABLE`・`ADD COLUMN`・`CREATE INDEX` の後でも受理する。束縛スキーマ・検証・
  commit 時の照合は共有 write txn から読む。権限・ポリシー・ロール・トリガの DDL の後、SCHEMA の DDL の後、DROP の後は `0A000`（受け皿は #3533）。
- 拡張クエリ（Parse・Bind・Execute）の COPY は、Bind 時に確定済みカタログで宛先を解決する。DDL 済みの Tx では Execute の入口が `0A000`
  （CopyInResponse を送らない。受け皿は #3533）。同じ Tx で作った表への COPY も、Parse・Bind は重ね見で通る（#3551）が Execute の入口が同じく `0A000`。
- 暗黙 Tx の COPY は DDL と 1 つの原子的な単位になる。COPY の失敗で、同じメッセージで作った表ごと消える。
- 詳細は [explicit-transaction.md](explicit-transaction.md) の「#3550 の実装記録」。

## Issue #4587: COPY TO の内側の採番（SQL-80・WIRE-20 のポインタ）

`COPY (SELECT ...) TO STDOUT` の内側の採番は `SELECT` と同じ数を消費し、自動コミットでは文単位の暗黙 Tx で commit する。詳細は [sequence-namespace-and-ledger.md](sequence-namespace-and-ledger.md)「Issue #4587 実装記録」。

- 関数の EXECUTE 権限は `SELECT` と同じく `COPY` の区間で検査する（DDL を積んだ Tx は同じ write txn から引く）。権限が無ければ採番の前に `42501`。
- `FORMAT binary` で出力できない型の列は、採番の前に `0A000`。型の判定は出力側（wire-server）が `SessionState::set_copy_binary_support` で engine へ渡し、判定が無い呼び出しも `0A000`（fail-closed）。
