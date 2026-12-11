//! 译文：把一批文本发给「OpenAI 兼容」的本地服务，按行取回。
//!
//! 为什么走 Rust 而不是前端 fetch：CSP 的 `connect-src` 只放行 `self` 与 ipc，
//! 页面里直接连 `127.0.0.1:5001` 会被拦掉；改 CSP 等于给整个前端开一个任意出网的口子。
//! 走 reqwest 还有个好处——安卓与桌面用的是同一份实现（依赖里已按平台分好 TLS）。
//!
//! 为什么默认本地而不是云：这是一款「不联网」的阅读器。默认端点指向本机常见的
//! 推理服务（koboldcpp / Ollama / LM Studio 都兼容 OpenAI 的 chat/completions），
//! 用户想接云端自己填端点，但默认不替他做决定。
//!
//! 提示词是**两维**的，不是一份万能模板：
//! `kind` 决定译文的形体（气泡短句 / 正文档段 / 文档文字），`mode` 决定语气
//! （直译 / 通顺 / 文学）。1.0.x 只有一份「这些是漫画气泡里的短句」，
//! 接小说时会把整段叙述压成对话体——那是模板与内容错配，不是模型不行。

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{AppError, Result};

/// 提示词版本。**改 `build_prompt` 的措辞就必须 +1**，否则旧缓存会继续喂给用户。
/// 缓存键里带着它，所以不需要写数据迁移。
///
/// v2：提示词从「漫画气泡专用」拆成「场景 × 风格」两个维度。
/// 旧条目全部作废是有意的——v1 的译文全是按气泡短句的口吻压出来的，
/// 拿它去喂正文段落只会更难读。
///
/// v3：「通顺」从写死「以中文的表达习惯为准」改为跟随目标语言。
/// 设置页允许 English / 日本語，旧措辞会让英文目标也按中文语序改写。
pub const PROMPT_VERSION: i64 = 3;

/// 单次请求最多塞多少行。7B 级模型一次给太多行会开始「合并同类项」，
/// 20 行是实测里还能保持一一对应的上限。
///
/// 任务引擎把「一批 = 一次请求」当不变式：`attempts` 是批级的，
/// 一批里塞 60 行会变成三次请求共用一份重试计数，失败时也说不清是哪一段。
/// `jobs::validate_new_batches` 用它做上限校验。
pub const CHUNK: usize = 20;

/// 单次请求的字符预算。与前端 `jobs.ts` 的 `BATCH_CHARS` 保持一致。
///
/// 20 条长段落合起来可能有 4 万字，直接塞给 8k 上下文的本地模型会整批失败；
/// 3000 字给输入、输出与提示词都留了余量。**不拆单条**：块与译文一一对应，
/// 拆一段就会让后面的译文整体错位。
pub const CHUNK_CHARS: usize = 3000;

/// 按「条数 ≤ CHUNK、累计字符 ≤ CHUNK_CHARS」切批；单条超预算时独占一批。
fn chunk_ranges(texts: &[String]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    while start < texts.len() {
        let mut end = start;
        let mut chars = 0;
        while end < texts.len() && end - start < CHUNK {
            let len = texts[end].chars().count();
            if end > start && chars + len > CHUNK_CHARS {
                break;
            }
            chars += len;
            end += 1;
        }
        out.push((start, end));
        start = end;
    }
    out
}

/// 内容场景。决定「译文的形体」——短句还是成段，这一层改不了风格。
///
/// 缺省是 `Prose` 而不是 `Bubble`：漏传时宁可让正文按段落翻，
/// 也不要让一整章小说被压成对话体。漫画那条链路自己会显式传 `bubble`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// 漫画气泡：OCR 出来的短句
    Bubble,
    /// 小说 / 章节正文
    #[default]
    Prose,
    /// 文档性文字：PDF 段落、脚注、说明
    Plain,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Bubble => "bubble",
            Kind::Prose => "prose",
            Kind::Plain => "plain",
        }
    }
}

/// 译文风格。只决定「怎么说话」，不决定「说成什么形状」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// 直译：词句对应优先
    Literal,
    /// 通顺：中文表达习惯优先
    #[default]
    Fluent,
    /// 文学：保留节奏、语气与修辞
    Literary,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Literal => "literal",
            Mode::Fluent => "fluent",
            Mode::Literary => "literary",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TranslateConfig {
    /// 完整的 chat/completions 地址，例如 http://127.0.0.1:5001/v1/chat/completions
    pub endpoint: String,
    /// 模型名。本地服务常忽略这个字段，但 OpenAI 兼容协议要求带上
    #[serde(default)]
    pub model: String,
    /// 目标语言的中文描述，直接写进提示词（「简体中文」「英语」）
    pub target: String,
    /// 可选 Bearer。**只作为显式覆盖**：为空时由命令层从系统凭据里补，
    /// 前端不再持有明文 Key。
    #[serde(default)]
    pub api_key: String,
    /// 内容场景，见 [`Kind`]
    #[serde(default)]
    pub kind: Kind,
    /// 译文风格，见 [`Mode`]
    #[serde(default)]
    pub mode: Mode,
}

#[derive(Debug, Serialize)]
pub struct TranslateOutcome {
    /// 与输入等长；某一行为空说明那行模型没给出来，前端保留原文即可
    pub texts: Vec<String>,
    /// 分几批发出（排查慢的原因时有用）
    pub batches: usize,
}

/// 失败的三类，决定「能不能自动重试」。分类取决于**发生了什么**，不取决于文案。
///
/// 只有这三类，是因为任务引擎的重试策略只有三套：等一会儿再试、按限流节奏等、
/// 以及「再试一百次也是同一个结果」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// 连不上、超时、5xx、响应读一半断了：过一会儿可能就好了
    Retryable,
    /// HTTP 429：服务活着，只是让我们慢点
    RateLimited,
    /// 401 / 403 / 404、地址填错、返回的不是 JSON：重试只会再撞一次
    Fatal,
}

impl FailureClass {
    pub fn as_str(self) -> &'static str {
        match self {
            FailureClass::Retryable => "retryable",
            FailureClass::RateLimited => "rate_limited",
            FailureClass::Fatal => "fatal",
        }
    }
}

/// 带分类的失败。任务引擎拿它决定退避还是直接 `failed`；
/// 阅读器那条链路（`translate`）把它折成一句人话，行为与以前完全一致。
#[derive(Debug, Clone)]
pub struct TranslateFailure {
    pub class: FailureClass,
    /// 给用户看的整句（含「该怎么改」的指引），直接落 `last_error`
    pub message: String,
    /// 服务在 `Retry-After` 里报的秒数。只有 429 可能有
    pub retry_after: Option<u64>,
}

impl TranslateFailure {
    fn new(class: FailureClass, message: impl Into<String>) -> Self {
        TranslateFailure {
            class,
            message: message.into(),
            retry_after: None,
        }
    }
}

impl std::fmt::Display for TranslateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// 缓存里服务身份用的命名空间前缀。
///
/// **改 `endpoint_key` 的规范化规则、或改身份里包含哪些部分，就要换它**（`ep2` → `ep3`）。
/// 换掉之后旧行一条都命不中——这正是想要的：旧行是按另一套规则算出来的，
/// 拿它当新规则的结果用，只在「规则恰好等价」时才正确，而那种巧合不值得赌。
const CACHE_NS: &str = "ep2";

/// 端点的**完整身份**：`scheme://host[:port]` + 路径 + 有效 query。
///
/// 路径必须参与身份。同一个 `host:port` 下挂多个服务是常见形态（网关按路径分流、
/// nginx 多 location、内网跳板）。把它们认成同一个来源有两个后果，都不是「少命中」：
///
/// 1. **缓存串译文**：A 服务翻过的段落，切到 B 服务后直接命中 A 的结果，根本没问 B。
///    用户以为换了个模型，看到的还是旧模型的输出；
/// 2. **任务被误判为重复**：`config_hash` 里带着它，`create` 会返回「已有任务」。
///
/// **唯一原则：身份相同 ⇔ 实际请求相同。** 所以这里不自己写解析，直接用
/// `reqwest::Url`——`post()` 里 `client.post(cfg.endpoint.trim())` 走的就是它。
/// 同一个解析器保证「算身份」和「发请求」对同一个字符串的理解完全一致：
///
/// | 输入差异 | 请求是否相同 | 身份 |
/// |---|---|---|
/// | `HTTP://Host/v1` vs `http://host/v1` | 相同（Url 归一 scheme/host 大小写） | **相同** |
/// | `http://host:80/v1` vs `http://host/v1` | 相同（默认端口被省掉） | **相同** |
/// | `http://host` vs `http://host/` | 相同（都发 `POST /`） | **相同** |
/// | `http://host/v1/a/../b` vs `http://host/v1/b` | 相同（Url 解析掉 `.`/`..`） | **相同** |
/// | `http://host/v1/` vs `http://host/v1` | **不同**（服务端可能 404 或路由到别处） | **不同** |
/// | `?a=1&b=2` vs `?b=2&a=1` | 不同（顺序原样发出） | **不同** |
/// | `#frag` 不同 | 相同（fragment 不发） | **相同** |
/// | `?key=A` vs `?key=B` | 不同（认证不同） | **相同**（见下） |
///
/// 前四行是「归一化到请求真实形态」，后两行是「宁可少复用，也不合并两个真实请求」。
/// 上一版会去掉尾部 `/`，那等于把两个可能不同的请求算成一个——服务端既然可能区别对待，
/// 就不该由我们替它决定「这俩一样」。
///
/// **唯一的例外是凭据**：`?key=` / `?token=` / `?secret=` 整对丢掉（[`is_sensitive_param`]）。
/// 理由是把 Key 写进缓存键等于把密码落库；代价是「两把 Key 指向不同租户/部署」的服务
/// 会共用缓存。这是**写进文档的假设**：Key 只承担认证。真按 Key 分租户的服务，
/// 必须把租户信息放进路径或非敏感 query（`?deployment=`），否则缓存隔离不了。
///
/// query 里**不排序**：重复参数（`?model=a&model=b`）在服务端的解释依赖顺序，
/// 排序会把两个可能不同的请求算成一个。顺序原样保留。
pub fn endpoint_key(endpoint: &str) -> String {
    let raw = endpoint.trim();
    // 没写 scheme 的端点按 http 补：用户填 `127.0.0.1:5001/v1/...` 很常见。
    // 不能先直接 parse——`localhost:5001/v1` 会被当成 scheme=localhost 的怪东西。
    let candidate = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("http://{raw}")
    };

    let Ok(url) = reqwest::Url::parse(&candidate) else {
        // 解析不了（`http://` 之类）：原样当身份。这种端点发请求也会失败，
        // 身份只要稳定、不撞别人就够了。
        return raw.split('#').next().unwrap_or(raw).to_string();
    };

    // `as_str()` 已经是请求会用的形态（大小写、默认端口、空路径、`.`/`..` 都归好了）
    let full = url.as_str();
    let no_frag = full.split('#').next().unwrap_or(full);

    match no_frag.split_once('?') {
        Some((base, query)) => match normalize_query(query) {
            Some(q) => format!("{base}?{q}"),
            None => base.to_string(),
        },
        None => no_frag.to_string(),
    }
}

/// 缓存键里的服务身份。**与 `jobs::config_hash` 用的是同一套规则**，
/// 两边不一致就会重新出现「任务认成两个、缓存认成一个」的老问题。
///
/// 身份 = 命名空间 + 服务地址（含路径与路由参数）+ **模型名**。
///
/// 命名空间前缀是有意的：1.1 及以前写进 `translation_cache.provider` 的是
/// `openai:<host>`（丢路径），`ep1` 又丢模型。前缀保证旧行一条都命中不了——
/// **不把旧的不完整身份猜成某个具体来源**，宁可让它失效。
/// 旧行留着不删（清理是另一件事，见设置页的「清缓存」）。
pub fn cache_provider(endpoint: &str, model: &str) -> String {
    // 两段都可能带 `|`（模型名尤其常见），直接拼接会产生分隔符歧义：
    // endpoint="a|b" + model="c" 与 endpoint="a" + model="b|c" 会算出同一个串。
    // 转义只影响极少数异常输入，正常端点/模型的身份字符串不变。
    format!(
        "{CACHE_NS}|{}|{}",
        endpoint_key(endpoint).replace('|', "%7C"),
        model_key(model).replace('|', "%7C")
    )
}

/// 缓存身份里的模型名。空值按 `local` 计——与 `post()` 发请求时的兜底同一个规则，
/// 否则「不填模型」与「填 local」会算出两个身份，同一段译文存两份。
fn model_key(model: &str) -> &str {
    let m = model.trim();
    if m.is_empty() {
        "local"
    } else {
        m
    }
}

/// query 里哪些参数是凭据。命中就整对丢弃——**连值一起丢**，不能只删名字。
///
/// 判据是「名字本身说明它是凭据」，不是「值看起来像随机串」：
/// 后者会误伤 `?model=qwen2.5:7b` 这类合法路由参数。
fn is_sensitive_param(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    const EXACT: [&str; 12] = [
        "key",
        "api_key",
        "apikey",
        "api-key",
        "token",
        "access_token",
        "auth",
        "authorization",
        "password",
        "passwd",
        "secret",
        "sig",
    ];
    if EXACT.contains(&n.as_str()) {
        return true;
    }
    // 变体：x-api-key / client_secret / refresh_token / api_signature / db-password
    [
        "_key",
        "-key",
        "token",
        "secret",
        "password",
        "passwd",
        "_sig",
        "-sig",
        "signature",
    ]
    .iter()
    .any(|suffix| n.ends_with(suffix))
}

/// 去掉敏感参数，**保持原有顺序**。返回 `None` 表示「筛完什么都不剩」，调用方据此不加 `?`。
///
/// 不排序：`?model=a&model=b` 这种重复参数，服务端取第一个还是最后一个由实现决定，
/// 排序会把两个可能不同的请求算成同一个身份——又是一次「错命中换少命中」。
/// 顺序不同但语义相同的端点确实拿不到同一份缓存，代价是重翻一次，不产生错误结果。
fn normalize_query(query: &str) -> Option<String> {
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            let name = pair.split('=').next().unwrap_or(pair);
            !is_sensitive_param(name)
        })
        .collect();
    if kept.is_empty() {
        return None;
    }
    Some(kept.join("&"))
}

fn hash_text(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher
        .finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// 带缓存的一批翻译：命中就走库，未命中才发请求，回来的写进库。
///
/// **只给测试用。** 它把「查缓存 → 网络 → 写缓存」挤在一个调用里，调用方必然
/// 持着数据库连接，网络那 90 秒就在锁里。生产路径是
/// `commands::translate_texts` 的三段式：查缓存（持锁）→ 网络（放锁）→ 写缓存（持锁）。
/// 留在测试里，是因为它正好把三个原语按正确顺序串了一遍。
#[cfg(test)]
pub fn translate_cached(
    conn: &rusqlite::Connection,
    cfg: &TranslateConfig,
    texts: &[String],
) -> Result<TranslateOutcome> {
    let (hits, misses) = cache_lookup(conn, cfg, texts);
    if misses.is_empty() {
        return Ok(combine(hits, &misses, &[], 0));
    }

    let batch: Vec<String> = misses.iter().map(|&i| texts[i].clone()).collect();
    let res = translate(cfg, &batch)?;
    let pairs: Vec<(String, String)> = misses
        .iter()
        .enumerate()
        .map(|(slot, &idx)| {
            (
                texts[idx].clone(),
                res.texts.get(slot).cloned().unwrap_or_default(),
            )
        })
        .collect();
    let _ = cache_store(conn, cfg, &pairs);
    Ok(combine(hits, &misses, &res.texts, res.batches))
}

/// 只查缓存，**不碰网络**。返回（按原顺序的命中，未命中的下标）。
///
/// 拆出来是为了让调用方能把「查缓存」与「发请求」放在不同的锁区间里：
/// 网络最长 90 秒，而 `AppState.db` 是单连接 + `Mutex`，持锁发请求会拖住书架、
/// 进度保存、标注——那正是任务引擎花了一轮解决的问题，阅读器这条链路也得照做。
pub fn cache_lookup(
    conn: &rusqlite::Connection,
    cfg: &TranslateConfig,
    texts: &[String],
) -> (Vec<Option<String>>, Vec<usize>) {
    let provider = cache_provider(&cfg.endpoint, &cfg.model);
    let kind = cfg.kind.as_str();
    let mode = cfg.mode.as_str();
    let mut hits: Vec<Option<String>> = vec![None; texts.len()];
    let mut misses: Vec<usize> = Vec::new();

    // 语句只编译一次：原来每条都走一遍 prepare（一页几十句就是几十次解析 + 规划）。
    // 编译失败按「全部未命中」处理——缓存是加速层，读不了不代表不能翻。
    let Ok(mut stmt) = conn.prepare(
        "SELECT target FROM translation_cache
         WHERE src_hash = ?1 AND src_lang = '' AND tgt_lang = ?2
           AND provider = ?3 AND prompt_version = ?4
           AND kind = ?5 AND mode = ?6",
    ) else {
        return (hits, (0..texts.len()).collect());
    };

    for (i, text) in texts.iter().enumerate() {
        let key = hash_text(text);
        let hit: Option<String> = stmt
            .query_row(
                rusqlite::params![key, cfg.target, provider, PROMPT_VERSION, kind, mode],
                |r| r.get(0),
            )
            .ok();
        match hit {
            Some(t) if !t.is_empty() => hits[i] = Some(t),
            _ => misses.push(i),
        }
    }
    (hits, misses)
}

/// 把「缓存命中」与「这一轮新翻的」拼回与输入等长的结果。
pub fn combine(
    mut hits: Vec<Option<String>>,
    misses: &[usize],
    translated: &[String],
    batches: usize,
) -> TranslateOutcome {
    for (slot, &idx) in misses.iter().enumerate() {
        if let Some(slot_val) = hits.get_mut(idx) {
            *slot_val = Some(translated.get(slot).cloned().unwrap_or_default());
        }
    }
    TranslateOutcome {
        texts: hits.into_iter().map(|t| t.unwrap_or_default()).collect(),
        batches,
    }
}

/* ---------------- 在途合并 ---------------- */

/// 同一句正在被另一条链路翻：后来的调用等它的结果，而不是再发一次。
///
/// 真实场景：漫画连翻两页，两页里有同一句拟声词；或者用户手快点了两下「翻译本页」。
/// 每次都是一次 7B 推理，重复发出去既慢又可能给出两个不同的译文——同一句在不同页上
/// 翻成两样，比慢更糟。
///
/// 只合并「同端点 + 同模型 + 同目标语 + 同提示词版本 + 同场景 + 同风格」的同句，
/// 与缓存主键同一套口径：能被缓存复用的，才值得合并。
struct Flight {
    slot: Mutex<Slot>,
    cv: Condvar,
}

enum Slot {
    /// 有人正在翻
    Running,
    /// 拿到结果（空串也是结果：模型没给出这一行）
    Done(String),
    /// 放弃（请求失败 / 超时 / 线程崩了），等待方自己翻
    Abandoned,
}

fn flights() -> &'static Mutex<HashMap<String, Arc<Flight>>> {
    static FLIGHTS: OnceLock<Mutex<HashMap<String, Arc<Flight>>>> = OnceLock::new();
    FLIGHTS.get_or_init(|| Mutex::new(HashMap::new()))
}

enum Claim {
    /// 由我发请求
    Owner(Arc<Flight>),
    /// 别人在翻，我等他的结果
    Waiter(Arc<Flight>),
}

fn claim(key: String) -> Claim {
    // 中毒也照常继续：一条链路 panic 不该让之后所有翻译都翻不了
    let mut map = match flights().lock() {
        Ok(m) => m,
        Err(e) => e.into_inner(),
    };
    if let Some(f) = map.get(&key) {
        return Claim::Waiter(Arc::clone(f));
    }
    let f = Arc::new(Flight {
        slot: Mutex::new(Slot::Running),
        cv: Condvar::new(),
    });
    map.insert(key, Arc::clone(&f));
    Claim::Owner(f)
}

/// 等别人的结果。返回 `None` 表示「别等了，自己翻」。
fn wait_for(f: &Flight, limit: Duration) -> Option<String> {
    let mut slot = f.slot.lock().ok()?;
    let deadline = std::time::Instant::now() + limit;
    loop {
        match &*slot {
            Slot::Done(t) => return Some(t.clone()),
            Slot::Abandoned => return None,
            Slot::Running => {}
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            // 对方卡死：不再等，宁愿自己再发一次
            return None;
        }
        let (next, _) = f.cv.wait_timeout(slot, left).ok()?;
        slot = next;
    }
}

/// 归我翻的那几条。`Drop` 负责收尾——**请求失败那条路也必须是干净的**，
/// 否则等待方会一直挂到超时。
///
/// `entries` 里带的是它在 `mine` 中的槽位。发布结果必须按槽位取：
/// 等待方超时/放弃后也会被追加进 `mine`，按 entries 下标取会把
/// 另一句的译文发给等待方。
#[derive(Default)]
struct Owned {
    entries: Vec<(usize, String, Arc<Flight>)>,
}

impl Owned {
    fn publish(&self, results: &[String]) {
        for (slot, _, f) in &self.entries {
            if let Ok(mut slot_guard) = f.slot.lock() {
                *slot_guard = Slot::Done(results.get(*slot).cloned().unwrap_or_default());
            }
            f.cv.notify_all();
        }
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        let mut map = match flights().lock() {
            Ok(m) => m,
            Err(e) => e.into_inner(),
        };
        for (_, key, f) in &self.entries {
            // 已经 publish 过的保持 Done；没拿到的标成放弃，让等待方自己翻
            if let Ok(mut slot) = f.slot.lock() {
                if matches!(*slot, Slot::Running) {
                    *slot = Slot::Abandoned;
                }
            }
            // 只在还指向自己时才删：期间的后来者可能已经重新登记了同一个键
            if let Some(cur) = map.get(key) {
                if Arc::ptr_eq(cur, f) {
                    map.remove(key);
                }
            }
            f.cv.notify_all();
        }
    }
}

/// 在途登记只需要一个「同一句」的身份，不必与缓存主键逐字一致，
/// 但两边的维度必须对齐，否则会出现「缓存认为不同、在途认为相同」的错合并。
fn flight_key(cfg: &TranslateConfig, text: &str) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}",
        hash_text(text),
        cache_provider(&cfg.endpoint, &cfg.model),
        cfg.target,
        PROMPT_VERSION,
        cfg.kind.as_str(),
        cfg.mode.as_str()
    )
}

/// 等别人结果的上限。必须比单次请求超时（90 秒）宽一点：
/// 否则对方还没失败，这边已经放弃又发了一次，等于没合并。
const FLIGHT_WAIT: Duration = Duration::from_secs(120);

/// 阅读器那条链路的完整流程：**查缓存（持锁）→ 网络（放锁）→ 写缓存（持锁）**。
///
/// 放在这里而不是命令层，是因为「网络期间必须放锁」这条约束需要一条能被单测
/// 直接调用的生产路径——只写在命令里的话，测试得先造一整套 Tauri `State` 夹具，
/// 最后测的会是框架而不是规则。
///
/// 锁失败分两处处理：查缓存失败直接报错（没有缓存可读，继续翻没意义）；
/// 写缓存失败只忽略（译文已经拿到了，缓存只是加速层，不能成为单点故障）。
pub fn translate_with_db(
    db: &Mutex<rusqlite::Connection>,
    cfg: &TranslateConfig,
    texts: &[String],
) -> Result<TranslateOutcome> {
    let (mut hits, misses) = {
        let conn = db.lock().map_err(|_| AppError::Other("数据库忙".into()))?;
        cache_lookup(&conn, cfg, texts)
    };
    if misses.is_empty() {
        return Ok(TranslateOutcome {
            texts: hits.into_iter().map(|t| t.unwrap_or_default()).collect(),
            batches: 0,
        });
    }

    // 1) 同一批里重复的句子只发一次：漫画一页里同一句拟声词出现两三次很常见，
    //    重复发出去既浪费一次推理，还可能拿回两份不一样的译文。
    let mut first_of: HashMap<&str, usize> = HashMap::new();
    let mut uniq: Vec<usize> = Vec::new();
    for &i in &misses {
        let text = texts[i].as_str();
        if !first_of.contains_key(text) {
            first_of.insert(text, i);
            uniq.push(i);
        }
    }

    // 2) 已经有人在翻的直接等；剩下的归我发
    let mut owned = Owned::default();
    let mut mine: Vec<usize> = Vec::new();
    for &i in &uniq {
        let key = flight_key(cfg, &texts[i]);
        match claim(key.clone()) {
            Claim::Owner(f) => {
                // 槽位是这条文本在 `mine` 里的位置；发布结果必须按它取
                owned.entries.push((mine.len(), key, f));
                mine.push(i);
            }
            Claim::Waiter(f) => {
                if let Some(t) = wait_for(&f, FLIGHT_WAIT) {
                    if !t.is_empty() {
                        hits[i] = Some(t);
                    }
                }
                // 对方放弃或超时：这一句只能自己来
                if hits[i].is_none() {
                    mine.push(i);
                }
            }
        }
    }

    let mut batches = 0;
    if !mine.is_empty() {
        let batch: Vec<String> = mine.iter().map(|&i| texts[i].clone()).collect();
        // 失败时 `owned` 的 Drop 会把等待方唤醒（标成 Abandoned），不会挂死
        let res = translate(cfg, &batch)?;
        batches = res.batches;
        owned.publish(&res.texts);
        for (slot, &i) in mine.iter().enumerate() {
            hits[i] = Some(res.texts.get(slot).cloned().unwrap_or_default());
        }

        let pairs: Vec<(String, String)> = mine
            .iter()
            .enumerate()
            .map(|(slot, &i)| (texts[i].clone(), res.texts.get(slot).cloned().unwrap_or_default()))
            .collect();
        if let Ok(conn) = db.lock() {
            let _ = cache_store(&conn, cfg, &pairs);
        }
    }

    // 3) 重复出现的句子跟着第一次出现的结果走
    for &i in &misses {
        if hits[i].is_none() {
            if let Some(&first) = first_of.get(texts[i].as_str()) {
                if first != i {
                    hits[i] = hits[first].clone();
                }
            }
        }
    }

    Ok(TranslateOutcome {
        texts: hits.into_iter().map(|t| t.unwrap_or_default()).collect(),
        batches,
    })
}

/// 同 [`translate_with_db`]，但允许调用方显式绕过缓存。
///
/// 目前只有一个使用者：设置页的「测试连接」。它要回答的是「服务现在通不通」，
/// 不是「这句话以前翻过什么」——命中缓存会让服务已经停了也显示连接正常。
/// 绕过缓存的路径**不写缓存**：测试句不该成为用户正文译文的一部分。
pub fn translate_with_db_mode(
    db: &Mutex<rusqlite::Connection>,
    cfg: &TranslateConfig,
    texts: &[String],
    use_cache: bool,
) -> Result<TranslateOutcome> {
    if use_cache {
        translate_with_db(db, cfg, texts)
    } else {
        translate(cfg, texts)
    }
}

/// 尽力写缓存，返回写进去的条数。
///
/// **调用方应当在事务外调它**（设计 6.4）：缓存是加速层，它失败不该让任务卡住；
/// 反过来「缓存写成功但批次没提交」也可以接受——下一轮任务会再写一次。
/// 所以这里对每一行的失败都只忽略，不往上冒错。
///
/// 整批包一个事务：20 条 INSERT 各自提交就是 20 次 fsync，在机械盘上能差出几十毫秒。
/// 用 `unchecked_transaction` 是因为签名是 `&Connection`（任务引擎共享借用），
/// 而「不在事务里调」本来就是这个函数的前提。
pub fn cache_store(
    conn: &rusqlite::Connection,
    cfg: &TranslateConfig,
    pairs: &[(String, String)],
) -> usize {
    match conn.unchecked_transaction() {
        Ok(tx) => {
            let n = store_rows(&tx, cfg, pairs);
            if tx.commit().is_err() {
                // 提交失败等于没写；不报错（缓存不该成为单点故障）
                return 0;
            }
            n
        }
        Err(_) => store_rows(conn, cfg, pairs),
    }
}

fn store_rows(
    conn: &rusqlite::Connection,
    cfg: &TranslateConfig,
    pairs: &[(String, String)],
) -> usize {
    let provider = cache_provider(&cfg.endpoint, &cfg.model);
    let kind = cfg.kind.as_str();
    let mode = cfg.mode.as_str();
    let mut written = 0;
    for (src, dst) in pairs {
        if dst.trim().is_empty() {
            continue;
        }
        let ok = conn.execute(
            "INSERT INTO translation_cache
               (src_hash, src_lang, tgt_lang, provider, prompt_version,
                kind, mode, target, created_at)
             VALUES (?1, '', ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT DO UPDATE SET target = excluded.target, created_at = excluded.created_at",
            rusqlite::params![
                hash_text(src),
                cfg.target,
                provider,
                PROMPT_VERSION,
                kind,
                mode,
                dst,
                now_secs()
            ],
        );
        if ok.is_ok() {
            written += 1;
        }
    }
    written
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn translate(cfg: &TranslateConfig, texts: &[String]) -> Result<TranslateOutcome> {
    translate_strict(cfg, texts).map_err(|f| AppError::Other(f.message))
}

/// 与 [`translate`] 同一条链路，但**保留失败分类**给任务引擎用。
///
/// 分成两个入口而不是给 `AppError` 加分类字段：`AppError` 是整个应用共用的错误类型，
/// 为一个模块加一个只有它认识的变体，会让所有 `match` 的地方多一条不该处理的臂。
pub fn translate_strict(
    cfg: &TranslateConfig,
    texts: &[String],
) -> std::result::Result<TranslateOutcome, TranslateFailure> {
    if texts.is_empty() {
        return Ok(TranslateOutcome {
            texts: Vec::new(),
            batches: 0,
        });
    }
    if cfg.endpoint.trim().is_empty() {
        return Err(TranslateFailure::new(
            FailureClass::Fatal,
            "没有配置翻译服务：请在设置里填本地推理服务的地址",
        ));
    }

    let mut out = Vec::with_capacity(texts.len());
    let mut batches = 0;

    for (start, end) in chunk_ranges(texts) {
        let chunk = &texts[start..end];
        batches += 1;
        let prompt = build_prompt(chunk, &cfg.target, cfg.kind, cfg.mode);
        let raw = post_classified(cfg, &prompt)?;
        let mut lines = parse_lines(&raw, chunk.len());
        // 数量对不上时按「缺的留空」，前端会退回原文——宁可不译，不要错位
        lines.resize(chunk.len(), String::new());
        out.extend(lines);
    }

    Ok(TranslateOutcome {
        texts: out,
        batches,
    })
}

/// 提示词：**两段约束 + 一条格式铁律**。
///
/// 铁律那部分三条不能动：只输出 JSON 数组、与输入等长、不要解释。
/// 7B 模型最容易犯的错是擅自合并短句或补一句「以下是翻译」，JSON 数组能同时挡住这两种。
///
/// 场景（`kind`）管形体，风格（`mode`）管语气。这两段分开写是有原因的：
/// 同一段文字「直译」和「文学」的差别应该在措辞，不该顺带把段落压成气泡。
fn build_prompt(texts: &[String], target: &str, kind: Kind, mode: Mode) -> String {
    let body = texts
        .iter()
        .map(|t| json!(t).to_string())
        .collect::<Vec<_>>()
        .join(",\n");

    let scene = match kind {
        Kind::Bubble => "这些是漫画气泡里的短句，译文要口语、简短，一条就是一句，不要换行。",
        Kind::Prose => {
            "这些是书里的正文段落，译文要保持段落完整：不要合并相邻条目，\
             不要把长句拆成多条，段落内部不要额外换行。"
        }
        Kind::Plain => {
            "这些是文档里的文字（说明、脚注、表格项），以准确为先，\
             保留原有的编号、列表符号与数字。"
        }
    };

    let style = match mode {
        Mode::Literal => {
            "风格：直译。以词句对应为准，宁可生硬也不改写；\
             人名、地名、专有名词保留原文或在括号里夹注。"
                .to_string()
        }
        Mode::Fluent => format!(
            "风格：通顺。以{target}的表达习惯为准，可以调整语序与断句；\
             同一人物的称谓前后一致。"
        ),
        Mode::Literary => {
            "风格：文学。保留原文的节奏、语气与修辞，不同人物的口吻要能分辨；\
             不要为了顺口丢掉细节。"
                .to_string()
        }
    };

    format!(
        "把下面 JSON 数组里的每一条翻译成{target}，保持条数、顺序完全一致。\n\
         只输出一个 JSON 字符串数组，不要任何解释、不要代码块标记。\n\
         {scene}\n\
         {style}\n\n\
         [{body}]"
    )
}

/// HTTP 状态码 → （分类，给用户的一句话）。
///
/// 408 单列 `Retryable`：它和「连不上」是同一类事（对面没在等我们了），
/// 但提示要不一样，否则用户会照着 401 的指引去翻 Key。
fn classify_status(status: u16) -> (FailureClass, &'static str) {
    match status {
        429 => (
            FailureClass::RateLimited,
            "请求太频繁被限流，稍等一下再试。",
        ),
        401 | 403 => (
            FailureClass::Fatal,
            "API Key 不正确，或这个服务需要 Key 而设置里留空。",
        ),
        404 => (
            FailureClass::Fatal,
            "路径或模型名不对。地址要写到 /v1/chat/completions，Ollama 的模型名必须是真实名字。",
        ),
        408 => (
            FailureClass::Retryable,
            "服务端等请求超时了，可以再试一次。",
        ),
        500..=599 => (
            FailureClass::Retryable,
            "服务端出错了，看看推理服务的窗口里有没有报错。",
        ),
        // 其余 4xx（400 参数不对、413 太长、422 语义错）：同一个请求重发还是同一个结果
        _ => (FailureClass::Fatal, "地址或参数可能填错了。"),
    }
}

/// 发一次请求并**分类失败**。任务引擎靠这里的分类决定退避还是直接 `failed`，
/// 阅读器那条链路则把分类折成一句人话（`translate` → `AppError`）。
/// 进程级复用的 HTTP Client。
///
/// 原来每个 chunk 新建一个 `blocking::Client`：本地 HTTP 只是多一次建连，
/// 云端 HTTPS 则是每批一次 TLS 握手。Client 内部自带连接池，复用之后
/// 同一服务的连续批次可以走同一条连接。
fn http_client() -> std::result::Result<&'static reqwest::blocking::Client, TranslateFailure> {
    static CLIENT: OnceLock<std::result::Result<reqwest::blocking::Client, String>> =
        OnceLock::new();
    match CLIENT.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(90))
            .build()
            .map_err(|e| e.to_string())
    }) {
        Ok(client) => Ok(client),
        Err(e) => Err(TranslateFailure::new(
            FailureClass::Fatal,
            format!("HTTP 初始化失败：{e}"),
        )),
    }
}

fn post_classified(
    cfg: &TranslateConfig,
    prompt: &str,
) -> std::result::Result<String, TranslateFailure> {
    let body = json!({
        "model": if cfg.model.trim().is_empty() { "local" } else { cfg.model.trim() },
        "messages": [{ "role": "user", "content": prompt }],
        "temperature": 0.2,
        "stream": false,
    });

    let client = http_client()?;

    // 不开 reqwest 的 `json` 特性（会多拉一套编解码），自己序列化 + 自声明 Content-Type
    let mut req = client
        .post(cfg.endpoint.trim())
        .header("Content-Type", "application/json; charset=utf-8")
        .body(serde_json::to_vec(&body).map_err(|e| {
            TranslateFailure::new(FailureClass::Fatal, format!("请求体序列化失败：{e}"))
        })?);
    if !cfg.api_key.trim().is_empty() {
        req = req.bearer_auth(cfg.api_key.trim());
    }

    /*
     * 报错要能指导下一步。
     *
     * 用户里有相当一部分不知道「端点」是什么，`error sending request` 对他们等于没说。
     * 这里按「最可能的原因 + 该去改什么」来分类，宁可啰嗦一句也不要让人卡在黑盒里。
     *
     * 分类那一侧只看「发生了什么」：连不上、超时、5xx 都是过一会儿可能就好的，
     * 401/404 是配置错了——它们的重试策略完全不同，混在一起会让用户对着一个
     * 填错的地址等三次退避。
     */
    let resp = req.send().map_err(|e| {
        if e.is_timeout() {
            TranslateFailure::new(
                FailureClass::Retryable,
                format!(
                    "翻译服务 90 秒没有响应（{}）。模型可能在加载大文件，或者服务卡住了。",
                    cfg.endpoint
                ),
            )
        } else if e.is_connect() {
            TranslateFailure::new(
                FailureClass::Retryable,
                format!(
                    "{} 上没有服务在运行。\n\
                     本机使用：先在电脑上启动 koboldcpp / Ollama / LM Studio。\n\
                     手机上使用：不要填 127.0.0.1（那是手机自己），改填电脑的局域网地址。",
                    cfg.endpoint
                ),
            )
        } else {
            TranslateFailure::new(FailureClass::Retryable, format!("请求翻译服务失败：{e}"))
        }
    })?;

    let status = resp.status().as_u16();
    if !resp.status().is_success() {
        // 404 基本都是「地址填了根路径 / 模型名不对」，401 是 Key 的问题
        let (class, hint) = classify_status(status);
        let mut failure = TranslateFailure::new(class, format!("翻译服务返回 {status}。{hint}"));
        if class == FailureClass::RateLimited {
            failure.retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());
        }
        return Err(failure);
    }

    let body = resp.text().map_err(|e| {
        // 响应头已经回来了、正文读到一半断了：连接层的问题，重试有意义
        TranslateFailure::new(FailureClass::Retryable, format!("读取响应失败：{e}"))
    })?;
    let v: Value = serde_json::from_str(&body).map_err(|e| {
        TranslateFailure::new(FailureClass::Fatal, format!("翻译服务返回的不是 JSON：{e}"))
    })?;

    // OpenAI 兼容：choices[0].message.content；少数实现把 content 拆成数组
    let content = v
        .pointer("/choices/0/message/content")
        .map(|c| match c {
            Value::String(s) => s.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join(""),
            _ => String::new(),
        })
        .filter(|s| !s.trim().is_empty())
        // 兜底：有的服务只回 completion
        .or_else(|| {
            v.get("completion")
                .and_then(|c| c.as_str())
                .map(|s| s.to_string())
        })
        .ok_or_else(|| {
            // 返回结构不对：换多少次都是同一个结构，重试没有意义
            TranslateFailure::new(FailureClass::Fatal, "翻译服务的返回里没有文本")
        })?;

    Ok(content)
}

/// 从模型输出里抠出数组。先按 JSON 解析，失败再退回「按行切」。
///
/// 两道兜底不是为了宽容，是因为 7B 模型经常在 JSON 外面裹一层 ```json。
///
/// **JSON 解析成功就一定按解析结果返回**，哪怕条数不足：少一条时调用方会补空，
/// 而继续走按行切会把 `["你好"]` 切成 `["[\"你好\"]"]` 这种语法碎片——
/// 那比缺一条更难查，用户会在正文里直接看到 JSON。
fn parse_lines(raw: &str, want: usize) -> Vec<String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();

    if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(stripped) {
        let mut out = items
            .into_iter()
            .map(|v| match v {
                Value::String(s) => s,
                // 模型偶尔把一项包成对象：宁可留空让前端退回原文，
                // 也不要把 `{"text":"…"}` 原样塞进正文
                _ => String::new(),
            })
            .collect::<Vec<_>>();
        out.truncate(want);
        return out;
    }

    // 退化路径：一行一条，去掉「1. 」这类序号
    raw.lines()
        .map(|l| {
            let l = l.trim();
            let l = l.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == '、');
            l.trim().trim_matches('"').to_string()
        })
        .filter(|l| !l.is_empty())
        .take(want)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Instant;

    /// 测试里的缓存身份：与生产同一条函数，少写一个参数
    fn provider(cfg: &TranslateConfig) -> String {
        cache_provider(&cfg.endpoint, &cfg.model)
    }

    #[test]
    fn parses_plain_json_array() {
        let got = parse_lines(r#"["你好","再见"]"#, 2);
        assert_eq!(got, vec!["你好", "再见"]);
    }

    #[test]
    fn parses_json_in_code_fence() {
        let got = parse_lines("```json\n[\"a\",\"b\"]\n```", 2);
        assert_eq!(got, vec!["a", "b"]);
    }

    #[test]
    fn falls_back_to_lines_with_numbering() {
        let got = parse_lines("1. 你好\n2. 再见", 2);
        assert_eq!(got, vec!["你好", "再见"]);
    }

    #[test]
    fn truncates_extra_items() {
        let got = parse_lines(r#"["a","b","c"]"#, 2);
        assert_eq!(got, vec!["a", "b"]);
    }

    /// 少一条时由调用方补空，不能把合法 JSON 再按行切一遍——
    /// 那会把 `["你好"]` 变成 `["[\"你好\"]"]` 这种语法碎片。
    #[test]
    fn short_json_array_is_not_reparsed_as_lines() {
        assert_eq!(parse_lines(r#"["你好"]"#, 2), vec!["你好"]);
    }

    #[test]
    fn non_string_items_become_empty() {
        assert_eq!(parse_lines(r#"[{"text":"你好"}]"#, 1), vec![""]);
    }

    #[test]
    fn chunks_by_item_cap() {
        let texts = vec!["a".to_string(); 45];
        assert_eq!(chunk_ranges(&texts), vec![(0, 20), (20, 40), (40, 45)]);
    }

    #[test]
    fn chunks_by_char_budget_without_splitting_items() {
        let texts = vec!["字".repeat(1200); 5];
        // 两条 2400 字放得下，第三条会超 3000
        assert_eq!(chunk_ranges(&texts), vec![(0, 2), (2, 4), (4, 5)]);
    }

    #[test]
    fn oversized_single_item_goes_alone() {
        let texts = vec!["长".repeat(10_000), "短".into()];
        assert_eq!(chunk_ranges(&texts), vec![(0, 1), (1, 2)]);
    }

    fn cfg(endpoint: &str) -> TranslateConfig {
        TranslateConfig {
            endpoint: endpoint.into(),
            model: "m".into(),
            target: "简体中文".into(),
            api_key: String::new(),
            kind: Kind::Bubble,
            mode: Mode::Fluent,
        }
    }

    /// `endpoint_key` 的核心职责：**路径参与身份**。
    /// 同一个 host:port 下挂两个服务（网关按路径分流）不是假想形态，
    /// 把它们的任务合成一个、缓存合到一处，是两件都会出错的事。
    #[test]
    fn endpoint_key_keeps_path() {
        assert_eq!(
            endpoint_key("http://127.0.0.1:5001/v1/chat/completions"),
            "http://127.0.0.1:5001/v1/chat/completions"
        );
        // 尾斜杠**保留为差异**：服务端可能把它路由到别处或直接 404，
        // 我们不能替它判断「这俩一样」——这是上一版写错的地方
        assert_ne!(
            endpoint_key("http://127.0.0.1:5001/v1/chat/completions/"),
            endpoint_key("http://127.0.0.1:5001/v1/chat/completions")
        );
        // 但 fragment 与凭据参数不影响身份
        assert_eq!(
            endpoint_key("http://127.0.0.1:5001/v1/chat/completions?key=sk-secret#x"),
            endpoint_key("http://127.0.0.1:5001/v1/chat/completions")
        );
        // scheme 与 host 大小写不敏感
        assert_eq!(
            endpoint_key("HTTP://LocalHost:5001/v1"),
            endpoint_key("http://localhost:5001/v1")
        );
        // 路径大小写敏感：两个不同接口不能并成一个
        assert_ne!(
            endpoint_key("http://h:1/V1/chat"),
            endpoint_key("http://h:1/v1/chat")
        );
        // 同 host 不同路径 = 两个服务
        assert_ne!(
            endpoint_key("http://localhost:5000/service-a/v1/chat/completions"),
            endpoint_key("http://localhost:5000/service-b/v1/chat/completions")
        );
        // 无路径与根路径归一
        assert_eq!(
            endpoint_key("http://127.0.0.1:5001"),
            "http://127.0.0.1:5001/"
        );
        assert_eq!(
            endpoint_key("http://127.0.0.1:5001/"),
            "http://127.0.0.1:5001/"
        );
        // 漏写 scheme 按 http 计（用户填 127.0.0.1:5001/v1 很常见）
        assert_eq!(
            endpoint_key("127.0.0.1:5001/v1"),
            endpoint_key("http://127.0.0.1:5001/v1")
        );
    }

    /// query 不能一刀切。`api-version` / `model` 这类是**路由**：
    /// 丢掉它们，两个不同的入口会被算成一个，缓存又开始串。
    #[test]
    fn endpoint_key_keeps_routing_query_params() {
        assert_eq!(
            endpoint_key("https://x.openai.azure.com/openai/deployments/d1/chat/completions?api-version=2024-10-21"),
            "https://x.openai.azure.com/openai/deployments/d1/chat/completions?api-version=2024-10-21"
        );
        assert_ne!(
            endpoint_key("http://gw:4000/v1/chat/completions?model=a"),
            endpoint_key("http://gw:4000/v1/chat/completions?model=b")
        );
        // 重复参数（如 `?model=a&model=b`）的语义由服务端决定，所以顺序不同**不合并**：
        // 宁可少复用一次缓存，也不能把两个可能不同的请求算成一个
        assert_ne!(
            endpoint_key("http://gw:4000/v1?model=a&group=x"),
            endpoint_key("http://gw:4000/v1?group=x&model=a")
        );
    }

    /// 身份必须与**实际发出的请求**等价：同一个解析器（`reqwest::Url`）算出来的字符串，
    /// 才谈得上「身份相同 ⇔ 请求相同」。这条测试直接和 `Url::as_str()` 对照，
    /// 防止以后有人给 `endpoint_key` 加一条「看着合理、实际改了请求语义」的归一化。
    #[test]
    fn endpoint_key_mirrors_request_url() {
        for raw in [
            "http://127.0.0.1:5001/v1/chat/completions",
            "HTTP://LocalHost:5001/v1/chat/completions",
            "http://127.0.0.1:80/v1",
            "http://127.0.0.1:5001",
            "http://127.0.0.1:5001/",
            "http://127.0.0.1:5001/v1/a/../b",
            "http://127.0.0.1:5001/v1/%7Euser",
        ] {
            let sent = reqwest::Url::parse(raw).unwrap();
            assert_eq!(
                endpoint_key(raw),
                sent.as_str(),
                "{raw} 的身份必须等于实际请求的 URL"
            );
        }

        // 默认端口与大小写：请求确实相同，身份也必须相同
        assert_eq!(
            endpoint_key("http://host:80/v1"),
            endpoint_key("http://HOST/v1")
        );
        // `.` / `..` 会被解析掉，请求因此相同
        assert_eq!(
            endpoint_key("http://host/v1/a/../b"),
            endpoint_key("http://host/v1/b")
        );
        // `%7E` 不会被解码成 `~`：两串在线上确实是不同的请求目标，
        // 服务端多数会解码成同一个资源，但那是服务端的判断，不由我们替他合并
        assert_ne!(
            endpoint_key("http://host/v1/%7Euser"),
            endpoint_key("http://host/v1/~user")
        );
    }

    /// 凭据类参数**整对**丢掉：留在缓存键里就是把 Key 写进数据库。
    #[test]
    fn endpoint_key_drops_credential_params() {
        let plain = endpoint_key("http://gw:4000/v1/chat");
        for q in [
            "key=sk-123",
            "api_key=sk-123",
            "api-key=sk-123",
            "access_token=abc",
            "token=abc",
            "client_secret=abc",
            "x-api-key=abc",
            "sig=deadbeef",
            "api_signature=deadbeef",
            "password=hunter2",
        ] {
            let with = endpoint_key(&format!("http://gw:4000/v1/chat?{q}"));
            assert_eq!(with, plain, "凭据参数 {q} 不该进入身份");
            assert!(!with.contains("sk-123") && !with.contains("hunter2"));
        }
        // 只剩凭据参数时，不能留下一个空 '?'
        assert!(!endpoint_key("http://gw:4000/v1?key=x").ends_with('?'));
    }

    /// 缓存身份必须与端点走同一套规则，并带命名空间前缀。
    /// 前缀让 1.1 以前那批 `openai:<host>` 的行一条都命中不了——
    /// **宁可失效，也不把旧的不完整身份猜成某个具体路径**。
    #[test]
    fn cache_provider_separates_paths_and_versions_the_namespace() {
        let a = cache_provider(
            "http://localhost:5000/service-a/v1/chat/completions",
            "local",
        );
        let b = cache_provider(
            "http://localhost:5000/service-b/v1/chat/completions",
            "local",
        );
        assert_ne!(a, b);
        assert!(
            a.starts_with("ep2|http://"),
            "身份要能被 SQL 一眼看出是哪套规则算的"
        );
        // 旧格式永远不相等（这是「不做迁移」的依据）
        assert_ne!(a, format!("openai:{}", "localhost:5000"));
    }

    /// 同一端点换模型 = 另一份译文。不算模型的话，用户切到 deepseek 之后
    /// 会静默读到 qwen 的输出——错误不会报，只会「感觉翻得不对」。
    #[test]
    fn cache_provider_separates_models() {
        let ep = "http://127.0.0.1:11434/v1/chat/completions";
        assert_ne!(
            cache_provider(ep, "qwen2.5:7b"),
            cache_provider(ep, "deepseek-r1:7b")
        );
        // 不填模型与填 local 是同一件事（与发请求时的兜底一致）
        assert_eq!(cache_provider(ep, ""), cache_provider(ep, "local"));
        assert_eq!(cache_provider(ep, "  "), cache_provider(ep, "local"));
    }

    #[test]
    fn a_translation_saved_under_one_model_is_not_reused_by_another() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&conn).unwrap();

        let mut qwen = cfg("http://127.0.0.1:1/v1/chat/completions");
        qwen.model = "qwen2.5:7b".into();
        let mut deepseek = qwen.clone();
        deepseek.model = "deepseek-r1:7b".into();

        conn.execute(
            "INSERT INTO translation_cache
               (src_hash, src_lang, tgt_lang, provider, prompt_version,
                kind, mode, target, created_at)
             VALUES (?1, '', ?2, ?3, ?4, 'bubble', 'fluent', 'qwen 的译文', 0)",
            rusqlite::params![
                hash_text("你好"),
                qwen.target,
                provider(&qwen),
                PROMPT_VERSION
            ],
        )
        .unwrap();

        // 同模型：命中（不发请求）
        assert_eq!(
            translate_cached(&conn, &qwen, &["你好".into()])
                .unwrap()
                .texts,
            vec!["qwen 的译文"]
        );
        // 换模型：必须当未命中 → 去连死端口 → 报错，绝不能返回上一版模型的输出
        assert!(
            translate_cached(&conn, &deepseek, &["你好".into()]).is_err(),
            "换模型后命中了旧模型的译文"
        );
    }

    /// 最小 OpenAI 兼容服务：只回一条 content 为 JSON 数组文本的响应。
    fn fake_service(body: &'static str, delay: Duration) -> (String, std::sync::Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&hits);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                counter.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                let payload = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(payload.as_bytes());
            }
        });
        (format!("http://127.0.0.1:{port}/v1/chat/completions"), hits)
    }

    #[test]
    fn read_and_write_use_the_same_identity() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&conn).unwrap();
        let c = cfg("http://127.0.0.1:1/v1/chat/completions");

        let written = cache_store(&conn, &c, &[("原文".into(), "译文".into())]);
        assert_eq!(written, 1);
        let (hits, misses) = cache_lookup(&conn, &c, &["原文".into()]);
        assert_eq!(hits[0].as_deref(), Some("译文"));
        assert!(misses.is_empty());

        // 同一身份才命中：模型不同就落到 misses
        let mut other = c.clone();
        other.model = "another-model".into();
        let (_, misses) = cache_lookup(&conn, &other, &["原文".into()]);
        assert_eq!(misses, vec![0]);
    }

    #[test]
    fn separator_inside_the_model_cannot_collide_with_a_path_separator() {
        assert_ne!(
            cache_provider("http://h/v1", "a|b"),
            cache_provider("http://h/v1|a", "b")
        );
    }

    #[test]
    fn short_model_array_is_padded_not_json_fragments() {
        let (url, _) = fake_service(
            r#"{"choices":[{"message":{"content":"[\"你好\"]"}}]}"#,
            Duration::ZERO,
        );
        let out = translate(&cfg(&url), &["a".into(), "b".into()]).unwrap();
        assert_eq!(
            out.texts,
            vec!["你好", ""],
            "模型少给一条时应留空，不能把 JSON 原文当译文"
        );
    }

    #[test]
    fn cache_write_failure_does_not_lose_the_translation() {
        let (url, _) = fake_service(
            r#"{"choices":[{"message":{"content":"[\"你好\"]"}}]}"#,
            Duration::ZERO,
        );
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&conn).unwrap();
        // 缓存表不存在：cache_store 必然失败，但这不该影响已经拿到的译文
        conn.execute_batch("DROP TABLE translation_cache").unwrap();

        let db = Mutex::new(conn);
        let out = translate_with_db(&db, &cfg(&url), &["hello".into()]).unwrap();
        assert_eq!(out.texts, vec!["你好"]);
        assert_eq!(out.batches, 1);
    }

    #[test]
    fn network_request_does_not_hold_the_database_mutex() {
        let (url, hits) = fake_service(
            r#"{"choices":[{"message":{"content":"[\"你好\"]"}}]}"#,
            Duration::from_millis(300),
        );
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&conn).unwrap();
        let db = std::sync::Arc::new(Mutex::new(conn));

        let worker_db = std::sync::Arc::clone(&db);
        let cfg = cfg(&url);
        let thread = std::thread::spawn(move || {
            translate_with_db(&worker_db, &cfg, &["hello".into()]).unwrap()
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while hits.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1, "请求没发出去");

        // 请求还在飞：另一条线程必须能立刻拿到同一把 Mutex
        let start = Instant::now();
        let _guard = db.lock().unwrap();
        let waited = start.elapsed();
        drop(_guard);
        assert!(
            waited < Duration::from_millis(100),
            "网络期间数据库锁没放开，等了 {waited:?}"
        );

        assert_eq!(thread.join().unwrap().texts, vec!["你好"]);
    }

    /// 同一句已经在路上时，后来的调用只等结果，不再发第二次请求。
    ///
    /// 场景：漫画连翻两页、或者手快点了两下「翻译本页」。每次都是一次 7B 推理，
    /// 重复发出去不只是慢——两份不同的译文各自写进缓存，读者会在两页上看到
    /// 同一句被翻成两样。
    #[test]
    fn identical_text_in_flight_is_merged() {
        let (url, hits) = fake_service(
            r#"{"choices":[{"message":{"content":"[\"你好\"]"}}]}"#,
            Duration::from_millis(400),
        );
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&conn).unwrap();
        let db = std::sync::Arc::new(Mutex::new(conn));

        let first_db = std::sync::Arc::clone(&db);
        let first_cfg = cfg(&url);
        let first = std::thread::spawn(move || {
            translate_with_db(&first_db, &first_cfg, &["hello".into()]).unwrap()
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while hits.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1, "第一条请求没发出去");

        // 同一句同时进来：等第一条的结果，而不是再发一次
        let second = translate_with_db(&db, &cfg(&url), &["hello".into()]).unwrap();
        assert_eq!(second.texts, vec!["你好"]);
        assert_eq!(first.join().unwrap().texts, vec!["你好"]);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "同一句并发未命中发了两次请求"
        );
    }

    /// 同一批里重复的句子只发一次：漫画一页里同一声拟声词出现两三次很常见，
    /// 重复发出去等于白烧一次推理。
    #[test]
    fn duplicate_lines_in_one_batch_are_sent_once() {
        let (url, hits) = fake_service(
            r#"{"choices":[{"message":{"content":"[\"咚\"]"}}]}"#,
            Duration::ZERO,
        );
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&conn).unwrap();
        let db = Mutex::new(conn);

        let out =
            translate_with_db(&db, &cfg(&url), &["ドン".into(), "ドン".into()]).unwrap();
        assert_eq!(out.texts, vec!["咚", "咚"], "重复项要跟着第一次的结果走");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "同一批里发了两次");
    }

    /// 发布结果必须按 `mine` 的槽位，而不是 entries 的插入顺序：
    /// 等待方超时/放弃后会被追加进 `mine`，两者可能错位。
    #[test]
    fn owned_publishes_by_mine_slot_not_entry_order() {
        let first = Arc::new(Flight {
            slot: Mutex::new(Slot::Running),
            cv: std::sync::Condvar::new(),
        });
        let second = Arc::new(Flight {
            slot: Mutex::new(Slot::Running),
            cv: std::sync::Condvar::new(),
        });
        let mut owned = Owned::default();
        // 故意让 entries 的顺序与槽位相反
        owned.entries.push((1, "k1".into(), Arc::clone(&first)));
        owned.entries.push((0, "k0".into(), Arc::clone(&second)));

        owned.publish(&["第一".into(), "第二".into()]);

        match &*first.slot.lock().unwrap() {
            Slot::Done(t) => assert_eq!(t, "第二"),
            _ => panic!("第一个 flight 没拿到结果"),
        }
        match &*second.slot.lock().unwrap() {
            Slot::Done(t) => assert_eq!(t, "第一"),
            _ => panic!("第二个 flight 没拿到结果"),
        }
    }

    /// 整批写缓存应当在一个事务里完成，且写得进去、读得回来。
    ///
    /// 原来逐条 INSERT 各自提交，20 条就是 20 次 fsync；机械盘上这一项能差出几十毫秒。
    #[test]
    fn cache_store_writes_a_whole_batch() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&conn).unwrap();
        let c = cfg("http://127.0.0.1:1/v1/chat/completions");

        let pairs: Vec<(String, String)> = (0..30)
            .map(|i| (format!("原文{i}"), format!("译文{i}")))
            .collect();
        assert_eq!(cache_store(&conn, &c, &pairs), 30, "整批都该写进去");

        let texts: Vec<String> = (0..30).map(|i| format!("原文{i}")).collect();
        let (hits, misses) = cache_lookup(&conn, &c, &texts);
        assert!(misses.is_empty(), "写进去的应当全部命中");
        assert_eq!(hits.iter().filter(|h| h.is_some()).count(), 30);
        assert_eq!(hits[7].as_deref(), Some("译文7"));
    }

    #[test]
    fn cache_hit_skips_network() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&conn).unwrap();
        let c = cfg("http://127.0.0.1:5001/v1/chat/completions");

        // 先手动塞一条，再用一个必然连不上的端点取——取得到就证明没发请求
        let key = hash_text("你好");
        conn.execute(
            "INSERT INTO translation_cache
               (src_hash, src_lang, tgt_lang, provider, prompt_version, target, created_at)
             VALUES (?1, '', ?2, ?3, ?4, 'hello', 0)",
            rusqlite::params![key, c.target, provider(&c), PROMPT_VERSION],
        )
        .unwrap();

        let dead = cfg("http://127.0.0.1:1/v1/chat/completions");
        // 来源不同 → 不该命中，会去连 1 端口并失败
        assert!(translate_cached(&conn, &dead, &["你好".into()]).is_err());

        // 同来源 → 命中缓存
        let got = translate_cached(&conn, &c, &["你好".into()]).unwrap();
        assert_eq!(got.texts, vec!["hello"]);
    }

    /// 「测试连接」必须能绕过缓存：缓存里有 `hello` 不代表服务现在活着。
    #[test]
    fn uncached_translation_never_reads_the_cache() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&conn).unwrap();
        let c = cfg("http://127.0.0.1:1/v1/chat/completions");
        conn.execute(
            "INSERT INTO translation_cache
               (src_hash, src_lang, tgt_lang, provider, prompt_version, target, created_at)
             VALUES (?1, '', ?2, ?3, ?4, '缓存里的译文', 0)",
            rusqlite::params![hash_text("你好"), c.target, provider(&c), PROMPT_VERSION],
        )
        .unwrap();
        let db = Mutex::new(conn);

        // 同身份、走缓存：命中
        assert_eq!(
            translate_with_db_mode(&db, &c, &["你好".into()], true)
                .unwrap()
                .texts,
            vec!["缓存里的译文"]
        );
        // 绕过缓存：必须真的去连死端点并失败
        assert!(
            translate_with_db_mode(&db, &c, &["你好".into()], false).is_err(),
            "绕过缓存的路径仍然命中了缓存"
        );
    }

    /// **这轮修正的核心**：同 host:port、不同路径的两个服务不能共用缓存。
    ///
    /// 用 1 端口（必然没人监听）做「死端点」：A 的译文预置进库，
    /// 用 B 去取必须走到网络并失败——如果它命中了 A 的译文，说明路径没进身份，
    /// 用户会在 B 上看到 A 的输出而毫不知情。
    #[test]
    fn cache_never_crosses_endpoint_paths() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&conn).unwrap();

        let a = cfg("http://127.0.0.1:1/service-a/v1/chat/completions");
        let b = cfg("http://127.0.0.1:1/service-b/v1/chat/completions");

        conn.execute(
            "INSERT INTO translation_cache
               (src_hash, src_lang, tgt_lang, provider, prompt_version, target, created_at)
             VALUES (?1, '', ?2, ?3, ?4, 'A 的译文', 0)",
            rusqlite::params![hash_text("你好"), a.target, provider(&a), PROMPT_VERSION],
        )
        .unwrap();

        // A 命中（不发请求）
        assert_eq!(
            translate_cached(&conn, &a, &["你好".into()]).unwrap().texts,
            vec!["A 的译文"]
        );
        // B 不命中 → 去连 1 端口 → 报错。**绝不能返回 A 的译文**
        assert!(
            translate_cached(&conn, &b, &["你好".into()]).is_err(),
            "不同路径的服务共用了缓存，用户会看到另一个服务的译文"
        );
    }

    /// 1.1 及以前写进 `translation_cache.provider` 的是 `openai:<host>`（丢路径）。
    /// 新身份带 `ep2|` 前缀，旧行一条都命中不了——**不猜它是哪个路径、哪个模型的**。
    /// 旧行保留不删（清缓存是用户主动的动作，不该被升级顺手做掉）。
    #[test]
    fn legacy_host_only_cache_rows_are_never_reused() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&conn).unwrap();
        let c = cfg("http://127.0.0.1:1/v1/chat/completions");

        conn.execute(
            "INSERT INTO translation_cache
               (src_hash, src_lang, tgt_lang, provider, prompt_version, target, created_at)
             VALUES (?1, '', ?2, 'openai:127.0.0.1:1', ?3, '旧译文', 0)",
            rusqlite::params![hash_text("你好"), c.target, PROMPT_VERSION],
        )
        .unwrap();

        assert!(
            translate_cached(&conn, &c, &["你好".into()]).is_err(),
            "旧的不完整身份不能命中"
        );
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM translation_cache WHERE provider = 'openai:127.0.0.1:1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 1, "旧行留着，清理是用户的动作");
    }

    /// Key 只影响请求头，不影响「这是哪个服务的哪段译文」。
    /// 反过来（把 Key 拼进缓存身份）等于把密码写进库，而且每次换 Key 都白翻一遍。
    #[test]
    fn api_key_is_not_part_of_cache_identity() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&conn).unwrap();

        let mut a = cfg("http://127.0.0.1:1/v1/chat/completions");
        a.api_key = "sk-first".into();
        let mut b = cfg("http://127.0.0.1:1/v1/chat/completions");
        b.api_key = "sk-second".into();

        assert_eq!(provider(&a), provider(&b));

        conn.execute(
            "INSERT INTO translation_cache
               (src_hash, src_lang, tgt_lang, provider, prompt_version, target, created_at)
             VALUES (?1, '', ?2, ?3, ?4, '译文', 0)",
            rusqlite::params![hash_text("你好"), a.target, provider(&a), PROMPT_VERSION],
        )
        .unwrap();

        // 换了 Key 仍然命中同一段译文（且库里没有出现 Key 的任何片段）
        assert_eq!(
            translate_cached(&conn, &b, &["你好".into()]).unwrap().texts,
            vec!["译文"]
        );
        let leaked: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM translation_cache WHERE provider LIKE '%sk-%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leaked, 0);
    }

    #[test]
    fn prompt_version_participates_in_key() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&conn).unwrap();
        let c = cfg("http://127.0.0.1:5001/v1/chat/completions");
        conn.execute(
            "INSERT INTO translation_cache
               (src_hash, src_lang, tgt_lang, provider, prompt_version, target, created_at)
             VALUES (?1, '', ?2, ?3, 0, 'old', 0)",
            rusqlite::params![hash_text("你好"), c.target, provider(&c)],
        )
        .unwrap();

        // 版本 0 的旧条目不该被当前版本用上
        let dead = cfg("http://127.0.0.1:1/v1/chat/completions");
        assert!(translate_cached(&conn, &dead, &["你好".into()]).is_err());
    }

    #[test]
    fn rejects_empty_endpoint() {
        let cfg = TranslateConfig {
            endpoint: "  ".into(),
            model: String::new(),
            target: "简体中文".into(),
            api_key: String::new(),
            kind: Kind::Prose,
            mode: Mode::Fluent,
        };
        assert!(translate(&cfg, &["hi".into()]).is_err());
    }

    /// 场景与风格必须真的写进提示词——这是 P0 的全部意义。
    /// 曾经只有一份「漫画气泡」模板，接小说时整段叙述会被压成对话体。
    #[test]
    fn prompt_carries_scene_and_style() {
        let texts = vec!["これは本です。".to_string()];

        let bubble = build_prompt(&texts, "简体中文", Kind::Bubble, Mode::Fluent);
        assert!(bubble.contains("漫画气泡"));
        assert!(!bubble.contains("正文段落"));

        let prose = build_prompt(&texts, "简体中文", Kind::Prose, Mode::Literary);
        assert!(prose.contains("正文段落"));
        assert!(!prose.contains("漫画气泡"));
        assert!(prose.contains("文学"));

        // 格式铁律三段都必须还在
        for p in [&bubble, &prose] {
            assert!(p.contains("JSON 字符串数组"));
            assert!(p.contains("保持条数、顺序完全一致"));
        }

        // 「通顺」跟随目标语言：英文目标不能仍要求「中文的表达习惯」
        let english = build_prompt(&texts, "English", Kind::Prose, Mode::Fluent);
        assert!(english.contains("English"));
        assert!(!english.contains("中文的表达习惯"));
    }

    /// 风格不同 = 缓存不共享。否则先按「直译」翻一遍，再切「文学」会直接命中旧结果。
    #[test]
    fn scene_and_mode_participate_in_cache_key() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&conn).unwrap();
        let c = cfg("http://127.0.0.1:5001/v1/chat/completions");

        conn.execute(
            "INSERT INTO translation_cache
               (src_hash, src_lang, tgt_lang, provider, prompt_version,
                kind, mode, target, created_at)
             VALUES (?1, '', ?2, ?3, ?4, 'bubble', 'fluent', '旧译文', 0)",
            rusqlite::params![hash_text("你好"), c.target, provider(&c), PROMPT_VERSION],
        )
        .unwrap();

        // 同端点、同文本，但场景换成正文 → 必须当未命中，去连一个死端口
        let mut prose = cfg("http://127.0.0.1:1/v1/chat/completions");
        prose.kind = Kind::Prose;
        assert!(translate_cached(&conn, &prose, &["你好".into()]).is_err());

        // 只改风格也一样
        let mut literary = cfg("http://127.0.0.1:1/v1/chat/completions");
        literary.mode = Mode::Literary;
        assert!(translate_cached(&conn, &literary, &["你好".into()]).is_err());
    }

    /// 全命中时不该发出任何请求，`batches` 也该是 0（旧实现写死 1，诊断时会误判）。
    #[test]
    fn batches_counts_only_real_requests() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&conn).unwrap();
        let c = cfg("http://127.0.0.1:5001/v1/chat/completions");
        conn.execute(
            "INSERT INTO translation_cache
               (src_hash, src_lang, tgt_lang, provider, prompt_version,
                kind, mode, target, created_at)
             VALUES (?1, '', ?2, ?3, ?4, 'bubble', 'fluent', '你好', 0)",
            rusqlite::params![hash_text("你好"), c.target, provider(&c), PROMPT_VERSION],
        )
        .unwrap();

        let got = translate_cached(&conn, &c, &["你好".into()]).unwrap();
        assert_eq!(got.batches, 0);
    }
}
