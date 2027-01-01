# 文の協調的中断と切断検出（Issue #1798）

## ステータス・対象

- ステータス: 採用（設計記録。Issue #1798 で実装）
- ビヘイビア ID（ポインタのみ）: SQL-34・WIRE-11（関連: WIRE-15・ERR-6・SQL-71）。spec 本文は転記しない
- 対象: engine の協調的中断の仕組み（`engine::interrupt`）と `57014`、wire-server の切断検出（`liveness`）
- 後続: #1950（statement_timeout。#1952・#1954 は完了。#1951 の機構は本文「文単位のデッドライン」節、#1953 の結線は「書き込み・COPY・ベクトル検索への結線」節）

## 背景

`LIMIT` 省略の結果は `cap + 1` 件目の確定で `54000` になる（[limit-omitted-result-cap.md](limit-omitted-result-cap.md)）。
ただし「上限内だが走査が長い」文は、クライアントが切断しても走査を続け、接続スレッドと接続スロットを占有し続けていた。
engine には中断の仕組みが無かったため、実行中の文を外から止める共通の入口を作った。

## 設計

### engine の中断スコープ

- `InterruptScope::install(poll)` が thread-local に `poll` を積み、RAII ガードの drop で外す（入れ子可）
- 走査ループは `interrupt::check()?` を呼ぶ。スコープが無ければ何もしない。`CHECK_STRIDE`（1024）回に 1 回、導入後の初回は必ず `poll` を評価する。中断が確定したら以降はラッチして同じ理由で失敗させる
- 集計の 3 つの行ループ（#3208）と GROUP BY の索引の列挙形のスロットループ（#3585）は `interrupt::RowCheck`（ループ局所のカウンタ）経由で、`ROW_CHECK_INTERVAL`（`CHECK_STRIDE` と同じ 1024）行ごとに間引きを通さず即時評価する。行ごとの thread-local アクセスを避けるための変更で、遅延の上限の記述は不変（[aggregate-loop-regression.md](aggregate-loop-regression.md)）。GROUP BY の全走査・候補走査形・JOIN 集約は計測で負担が帯内だったため行ごとの `check()` のまま
- `poll` が返す `InterruptReason` は `ClientGone`（本件）・`UserCancel`・`StatementTimeout`（#1951 の `DeadlineScope` が発生させる）
- エラーは `SqlSurfaceError::QueryCanceled` から `ErrorClass::QueryCanceled`（`57014`、ラベル `QUERY_CANCELED`）。文言は PostgreSQL と同じ固定の英語で、理由・件数・テナント・行の内容を含めない。HTTP への射影は 503
- 確認点: `sql::scan::with_visible_row`（全走査経路が通る入口。順序なし・経路 (A)・(B) の両パス・PK 点検索・GIN 候補）、`sql::window` の実体化ループ、`sql::group_by`・`sql::aggregate` の行取り込みループ、`sql::relation_snapshot` の入力読み込み、`sql::join::exec` のプローブと一致ペアのループ
- 置かない場所: commit 処理中・台帳（recovery）・commit 成功境界より後。中断は commit 前の `Err` としてしか起きないので、autocommit は副作用ゼロ、明示トランザクションは `Failed`（`25P02`）という既存の契約がそのまま成り立つ
- 分割実行 DML（PARTITIONED）は `interrupt::suppressed` でジョブ全体を包み、この Issue では中断の対象外にする。チャンク commit 後に `57014` を返すと、commit 済みなら `VD001` という契約（SQL-32／SQL-71 (4)）とずれるため。文の期限だけは #1953 で注入時計により明示評価する（「書き込み・COPY・ベクトル検索への結線」節）
- `SessionState` や `PolicyContext` には載せない。前者は値型で `sql/transaction.rs` が clone して巻き戻し、後者は `Eq` を索引の同一性照合に使っているため。engine には既に thread-local の前例がある
- `parallel_search` の `thread::scope` ワーカーからは thread-local が見えない。距離 ORDER BY の `LIMIT` 省略は #2242 の管轄で本件の経路外

### 文単位のデッドライン（Issue #1951）

SQL-71 のポインタ。statement_timeout の engine 側の機構で、同じ `interrupt::check()` に時刻比較を足して実現した（第 2 の仕組みは作らない）。`57014` と `InterruptReason::StatementTimeout` を共有する。

- API: `StatementDeadline`（`disabled`／`after(start, timeout)`／`at(instant)`・`is_expired_at`・`remaining_at`・`check`）、`DeadlineScope::install(deadline)`（RAII の `DeadlineGuard`）、`current_deadline()`。`timeout` が 0 のときと加算が溢れるときは無効（PostgreSQL の `0` = 無効に合わせる）
- 置き場所: poll スタックとは別の thread-local スロット（期限・残り確認回数・ラッチ）。poll スタックは最内スコープしか評価しないため、期限をスタックへ積むと liveness スコープと重ねたときに切断検出か期限のどちらかが評価されなくなる。別スロットなら導入順・入れ子に影響されず、liveness を持たない経路（将来の HTTP 表層）にも期限だけを入れられる。不採用案: `Scope` に期限フィールドを足す方式（最内限定の評価規則を引きずるため）
- 入れ子は厳しい側が勝つ（`min`）。内側で期限を緩められない。ガード drop で直前のスロットへ戻る
- 評価順: `suppressed` 区間なら期限も評価しない → デッドライン → poll スタック
- チェック頻度: `CHECK_STRIDE`（1024）を共有し、カウンタはデッドライン専用に持つ。導入後の初回は必ず時計を読み、以後は 1024 回に 1 回。期限超過を検出したらラッチする。確認点は既に行ループ単位なので、1024 回に 1 回の時計読み出しは行処理コストに対して無視できる
- 無効時のコスト: thread-local の読み出しと分岐 1 つだけで、時計は読まない。時計の読み出しは `clock_now()` に集約し、単体テストが「無効時は 0 回・有効時は stride ごとに 1 回」を決定的に固定する（壁時計ベンチは揺らぐため受け入れの根拠にしない）。既存ベンチでの実測確認は #1950 全体の受け入れで扱う
- 期限後の中断遅れの上限（SQL-71 (3) のポインタ）: 期限到達後、最大 `CHECK_STRIDE` 回分の確認点間隔の処理時間 + 確認点を持たない区間（ソート本体〔比較関数内は中断しない。「確認点の網羅表」節〕・ベクトル検索カーネル等。後者は #1953 で結線）+ `Err` の巻き戻し。壁時計の固定値ではなく「最も重い確認点間隔の 1024 倍」として見積もる。重い 1 反復を持つループで間隔を縮める必要が出たら別判断とする
- 既存の資源上限（総走査行数・結果件数・明示 Tx の時間／文数・書き込みロック待ち）には手を入れない。デッドラインはそれらを緩めも置き換えもせず、先に達したもので止まる
- エラー文言: `StatementTimeout` は `canceling statement due to statement timeout`、それ以外は従来の `canceling statement due to user request`。いずれも固定文言で件数・テナント・期限値を含めない
- `parallel_search` のワーカースレッドからは thread-local が見えない（期限の伝搬は対象外）

後続への申し送り: セッション状態・`SET`／`SHOW statement_timeout`・wire の `'Q'`／`'E'` での導入は #1954（完了。「wire・CLI の結線」節）、走査・結合・集約・ソートの確認点は #1952（完了。次節）、書き込み・COPY・ベクトル検索の確認点とロック待ちの期限内計上（`remaining_at`／`current_deadline`）は #1953、分割実行 DML への期限適用は #1950。

### 確認点の網羅表（Issue #1952）

commit 前の読み取り側 SQL 実行ループに `interrupt::check()?` を結線した（SQL-71 のポインタ）。

- 粒度: 件数がテーブル行数・結果行数・タプル数・グループ数に比例するループは 1 反復ごとに 1 回置く。列・セル・計画項目の反復（件数が SQL 文の大きさで有界）には置かない。二重ループは内側の 1 反復が重くなりうる場合のみ内側にも置く
- ソート本体: `sort_by` の比較関数は `Result` を返せず、途中から全順序でなくなる比較関数は標準ソートが panic しうるため、比較関数内では中断しない。各ソートの直前のキー抽出ループに行ごとの確認点を置き、ソート直後に 1 回確認する。ソート本体（O(n log n)）は確認点を持たない区間として残るが、n は結果行数・JOIN 出力・グループ数・共有バイト予算の既存上限で有界
- 確認点は commit 前の `Err` としてのみ発火する（commit 処理・台帳・成功境界より後には置かない）。中断を `None`・空結果・フォールバックへ化けさせない（索引集約の `54000` 退避判定は別文言のため中断は伝播する）

| 経路 | モジュール::ループ | 確認点 |
| ---- | ------------------ | ------ |
| 単一表走査 | `scan::with_visible_row`・`relation_snapshot` | 既存（#1798） |
| 単一表の索引集約 | `aggregate`（スナップショット可視行・候補スロット） | 新規（#1952） |
| 単一表の索引集約（スナップショット採取） | `aggregate::capture_scalar_index_snapshot` | 対象外（戻り値が `Option` で、中断が `None`＝フォールバックに化けるため。採取は派生キャッシュで 1 回限り） |
| GIN 相当索引 | `gin_scan`（テナント列挙・縮退範囲走査・leapfrog 交差・k-way マージ） | 新規（#1952） |
| JOIN | `join::exec`（ビルド側・プローブ側・一致ペア・実体化・順序配列構築・ソート直後） | 既存＋新規（ビルド側を無条件化・実体化・順序配列・ソート直後） |
| JOIN | `join::residual`（残余 WHERE・ORDER BY のキー抽出・ソート直後）・`join::mod`（出力射影）・`join::aggregate`（取り込み・確定・ソート直後・出力） | 新規（#1952） |
| JOIN | `join::nlj`・`join::semi` | 既存（#1798） |
| GROUP BY・集約 | `group_by`（索引経路のグループ・スロット・候補、グループ確定、ソート直後、出力射影）。列挙形のスロットは `RowCheck`（#3585） | 新規（#1952） |
| GROUP BY・集約 | `group_by`・`aggregate` の行取り込み、`window` | 既存（#1798） |
| 集合演算 | `set_op::eval_tree`（UNION／INTERSECT／EXCEPT の行ループ） | 新規（#1952） |
| サブクエリ | `subquery`（IN・数量比較・スカラー投影の統合・相関集約・相関キー構築） | 新規（#1952）。本文の評価は既存経路 |
| CTE・派生表・関数スキャン | `view_buffered`（外側 WHERE・ウィンドウ・射影・集計・ソート・並べ替え適用） | 新規（#1952）。本文は既存経路。再帰 CTE（`recursive_eval`）は既存 |
| 点検索・カーソル・定数 SELECT | `pk_point`・`cursor`・`fetch_clause`・`const_select` | 不要（件数が有界） |
| 書き込み・COPY・ベクトル検索 | `insert_select`・`dml_from*`・`view_dml`・HNSW・sparse 等 | #1953 |
| `USING PLAN` の LLM と埋め込みの待ち | `core::expand_query`・`query_planner::LlmStream`（待ちを 50 ms ごとに区切る。独自の `LlmClient` と `Embedder` は戻った直後） | #4661 |
| 分割実行 DML | `partitioned`（`interrupt::suppressed`） | #1950 |

### 書き込み・COPY・ベクトル検索への結線（Issue #1953）

SQL-71・SQL-32 のポインタ。#1951 の機構を、書き込み・COPY・分割実行 DML・ベクトル検索・GPU バッチへ広げた。期限が無効なら従来と挙動・性能は変わらない（時計を読まない）。導入口（wire の `statement_timeout`）は #1954。

確認点

| 経路 | 場所 | 中断時の扱い |
| ---- | ---- | ------------ |
| INSERT／UPSERT／UPDATE／DELETE／TRUNCATE の行ループ | `tenant::check_interrupt`。候補の列挙（`enumerate_dml_candidates_with`）・適用段・INSERT の行書き込み・UPSERT の行ごとの分岐・TRUNCATE の表ごとの段・FK 参照アクションの連鎖の段・置換（`replace_typed_rows_by_text_key`） | commit 前の `Err`。autocommit は副作用ゼロ、明示 Tx は `25P02`（savepoint があれば `ROLLBACK TO` で復帰） |
| COPY FROM | 開始時の期限を `CopyInSession` に保持し、`feed`／`feed_fields`／`finish`・行の取り込み（1024 行に 1 回）で確認する。バッチへ引き継ぎ、`commit_copy_in(_txn)` が `DeadlineScope` に入れて INSERT の行ループと書き込みロック待ちへ効かせる | 同上。台帳にも残らない |
| 書き込みロック待ち | `Storage` の writer 取得点（autocommit・明示 Tx・分割実行のチャンク）の待機時間を `min(write_lock_wait, 残り時間)` にする（`interrupt::effective_lock_wait`）。期限が先に来た待機失敗は `55P03` ではなく `57014`（`interrupt::lock_wait_error`。写像点は DML・DDL・Tx・分割実行の取り消し） | 待機を縮めるだけで `write_lock_wait` の上限は緩めない。NOWAIT・`SKIP LOCKED` の判定は変えない |
| 分割実行 DML | `suppressed` を維持したまま、`chunk_loop` がジョブ開始時に期限を読み、注入時計で (a) チャンク開始前 (b) 走査の行ごと (c) 適用段の打ち切り判定 (d) commit 直前を評価する（`PartitionedStopCause::DeadlineExceeded`） | 実行中のチャンクは commit せず破棄する（適用段で検出しても部分 commit にしない）。commit 済みが無ければ `57014`、あれば `VD001`（原因 `57014`）。同じ `operation_id` の再送で続きから再開できる |
| kNN・WHERE 付き kNN・hybrid・HNSW | arena の構築ループ（redb 走査・キャッシュ済み行・部分集合）。RLS で落ちる他テナント行も走査コストを払うため `predicate` より前に置く。DISTANCE 段の呼び出しの直前と直後に即時の確認を置く。`ArenaError::Interrupted` を `57014` に戻し、WHERE 内の評価が返した `57014` も `XX000` に丸めない | commit 前の読み取りなので副作用なし |
| GPU バッチ（engine の公開 API を直接呼ぶ用途） | `run_batch_search` の行ループ、`run_tiled_batch_search` の group／tile／chunk 境界。`BatchSearchError::QueryCanceled` | 必ず `BatchExecError::Input` で返し、CPU 縮退・ラッチ・縮退イベントを起こさない |

commit 境界より後（`commit_boundary::commit` の後・台帳の記録・recovery）には確認点を置かない。

分割実行で `suppressed` を外さない理由: 切断（`ClientGone`）まで分割実行で効かせると #1798 の判断（チャンク commit 後に `57014` を返さない）が崩れる。期限だけを注入時計で明示評価すれば、既存の `committed == 0 ? 原因のコード : VD001` の写像がそのまま SQL-71 (4) を満たす。#1951 の「分割実行への期限適用は #1950」の申し送りは本 Issue で置き換える。

公開 API の変更（BREAKING）: `ArenaError::Interrupted(InterruptReason)` と `BatchSearchError::QueryCanceled { reason }` を追加した（網羅的 `match` の下流は追随が必要）。`TenantWriteError` には variant を足さず、`TriggerFailed` が `SqlSurfaceError` を透過するキャリアとして `57014` を運ぶ。`core_api.snapshot` は `ArenaError` の追記で更新した。

中断遅れの上限: 行ループは「最も重い 1 反復 × `CHECK_STRIDE`」。ベクトル検索は距離カーネル・`parallel_search` のワーカー・HNSW の ef 探索と索引の構築（キャッシュミス時）の内部に確認点を持たないため、期限後も呼び出し 1 回分（HNSW 索引構築を含みうる）が走り切ってから、直後の確認で止まる。

テスト: `tests/sql_t40_up/sql1953_deadline_writes.rs`・`sql1953_deadline_vector.rs`（sleep なしの決定的テスト）、`tests/sql1953_deadline_lock_wait.rs`（実時間のロック待ち。束ねず単独）、`tenant/partitioned_dml/tests.rs`（疑似時計）、`batch_search`・`batch_fallback`・`arena`・`interrupt/deadline` の単体テスト。

対象外（#1953）: wire の `SET`／`SHOW statement_timeout`・起動時 CLI・`'Q'`／`'E'` での導入（#1954。COPY FROM でクライアントのデータ送信を待つ読み取りは協調的中断では止められない）、距離カーネル内部・`parallel_search`・HNSW 内部への確認点（`KernelError`／`SearchProvider` の公開 API 変更と `search_or_fallback` の縮退吸収の整理が要る）、DDL の行ループ（索引構築・`ALTER TABLE` の書き換え）、分割実行での `ClientGone`・SQL-77 のチャンク間待機、HTTP（NoSQL）表層の既定値、既存ベンチでの無効時オーバーヘッドの実測。

### Tx 内 DDL の走査ループ（Issue #3314）

既存行を走査する DDL（一意制約の重複走査・`SET NOT NULL`・部分/式索引の既存行検証・GIN の初回構築・生成列の `ADD COLUMN`・実体化ビューの一意索引）の行ループに `check_reason()` を置いた。エラーは `CatalogError::Interrupted` で返し、表層で `QueryCanceled` に写す。確認点は commit より前にあるため副作用は残らない。明示・暗黙 Tx の DDL は `execute_table_ddl_in_txn` が Tx の持続時間の期限を張るため、`statement_timeout` との早い方で打ち切られ、Tx の期限なら `54000` になる。同じ本体を通る autocommit の DDL も `statement_timeout`・切断検出で中断できる。テスト用プローブ（`install_fire_after_checks`）は入れ子の `install` で外れない。

結合テスト用に、即時確認点（`check_now_reason` 系。時計を直接読む）も通過回数に数えるプローブ `install_fire_after_checks_counting_immediate`（Issue #3611）を足した。時計は読まず、発火へ遷移した確認点の名前を別の thread-local に記録し、`probe_fired_site` で読める（名前の無い確認点は `(unnamed)`）。既存の `install_fire_after_checks` の意味は変えない（他の結合テストの確認回数の較正を守るため）。本番経路ではプローブが無効で、判定と時計の読み出しは従来と同一。

アドバイザリロックの待ち（Issue #4531。[advisory-lock.md](advisory-lock.md)）は、100 ms ごとに間引きなしの即時確認点（`check_now_at`）で切断・取り消し・期限を確かめる。

### wire の切断検出

- `WireStream::liveness_probe()`（既定は `None`）が、接続ソケットの複製と受信経路と共有する side buffer の組を返す。認証後セッションの受信経路は `SideBufTcp` で包み、TLS 接続でも TLS レコード復号より下層（生バイト列）に置くため順序が保たれる
- `post_auth_loop` が `'Q'`（COPY のサブプロトコルを含む）と `'E'` の処理中だけ、`liveness::install` で切断検出のスコープを入れる。接続ごとに複製を 1 回だけ取り、メッセージごとの dup を避ける
- probe は `PROBE_INTERVAL`（250ms）以上の間隔で、非ブロッキングにして読めるバイトを上限（`SIDE_BUF_CAP` = 64KiB）つきの side buffer へ実際に読み取り、必ず blocking へ戻す。peek は未読バイトが残ると FIN 到達後も同じバイトを返し切断を判別できないため使わない（Execute と Sync を続けて送って閉じる通常の拡張クエリで起きる）。read が `Ok(0)`・`ECONNRESET` 等なら `ClientGone`、`WouldBlock` は継続、blocking へ戻せなければ接続を閉じる側へ倒す。受信経路は次の読み取りでまず side buffer を消費するのでバイトは欠けず順序も崩れない。side buffer が満杯の間は切断判定をせず生存扱い（クライアントが送信中。64KiB を超える未読パイプラインの後に閉じた場合は走査終了まで検出しない）
- 中断後は通常のエラー経路に乗る。ErrorResponse の書き込み失敗で接続が終わり、`SessionTransaction` の drop でライタが解放される
- PostgreSQL 17 との差: PG は既定（`client_connection_check_interval = 0`）では実行中の切断を検出しない。本実装は資源保護のために常に検出する。書き込み側だけ閉じた（半閉じ）クライアントも切断として扱い中断する。CLI での切り替えは足していない

### CancelRequest（今回は受け付けない）

spec の wire-protocol の「制約・宿題」は CancelRequest を未対応としており、WIRE-8 の改訂注記は WIRE-11 の確定後に拒否契約へ縮小改訂するとしている。
SQL-34・WIRE-11 に CancelRequest の受理契約は無いため、認証の無い新しい入口は有効にせず、現行の拒否契約を変えない。
spec 側の判断（CancelRequest の受理契約の新設）が必要で、Issue の受け入れ条件のうち「CancelRequest で止める」は未達として残る。

将来受け付けるときの前提条件:

- BackendKeyData の secret は CSPRNG（`auth::read_urandom`）から作る。現状は連番カウンタで予測でき、pid もプロセス共通のため、そのまま受け付けると他接続（他テナント）の文を推測でキャンセルできてしまう
- pid は接続ごとに一意にし、接続ごとの中断ハンドルをプロセス全体のレジストリ（`pid → (secret, handle)`）に登録する。セッション終了時に RAII で必ず外す
- CancelRequest は長さを厳密に検証し（16 バイト）、secret は定数時間で比べ、一致の有無にかかわらず応答を送らずに閉じる。TLS 前後の経路を同じ関数で扱う
- アイドル中に届いたキャンセルは無視し、文の開始時に中断状態を戻す

### wire・CLI の結線（Issue #1954）

SQL-71・SQL-46 のポインタ。#1951 の機構を、セッション変数 `statement_timeout` と起動時 CLI に結線した。

- 値の置き場: `SessionState` の `statement_timeout_ms`（現在値）と `statement_timeout_reset_ms`（`RESET`／`SET ... TO DEFAULT` の戻り先）。`BEGIN`・`SAVEPOINT` で複製され `ROLLBACK`・`ROLLBACK TO` で復元されるため、Tx 内の `SET` の巻き戻しは追加実装なしで得られる
- 構文: `SET [SESSION] statement_timeout {= | TO} {<整数> | '<整数>[<単位>]' | DEFAULT}`・`RESET statement_timeout`・`SHOW statement_timeout`（列名 `statement_timeout`・text）。単位は `ms`・`s`・`min`・`h`・`d`（大文字小文字を区別。単位なしはミリ秒）。範囲は `0`〜`2147483647`（`0` は無効）で、範囲外・不正値は `22023`（固定文言で入力値を反射しない）。`SHOW` は割り切れる最大の単位で表示する。範囲検証・パース・表示は `interrupt/statement_timeout.rs` に集約した
- 期限を張る位置: 文の実行開始時（`simple_query::install_statement_deadline`）。簡易クエリは `run_statement_as`（単独・暗黙 Tx の各文）と `run_copy_statement_as`、拡張クエリは Execute（`execute_portal`。`max_rows` による再開も Execute ごとに新しい期限）。`'Q'` メッセージ単位で 1 回だけ張る案は、同じメッセージ内の `SET statement_timeout = ...; <後続文>` が後続文に効かないため不採用。Parse／Bind／Describe には張らない。入れ子（Execute と COPY）は engine 側が早い方を採る
- 期限超過時: `57014`（既存の固定文言）。明示 Tx は `Failed`（以降は `25P02`）で、`SAVEPOINT` 後なら `ROLLBACK TO` で復帰できる（`QueryCanceled` は復帰不可クラスではない）。autocommit は副作用ゼロ
- 起動時 CLI: `--statement-timeout-ms <0-2147483647>`（未指定は `0`）。厳密な 10 進パース・範囲外・値欠落・重複指定は起動エラー。`EngineCore::with_default_statement_timeout` へ 1 回だけ注入し、各セッションは認証成功後に現在値と reset 値の両方へ取り込む（上限ではなく既定値なので `SET` で上書きできる）。StartupMessage の `statement_timeout` は従来どおり読み捨てる
- 不受理（受理を狭める側）: `SET LOCAL statement_timeout` は `0A000`（`row_security` などと同じ。COMMIT 時に値を戻す機構を作らない）。小数（`'1.5s'`）・`us` 単位・16 進は `22023`。PostgreSQL との差として記録する
- セッションを持たない入口（`execute_sql` 等）では `SET`／`SHOW statement_timeout` は `42601`。READ ONLY Tx でも `SET`／`SHOW` は可
- NoSQL（HTTP）表層・分割実行 DML・`parallel_search` ワーカーへの適用は本節の対象外。HTTP には切断の検出も無い（`liveness::install` を呼ぶのは pg wire の `post_auth_loop` だけ。#4716 で扱う）

## テスト

- engine: `crates/engine/tests/sql1798_interrupt.rs`（毒行の手前で止まること・明示トランザクションの `Failed`・autocommit の副作用ゼロ・stride・ガード drop）と `interrupt.rs` の単体テスト。デッドラインは `interrupt/deadline.rs` の単体テストと `crates/engine/tests/sql_t40_up/sql1951_statement_deadline.rs`（sleep なしの決定的テスト）
- #1954: engine は `tests/sql_t40_up/sql1954_statement_timeout_setting.rs`（決定的）と `tests/core_misc/describe_parity.rs`、wire は `tests/wire_sql/wire_statement_timeout_setting.rs`・`tests/wire_cli/wire_statement_timeout_cli.rs`（決定的）と単独バイナリ `tests/wire1954_statement_timeout.rs`（時間依存。最終的に `57014` になることだけを固定し経過時間は測らない）
- wire: `crates/wire-server/tests/wire1798_limit_omitted_streaming.rs`（simple / extended の上限内完走と上限超過、`max_rows` 分割、切断後のスロット回収）と `liveness.rs` の単体テスト
- 切断後のスロット回収はタイミングに依存するため、「最終的に回復する」ことだけを固定する

## 対象外

- CancelRequest の受け付け（spec 判断待ち）
- 分割実行 DML の切断（`ClientGone`）による中断（#1798 の判断を維持。文の期限は #1953 で適用済み）
- `SET LOCAL statement_timeout`・小数／`us` 単位・StartupMessage 由来の値・暗黙 Tx 開始時の writer 待機の期限内計上・NoSQL 表層への適用（#1954 の対象外）。#1953 の対象外は同節末尾
- 切断検出の CLI による無効化・間隔変更
