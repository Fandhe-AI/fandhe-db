//! LLM クエリプランニング（TASK-110、対象ビヘイビア: PLAN-1。ポインタ:
//! `docs/spec/05-tasks.md` TASK-110・`docs/spec/04-behavior/query-planning.md` PLAN-1）。
//!
//! 常駐 LLM プロセス（Ollama 等）に対する**純粋なクエリ展開クライアント層**。`storage`/`catalog`/
//! `policy` へは結線しない。辞書スナップショット（`Arc<Dictionary>`。テナント境界の担保は
//! `dictionary_snapshot` 側）を固定接頭辞コンテキストにして質問文と連結し、[`LlmClient`] の
//! 応答を検証済みの [`QueryExpansion`] へパースするまでを担う。`EngineCore` への注入は
//! `core.rs::EngineCore::with_query_planner` / `plan_query` の管轄。依存は追加せず、HTTP/1.1
//! クライアント（`TcpStream`・`Content-Length`／chunked）とリクエスト用の文字列エスケープは自作し、
//! 応答パースは共有の [`crate::json`] を使う。`QueryExpansion::mode_hint` は `sql::mode::SearchMode`
//! への一方向の依存（`sql::mode` 側は本モジュールを知らない）。
//!
//! fail-closed の判断根拠（security.md「不安全な設計」）:
//! - LLM 出力（untrusted）は型付き・上限検証を通過した [`QueryExpansion`] だけを返す。影響は
//!   検証済みの検索語・ソフトヒントに閉じ、SQL・プラン文字列へ未検証で連結する経路を持たない。
//! - 未知フィールドは無視するが、`search_terms`・`path_hint`・`kind_hint` の型不一致・欠落・
//!   上限超過は [`PlanError::InvalidResponse`] で応答全体を拒否する（切り詰めない）。
//!   **`mode` のみ例外**（PLAN-11。[`QueryExpansion::mode_hint`] 参照）。
//! - 接続先は既定でループバック（`127.0.0.1`）のみ。untrusted 入力からホスト・URL を組み立てない（SSRF）。
//! - `PlanError`・ログにプロンプト本文・LLM 応答本文を含めない（`embedding.rs` の `EmbedError` と同方針）。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::json::{self, JsonError, JsonValue};

/// [`LlmClient::complete`] の失敗理由。メッセージは英語
/// （japanese-style.md: プログラム出力文字列は英語）。プロンプト本文・応答本文は
/// 含めない（security.md P0・`embedding.rs::EmbedError` と同じ方針）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    /// LLM サービスへ接続できなかった（未起動・DNS 不達・接続拒否等）。
    Unavailable,
    /// 接続・読み書きが設定タイムアウトを超えた。
    Timeout,
    /// LLM サービスの応答（HTTP 応答自体、または応答内の JSON）が想定形状ではなかった。
    InvalidResponse,
    /// 応答本文が [`MAX_RESPONSE_BYTES`] を超えた（無制限確保を避けるための拒否）。
    ResponseTooLarge,
    /// 組み立てたプロンプトが [`MAX_PROMPT_BYTES`] を超えた。
    PromptTooLarge,
    /// 名前解決先がループバック以外だった（SSRF 対策の fail-closed 拒否）。
    /// テナント固有情報を含むプロンプトをループバック以外へ送信しうる構成を許さない。
    UnsafeTarget,
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlanError::Unavailable => write!(f, "query planning llm unavailable"),
            PlanError::Timeout => write!(f, "query planning llm request timed out"),
            PlanError::InvalidResponse => {
                write!(f, "query planning llm returned an invalid response")
            }
            PlanError::ResponseTooLarge => {
                write!(f, "query planning llm response exceeded the size limit")
            }
            PlanError::PromptTooLarge => write!(f, "query planning prompt exceeded the size limit"),
            PlanError::UnsafeTarget => {
                write!(
                    f,
                    "query planning llm target must resolve to a loopback address"
                )
            }
        }
    }
}

impl std::error::Error for PlanError {}

/// 常駐 LLM プロセスに対するクエリ展開の差し替え可能な注入点
/// （[`crate::embedding::Embedder`] と同型の設計）。
///
/// 呼び出し元は `core.rs::EngineCore::plan_query`。
pub trait LlmClient: Send + Sync {
    /// `prompt` を LLM へ渡し、生成テキストをそのまま返す（JSON 抽出・検証は
    /// 呼び出し元の [`parse_expansion`] が行う。本 trait は completion 取得のみに
    /// 責務を限定する）。
    fn complete(&self, prompt: &str) -> Result<String, PlanError>;

    /// [`Self::complete`] と同じ働きで、応答を待つ間も `interrupted` を確かめる。`EngineCore` はこちらを呼ぶ。
    /// - `interrupted`: 文の期限・取り消し・切断・トランザクションの時間の上限のどれかが来たら真。短い間隔で呼び、
    ///   真なら待つのをやめて [`PlanError::Timeout`] を返す。理由は呼び出し元が確かめ直す
    /// - 既定の実装は `interrupted` を見ない。応答を待つ間は止められず、戻った直後に呼び出し元が確かめる。
    ///   書き込みの占有を持つトランザクションからも呼ばれるので、外部を待つ実装は上書きする
    fn complete_interruptible(
        &self,
        prompt: &str,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<String, PlanError> {
        let _ = interrupted;
        self.complete(prompt)
    }
}

/// クエリ展開結果。あくまでソフトな補助情報であり、ハードフィルタ化はしない
/// （TASK-111 のソフトブースト機構でも同様。本モジュールのドキュメント参照）。
///
/// **TASK-164（PLAN-11）で意図的に付与した破壊的変更（BREAKING CHANGE）**:
/// `mode_hint` フィールド追加に合わせ `#[non_exhaustive]` を付与した。クレート外で
/// 構造体リテラルを構築していたコードは `QueryExpansion::default()` ＋フィールド
/// 代入形式へ変更が必須になる（`sql::mode::ResolvedMode` と同種の拡張点保護。
/// PR #188 の前例に倣う）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct QueryExpansion {
    /// 展開された検索語。件数上限は [`MAX_SEARCH_TERMS`]、各語の長さ上限は
    /// [`MAX_TERM_LEN`] 文字。
    pub search_terms: Vec<String>,
    /// パスのソフトヒント（部分一致等の補助情報として使う想定。ハードフィルタではない）。
    pub path_hint: Option<String>,
    /// シンボル種別のソフトヒント（例: "fn"・"struct"）。
    pub kind_hint: Option<String>,
    /// LLM による取得モード（`recall`／`precision`）推定（TASK-164・PLAN-11）。
    ///
    /// `crate::sql::mode::resolve_mode_with_planner` へそのまま渡す契約の値。
    /// `search_terms`・`path_hint`・`kind_hint` とは異なる非対称な検証方針を持つ
    /// （[`parse_expansion`] のドキュメント参照）。解決契約の詳細は spec の
    /// ビヘイビア定義〔PLAN-11〕を参照。
    pub mode_hint: Option<crate::sql::mode::SearchMode>,
}

/// [`QueryExpansion`] とその `mode_hint` を明示指定（クエリ句・セッション変数）と
/// 突き合わせて解決した実効モードの組（TASK-164・PLAN-11）。
///
/// `core.rs::EngineCore::plan_query_with_mode` が構築する。`EXPLAIN`（TASK-78・SQL-6）
/// が採用モード・指定元を可視化する際に読むためのデータを提供するところまでが
/// 本タスクの範囲で、`EXPLAIN` 自体の wire 応答形式・SQL 構文結線
/// （`USING PLAN`。TASK-77）はここでは扱わない。
///
/// `#[non_exhaustive]`: [`ResolvedMode`](crate::sql::mode::ResolvedMode) と同様の
/// 拡張点保護。将来フィールドを追加してもクレート外の構造体リテラル構築を壊さない。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlannedQuery {
    expansion: QueryExpansion,
    mode: crate::sql::mode::ResolvedMode,
}

impl PlannedQuery {
    /// `core.rs::EngineCore::plan_query_with_mode` からのみ構築される想定
    /// （展開結果とモード解決を同じ呼び出しの中で対にするため）。
    pub(crate) fn new(expansion: QueryExpansion, mode: crate::sql::mode::ResolvedMode) -> Self {
        Self { expansion, mode }
    }

    /// LLM クエリ展開結果（検索語・ソフトヒント・生の `mode_hint`）。
    pub fn expansion(&self) -> &QueryExpansion {
        &self.expansion
    }

    /// クエリ句・セッション変数・プランナー推定を優先順位に従って解決した実効モード。
    pub fn mode(&self) -> crate::sql::mode::ResolvedMode {
        self.mode
    }
}

// ---------------------------------------------------------------------------
// プロンプト組み立て
// ---------------------------------------------------------------------------

/// 固定接頭辞（辞書コンテキスト）の最大バイト量。超過分は決定的に切り詰める
/// （`dictionary.rs` の切り詰め方針を踏襲。バイト境界ではなく `push_bounded` が
/// 追加単位ごとに判定するため、実際の切り詰め位置は追加単位の境界に揃う）。
pub const MAX_PROMPT_PREFIX_BYTES: usize = 64 * 1024;

/// 質問文として受理する最大文字数。超過分は決定的に切り詰める。
pub const MAX_QUESTION_CHARS: usize = 2_000;

/// 組み立て後のプロンプト全体（接頭辞＋質問）の最大バイト量。
/// [`MAX_PROMPT_PREFIX_BYTES`]・[`MAX_QUESTION_CHARS`] の上限を足し合わせても
/// 通常はここへ到達しないが、独立した防御線として保持する（コーディング規約:
/// 「長さフィールドは上限検証してからアロケーションに使う」）。
pub const MAX_PROMPT_BYTES: usize = 256 * 1024;

/// LLM へ渡す出力スキーマの指示文（英語固定。プログラム出力文字列は英語の規約）。
/// `mode` フィールド（TASK-164・PLAN-11）の扱いは呼び出し元（[`parse_expansion`]）の
/// ドキュメント参照。
const INSTRUCTION_HEADER: &str = "You are a query planning assistant for a local vector search \
engine. Given the dictionary context below and a user question, respond with ONLY a single \
JSON object (no markdown fences, no extra text before or after) with exactly these fields:\n\
  \"search_terms\": an array of short search keyword strings\n\
  \"path_hint\": a file path substring hint, or null\n\
  \"kind_hint\": a symbol kind hint such as \"fn\" or \"struct\", or null\n\
  \"mode\": \"precision\" if the question asks for a specific, pinpoint answer, \"recall\" if \
it asks for broad or exploratory results, or null if unsure\n\
Do not include any explanation outside the JSON object.\n";

/// `out` の末尾へ `s` を追加する。追加後のバイト長が [`MAX_PROMPT_PREFIX_BYTES`] を
/// 超える場合は追加せず `false` を返す（呼び出し元はこれ以上の追加を打ち切る）。
fn push_bounded(out: &mut String, s: &str) -> bool {
    if out.len().saturating_add(s.len()) > MAX_PROMPT_PREFIX_BYTES {
        return false;
    }
    out.push_str(s);
    true
}

/// 辞書的情報源（TASK-109・`dictionary.rs::Dictionary`）から決定的な固定接頭辞
/// テキストをレンダリングする。`Dictionary` の内部コンテナはすべて `BTreeSet`/
/// `BTreeMap` のため反復順序は決定的（モジュールドキュメント「決定性」参照）で、
/// 同一辞書（同一世代のスナップショット）から呼ぶ限り常にバイト同一の出力を返す
/// （常駐 LLM プロセスに対する接頭辞の使い回し前提。`docs/spec/04-behavior/
/// query-planning.md` PLAN-1 の性質に対応）。
pub fn render_prompt_prefix(dictionary: &crate::dictionary::Dictionary) -> String {
    let mut out = String::new();
    // ヘッダ自体が上限を超えることは実運用上ない（固定の短い定数文字列）が、
    // 一貫した打ち切り契約のため同じ `push_bounded` を通す。
    if !push_bounded(&mut out, INSTRUCTION_HEADER) {
        return out;
    }

    if !push_bounded(&mut out, "\n# Symbols\n") {
        return out;
    }
    for symbol in &dictionary.symbols {
        let line = format!(
            "{}:{} {:?} {}\n",
            symbol.path, symbol.line, symbol.kind, symbol.name
        );
        if !push_bounded(&mut out, &line) {
            return out;
        }
    }

    if !push_bounded(&mut out, "\n# Files\n") {
        return out;
    }
    for path in &dictionary.file_tree.paths {
        let line = format!("{path}\n");
        if !push_bounded(&mut out, &line) {
            return out;
        }
    }
    for (ext, count) in &dictionary.file_tree.by_extension {
        let line = format!("ext:{ext}={count}\n");
        if !push_bounded(&mut out, &line) {
            return out;
        }
    }
    for (dir, count) in &dictionary.file_tree.by_top_dir {
        let line = format!("dir:{dir}={count}\n");
        if !push_bounded(&mut out, &line) {
            return out;
        }
    }

    if !push_bounded(&mut out, "\n# Top terms\n") {
        return out;
    }
    for (term, count) in &dictionary.term_index {
        let line = format!("{term}={count}\n");
        if !push_bounded(&mut out, &line) {
            return out;
        }
    }

    out
}

/// untrusted な `question` の制御文字（改行・タブを除く）を除去し
/// [`MAX_QUESTION_CHARS`] 文字で決定的に切り詰める（untrusted 入力の有界化。
/// coding-rust.md）。[`render_full_prompt`]・[`render_reembedding_text`]
/// （TASK-114・PLAN-10）の両方が同じ切り詰め規則で質問文を扱うことを、コメントの
/// 重複ではなく本関数の共有によって保証する。`sql::using_plan`（TASK-77・SQL-5）も
/// 密側の再埋め込み対象・疎側の検索テキストの構成に本関数を直接呼び出すため公開する
/// （呼び出し元が別々に切り詰めロジックを複製すると、LLM が見る質問テキストと検索に
/// 使う質問テキストが食い違いうる。全経路が常に同じ切り詰め結果を共有する）。
pub fn sanitize_question(question: &str) -> String {
    question
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .take(MAX_QUESTION_CHARS)
        .collect()
}

/// `prefix`（[`render_prompt_prefix`] の出力）と untrusted な `question` から完全な
/// プロンプトを組み立てる。`question` は [`sanitize_question`] で制御文字を除去し
/// [`MAX_QUESTION_CHARS`] 文字まで決定的に切り詰める（untrusted 入力の有界化。
/// coding-rust.md）。
pub fn render_full_prompt(prefix: &str, question: &str) -> Result<String, PlanError> {
    let sanitized = sanitize_question(question);

    let mut out = String::new();
    out.push_str(prefix);
    out.push_str("\n# Question\n");
    out.push_str(&sanitized);
    out.push('\n');

    if out.len() > MAX_PROMPT_BYTES {
        return Err(PlanError::PromptTooLarge);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 再埋め込み規則（TASK-114・PLAN-10）
// ---------------------------------------------------------------------------

/// 再埋め込みテキストの先頭に付す固定接頭辞（TASK-114・PLAN-10）。
pub(crate) const SEARCH_QUERY_PREFIX: &str = "search_query: ";

/// LLM クエリ展開（[`QueryExpansion`]）の結果から、再埋め込み対象テキストを
/// 決定的に合成する（TASK-114・PLAN-10）。
///
/// `expansion` はパース済み（[`parse_expansion`] 経由）であれば `search_terms` の
/// 件数・各語長は [`MAX_SEARCH_TERMS`]・[`MAX_TERM_LEN`] 以内だが、本関数は
/// `QueryExpansion` を直接構築する呼び出し元（テスト等）にも同じ上限を強制する
/// （coding-rust.md「長さフィールドは上限検証してからアロケーションに使う」。
/// パース経路だけが守る前提に依存しない）。
pub fn render_reembedding_text(question: &str, expansion: &QueryExpansion) -> String {
    let sanitized_question = sanitize_question(question);

    let mut out = String::with_capacity(SEARCH_QUERY_PREFIX.len() + sanitized_question.len());
    out.push_str(SEARCH_QUERY_PREFIX);
    out.push_str(&sanitized_question);

    for term in expansion.search_terms.iter().take(MAX_SEARCH_TERMS) {
        let bounded_term: String = term.chars().take(MAX_TERM_LEN).collect();
        if bounded_term.is_empty() {
            continue;
        }
        out.push(' ');
        out.push_str(&bounded_term);
    }

    out
}

/// [`render_reembedding_text`] で合成したテキストを 1 件だけ [`Embedder::embed_batch`]
/// （TASK-120）へ渡し、次元・件数を検証したベクトルを返す。
///
/// 呼び出し元は `core.rs::EngineCore::plan_and_embed_query`（TASK-114・PLAN-10）。
///
/// 埋め込みサービスからの戻り値は untrusted 応答として扱い、件数が 1 件でない・
/// 次元が `embedder.dim()` と異なる場合は [`crate::embedding::EmbedError::InvalidResponse`]・
/// [`crate::embedding::EmbedError::DimMismatch`] で fail-closed に拒否する
/// （`embedding.rs` の「入力本文をエラーへ含めない」方針を踏襲し、質問文・展開語を
/// エラーへ含めない）。
pub fn reembed_expansion(
    embedder: &dyn crate::embedding::Embedder,
    question: &str,
    expansion: &QueryExpansion,
) -> Result<Vec<f32>, crate::embedding::EmbedError> {
    let text = render_reembedding_text(question, expansion);
    let mut vectors = embedder.embed_batch(&[text.as_str()])?;
    if vectors.len() != 1 {
        return Err(crate::embedding::EmbedError::InvalidResponse);
    }
    // `vectors.len() == 1` を確認済みのため `pop` は必ず `Some` を返すが、
    // untrusted な `Embedder` 実装の契約違反を panic ではなく `Result` で扱う方針
    // （coding-rust.md）を貫き、添字アクセスは使わない。
    let vector = vectors
        .pop()
        .ok_or(crate::embedding::EmbedError::InvalidResponse)?;
    let expected = embedder.dim();
    if vector.len() != expected as usize {
        return Err(crate::embedding::EmbedError::DimMismatch {
            expected,
            got: vector.len(),
        });
    }
    // 非有限値（`NaN`/`±Inf`）を検索経路へ渡す前に拒否する。増分索引の
    // 埋め込み経路（`incremental.rs`）が同じ検証を行っており、この
    // 再埋め込み経路だけ検証を欠くと後続の密ベクトル検索スコア・順位が
    // 不定になる（coding-rust.md「エラー契約は fail-closed とする」）。
    if vector.iter().any(|x| !x.is_finite()) {
        return Err(crate::embedding::EmbedError::InvalidResponse);
    }
    Ok(vector)
}

/// [`crate::core::EngineCore::plan_and_embed_query`] の戻り値。LLM 展開結果と、
/// [`reembed_expansion`] による再埋め込みベクトルの組。
///
/// モード解決結果を運ぶ [`PlannedQuery`]（TASK-164・PLAN-11）とは別の構造体
/// （名称衝突を避けるため `EmbeddedQuery` とした。両者は独立した呼び出し経路
/// （[`crate::core::EngineCore::plan_query_with_mode`] と
/// [`crate::core::EngineCore::plan_and_embed_query`]）が返す異なる戻り値であり、
/// 統合の要否は spec 側の判断に委ねる）。
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddedQuery {
    pub expansion: QueryExpansion,
    pub embedding: Vec<f32>,
}

/// `s` の中から最初のバランスの取れた JSON オブジェクト（`{`〜対応する `}`）を抽出する。
/// LLM 応答にコードフェンス（```` ```json ... ``` ````）や前後の説明文が混じっていても、
/// 最初に現れる完結した `{...}` を拾える（文字列リテラル内の `{`/`}` は無視する）。
/// バイト単位の走査だが、比較対象はすべて 1 バイト ASCII（`"`・`\`・`{`・`}`）であり
/// UTF-8 の継続バイト（`0x80..=0xBF`）はこれらと衝突しないため、マルチバイト文字を
/// 含む入力に対しても境界を壊さない。
fn extract_first_json_object(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    let start = s.find('{')?;
    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut escape = false;
    let mut i = start;
    while i < bytes.len() {
        // ループ条件 `i < bytes.len()` により範囲内が保証されるが、untrusted 入力
        // 経路のため添字アクセスではなく `get()` を使う（coding-rust.md）。
        // 取得できなければ走査を打ち切り fail-closed に拒否する。
        let &b = bytes.get(i)?;
        if in_string {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else {
            match b {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return s.get(start..=i);
                    }
                    if depth < 0 {
                        return None;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

// ---------------------------------------------------------------------------
// 展開結果パース
// ---------------------------------------------------------------------------

/// [`QueryExpansion::search_terms`] の最大件数。
pub const MAX_SEARCH_TERMS: usize = 32;
/// 検索語 1 件あたりの最大文字数。
pub const MAX_TERM_LEN: usize = 128;
/// `path_hint`/`kind_hint` の最大文字数。
pub const MAX_HINT_LEN: usize = 256;

/// LLM の生成テキスト `response` から [`QueryExpansion`] を厳格パースする。
///
/// コードフェンス等が混在していても最初に現れる完結した JSON オブジェクトを対象とする
/// （[`extract_first_json_object`]）。未知フィールドは無視するが、`search_terms`・
/// `path_hint`・`kind_hint` の型不一致・欠落（キー自体が存在しない）・上限超過は
/// いずれも [`PlanError::InvalidResponse`] として応答全体を fail-closed に拒否する
/// （切り詰めて部分的に受理しない。モジュールドキュメント参照）。
///
/// **`mode` フィールドのみ非対称**（TASK-164・PLAN-11）: 応答全体を拒否せず
/// `mode_hint: None` とする扱いの詳細は [`QueryExpansion::mode_hint`] のドキュメント、
/// fail-safe の解決契約は spec のビヘイビア定義〔PLAN-11〕を参照。
pub fn parse_expansion(response: &str) -> Result<QueryExpansion, PlanError> {
    let json_text = extract_first_json_object(response).ok_or(PlanError::InvalidResponse)?;
    let value = json::parse_json(json_text)?;
    let JsonValue::Object(map) = value else {
        return Err(PlanError::InvalidResponse);
    };

    let search_terms = match map.get("search_terms") {
        Some(JsonValue::Array(items)) => {
            if items.len() > MAX_SEARCH_TERMS {
                return Err(PlanError::InvalidResponse);
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let JsonValue::String(s) = item else {
                    return Err(PlanError::InvalidResponse);
                };
                if s.chars().count() > MAX_TERM_LEN {
                    return Err(PlanError::InvalidResponse);
                }
                // path_hint/kind_hint と同じく、untrusted な LLM 出力を fail-closed に
                // 検証する。改行・NUL 等の制御文字を含む検索語は、後続で SQL/プラン文字列へ
                // 連結される経路（coding-rust.md「untrusted 入力の扱い」）に持ち込ませない。
                if s.chars().any(|c| c.is_control()) {
                    return Err(PlanError::InvalidResponse);
                }
                out.push(s.clone());
            }
            out
        }
        _ => return Err(PlanError::InvalidResponse),
    };

    let path_hint = parse_optional_hint(map.get("path_hint"))?;
    let kind_hint = parse_optional_hint(map.get("kind_hint"))?;
    let mode_hint = parse_optional_mode(map.get("mode"));

    Ok(QueryExpansion {
        search_terms,
        path_hint,
        kind_hint,
        mode_hint,
    })
}

/// `mode` フィールドの fail-safe パース（TASK-164・PLAN-11）。
/// `path_hint`/`kind_hint`（[`parse_optional_hint`]）と異なり `Result` を返さない:
/// キー欠落・`null`・`"recall"`／`"precision"` 以外の値（未知の文字列・数値・真偽値等）
/// は区別なくすべて `None` を返し、応答全体を拒否しない（[`parse_expansion`]・
/// [`QueryExpansion::mode_hint`] のドキュメント参照）。
fn parse_optional_mode(value: Option<&JsonValue>) -> Option<crate::sql::mode::SearchMode> {
    match value {
        Some(JsonValue::String(s)) => crate::sql::mode::SearchMode::parse_literal(s).ok(),
        _ => None,
    }
}

/// `path_hint`/`kind_hint` 共通の検証: キー自体が存在しない場合は拒否
/// （「欠落」。モジュールドキュメント参照）。値が JSON `null` なら `None`、
/// 文字列なら長さ上限・制御文字の不在を検証して `Some` を返す。それ以外の型は拒否する。
fn parse_optional_hint(value: Option<&JsonValue>) -> Result<Option<String>, PlanError> {
    match value {
        None => Err(PlanError::InvalidResponse),
        Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(s)) => {
            if s.chars().count() > MAX_HINT_LEN {
                return Err(PlanError::InvalidResponse);
            }
            if s.chars().any(|c| c.is_control()) {
                return Err(PlanError::InvalidResponse);
            }
            Ok(Some(s.clone()))
        }
        _ => Err(PlanError::InvalidResponse),
    }
}

// ---------------------------------------------------------------------------
// Ollama クライアント（自作 HTTP/1.1・依存追加なし）
// ---------------------------------------------------------------------------

/// [`OllamaConfig`] の既定接続先ホスト（ループバック限定。SSRF 面の安全側。
/// モジュールドキュメント参照）。
pub const DEFAULT_OLLAMA_HOST: &str = "127.0.0.1";
/// [`OllamaConfig`] の既定接続先ポート（Ollama の既定値）。
pub const DEFAULT_OLLAMA_PORT: u16 = 11434;

/// 1 回の応答本文として受理する最大バイト数（無制限確保を避ける安全弁）。
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
// `crate::json::MAX_JSON_STRING_CHARS`（応答パース用の共有 JSON パーサが持つ文字列長
// 上限）は本モジュールの `MAX_RESPONSE_BYTES` と同じ実用上のサイズ感を意図した独立
// 定数（Issue #731 で共有モジュールへ移設した際、コンシューマ非依存性のため相互参照を
// 持たせない設計にした）。数値のズレが将来気づかれないよう、コンパイル時に一致を
// 検証する。
const _: () = assert!(crate::json::MAX_JSON_STRING_CHARS == MAX_RESPONSE_BYTES);

/// [`json::parse_json`] の失敗（[`JsonError`]）を、本モジュールの応答検証失敗
/// （[`PlanError::InvalidResponse`]）へ写像する。共有 JSON パーサは単一の不透明な
/// 失敗理由のみを返す fail-closed 設計であり、本モジュール側もそれを緩めず常に
/// `InvalidResponse` として扱う（`parse_expansion`・`extract_response_field` から
/// `?` 演算子経由で利用）。
impl From<JsonError> for PlanError {
    fn from(_: JsonError) -> Self {
        PlanError::InvalidResponse
    }
}

/// HTTP 応答ヘッダ部（ステータス行＋ヘッダ）として受理する最大バイト数。
const MAX_HTTP_HEADER_BYTES: usize = 8 * 1024;
/// `Transfer-Encoding: chunked` デコード中にストリームから読み取る総バイト数
/// （デコード後データだけでなく、チャンクサイズ行・CRLF 等のオーバーヘッドも含む）の
/// 上限。デコード後データは [`MAX_RESPONSE_BYTES`] で頭打ちだが、極小チャンクを大量に返す
/// 応答ではメタデータのオーバーヘッドだけが際限なく蓄積しうるため、受信総量そのものに
/// 独立した上限を設けて無制限アロケーションを防ぐ（AGENTS.md 入力検証方針）。
const MAX_CHUNKED_TOTAL_BYTES: usize = MAX_RESPONSE_BYTES * 8;

/// [`OllamaClient`] の接続構成。
///
/// `host`／`port` は private フィールドとし、[`Self::new`] の既定値
/// （ループバック・標準ポート）または [`Self::with_host`]／[`Self::with_port`]
/// 経由でのみ設定できる。フィールドを直接代入可能にすると、テナント固有情報
/// （辞書スナップショット由来のファイルパス・シンボル名等）を含むプロンプトの
/// 送信先を呼び出し元が任意の値へ設定できてしまう。ただし本当の安全弁は接続直前に
/// [`resolve_socket_addrs`] の結果を検証する `is_loopback` チェック（[`http_post_json`]）で、
/// 本構造体の private 化はその契約を破りにくくする補助的な防御である。
#[derive(Debug, Clone)]
pub struct OllamaConfig {
    /// 接続先ホスト。既定はループバック（[`DEFAULT_OLLAMA_HOST`]）。untrusted 入力から
    /// 組み立てず、サーバー構成としてのみ設定する（SSRF 対策。モジュールドキュメント）。
    host: String,
    /// 接続先ポート（既定 [`DEFAULT_OLLAMA_PORT`]）。
    port: u16,
    /// 使用するモデル名。
    pub model: String,
    /// TCP 接続確立のタイムアウト。
    pub connect_timeout: Duration,
    /// 読み書きのタイムアウト。
    pub read_timeout: Duration,
    /// Ollama の `keep_alive` パラメータ（常駐プロセスをアンロードさせない設定値。
    /// 例: `"5m"`）。
    pub keep_alive: String,
}

impl OllamaConfig {
    /// `model` 以外は既定値（ループバック・標準ポート・タイムアウト 30 秒・
    /// `keep_alive: "5m"`）で構成を作る。
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            host: DEFAULT_OLLAMA_HOST.to_string(),
            port: DEFAULT_OLLAMA_PORT,
            model: model.into(),
            connect_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(30),
            keep_alive: "5m".to_string(),
        }
    }

    /// 接続先ホストを差し替える（テスト用スタブ接続先の設定等）。`host` が IP
    /// リテラルとして解釈できる場合は、ループバック以外を構築時点で
    /// [`PlanError::UnsafeTarget`] として拒否する（fail-closed の早期化）。
    /// ホスト名文字列（DNS 名）は名前解決を経ないと判定できないため、ここでは
    /// そのまま受理する。ホスト名の場合の最終防御は接続直前の名前解決結果を
    /// 検証する `is_loopback` チェック（[`http_post_json`]）が担う。
    pub fn with_host(mut self, host: impl Into<String>) -> Result<Self, PlanError> {
        let host = host.into();
        if let Ok(ip) = host.parse::<std::net::IpAddr>() {
            if !ip.is_loopback() {
                return Err(PlanError::UnsafeTarget);
            }
        }
        self.host = host;
        Ok(self)
    }

    /// 接続先ポートを差し替える（テスト用スタブ接続先の設定等）。
    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// 現在の接続先ホストを返す。
    pub fn host(&self) -> &str {
        &self.host
    }

    /// 現在の接続先ポートを返す。
    pub fn port(&self) -> u16 {
        self.port
    }
}

/// Ollama（`POST /api/generate`、`stream: false`）に対する [`LlmClient`] 実装。
/// TCP 接続・HTTP/1.1 リクエスト送信・応答受信は本構造体内に閉じる。
#[derive(Debug, Clone)]
pub struct OllamaClient {
    config: OllamaConfig,
}

impl OllamaClient {
    pub fn new(config: OllamaConfig) -> Self {
        Self { config }
    }
}

impl LlmClient for OllamaClient {
    fn complete(&self, prompt: &str) -> Result<String, PlanError> {
        self.complete_interruptible(prompt, &|| false)
    }

    fn complete_interruptible(
        &self,
        prompt: &str,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<String, PlanError> {
        if prompt.len() > MAX_PROMPT_BYTES {
            return Err(PlanError::PromptTooLarge);
        }
        let body = build_generate_request_body(&self.config.model, prompt, &self.config.keep_alive);
        let response_bytes = http_post_json(&self.config, "/api/generate", &body, interrupted)?;
        let response_text =
            String::from_utf8(response_bytes).map_err(|_| PlanError::InvalidResponse)?;
        extract_response_field(&response_text)
    }
}

/// `out` の末尾へ JSON 文字列リテラル（引用符込み）として `s` をエスケープ出力する
/// （リクエスト組み立て専用の最小エスケーパ。応答パース用の共有パーサ
/// （[`crate::json::parse_json`]）とは非対称の単純な片方向処理で十分）。
fn json_write_escaped_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Ollama `/api/generate`（`stream: false`）のリクエスト JSON 本文を組み立てる。
fn build_generate_request_body(model: &str, prompt: &str, keep_alive: &str) -> String {
    let mut out = String::new();
    out.push_str("{\"model\":");
    json_write_escaped_string(&mut out, model);
    out.push_str(",\"prompt\":");
    json_write_escaped_string(&mut out, prompt);
    out.push_str(",\"stream\":false,\"keep_alive\":");
    json_write_escaped_string(&mut out, keep_alive);
    out.push('}');
    out
}

/// `std::io::Error` を [`PlanError`] へ分類する（タイムアウト系は
/// [`PlanError::Timeout`]、それ以外は [`PlanError::Unavailable`]）。
fn classify_io_error(e: std::io::Error) -> PlanError {
    match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => PlanError::Timeout,
        _ => PlanError::Unavailable,
    }
}

/// 外部を待つ 1 区切りの上限。区切りごとに中断を確かめるので、止まるまでの遅れもこの長さになる。
const WAIT_SLICE: Duration = Duration::from_millis(50);

/// 次の 1 区切りの長さ。中断か `until` の到達なら [`PlanError::Timeout`]。
fn next_slice(interrupted: &dyn Fn() -> bool, until: Instant) -> Result<Duration, PlanError> {
    let remaining = until.saturating_duration_since(Instant::now());
    if interrupted() || remaining.is_zero() {
        return Err(PlanError::Timeout);
    }
    Ok(remaining.min(WAIT_SLICE))
}

/// LLM との接続。読み書きを [`WAIT_SLICE`] ごとに区切って中断を確かめる。1 回の読み書きが進まずに待つ時間の上限は、
/// [`OllamaConfig::read_timeout`] のまま。
struct LlmStream<'a> {
    socket: TcpStream,
    idle_limit: Duration,
    interrupted: &'a dyn Fn() -> bool,
}

impl LlmStream<'_> {
    /// `io` を、1 バイトでも進むか失敗するまで繰り返す。区切りの時間切れと `EINTR` だけを続行する。
    fn wait(
        &mut self,
        mut io: impl FnMut(&mut TcpStream) -> std::io::Result<usize>,
    ) -> Result<usize, PlanError> {
        // 加算があふれるほど長い上限は、1 回の待ちでは過ぎない長さへ丸める。
        let now = Instant::now();
        let until = now
            .checked_add(self.idle_limit)
            .unwrap_or_else(|| now + Duration::from_secs(365 * 24 * 60 * 60));
        loop {
            let slice = Some(next_slice(self.interrupted, until)?);
            self.socket
                .set_read_timeout(slice)
                .and_then(|()| self.socket.set_write_timeout(slice))
                .map_err(classify_io_error)?;
            match io(&mut self.socket) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                other => return other.map_err(classify_io_error),
            }
        }
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, PlanError> {
        self.wait(|s| s.read(buf))
    }

    fn write_all(&mut self, mut rest: &[u8]) -> Result<(), PlanError> {
        while !rest.is_empty() {
            let n = self.wait(|s| s.write(rest))?;
            rest = match rest.get(n..) {
                Some(next) if n > 0 => next,
                _ => return Err(PlanError::Unavailable),
            };
        }
        Ok(())
    }
}

/// `haystack` 内で `needle` が最初に現れるバイトオフセットを返す（依存追加なしの
/// 単純な部分列探索。応答本文は [`MAX_RESPONSE_BYTES`] 級で小さく、線形探索で十分）。
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// ステータス行が `HTTP/1.x 2xx ...` 形式かを判定する。
fn is_success_status_line(line: &str) -> bool {
    let mut parts = line.split_whitespace();
    let Some(proto) = parts.next() else {
        return false;
    };
    if !proto.starts_with("HTTP/1.") {
        return false;
    }
    let Some(code) = parts.next() else {
        return false;
    };
    code.len() == 3 && code.starts_with('2') && code.bytes().all(|b| b.is_ascii_digit())
}

/// 名前解決のために同時に存在しうる未完了バックグラウンドスレッド数の上限。
/// `resolve_socket_addrs` は DNS 解決に締切を渡せないため別スレッドで実行し
/// `recv_timeout` で待ち合わせるが、名前解決が長時間停止する環境で `plan_query`
/// が繰り返されると、タイムアウト済みでも解決完了（またはプロセス終了）まで
/// 存在し続けるスレッドが無制限に蓄積し、メモリ・スレッド上限を枯渇させうる。
/// 同時未完了数をこの上限で有界化し、上限到達時は新規スレッドを生成せず fail-closed に
/// 拒否する。[`try_reserve_slot`] は `fetch_add` による楽観的な判定のため、複数呼び出しが同時に枠を確保しようと
/// した場合、上限を一時的に超えて観測されうる（超過分は即座に `fetch_sub` で
/// 取り消されるため、蓄積自体は有界のまま保たれるソフトな上限）。
const MAX_OUTSTANDING_NAME_RESOLUTIONS: usize = 64;

/// 現在の名前解決バックグラウンドスレッド数（[`resolve_socket_addrs`] からのみ
/// 増減する。[`try_reserve_slot`]／[`release_slot`] 経由）。
static OUTSTANDING_NAME_RESOLUTIONS: AtomicUsize = AtomicUsize::new(0);

/// `counter` を 1 加算し、加算前の値が `limit` 未満だった場合のみ枠を確保できた
/// ものとして `true` を返す（超過時は加算を取り消して `false` を返す）。
/// `resolve_socket_addrs` の同時未完了スレッド数上限判定から独立してテストできる
/// よう純粋なカウンタ操作として切り出す（グローバル `static` を直接書き換えて
/// テストすると、並行実行される他テストのスレッド生成と競合し不安定になるため）。
fn try_reserve_slot(counter: &AtomicUsize, limit: usize) -> bool {
    let outstanding = counter.fetch_add(1, Ordering::SeqCst);
    if outstanding >= limit {
        counter.fetch_sub(1, Ordering::SeqCst);
        false
    } else {
        true
    }
}

/// [`try_reserve_slot`] で確保した枠を解放する。
fn release_slot(counter: &AtomicUsize) {
    counter.fetch_sub(1, Ordering::SeqCst);
}

/// `config.host()`／`config.port()` を名前解決する（`(host, port)` タプル形式の
/// `ToSocketAddrs` を使い、`format!("{host}:{port}")` によるアドレス文字列組み立てを
/// 避ける。IPv6 リテラル（例: `::1`）は `format!` だと `::1:11434` のような曖昧な
/// 文字列になり `to_socket_addrs()` が解釈に失敗するため）。
///
/// 名前解決自体は `connect_timeout` の対象外（同期 DNS 呼び出しには締切を渡せない）
/// ため、別スレッドで実行して `mpsc::Receiver::recv_timeout` で待ち合わせる。締切超過時は
/// 呼び出し元へ即座に [`PlanError::Timeout`] を返すが、バックグラウンドスレッドは解決が完了するか
/// プロセス終了まで存在し続けうる（std に解決処理を中断する手段がないための
/// 既知の制約。呼び出し元がブロックされ続けることだけは防ぐ）。
///
/// `host` が IP リテラル（IPv4/IPv6）の場合は DNS 解決そのものが不要なため、
/// スレッドを起こさずその場で `SocketAddr` を構築する。接続先はループバックへ制限
/// （[`OllamaConfig::with_host`] 参照）されているため、実運用上のホストはほぼ常に
/// この分岐を通り、以降のスレッド生成・上限判定は事実上使われない。ホスト名
/// （DNS 名）の場合のみ [`MAX_OUTSTANDING_NAME_RESOLUTIONS`] による同時未完了数の
/// 上限判定を経てスレッドを生成する。
fn resolve_socket_addrs(
    config: &OllamaConfig,
    deadline: Instant,
    interrupted: &dyn Fn() -> bool,
) -> Result<Vec<SocketAddr>, PlanError> {
    let host = config.host().to_string();
    let port = config.port();

    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    if !try_reserve_slot(
        &OUTSTANDING_NAME_RESOLUTIONS,
        MAX_OUTSTANDING_NAME_RESOLUTIONS,
    ) {
        return Err(PlanError::Unavailable);
    }

    let (tx, rx) = mpsc::channel();
    // スレッド生成に失敗した場合（リソース枯渇等）も fail-closed で Unavailable とし、
    // untrusted な外部要因でパニックさせない。確保済みの枠は必ず解放する。
    if thread::Builder::new()
        .spawn(move || {
            let resolved = (host.as_str(), port)
                .to_socket_addrs()
                .map(|it| it.collect::<Vec<SocketAddr>>());
            // 受信側が既にタイムアウトして rx を破棄していても send の失敗は無視する。
            let _ = tx.send(resolved);
            // このスレッドは解決完了（またはプロセス終了）まで存在し続けうるため、
            // 完了時に必ず枠を解放し、同時未完了数の上限判定を正しく保つ。
            release_slot(&OUTSTANDING_NAME_RESOLUTIONS);
        })
        .is_err()
    {
        release_slot(&OUTSTANDING_NAME_RESOLUTIONS);
        return Err(PlanError::Unavailable);
    }

    loop {
        match rx.recv_timeout(next_slice(interrupted, deadline)?) {
            Ok(Ok(addrs)) if !addrs.is_empty() => return Ok(addrs),
            Ok(Ok(_)) | Ok(Err(_)) => return Err(PlanError::Unavailable),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(PlanError::Timeout),
        }
    }
}

/// `Host:` ヘッダの値（authority-form）を組み立てる。`host` が IPv6 リテラル
/// （`:` を含む）の場合は RFC 3986 に従い `[...]` で囲む。ポート番号は HTTP の既定ポート
/// （80）以外では省略できない（RFC 9110
/// §7.2。省略すると受信側がデフォルトポート＝80 宛と誤解釈しうる）ため、`port`
/// が 80 以外の場合は `:port` を付与する。
/// `http_post_json` からのみ呼ばれる。`host` はホスト名／IPv4／IPv6 リテラルの
/// いずれも保持しうる契約（[`resolve_socket_addrs`] のドキュメント参照）。
fn format_host_header(host: &str, port: u16) -> String {
    let bracketed_host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    if port == 80 {
        bracketed_host
    } else {
        format!("{bracketed_host}:{port}")
    }
}

/// `POST {path}` で `body`（JSON）を送信し、HTTP 応答本文（生バイト列）を返す。
/// 接続・読み書きタイムアウト、応答ヘッダ・本文の各サイズ上限、`Content-Length`／
/// `Transfer-Encoding: chunked` の双方に対応する（モジュールドキュメント参照）。
/// 名前解決から応答の終わりまで、待つ間は [`WAIT_SLICE`] ごとに `interrupted` を確かめる。
fn http_post_json(
    config: &OllamaConfig,
    path: &str,
    body: &str,
    interrupted: &dyn Fn() -> bool,
) -> Result<Vec<u8>, PlanError> {
    // 名前解決＋接続試行の全体に対する締切。名前解決だけで枠を使い切った場合、
    // 以降の接続試行はゼロ幅の `remaining`（即タイムアウト）として扱われる。
    let deadline = Instant::now() + config.connect_timeout;
    let addrs = resolve_socket_addrs(config, deadline, interrupted)?;

    // 名前解決結果が 1 件でもループバック外を含む場合は接続前に fail-closed で
    // 拒否する。`OllamaConfig` は公開フィールドの
    // 直接代入を禁止しているが、設定ミスや将来の呼び出し元がテナント固有情報
    // （辞書スナップショット由来のプロンプト）を外部ホストへ送信してしまう経路を
    // 構造的に塞ぐため、実際の安全弁はここに置く。エラーメッセージへ解決先の
    // ホスト・IP を含めず、他テナント情報はもとより解決先情報自体も漏らさない。
    if addrs.iter().any(|addr| !addr.ip().is_loopback()) {
        return Err(PlanError::UnsafeTarget);
    }

    // 名前解決で複数候補（IPv4/IPv6 混在含む）が返る場合、先頭 1 件のみを試すと
    // その 1 件が到達不能なだけで常に Unavailable になりうる。
    // 締切内で候補を順に試し、最後に観測したエラーを返す。
    let mut socket: Option<TcpStream> = None;
    let mut last_err = PlanError::Unavailable;
    for sock_addr in &addrs {
        match connect(sock_addr, deadline, interrupted) {
            Ok(s) => {
                socket = Some(s);
                break;
            }
            Err(e) => last_err = e,
        }
    }
    let mut stream = LlmStream {
        socket: socket.ok_or(last_err)?,
        idle_limit: config.read_timeout,
        interrupted,
    };

    let header_host = format_host_header(config.host(), config.port());
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\n\
         Content-Length: {len}\r\nConnection: close\r\n\r\n{body}",
        path = path,
        host = header_host,
        len = body.len(),
        body = body,
    );
    stream.write_all(request.as_bytes())?;

    read_http_response_body(&mut stream)
}

/// 1 つの候補へ `deadline` まで接続を試みる。区切りの時間切れでは、中断を確かめてから繋ぎ直す。
/// 相手はループバックに限られる（呼び出し元が検証済み）ので、往復の遅れのために区切りの中で繋がらないことはない。
fn connect(
    addr: &SocketAddr,
    deadline: Instant,
    interrupted: &dyn Fn() -> bool,
) -> Result<TcpStream, PlanError> {
    loop {
        match TcpStream::connect_timeout(addr, next_slice(interrupted, deadline)?) {
            Ok(s) => return Ok(s),
            Err(e) => match classify_io_error(e) {
                PlanError::Timeout => {}
                other => return Err(other),
            },
        }
    }
}

/// HTTP 応答（ステータス行・ヘッダ・本文）を受信して本文のみを返す。
fn read_http_response_body(stream: &mut LlmStream<'_>) -> Result<Vec<u8>, PlanError> {
    let mut buf: Vec<u8> = Vec::new();
    let mut read_buf = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            let end = pos + 4;
            // 区切り（`\r\n\r\n`）は 1 回の `read` が一括で大きなバイト列を
            // 運んできた場合、`buf.len()` が `MAX_HTTP_HEADER_BYTES` 未満のまま
            // 見つかることがある（下方の読み取り量制限だけでは、区切り発見時点の
            // 総量チェックを兼ねられない）。区切り発見のたびに実ヘッダ長
            // （`end`）そのものを上限と照合し、超過分は fail-closed に拒否する。
            if end > MAX_HTTP_HEADER_BYTES {
                return Err(PlanError::InvalidResponse);
            }
            break end;
        }
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            return Err(PlanError::InvalidResponse);
        }
        // 1 回の read で受理できる残り許容量までに読み取り量を制限し、
        // 上限超過分を一度でも `buf` へ取り込まないようにする。
        let remaining = MAX_HTTP_HEADER_BYTES - buf.len();
        let read_len = remaining.min(read_buf.len());
        let n = stream.read(&mut read_buf[..read_len])?;
        if n == 0 {
            return Err(PlanError::InvalidResponse);
        }
        buf.extend_from_slice(&read_buf[..n]);
    };

    // `header_end` は直前のループが `find_subslice(&buf, ...)` の一致位置から
    // 導いた値で、一致条件成立時点で常に `buf.len()` 以内（境界はループの不変条件で
    // 保証済み。`[]` は panic しない）。加えて上のループで
    // `header_end <= MAX_HTTP_HEADER_BYTES` も確認済み。
    let head = std::str::from_utf8(&buf[..header_end]).map_err(|_| PlanError::InvalidResponse)?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or(PlanError::InvalidResponse)?;
    if !is_success_status_line(status_line) {
        return Err(PlanError::InvalidResponse);
    }

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if name == "content-length" {
            let len: usize = value.parse().map_err(|_| PlanError::InvalidResponse)?;
            if len > MAX_RESPONSE_BYTES {
                return Err(PlanError::ResponseTooLarge);
            }
            content_length = Some(len);
        } else if name == "transfer-encoding" && value.eq_ignore_ascii_case("chunked") {
            chunked = true;
        }
    }

    let body = buf.split_off(header_end);

    if chunked {
        return dechunk_body(stream, body);
    }

    if let Some(len) = content_length {
        return read_fixed_length_body(stream, body, len);
    }

    // `Content-Length` も `chunked` も無い応答: EOF まで読む（上限あり）。
    read_until_eof_bounded(stream, body)
}

/// `Content-Length: len` の応答本文を、既読分 `body` に続けて `len` バイトへ到達する
/// まで読み進める。
fn read_fixed_length_body(
    stream: &mut LlmStream<'_>,
    mut body: Vec<u8>,
    len: usize,
) -> Result<Vec<u8>, PlanError> {
    let mut read_buf = [0u8; 4096];
    while body.len() < len {
        if body.len() >= MAX_RESPONSE_BYTES {
            return Err(PlanError::ResponseTooLarge);
        }
        let n = stream.read(&mut read_buf)?;
        if n == 0 {
            return Err(PlanError::InvalidResponse);
        }
        body.extend_from_slice(&read_buf[..n]);
    }
    body.truncate(len);
    Ok(body)
}

/// 長さ情報を持たない応答本文を、接続が閉じられる（`read` が 0 を返す）まで読む。
///
/// ループ先頭の上限チェックは、`extend_from_slice` の直後に必ず次の反復の先頭で
/// 再評価されるため、`body.len()` が [`MAX_RESPONSE_BYTES`] を超えたまま `break`
/// （＝ `Ok(body)` での返却）へ到達する経路は無い（`break` は `n == 0` の分岐のみで
/// 発生し、その分岐へは毎回このチェックを通過してから到達するため）。ただし
/// 1 回の `read` が無条件に最大 4096 バイトを取り込むため、`body` が上限を最大
/// 4095 バイト一時的に超過しうる（返り値としては次の反復で確実に拒否されるが、
/// 一時的な超過アロケーション自体は避けたい）。ヘッダ読み取りループ（本ファイル
/// 該当箇所）と同様に、残り許容量までに読み取り量を制限し、超過分を一度も
/// `body` へ取り込まないようにする。
fn read_until_eof_bounded(
    stream: &mut LlmStream<'_>,
    mut body: Vec<u8>,
) -> Result<Vec<u8>, PlanError> {
    let mut read_buf = [0u8; 4096];
    loop {
        if body.len() >= MAX_RESPONSE_BYTES {
            // 本文がちょうど MAX_RESPONSE_BYTES に達した状態。ここで直ちに
            // ResponseTooLarge とすると、同じちょうど MAX_RESPONSE_BYTES の
            // 応答が Content-Length 経由（read_fixed_length_body。`len >
            // MAX_RESPONSE_BYTES` のみを拒否＝ちょうどは受理）では受理される
            // のに対し、転送形式によって境界契約が食い違う。追加 1 バイトだけ
            // 固定長バッファへ probe し、
            // 相手が既に接続を閉じていれば（`n == 0`）「ちょうど上限」の
            // 正当な応答として受理し、まだデータがあれば（`n > 0`）「超過」
            // として拒否する。この分岐に到達する時点で `body.len() <
            // MAX_RESPONSE_BYTES` は必ず成立しない（`>=` 条件のため）ため、
            // 下の `remaining` クランプが 0 長 `read`（`Ok(0)` が EOF と
            // 区別できず誤って本文を打ち切りうる）を発行することはない。
            let mut probe = [0u8; 1];
            let n = stream.read(&mut probe)?;
            if n == 0 {
                break;
            }
            return Err(PlanError::ResponseTooLarge);
        }
        let remaining = MAX_RESPONSE_BYTES - body.len();
        let read_len = remaining.min(read_buf.len());
        let n = stream.read(&mut read_buf[..read_len])?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&read_buf[..n]);
    }
    Ok(body)
}

/// `Transfer-Encoding: chunked` の応答本文をデコードする。`buf` はヘッダ読み取り時に
/// 既に受信済みのボディ先頭部分（チャンクサイズ行の途中を含みうる）。
fn dechunk_body(stream: &mut LlmStream<'_>, mut buf: Vec<u8>) -> Result<Vec<u8>, PlanError> {
    let mut read_buf = [0u8; 4096];
    let mut out: Vec<u8> = Vec::new();
    let mut pos = 0usize;
    // ストリームから読み取った総バイト数（チャンクサイズ行・CRLF オーバーヘッドを含む）。
    // `buf` の増分ごとに加算し [`MAX_CHUNKED_TOTAL_BYTES`] で頭打ちにする。
    let mut total_received: usize = buf.len();

    loop {
        // 前反復までに処理済みの先頭領域（`buf[..pos]`）を破棄する。破棄せずに
        // 追記のみ続けると、`buf` 自体の確保量が受信総量に比例して際限なく
        // 増え続ける（total_received の上限チェックだけでは “その時点までの
        // ピークメモリ” を抑えられない）ため、処理済み分は都度解放する。
        if pos > 0 {
            buf.drain(0..pos);
            pos = 0;
        }

        let size_line_end = loop {
            if let Some(rel) = find_subslice(&buf[pos..], b"\r\n") {
                break pos + rel;
            }
            if buf.len().saturating_sub(pos) > MAX_HTTP_HEADER_BYTES {
                return Err(PlanError::InvalidResponse);
            }
            let n = stream.read(&mut read_buf)?;
            if n == 0 {
                return Err(PlanError::InvalidResponse);
            }
            total_received = total_received
                .checked_add(n)
                .ok_or(PlanError::ResponseTooLarge)?;
            if total_received > MAX_CHUNKED_TOTAL_BYTES {
                return Err(PlanError::ResponseTooLarge);
            }
            buf.extend_from_slice(&read_buf[..n]);
        };

        // `size_line_end` は `find_subslice` の一致位置由来で `buf.len()` 以内
        // （直前ループの不変条件）。`pos <= size_line_end` は前回反復の
        // `pos = size_line_end + 2` 更新か初期値 0 のいずれかで維持される。
        let size_line = std::str::from_utf8(&buf[pos..size_line_end])
            .map_err(|_| PlanError::InvalidResponse)?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16).map_err(|_| PlanError::InvalidResponse)?;
        pos = size_line_end + 2;

        if size == 0 {
            // トレーラセクション（0 件以上のトレーラ行 + 終端の空行）を読み進める。
            // トレーラ行自体の内容はデコード結果に影響しないため読み捨てるが、
            // 空行（終端）に到達するまでの形式検証はスキップしない
            // （zero chunk を即成功として受理すると、終端形式が壊れた不正な HTTP 応答も
            // 無検証で受理してしまうため）。
            loop {
                let line_end = loop {
                    if let Some(rel) = find_subslice(&buf[pos..], b"\r\n") {
                        break pos + rel;
                    }
                    if buf.len().saturating_sub(pos) > MAX_HTTP_HEADER_BYTES {
                        return Err(PlanError::InvalidResponse);
                    }
                    let n = stream.read(&mut read_buf)?;
                    if n == 0 {
                        return Err(PlanError::InvalidResponse);
                    }
                    total_received = total_received
                        .checked_add(n)
                        .ok_or(PlanError::ResponseTooLarge)?;
                    if total_received > MAX_CHUNKED_TOTAL_BYTES {
                        return Err(PlanError::ResponseTooLarge);
                    }
                    buf.extend_from_slice(&read_buf[..n]);
                };
                let is_terminator = line_end == pos;
                pos = line_end + 2;
                if is_terminator {
                    return Ok(out);
                }
            }
        }

        let new_out_len = out
            .len()
            .checked_add(size)
            .ok_or(PlanError::ResponseTooLarge)?;
        if new_out_len > MAX_RESPONSE_BYTES {
            return Err(PlanError::ResponseTooLarge);
        }

        let data_end = pos.checked_add(size).ok_or(PlanError::ResponseTooLarge)?;
        // チャンクデータ末尾に続く終端 CRLF（2 バイト）込みの境界。直前の
        // `new_out_len > MAX_RESPONSE_BYTES` チェックが `size` を実質
        // `MAX_RESPONSE_BYTES` 以下に制限し、かつ `pos` は本ループの直前で
        // 常に 0 リセットされる（`buf.drain(0..pos)` 参照）ため、現状の呼び出し
        // 経路では `data_end` が `usize::MAX` 近傍に到達することはなく、続く
        // `+ 2` が実際にオーバーフローすることはない。ただし `size` は
        // untrusted な chunk-size 行由来の値であり（`coding-rust.md`:
        // 整数演算は checked_*/saturating_* を使う）、上記 2 チェックの順序・
        // 存在に依存せず境界計算自体を安全にしておくため、`checked_add` で
        // 検証済みの `chunk_end` を一度だけ計算し、以降の全使用箇所
        // （while 条件・`buf.get` 範囲・次反復の `pos` 更新）でこの値のみを
        // 用いる（前段チェックの順序が将来変わっても安全なよう、独立した防御として維持する）。
        let chunk_end = data_end.checked_add(2).ok_or(PlanError::ResponseTooLarge)?;
        while buf.len() < chunk_end {
            if buf.len().saturating_sub(pos) > MAX_RESPONSE_BYTES + MAX_HTTP_HEADER_BYTES {
                return Err(PlanError::ResponseTooLarge);
            }
            let n = stream.read(&mut read_buf)?;
            if n == 0 {
                return Err(PlanError::InvalidResponse);
            }
            total_received = total_received
                .checked_add(n)
                .ok_or(PlanError::ResponseTooLarge)?;
            if total_received > MAX_CHUNKED_TOTAL_BYTES {
                return Err(PlanError::ResponseTooLarge);
            }
            buf.extend_from_slice(&read_buf[..n]);
        }
        // 直前の `while buf.len() < chunk_end` ループが抜けた時点で
        // `buf.len() >= chunk_end` が成立している（境界はループの不変条件で保証済み）。
        // チャンクデータ直後の 2 バイトは仕様上 CRLF でなければならない。ここを
        // 検証せずに読み飛ばすと、境界がずれた不正な chunked 応答（例: 宣言した
        // `size` とデータ実体が食い違う応答）を無検証で受理してしまう（fail-closed 契約）。
        if buf.get(data_end..chunk_end) != Some(b"\r\n") {
            return Err(PlanError::InvalidResponse);
        }
        out.extend_from_slice(&buf[pos..data_end]);
        pos = chunk_end;
    }
}

/// Ollama `/api/generate`（`stream: false`）の JSON 応答本文から `response`
/// フィールド（生成テキスト）を取り出す。
fn extract_response_field(json_text: &str) -> Result<String, PlanError> {
    let value = json::parse_json(json_text)?;
    let JsonValue::Object(map) = value else {
        return Err(PlanError::InvalidResponse);
    };
    match map.get("response") {
        Some(JsonValue::String(s)) => Ok(s.clone()),
        _ => Err(PlanError::InvalidResponse),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dictionary::{Dictionary, DictionaryBuilder, DictionaryConfig};
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::thread;

    fn build_test_dictionary() -> Dictionary {
        let mut builder = DictionaryBuilder::new(DictionaryConfig::default());
        builder.ingest("src/lib.rs", "pub fn hello() {}\npub struct Foo;\n");
        builder.ingest("README.md", "some readme body text here\n");
        builder.finish()
    }

    // --- プロンプト組み立て ---

    #[test]
    fn render_prompt_prefix_is_deterministic_for_same_dictionary() {
        let dict = build_test_dictionary();
        let a = render_prompt_prefix(&dict);
        let b = render_prompt_prefix(&dict);
        assert_eq!(a, b);
    }

    #[test]
    fn render_prompt_prefix_contains_symbols_and_files() {
        let dict = build_test_dictionary();
        let prefix = render_prompt_prefix(&dict);
        assert!(prefix.contains("src/lib.rs"));
        assert!(prefix.contains("README.md"));
        assert!(prefix.contains("hello"));
    }

    #[test]
    fn render_prompt_prefix_truncates_within_budget() {
        let mut builder = DictionaryBuilder::new(DictionaryConfig::default());
        for i in 0..5_000 {
            builder.ingest(
                &format!("src/file_{i}.rs"),
                &format!("pub fn sym_{i}() {{}}\n"),
            );
        }
        let dict = builder.finish();
        let prefix = render_prompt_prefix(&dict);
        assert!(prefix.len() <= MAX_PROMPT_PREFIX_BYTES);
    }

    #[test]
    fn render_full_prompt_strips_control_chars_and_bounds_length() {
        let prefix = "PREFIX\n";
        let question = "hello\u{0}world\u{7}!";
        let prompt = render_full_prompt(prefix, question).unwrap();
        assert!(!prompt.contains('\u{0}'));
        assert!(!prompt.contains('\u{7}'));
        assert!(prompt.starts_with(prefix));
    }

    #[test]
    fn render_full_prompt_truncates_overlong_question() {
        let prefix = "PREFIX\n";
        let question = "x".repeat(MAX_QUESTION_CHARS + 500);
        let prompt = render_full_prompt(prefix, &question).unwrap();
        let question_section = prompt.split("# Question\n").nth(1).unwrap();
        assert!(question_section.trim_end().chars().count() <= MAX_QUESTION_CHARS);
    }

    // --- 再埋め込み規則（TASK-114・PLAN-10） ---

    fn sample_expansion() -> QueryExpansion {
        QueryExpansion {
            search_terms: vec!["batch".to_string(), "cache".to_string()],
            path_hint: Some("src/".to_string()),
            kind_hint: Some("fn".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn render_reembedding_text_starts_with_search_query_prefix() {
        let text = render_reembedding_text("how does batching work?", &sample_expansion());
        assert!(text.starts_with(SEARCH_QUERY_PREFIX));
    }

    #[test]
    fn render_reembedding_text_orders_question_then_terms() {
        let text = render_reembedding_text("how does batching work?", &sample_expansion());
        assert_eq!(text, "search_query: how does batching work? batch cache");
    }

    #[test]
    fn render_reembedding_text_is_deterministic() {
        let expansion = sample_expansion();
        let a = render_reembedding_text("question", &expansion);
        let b = render_reembedding_text("question", &expansion);
        assert_eq!(a, b);
    }

    #[test]
    fn render_reembedding_text_falls_back_to_prefix_and_question_when_no_terms() {
        let expansion = QueryExpansion {
            search_terms: vec![],
            path_hint: None,
            kind_hint: None,
            ..Default::default()
        };
        let text = render_reembedding_text("bare question", &expansion);
        assert_eq!(text, "search_query: bare question");
    }

    #[test]
    fn render_reembedding_text_truncates_overlong_question() {
        let expansion = sample_expansion();
        // `x` は検索語（"batch"・"cache"）に出現しない文字のため、質問部分と
        // 検索語部分の境界を空白分割で一意に切り出せる。
        let question = "x".repeat(MAX_QUESTION_CHARS + 500);
        let text = render_reembedding_text(&question, &expansion);
        let question_part = text
            .strip_prefix(SEARCH_QUERY_PREFIX)
            .expect("must start with prefix");
        // 質問部分（検索語より前の最初の空白区切りトークン）の文字数が
        // ちょうど MAX_QUESTION_CHARS まで切り詰められていること
        // （`take(MAX_QUESTION_CHARS)` による自明な再導出ではなく、実際の出力を
        // 検証する）。
        let question_segment = question_part.split(' ').next().expect("question segment");
        assert_eq!(question_segment.chars().count(), MAX_QUESTION_CHARS);
        assert!(question_segment.chars().all(|c| c == 'x'));
    }

    #[test]
    fn render_reembedding_text_ignores_path_and_kind_hints() {
        let expansion = QueryExpansion {
            search_terms: vec!["term".to_string()],
            path_hint: Some("should/not/appear.rs".to_string()),
            kind_hint: Some("struct".to_string()),
            ..Default::default()
        };
        let text = render_reembedding_text("q", &expansion);
        assert!(!text.contains("should/not/appear.rs"));
        assert!(!text.contains("struct"));
    }

    #[test]
    fn render_reembedding_text_bounds_hand_built_expansion_beyond_parse_limits() {
        // `QueryExpansion` はパースを経由せずテストコードから直接構築できるため、
        // `parse_expansion` の上限（`MAX_SEARCH_TERMS`・`MAX_TERM_LEN`）を超える値を
        // 手で作っても本関数側で有界化されることを確認する。
        let expansion = QueryExpansion {
            search_terms: vec!["t".repeat(MAX_TERM_LEN + 50); MAX_SEARCH_TERMS + 10],
            path_hint: None,
            kind_hint: None,
            ..Default::default()
        };
        let text = render_reembedding_text("q", &expansion);
        let term_count = text
            .split_whitespace()
            .skip(2) // "search_query:" は空白込みでプレフィックス定数のため 1 語、"q" が質問。
            .count();
        assert!(term_count <= MAX_SEARCH_TERMS);
        for term in text.split_whitespace().skip(2) {
            assert!(term.chars().count() <= MAX_TERM_LEN);
        }
    }

    struct StubEmbedder {
        dim: u32,
        response: Vec<Vec<f32>>,
    }

    impl crate::embedding::Embedder for StubEmbedder {
        fn dim(&self) -> u32 {
            self.dim
        }

        fn embed_batch(
            &self,
            _texts: &[&str],
        ) -> Result<Vec<Vec<f32>>, crate::embedding::EmbedError> {
            Ok(self.response.clone())
        }
    }

    #[test]
    fn reembed_expansion_returns_vector_matching_embedder_dim() {
        let embedder = crate::embedding::HashingEmbedder::new(16).expect("valid dim");
        let vector =
            reembed_expansion(&embedder, "how does batching work?", &sample_expansion()).unwrap();
        assert_eq!(vector.len(), 16);
    }

    #[test]
    fn reembed_expansion_rejects_wrong_output_count() {
        let embedder = StubEmbedder {
            dim: 8,
            response: vec![vec![0.0; 8], vec![0.0; 8]],
        };
        let err = reembed_expansion(&embedder, "q", &sample_expansion()).unwrap_err();
        assert_eq!(err, crate::embedding::EmbedError::InvalidResponse);
    }

    #[test]
    fn reembed_expansion_rejects_dim_mismatch() {
        let embedder = StubEmbedder {
            dim: 8,
            response: vec![vec![0.0; 4]],
        };
        let err = reembed_expansion(&embedder, "q", &sample_expansion()).unwrap_err();
        assert_eq!(
            err,
            crate::embedding::EmbedError::DimMismatch {
                expected: 8,
                got: 4,
            }
        );
    }

    #[test]
    fn reembed_expansion_rejects_non_finite_vector() {
        let embedder = StubEmbedder {
            dim: 4,
            response: vec![vec![0.0, f32::NAN, 0.0, 0.0]],
        };
        let err = reembed_expansion(&embedder, "q", &sample_expansion()).unwrap_err();
        assert_eq!(err, crate::embedding::EmbedError::InvalidResponse);

        let embedder = StubEmbedder {
            dim: 4,
            response: vec![vec![0.0, f32::INFINITY, 0.0, 0.0]],
        };
        let err = reembed_expansion(&embedder, "q", &sample_expansion()).unwrap_err();
        assert_eq!(err, crate::embedding::EmbedError::InvalidResponse);
    }

    // --- 展開結果パース ---

    #[test]
    fn parse_expansion_accepts_well_formed_json() {
        let response =
            r#"{"search_terms": ["hello", "world"], "path_hint": "src/", "kind_hint": "fn"}"#;
        let expansion = parse_expansion(response).unwrap();
        assert_eq!(expansion.search_terms, vec!["hello", "world"]);
        assert_eq!(expansion.path_hint.as_deref(), Some("src/"));
        assert_eq!(expansion.kind_hint.as_deref(), Some("fn"));
    }

    #[test]
    fn parse_expansion_accepts_null_hints() {
        let response = r#"{"search_terms": [], "path_hint": null, "kind_hint": null}"#;
        let expansion = parse_expansion(response).unwrap();
        assert!(expansion.search_terms.is_empty());
        assert_eq!(expansion.path_hint, None);
        assert_eq!(expansion.kind_hint, None);
    }

    #[test]
    fn parse_expansion_strips_surrounding_code_fence_and_prose() {
        let response = "Sure, here is the plan:\n```json\n{\"search_terms\": [\"a\"], \
                         \"path_hint\": null, \"kind_hint\": null}\n```\nHope that helps!";
        let expansion = parse_expansion(response).unwrap();
        assert_eq!(expansion.search_terms, vec!["a"]);
    }

    #[test]
    fn parse_expansion_ignores_unknown_fields() {
        let response =
            r#"{"search_terms": ["a"], "path_hint": null, "kind_hint": null, "extra": 123}"#;
        let expansion = parse_expansion(response).unwrap();
        assert_eq!(expansion.search_terms, vec!["a"]);
    }

    #[test]
    fn parse_expansion_rejects_missing_required_field() {
        let response = r#"{"search_terms": ["a"], "path_hint": null}"#;
        assert_eq!(
            parse_expansion(response).unwrap_err(),
            PlanError::InvalidResponse
        );
    }

    #[test]
    fn parse_expansion_rejects_control_char_in_search_term() {
        // path_hint/kind_hint と同様に search_terms も untrusted な LLM 出力であり、
        // 改行等の制御文字を含む検索語を無検証で受理してはならない。
        let response = r#"{"search_terms": ["a\nb"], "path_hint": null, "kind_hint": null}"#;
        assert_eq!(
            parse_expansion(response).unwrap_err(),
            PlanError::InvalidResponse
        );
    }

    #[test]
    fn parse_expansion_rejects_type_mismatch() {
        let response = r#"{"search_terms": "not-an-array", "path_hint": null, "kind_hint": null}"#;
        assert_eq!(
            parse_expansion(response).unwrap_err(),
            PlanError::InvalidResponse
        );
    }

    #[test]
    fn parse_expansion_rejects_too_many_search_terms() {
        let terms: Vec<String> = (0..MAX_SEARCH_TERMS + 1)
            .map(|i| format!("\"t{i}\""))
            .collect();
        let response = format!(
            "{{\"search_terms\": [{}], \"path_hint\": null, \"kind_hint\": null}}",
            terms.join(",")
        );
        assert_eq!(
            parse_expansion(&response).unwrap_err(),
            PlanError::InvalidResponse
        );
    }

    #[test]
    fn parse_expansion_rejects_no_json_object_present() {
        assert_eq!(
            parse_expansion("no json here at all").unwrap_err(),
            PlanError::InvalidResponse
        );
    }

    // 回帰テスト（Issue #731）: `extract_first_json_object` はバランスの取れた
    // `{...}` を抽出できる（＝この段は通過する）が、内部の JSON 構文自体が不正
    // （配列の末尾カンマ）な入力。`json::parse_json` の `JsonError` が
    // `From<JsonError> for PlanError` 経由で `PlanError::InvalidResponse` へ正しく
    // 写像されることを固定する（共有モジュール移設後もこの経路が空振りにならない
    // ことの確認）。
    #[test]
    fn parse_expansion_rejects_malformed_json_syntax() {
        let response = r#"{"search_terms": ["a",], "path_hint": null, "kind_hint": null}"#;
        assert_eq!(
            parse_expansion(response).unwrap_err(),
            PlanError::InvalidResponse
        );
    }

    #[test]
    fn parse_expansion_rejects_overlong_hint() {
        let long_hint = "x".repeat(MAX_HINT_LEN + 1);
        let response = format!(
            "{{\"search_terms\": [], \"path_hint\": \"{long_hint}\", \"kind_hint\": null}}"
        );
        assert_eq!(
            parse_expansion(&response).unwrap_err(),
            PlanError::InvalidResponse
        );
    }

    // --- OllamaClient: プロセス内 TCP スタブサーバー経由の結合テスト ---

    /// 1 接続だけを受理し、`handler` が返すバイト列をそのまま応答として返す最小の
    /// スタブサーバーを立てる。戻り値はスタブが待ち受けるアドレス。
    fn spawn_stub_server(
        handler: impl FnOnce(String) -> Vec<u8> + Send + 'static,
    ) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub listener");
        let addr = listener.local_addr().expect("local addr");
        thread::spawn(move || {
            if let Ok((mut socket, _)) = listener.accept() {
                let mut reader = BufReader::new(socket.try_clone().expect("clone socket"));
                let mut request_line = String::new();
                let _ = reader.read_line(&mut request_line);
                // ヘッダを読み飛ばす（本文はテストが直接検証しないため不要）。
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let response = handler(request_line);
                let _ = socket.write_all(&response);
            }
        });
        addr
    }

    /// `n` 回目の確認で中断する `interrupted` と、確認の回数。
    fn interrupt_at(n: usize) -> (impl Fn() -> bool, std::rc::Rc<std::cell::Cell<usize>>) {
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = calls.clone();
        let interrupted = move || {
            seen.set(seen.get() + 1);
            seen.get() >= n
        };
        (interrupted, calls)
    }

    /// 応答しない相手と、ヘッダか本文（長さ指定・チャンク・長さ指定なし）を 1 バイトずつ返し続ける相手の、どれを
    /// 待っていても中断で止まる（Issue #4661）。1 回の読み書きの上限は 1 時間なので、止めたのは中断だけ。
    #[test]
    fn ollama_client_stops_waiting_when_interrupted() {
        for (what, head) in [
            ("silent", None),
            ("header", Some("HTTP/1.1 200 OK\r\nX-Slow: ")),
            (
                "fixed length",
                Some("HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n"),
            ),
            (
                "chunked",
                Some("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10000\r\n"),
            ),
            ("until close", Some("HTTP/1.1 200 OK\r\n\r\n")),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub listener");
            let mut config = config_for(listener.local_addr().expect("local addr"));
            config.read_timeout = Duration::from_secs(3600);
            let (stop, stopped) = mpsc::channel::<()>();
            let server = thread::spawn(move || {
                let (mut socket, _) = listener.accept().expect("accept");
                if let Some(head) = head {
                    let _ = socket.write_all(head.as_bytes());
                }
                // クライアントが戻るまで接続を保つ。
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(Duration::from_millis(5))
                {
                    if head.is_some() {
                        let _ = socket.write_all(b"x");
                    }
                }
            });
            let (interrupted, calls) = interrupt_at(20);
            let result = OllamaClient::new(config).complete_interruptible("prompt", &interrupted);
            drop(stop);
            server.join().expect("server");
            assert_eq!(result, Err(PlanError::Timeout), "{what}");
            assert_eq!(calls.get(), 20, "{what}");
        }
    }

    /// 相手が読まずに送信が詰まっている間も、中断で止まる。
    #[test]
    fn a_blocked_request_write_stops_when_interrupted() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub listener");
        let addr = listener.local_addr().expect("local addr");
        let (interrupted, calls) = interrupt_at(5);
        let mut stream = LlmStream {
            socket: TcpStream::connect(addr).expect("connect"),
            idle_limit: Duration::from_secs(3600),
            interrupted: &interrupted,
        };
        let request = vec![0u8; 64 * 1024 * 1024];
        assert_eq!(stream.write_all(&request), Err(PlanError::Timeout));
        assert_eq!(calls.get(), 5);
    }

    /// 始める前に中断していれば、相手へ繋がない。
    #[test]
    fn an_interrupted_call_does_not_connect() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub listener");
        let config = config_for(listener.local_addr().expect("local addr"));
        let result = OllamaClient::new(config).complete_interruptible("prompt", &|| true);
        assert_eq!(result, Err(PlanError::Timeout));
        listener.set_nonblocking(true).expect("nonblocking");
        assert!(listener.accept().is_err());
    }

    fn config_for(addr: std::net::SocketAddr) -> OllamaConfig {
        let mut config = OllamaConfig::new("test-model")
            .with_host(addr.ip().to_string())
            .expect("loopback stub address")
            .with_port(addr.port());
        config.connect_timeout = Duration::from_secs(2);
        config.read_timeout = Duration::from_secs(2);
        config
    }

    #[test]
    fn ollama_client_parses_normal_response() {
        let addr = spawn_stub_server(|_req| {
            let body = br#"{"model":"test-model","response":"{\"search_terms\":[\"a\"],\"path_hint\":null,\"kind_hint\":null}","done":true}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .into_bytes()
            .into_iter()
            .chain(body.iter().copied())
            .collect()
        });
        let client = OllamaClient::new(config_for(addr));
        let text = client.complete("does not matter").unwrap();
        let expansion = parse_expansion(&text).unwrap();
        assert_eq!(expansion.search_terms, vec!["a"]);
    }

    #[test]
    fn ollama_client_rejects_invalid_json_body() {
        let addr = spawn_stub_server(|_req| {
            let body = b"not json";
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
                .into_bytes()
                .into_iter()
                .chain(body.iter().copied())
                .collect()
        });
        let client = OllamaClient::new(config_for(addr));
        assert_eq!(
            client.complete("q").unwrap_err(),
            PlanError::InvalidResponse
        );
    }

    #[test]
    fn ollama_client_rejects_oversized_response() {
        let addr = spawn_stub_server(|_req| {
            let len = MAX_RESPONSE_BYTES + 1;
            format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n\r\n").into_bytes()
        });
        let client = OllamaClient::new(config_for(addr));
        assert_eq!(
            client.complete("q").unwrap_err(),
            PlanError::ResponseTooLarge
        );
    }

    // `Content-Length` も
    // `Transfer-Encoding: chunked` も無い応答（EOF まで読み取る経路。
    // `read_until_eof_bounded`）で、本文が `MAX_RESPONSE_BYTES` を 1 バイト超えた
    // 場合に `ResponseTooLarge` を返すことを確認する（`Content-Length` 経由の
    // `ollama_client_rejects_oversized_response` は同経路をカバーしないため、
    // 独立して確認する）。
    #[test]
    fn ollama_client_rejects_oversized_response_on_eof_path() {
        let addr = spawn_stub_server(|_req| {
            let body = vec![b'a'; MAX_RESPONSE_BYTES + 1];
            let mut response =
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n".to_vec();
            response.extend_from_slice(&body);
            response
        });
        let client = OllamaClient::new(config_for(addr));
        assert_eq!(
            client.complete("q").unwrap_err(),
            PlanError::ResponseTooLarge
        );
    }

    // EOF 読み取り経路
    // （`Content-Length` も `chunked` も無い応答）で、本文がちょうど
    // `MAX_RESPONSE_BYTES` の場合は受理されることを確認する。`Content-Length`
    // 経由（`read_fixed_length_body`）はちょうど `MAX_RESPONSE_BYTES` を既に
    // 受理する契約（`ollama_client_rejects_oversized_response` は `+1` のみを
    // 拒否）のため、転送形式間で境界契約を揃える。
    #[test]
    fn ollama_client_accepts_response_at_exact_size_limit_on_eof_path() {
        const PREFIX: &[u8] = br#"{"response":""#;
        const SUFFIX: &[u8] = br#""}"#;
        let pad_len = MAX_RESPONSE_BYTES - PREFIX.len() - SUFFIX.len();

        let addr = spawn_stub_server(move |_req| {
            let mut body = Vec::with_capacity(MAX_RESPONSE_BYTES);
            body.extend_from_slice(PREFIX);
            body.extend(std::iter::repeat_n(b'a', pad_len));
            body.extend_from_slice(SUFFIX);
            assert_eq!(body.len(), MAX_RESPONSE_BYTES);

            let mut response =
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n".to_vec();
            response.extend_from_slice(&body);
            response
        });
        let client = OllamaClient::new(config_for(addr));
        let text = client
            .complete("q")
            .expect("exact-limit EOF-path response should be accepted");
        assert_eq!(text.len(), pad_len);
    }

    // ヘッダ区切り（`\r\n\r\n`）が
    // 1 回の `read` で `MAX_HTTP_HEADER_BYTES` の閾値をまたいで見つかった場合、
    // 区切り発見を理由にサイズ検査より先に受理してしまわないことを確認する。
    // サーバー側で書き込みを 2 回に分け、間に短いスリープを挟むことで、
    // クライアント側の 1 回目の `read` 群がヘッダ本体（区切り未満）だけを受信し、
    // 区切りが後続の別 `read` にまたがって出現する状況を決定的に再現する。
    #[test]
    fn ollama_client_rejects_header_exceeding_limit_found_in_single_read() {
        // `spawn_stub_server` は 1 回の書き込みで応答を返すクロージャ形状のため、
        // 意図的な分割書き込みを行うにはここで専用のサーバースレッドを立てる。
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub listener");
        let addr = listener.local_addr().expect("local addr");

        // 1 回目の書き込み: `MAX_HTTP_HEADER_BYTES`（8 KiB）未満のヘッダ本体
        // （区切りは含まない）。ステータス行 + パディングヘッダ行。
        let status_line = "HTTP/1.1 200 OK\r\n";
        let mut first_chunk = status_line.as_bytes().to_vec();
        // `MAX_HTTP_HEADER_BYTES` から十分な余裕（200 バイト）を残して止める。
        // 1 回目の受信だけでは上限に達しないことを保証する。
        let pad_target = MAX_HTTP_HEADER_BYTES - 200;
        while first_chunk.len() < pad_target {
            first_chunk.extend_from_slice(b"X-Pad: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n");
        }
        assert!(first_chunk.len() < MAX_HTTP_HEADER_BYTES);

        // 2 回目の書き込み: 区切り（`\r\n\r\n`）を含む残りのヘッダ行。単独では
        // 数百バイトで小さく、TCP の 1 回の `read` で丸ごと受信されうる大きさに
        // 収めつつ、`first_chunk` と合算するとヘッダ総量が `MAX_HTTP_HEADER_BYTES`
        // を明確に超えるよう十分なパディングを積む。
        let mut second_chunk = Vec::new();
        while second_chunk.len() < 400 {
            second_chunk.extend_from_slice(b"X-Tail: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n");
        }
        // 本文は他テストと同じ、正当な Ollama `/api/generate` 応答形状にする。
        // ヘッダ上限違反を見逃す旧実装では、この本文が正常にパースされ
        // `client.complete` が `Ok` を返してしまう（本テストが検出したい誤り）。
        // 上限を正しく検査する実装は、本文の妥当性に関わらずヘッダ段階で
        // `InvalidResponse` を返す。
        let body = br#"{"model":"test-model","response":"{\"search_terms\":[\"a\"],\"path_hint\":null,\"kind_hint\":null}","done":true}"#;
        second_chunk
            .extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
        second_chunk.extend_from_slice(body);
        assert!(first_chunk.len() + second_chunk.len() > MAX_HTTP_HEADER_BYTES);

        let first_chunk_for_server = first_chunk.clone();
        let second_chunk_for_server = second_chunk.clone();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept stub connection");
            let mut reader = BufReader::new(socket.try_clone().expect("clone socket"));
            let mut request_line = String::new();
            let _ = reader.read_line(&mut request_line);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            socket
                .write_all(&first_chunk_for_server)
                .expect("write first chunk");
            socket.flush().expect("flush first chunk");
            // クライアント側の読み取りが 1 回目の書き込み分を使い切ってから
            // 2 回目の書き込みが独立した `read` として届くよう間隔を空ける。
            thread::sleep(Duration::from_millis(50));
            socket
                .write_all(&second_chunk_for_server)
                .expect("write second chunk");
        });

        let client = OllamaClient::new(config_for(addr));
        assert_eq!(
            client.complete("q").unwrap_err(),
            PlanError::InvalidResponse
        );
        server.join().expect("stub server thread should not panic");
    }

    // 回帰テスト（advisor 指摘対応）: 実際の Ollama `/api/generate` 非ストリーミング
    // 応答は `response`（LLM 生成テキスト全体。プロンプト接頭辞を大きく取るほど
    // 数千〜数万文字になりうる）に加え `context`（プロンプト＋応答のトークン列。
    // 数千要素の整数配列）を含む。共有 JSON パーサ（`crate::json`）のトランスポート層
    // 上限（`MAX_JSON_STRING_CHARS`/`MAX_JSON_CONTAINER_ITEMS`）が展開結果向けの狭い
    // 上限のままだと、この現実的な応答形状を `InvalidResponse` として毎回拒否して
    // しまう（スタブが小さな応答しか返さない他のテストでは検知できなかった）。
    #[test]
    fn ollama_client_accepts_realistic_wrapper_with_long_response_and_context_array() {
        let addr = spawn_stub_server(|_req| {
            let long_response_text = "x".repeat(20_000);
            let context_ints: Vec<String> = (0..3_000).map(|i| i.to_string()).collect();
            let mut response_json = String::new();
            response_json.push_str("{\"search_terms\":[],\"path_hint\":null,\"kind_hint\":null}");
            // 実際の `response` は上記のような JSON 断片の前後に自由テキストが
            // 付くことも多いため、末尾へ長い散文を足して現実の形状に近づける。
            response_json.push_str(&long_response_text);

            let mut body = String::new();
            body.push_str("{\"model\":\"test-model\",\"response\":");
            json_write_escaped_string(&mut body, &response_json);
            body.push_str(",\"context\":[");
            body.push_str(&context_ints.join(","));
            body.push_str("],\"done\":true}");

            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
                .into_bytes()
                .into_iter()
                .chain(body.into_bytes())
                .collect()
        });
        let client = OllamaClient::new(config_for(addr));
        let text = client
            .complete("q")
            .expect("realistic ollama wrapper (long response + context array) should parse");
        let expansion = parse_expansion(&text).expect("embedded expansion json should parse");
        assert!(expansion.search_terms.is_empty());
    }

    #[test]
    fn ollama_client_reports_unavailable_on_connection_refused() {
        // OS に割り当てさせたポートを一旦閉じ、誰も listen していないアドレスへ
        // 接続を試みることで確実に「接続不能」を再現する。
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local addr");
        drop(listener);

        let client = OllamaClient::new(config_for(addr));
        assert_eq!(client.complete("q").unwrap_err(), PlanError::Unavailable);
    }

    #[test]
    fn ollama_client_connects_via_ipv6_literal_host() {
        // `config.host()` に IPv6 リテラル（`::1`）を設定した場合、`format!("{host}:{port}")`
        // （`::1:PORT` は不正な文字列になる）ではなく `(host, port)` タプル形式の
        // `ToSocketAddrs` を使うことで正しく接続できることを確認する。あわせて、送信された
        // `Host:` ヘッダが `[::1]:PORT`（RFC 3986 の角括弧付き・非既定ポート付き）形式に
        // なっていることをスタブ側で受信した生リクエストから検証する。
        let listener = TcpListener::bind("[::1]:0").expect("bind ipv6 stub listener");
        let addr = listener.local_addr().expect("local addr");
        let (header_tx, header_rx) = mpsc::channel::<String>();
        thread::spawn(move || {
            if let Ok((mut socket, _)) = listener.accept() {
                let mut reader = BufReader::new(socket.try_clone().expect("clone socket"));
                let mut request_line = String::new();
                let _ = reader.read_line(&mut request_line);
                let mut host_header = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if line.to_ascii_lowercase().starts_with("host:") {
                        host_header = line.trim_end().to_string();
                    }
                }
                let _ = header_tx.send(host_header);
                let body = br#"{"model":"test-model","response":"{\"search_terms\":[\"a\"],\"path_hint\":null,\"kind_hint\":null}","done":true}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes());
                let _ = socket.write_all(body);
            }
        });

        // `SocketAddr::ip().to_string()` は IPv6 を `::1` のように角括弧なしで返す
        // （`OllamaConfig::with_host` はホスト名のみを保持する契約のため、ここでも
        // その形式に揃え、角括弧の付与は `http_post_json` 側の責務とする）。
        let mut config = OllamaConfig::new("test-model")
            .with_host(addr.ip().to_string())
            .expect("ipv6 loopback address")
            .with_port(addr.port());
        config.connect_timeout = Duration::from_secs(2);
        config.read_timeout = Duration::from_secs(2);

        let client = OllamaClient::new(config);
        let expansion = client
            .complete("q")
            .expect("ipv6 loopback connection should succeed");
        assert!(expansion.contains("search_terms"));

        // スタブは OS 割り当ての非既定（非 80）ポートで待ち受けるため、
        // Host ヘッダにポート番号が付与されることも合わせて検証する。
        let host_header = header_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("stub should capture Host header");
        assert_eq!(host_header, format!("Host: [::1]:{}", addr.port()));
    }

    #[test]
    fn ollama_config_rejects_non_loopback_ip_literal_at_construction() {
        // `with_host` に IP リテラルの
        // 非ループバックアドレス（ここでは TEST-NET-1 の予約アドレス
        // `192.0.2.1`。RFC 5737）を渡した場合、構築時点で `UnsafeTarget` として
        // fail-closed に拒否されることを確認する。テナント固有情報を含む
        // プロンプトが任意の外部ホストへ送信される経路を残さないための安全弁
        // （[`OllamaConfig`] ドキュメント参照）。
        let err = OllamaConfig::new("test-model")
            .with_host("192.0.2.1")
            .unwrap_err();
        assert_eq!(err, PlanError::UnsafeTarget);
    }

    #[test]
    fn ollama_client_reports_timeout_when_server_never_responds() {
        // 接続は受理するが応答を一切書かないスタブへ、短い読み取りタイムアウトで
        // アクセスし、`Timeout`（`WouldBlock`/`TimedOut` の分類）が返ることを確認する。
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub listener");
        let addr = listener.local_addr().expect("local addr");
        thread::spawn(move || {
            if let Ok((socket, _)) = listener.accept() {
                // 応答を書かずに接続だけ保持する（drop すると即座に接続が閉じ、
                // 読み取りタイムアウトではなく EOF による `InvalidResponse` に
                // なってしまうため、テストスレッドの生存期間中保持する）。
                thread::sleep(Duration::from_secs(2));
                drop(socket);
            }
        });

        let mut config = config_for(addr);
        config.connect_timeout = Duration::from_secs(2);
        config.read_timeout = Duration::from_millis(200);
        let client = OllamaClient::new(config);
        assert_eq!(client.complete("q").unwrap_err(), PlanError::Timeout);
    }

    #[test]
    fn ollama_client_parses_chunked_response() {
        let addr = spawn_stub_server(|_req| {
            let body = br#"{"model":"test-model","response":"{\"search_terms\":[],\"path_hint\":null,\"kind_hint\":null}","done":true}"#;
            let mut out = Vec::new();
            out.extend_from_slice(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
            // 1 チャンクへまとめて送る（デコード経路の基本確認）。
            out.extend_from_slice(format!("{:x}\r\n", body.len()).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\r\n0\r\n\r\n");
            out
        });
        let client = OllamaClient::new(config_for(addr));
        let text = client.complete("q").unwrap();
        let expansion = parse_expansion(&text).unwrap();
        assert!(expansion.search_terms.is_empty());
    }

    // `dechunk_body` はデコード後
    // データを `MAX_RESPONSE_BYTES` で頭打ちにしているが、1 バイトの極小チャンクを
    // チャンク拡張パラメータ（`;` 以降のジャンク文字列）で水増しして大量に送る
    // 応答では、デコード後データはごく小さいままチャンクメタデータの
    // オーバーヘッドだけが際限なく蓄積しうる。`MAX_CHUNKED_TOTAL_BYTES` による
    // 受信総量の独立した上限で拒否されることを確認する。
    #[test]
    fn ollama_client_rejects_chunked_metadata_overhead_flood() {
        let addr = spawn_stub_server(|_req| {
            let mut out = Vec::new();
            out.extend_from_slice(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
            // 各チャンクはデータ 1 バイトのみだが、チャンクサイズ行に 4000 バイトの
            // 拡張ジャンクを付け、これを 2100 回繰り返す。デコード後データ総量は
            // 2100 バイト（`MAX_RESPONSE_BYTES` の 1MiB を大きく下回る）のままだが、
            // オーバーヘッド総量は約 8.4MiB に達し `MAX_CHUNKED_TOTAL_BYTES`
            // （`MAX_RESPONSE_BYTES` の 8 倍 = 8MiB）を超える。
            let extension = "a".repeat(4000);
            for _ in 0..2100 {
                out.extend_from_slice(format!("1;{extension}\r\n").as_bytes());
                out.extend_from_slice(b"X\r\n");
            }
            out.extend_from_slice(b"0\r\n\r\n");
            out
        });
        let client = OllamaClient::new(config_for(addr));
        assert_eq!(
            client.complete("q").unwrap_err(),
            PlanError::ResponseTooLarge
        );
    }

    // チャンクデータ直後の 2 バイトが
    // 実際には CRLF でない不正な chunked 応答を、境界がずれたまま無検証で受理しない
    // ことを確認する。
    #[test]
    fn ollama_client_rejects_chunk_without_trailing_crlf() {
        let addr = spawn_stub_server(|_req| {
            let mut out = Vec::new();
            out.extend_from_slice(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
            // 宣言サイズどおりの 1 バイトデータの直後が `\r\n` ではなく `XX` になっている。
            out.extend_from_slice(b"1\r\nAXX0\r\n\r\n");
            out
        });
        let client = OllamaClient::new(config_for(addr));
        assert_eq!(
            client.complete("q").unwrap_err(),
            PlanError::InvalidResponse
        );
    }

    // size 0 のチャンク（終端）の後が
    // 空行（トレーラなし終端）ではなく不正な内容の場合に無検証で成功しないことを確認する。
    #[test]
    fn ollama_client_rejects_malformed_zero_chunk_terminator() {
        let addr = spawn_stub_server(|_req| {
            let mut out = Vec::new();
            out.extend_from_slice(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
            // 終端チャンク行の後、空行の代わりに接続を閉じてしまう不正な応答。
            out.extend_from_slice(b"0\r\n");
            out
        });
        let client = OllamaClient::new(config_for(addr));
        assert_eq!(
            client.complete("q").unwrap_err(),
            PlanError::InvalidResponse
        );
    }

    #[test]
    fn build_generate_request_body_escapes_prompt() {
        let body = build_generate_request_body("m", "line1\nline2\"quoted\"", "5m");
        assert!(body.contains("\\n"));
        assert!(body.contains("\\\"quoted\\\""));
    }

    // `format_host_header` の
    // authority-form 組み立てを、IPv4／ホスト名／IPv6・既定ポート（80）省略／
    // 非既定ポート付与の各組み合わせで直接検証する。
    #[test]
    fn format_host_header_appends_non_default_port_for_ipv4() {
        assert_eq!(format_host_header("127.0.0.1", 11434), "127.0.0.1:11434");
    }

    #[test]
    fn format_host_header_appends_non_default_port_for_hostname() {
        assert_eq!(format_host_header("localhost", 11434), "localhost:11434");
    }

    #[test]
    fn format_host_header_brackets_ipv6_and_appends_non_default_port() {
        assert_eq!(format_host_header("::1", 11434), "[::1]:11434");
    }

    #[test]
    fn format_host_header_omits_default_http_port_for_ipv4() {
        assert_eq!(format_host_header("127.0.0.1", 80), "127.0.0.1");
    }

    #[test]
    fn format_host_header_omits_default_http_port_for_ipv6() {
        assert_eq!(format_host_header("::1", 80), "[::1]");
    }

    // `host` が IP リテラル
    // （IPv4/IPv6）の場合、`resolve_socket_addrs` はバックグラウンドスレッドを
    // 起こさずその場で解決する。締切をすでに経過した値（`Instant::now()`。
    // スレッド＋`recv_timeout` 経路を通っていれば `Timeout` になるはずの締切）
    // を渡しても `Ok` が決定的に返ることで、スレッド生成を経ていないことを
    // 確認する。
    #[test]
    fn resolve_socket_addrs_short_circuits_ip_literal_without_thread() {
        let config = OllamaConfig::new("test-model")
            .with_host("127.0.0.1")
            .expect("loopback ipv4 literal")
            .with_port(11434);
        let deadline = Instant::now();
        let addrs = resolve_socket_addrs(&config, deadline, &|| false)
            .expect("ip literal should resolve synchronously regardless of an elapsed deadline");
        assert_eq!(
            addrs,
            vec![SocketAddr::new(
                std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)),
                11434
            )]
        );
    }

    #[test]
    fn resolve_socket_addrs_short_circuits_ipv6_literal_without_thread() {
        let config = OllamaConfig::new("test-model")
            .with_host("::1")
            .expect("loopback ipv6 literal")
            .with_port(11434);
        let deadline = Instant::now();
        let addrs = resolve_socket_addrs(&config, deadline, &|| false)
            .expect("ip literal should resolve synchronously regardless of an elapsed deadline");
        assert_eq!(
            addrs,
            vec![SocketAddr::new(
                std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
                11434
            )]
        );
    }

    // 同時未完了スレッド数の
    // 上限判定（`try_reserve_slot`）を、グローバル `static` ではなくテスト専用の
    // 独立した `AtomicUsize` に対して検証する。グローバル `static` を直接
    // 書き換えるテストは、並行実行される他テストの名前解決スレッド生成と
    // 競合し不安定になるため避ける。
    #[test]
    fn try_reserve_slot_rejects_once_limit_reached() {
        let counter = AtomicUsize::new(0);
        let limit = 2;
        assert!(try_reserve_slot(&counter, limit));
        assert!(try_reserve_slot(&counter, limit));
        // 上限（2）に到達済み。3 件目は拒否され、カウンタも加算前へ戻る。
        assert!(!try_reserve_slot(&counter, limit));
        assert_eq!(counter.load(Ordering::SeqCst), limit);
    }

    #[test]
    fn try_reserve_slot_allows_again_after_release() {
        let counter = AtomicUsize::new(0);
        let limit = 1;
        assert!(try_reserve_slot(&counter, limit));
        assert!(!try_reserve_slot(&counter, limit));
        release_slot(&counter);
        assert!(try_reserve_slot(&counter, limit));
    }
}
