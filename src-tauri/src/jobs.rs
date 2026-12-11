//! 翻译任务的数据层。
//!
//! P1.2.1 落了建表语句（在 `db::SCHEMA` 里）与**配置身份**（[`config_hash`]）。
//! P1.2.2 加**状态机**：六态、四种用户动作的合法起点、批次不变式。
//! P1.2.3 加生命周期锁与任务 API。P1.2.4 加启动恢复与控制块；
//! 执行循环本身在 [`crate::jobs_worker`]——数据层不碰网络。
//!
//! 为什么配置身份要单独算：任务表的唯一索引里有 `config_hash`，
//! 目的是「同一本书、同一范围、同一份配置，同时只能有一个活跃任务」。
//! 这里算错的两个方向都有代价——算宽了，用户换目标语言会被无理由挡住；
//! 算窄了，同一章被翻两遍、结果两份。

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{AppError, Result};
use crate::translate::{endpoint_key, Kind, Mode, TranslateConfig, PROMPT_VERSION};

/// 哈希算法版本。**进入哈希的字段集合变了就换它**（`v1` → `v2`）。
///
/// 不换的后果：新算法算出的哈希与旧任务偶然相同时，两个语义不同的任务会被
/// 唯一索引认成同一个，`create` 直接返回旧任务——用户以为在翻英文，拿到的却是日文译文。
const HASH_VERSION: &str = "v1";

/// 目标语言的默认值。与设置页的初始值一致（`prefs.ts` 的 `translateTarget`）。
const DEFAULT_TARGET: &str = "简体中文";

/// 模型名为空时的占位。与 `translate::post()` 里的兜底一致：
/// 本地服务多半忽略 model 字段，但协议要求带上，空字符串会被某些网关直接 400。
const DEFAULT_MODEL: &str = "local";

/// 一份翻译配置的身份。**同样的活儿算出同样的值。**
///
/// 进入哈希的只有五样（外加算法版本与提示词版本），白名单写死在这里，
/// 不遍历 `config_json`——遍历会把「后来加的、跟译文语义无关的字段」也算进去，
/// 那种字段每加一个，旧任务就会被判成另一份配置。
///
/// **`api_key` 不参与**：它是凭据，换一把 Key 不该产生新任务；
/// 而且它连 `config_json` 都不存（见 `secrets` 模块）。
pub fn config_hash(cfg: &TranslateConfig) -> String {
    // 定长拼接而不是序列化 JSON 后哈希：键序、空格、转义、null 与缺字段的差别，
    // 每一个都是「同一份配置算出两个哈希」的来源。拼接只有一种写法。
    let raw = format!(
        "{HASH_VERSION}|{}|{}|{}|{}|{}|{PROMPT_VERSION}",
        normalize_target(&cfg.target),
        endpoint_key(&cfg.endpoint),
        normalize_model(&cfg.model),
        cfg.kind.as_str(),
        cfg.mode.as_str(),
    );

    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    hasher
        .finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn normalize_target(target: &str) -> String {
    let t = target.trim();
    if t.is_empty() {
        DEFAULT_TARGET.to_string()
    } else {
        t.to_string()
    }
}

fn normalize_model(model: &str) -> String {
    let m = model.trim();
    if m.is_empty() {
        DEFAULT_MODEL.to_string()
    } else {
        m.to_string()
    }
}

/* ---------------- 状态机 ---------------- */

/// 任务状态。字符串值就是库里 `status` 列的值，**不要改名**——
/// 改一次就要写数据迁移，而这张表的价值在于「几年后还能读懂」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    /// 已创建，等 worker 拾起
    Queued,
    /// worker 正在处理某一批
    Running,
    /// 用户主动暂停；重启后仍是 paused，不偷偷开跑
    Paused,
    /// 全部批次完成
    Completed,
    /// 停下且不可自动继续（致命错误 / 重试耗尽）
    Failed,
    /// 用户取消
    Cancelled,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::Running => "running",
            JobStatus::Paused => "paused",
            JobStatus::Completed => "completed",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
        }
    }

    /// 库里的字符串转枚举。**未知值必须是错误**，不能悄悄当成 `queued`：
    /// 那会让一个状态损坏的任务被重新跑一遍，用户看到的是「翻译又从头开始了」。
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "queued" => Ok(JobStatus::Queued),
            "running" => Ok(JobStatus::Running),
            "paused" => Ok(JobStatus::Paused),
            "completed" => Ok(JobStatus::Completed),
            "failed" => Ok(JobStatus::Failed),
            "cancelled" => Ok(JobStatus::Cancelled),
            other => Err(AppError::Other(format!("任务状态无法识别：{other}"))),
        }
    }

    /// **活跃** = 参与 `idx_jobs_active` 那个部分唯一索引的三个状态。
    ///
    /// 与 `db.rs` 里的 `WHERE status IN ('queued','running','paused')` **必须一致**：
    /// 这里漏一个，同一配置就会多出第二个活跃任务；多一个，用户的第二个目标语言会被挡。
    /// `active_statuses_match_unique_index` 那条测试直接读 `sqlite_master` 对账。
    ///
    /// 运行时不调它：worker 与命令层的筛选都写在 SQL 里（`status IN (...)`），
    /// 在这里再判一次等于第二份真相。留作测试的参照物。
    #[allow(dead_code)]
    pub fn is_active(self) -> bool {
        matches!(
            self,
            JobStatus::Queued | JobStatus::Running | JobStatus::Paused
        )
    }

    /// 终态：worker 不会再自己动它。注意 `failed` 仍是终态——但它有一个用户出口（重试）。
    ///
    /// 同 [`JobStatus::is_active`]：运行时判定在 SQL 与 worker 的条件 UPDATE 里，
    /// 这里留给测试与将来可能的状态矩阵。
    #[allow(dead_code)]
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
        )
    }

    /// 给用户看的中文名。写进「当前是「已暂停」，不能重试」这类错误里。
    pub fn label(self) -> &'static str {
        match self {
            JobStatus::Queued => "排队中",
            JobStatus::Running => "进行中",
            JobStatus::Paused => "已暂停",
            JobStatus::Completed => "已完成",
            JobStatus::Failed => "已失败",
            JobStatus::Cancelled => "已取消",
        }
    }
}

/// 用户能对任务做的四件事。**没有「重新开始」**：那是新建任务，不是状态转换。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobAction {
    Pause,
    Resume,
    Cancel,
    Retry,
}

impl JobAction {
    /// 允许的起始状态。三个终态各有唯一出口，这条表就是它的实现：
    ///
    /// - `paused` 只能 `Resume`（不能 `Retry`——它没有被哪个批次卡住）
    /// - `failed` 只能 `Retry`（不能 `Resume`——否则界面显示恢复，worker 一批都选不中）
    /// - `cancelled` 什么都不能做，要重来就新建任务
    pub fn allowed_from(self) -> &'static [JobStatus] {
        match self {
            JobAction::Pause => &[JobStatus::Running],
            JobAction::Resume => &[JobStatus::Paused],
            // 排队中也能取消：用户刚点完就后悔，不该逼他等 worker 跑起来再取消
            JobAction::Cancel => &[JobStatus::Queued, JobStatus::Running, JobStatus::Paused],
            JobAction::Retry => &[JobStatus::Failed],
        }
    }

    pub fn target(self) -> JobStatus {
        match self {
            JobAction::Pause => JobStatus::Paused,
            JobAction::Resume | JobAction::Retry => JobStatus::Queued,
            JobAction::Cancel => JobStatus::Cancelled,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            JobAction::Pause => "暂停",
            JobAction::Resume => "继续",
            JobAction::Cancel => "取消",
            JobAction::Retry => "重试",
        }
    }

    pub fn can_apply(self, from: JobStatus) -> bool {
        self.allowed_from().contains(&from)
    }
}

/// 施加一个用户动作，返回新状态。非法转换返回 `Err` 且**一行都不改**。
///
/// **只改任务行**：批次的重置不在这里。`retry` 要把 `failed` 批次改回 `pending`、
/// `attempts` 归零、`error_class` 清空（设计 5.4），那几笔和这里的 UPDATE 必须在
/// **同一个事务**里，由命令层（P1.2.3）负责。放在这里会变成一个「改了状态却没重置批次」
/// 的半截操作——正是设计里反复拦的那种。
///
/// 两步不是多余的：
///
/// 1. 读当前状态，先判断合不合法——这样错误信息是「当前是已暂停，不能暂停」，
///    而不是「更新了 0 行」；
/// 2. 条件 `UPDATE ... WHERE status = <读到的那个>`——这中间若被别处改过（worker 收尾、
///    另一个窗口点了取消），影响 0 行，返回「状态刚变过」而不是把旧判断写回去。
///
/// 不做「先 SELECT 再无条件 UPDATE」：那正是竞态的形状，测起来也测不出来。
pub fn apply_action(conn: &Connection, job_id: &str, action: JobAction) -> Result<JobStatus> {
    let current = read_status(conn, job_id)?;
    if !action.can_apply(current) {
        return Err(AppError::Other(format!(
            "任务当前是「{}」，不能{}",
            current.label(),
            action.label()
        )));
    }

    let to = action.target();
    let changed = conn.execute(
        "UPDATE translation_jobs SET status = ?1, updated_at = ?2
          WHERE id = ?3 AND status = ?4",
        params![to.as_str(), now_secs(), job_id, current.as_str()],
    )?;
    if changed == 0 {
        // 读与写之间状态被别人改了（worker 收尾、另一处点击）。不重试、不覆盖。
        return Err(AppError::Other(
            "任务状态刚刚变了，请刷新后再试".to_string(),
        ));
    }
    Ok(to)
}

pub fn read_status(conn: &Connection, job_id: &str) -> Result<JobStatus> {
    let raw: String = conn
        .query_row(
            "SELECT status FROM translation_jobs WHERE id = ?1",
            params![job_id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| AppError::Other("任务不存在".to_string()))?;
    JobStatus::parse(&raw)
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/* ---------------- 批次不变式 ---------------- */

/// 创建任务时的一批原文。`seq` 不在这里——它等于数组下标，
/// 让调用方自己编序号，早晚会编出重号或空号。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewBatch {
    /// 'href:...' 或 'txt:12000-18400'，导出时定位用
    #[serde(default)]
    pub chapter_ref: Option<String>,
    /// 该批在本章内的起始块序号
    #[serde(default)]
    pub block_index: Option<i64>,
    /// 整批原文，JSON 字符串数组（与请求体同形）
    pub source_text: String,
}

/// 创建前的校验。`total_batches` 就是 `batches.len()`，所以「空任务」在这里被拒。
///
/// 校验放在建任务之前，而不是让 worker 跑到一半发现第 7 批是空的：
/// 那时用户已经等了十几分钟，错误还只能显示成「有一批失败了」。
///
/// **一批最好一次请求**（≤ [`CHUNK`] 行）。调用方还应按字符预算
/// （[`crate::translate::CHUNK_CHARS`]）切批；超预算的老批次会在请求层再拆，
/// 失败时按整批重试。`attempts` 记在批次上，一批里塞 60 行会变成三次请求
/// 共用一份重试计数：失败时说不清是哪一段、退避也按三次算。
/// 这条不做成「自动拆分」，是因为自动拆分会改变 `total_batches`，
/// 而 `total_batches` 是建任务时就算定的——让调用方切好再传，比分完再合并更清楚。
pub fn validate_new_batches(batches: &[NewBatch]) -> Result<()> {
    if batches.is_empty() {
        return Err(AppError::Other("这个范围里没有可翻译的文本".to_string()));
    }
    for (i, batch) in batches.iter().enumerate() {
        let items = parse_text_array(&batch.source_text)
            .map_err(|e| AppError::Other(format!("第 {} 批的原文有问题：{e}", i + 1)))?;
        if items.is_empty() {
            return Err(AppError::Other(format!("第 {} 批是空的", i + 1)));
        }
        if items.len() > crate::translate::CHUNK {
            return Err(AppError::Other(format!(
                "第 {} 批有 {} 行，超过单次请求上限 {}。请按每批 {} 行切开。",
                i + 1,
                items.len(),
                crate::translate::CHUNK,
                crate::translate::CHUNK
            )));
        }
    }
    Ok(())
}

/// 一批译文写回前的校验：与原文**等长**，且每项都是字符串。
///
/// 模型最常见的两种坏输出——少一条、多一条——都在这里拦住。少一条会让后面所有行的
/// 对应关系错位（第 3 段的译文贴到第 4 段上），比整批失败难查得多。
///
/// 调用方是 worker：写回前用它挡一次「条数对不上」。
pub fn validate_translated(source_text: &str, translated_text: &str) -> Result<usize> {
    let src = parse_text_array(source_text)
        .map_err(|e| AppError::Other(format!("原文不是 JSON 字符串数组：{e}")))?;
    let dst = parse_text_array(translated_text)
        .map_err(|e| AppError::Other(format!("译文不是 JSON 字符串数组：{e}")))?;
    if src.len() != dst.len() {
        return Err(AppError::Other(format!(
            "译文条数与原文不一致（{} 对 {}），这一批不采用",
            src.len(),
            dst.len()
        )));
    }
    Ok(src.len())
}

fn parse_text_array(raw: &str) -> Result<Vec<String>> {
    let v: Vec<serde_json::Value> = serde_json::from_str(raw)?;
    v.into_iter()
        .map(|item| match item {
            serde_json::Value::String(s) => Ok(s),
            other => Err(AppError::Other(format!("数组里混进了非字符串：{other}"))),
        })
        .collect()
}

/* ---------------- 任务模型 ---------------- */

/// 任务类型。与 `scope_key` 一起进唯一索引，所以字符串也是身份的一部分。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskType {
    Novel,
    Epub,
    Doc,
    Pdf,
    Manga,
}

impl TaskType {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskType::Novel => "novel",
            TaskType::Epub => "epub",
            TaskType::Doc => "doc",
            TaskType::Pdf => "pdf",
            TaskType::Manga => "manga",
        }
    }
}

/// 翻译范围。`key()` 的结果进库，也是唯一索引的一列——
/// **改格式等于换身份**，旧任务不会再被当成同一个，所以别随手改。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Scope {
    /// 整本
    All,
    /// 章节区间（1 基，闭区间）
    Chapters { start: i64, end: i64 },
    /// EPUB 里的单个文档
    Href { href: String },
    /// 漫画页区间（0 基）
    Pages { start: i64, end: i64 },
}

impl Scope {
    pub fn key(&self) -> String {
        match self {
            Scope::All => "all".to_string(),
            Scope::Chapters { start, end } => format!("ch:{start}-{end}"),
            Scope::Href { href } => format!("href:{href}"),
            Scope::Pages { start, end } => format!("pg:{start}-{end}"),
        }
    }
}

/// 创建任务的入参。
///
/// `batches` 是**已经切好**的批次：切分规则（按章、按块、每批多少条）属于每种格式自己，
/// 放到这里就变成「一个函数猜五种格式」，改一处影响全部。PDF 的文字层抽取仍在前端，
/// 抽完同样切成批次传进来（设计里叫 `blocks`，这里合并成 `batches` 一层，少一次搬运）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateInput {
    pub book_id: String,
    pub task_type: TaskType,
    pub scope: Scope,
    pub config: TranslateConfig,
    pub batches: Vec<NewBatch>,
}

/// 任务概览。**计数由查询派生**，不是存字段——计数器会在「写库失败但内存里加过一」
/// 这类路径上漂移，而漂移过的进度条是最难查的 bug。
#[derive(Debug, Clone, Serialize)]
pub struct JobSummary {
    pub id: String,
    pub book_id: String,
    pub task_type: String,
    pub status: JobStatus,
    pub scope_key: String,
    pub total: i64,
    pub completed: i64,
    pub failed: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub last_error: Option<String>,
    pub error_class: Option<String>,
}

/// 批次元信息。**不含原文与译文**：一章 1500 条一次传 1.8 MB，
/// 列表页只需要进度，正文走单独的命令按批取。
#[derive(Debug, Clone, Serialize)]
pub struct BatchMeta {
    pub seq: i64,
    pub status: String,
    pub chapter_ref: Option<String>,
    pub block_index: Option<i64>,
    pub attempts: i64,
    pub manual_retries: i64,
    pub error_class: Option<String>,
    pub last_error: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobDetail {
    pub job: JobSummary,
    pub batches: Vec<BatchMeta>,
}

/// `create` 的结果。三个字段合起来才能说清三种情况：
///
/// - 新建：`created = true`
/// - 命中同配置的既有任务：`created = false, cancelling = false`（幂等，不是错误）
/// - 上一轮正在收尾，墓碑还占着位置：`created = false, cancelling = true`
#[derive(Debug, Clone, Serialize)]
pub struct CreateOutcome {
    pub job: JobSummary,
    pub created: bool,
    pub cancelling: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteOutcome {
    pub deleted: bool,
    pub cancelling: bool,
}

/// 同时执行的任务数上限。worker 线程池按它开满，实际并发由设置决定（默认 1）。
///
/// 单个任务内部仍然串行：一个任务跑完一批再跑下一批，并发发生在任务之间。
pub const MAX_CONCURRENCY: usize = 4;

/// worker 健康状态。见设计 5.5：事件是即时通知、不留历史，
/// 所以还要一个能随时查的内存态，免得前端错过事件后永远以为「还在跑」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerState {
    Idle,
    Running,
    Halted,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkerStatus {
    pub state: WorkerState,
    pub job_id: Option<String>,
    pub reason: Option<String>,
    pub message: Option<String>,
}

impl WorkerStatus {
    pub fn idle() -> Self {
        WorkerStatus {
            state: WorkerState::Idle,
            job_id: None,
            reason: None,
            message: None,
        }
    }
}

impl Default for WorkerStatus {
    fn default() -> Self {
        WorkerStatus::idle()
    }
}

/* ---------------- 生命周期锁（含租约表） ---------------- */

/// 「谁正在用这个任务」+「此刻有人正在做生命周期操作」，一把锁同时管两件事。
///
/// 只锁内存，一条记录都没有落到库里：进程一死租约就该消失，落地反而要处理「过期租约」。
/// 数据库里留下的 `running` 由启动恢复兜住（设计 6.3）。
pub struct JobLifecycle {
    inner: std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
}

impl JobLifecycle {
    pub fn new() -> Self {
        JobLifecycle {
            inner: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// 取锁。**锁序恒为 `lifecycle → db`**：拿着它再去锁数据库可以，反过来不行。
    ///
    /// 所有下面的 `pub fn xxx(conn, leases, ...)` 都要求调用方已经拿到这把锁并把表传进来，
    /// 这样「忘记加锁」在类型上就写不出来——比在文档里写一句「记得加锁」可靠。
    pub fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, std::time::Instant>> {
        // 中毒说明有线程在持锁时 panic 了。租约表本身不会被写坏（只有 insert/remove），
        // 所以直接取回内部值继续用，比让整个翻译功能罢工好。
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 便捷查询：有没有 worker 在用它。命令层不走这条（它们已经拿着锁了）。
    pub fn holds(&self, job_id: &str) -> bool {
        self.lock().contains_key(job_id)
    }
}

impl Default for JobLifecycle {
    fn default() -> Self {
        JobLifecycle::new()
    }
}

/// 租约凭证，`Drop` 时自动把 id 从表里去掉。
///
/// 为什么靠 RAII：任务退出有六条路径（正常结束、暂停、取消、自删、写库失败停机、
/// 任何 `return Err` 早退），靠「记得在每条路径上释放」迟早漏一条，漏掉的表现是
/// 「这个任务永远显示正在收尾、删不掉」。
///
/// **它只负责移除**。登记必须发生在抢任务的那个临界区里（`UPDATE ... WHERE status='queued'`
/// 与 `insert` 之间不能松锁），所以构造它之前，调用方应当已经把 id 放进表里了。
///
/// 生产者是 worker 的 `HoldGuard`；测试也用。
pub struct LeaseGuard {
    owner: std::sync::Arc<JobLifecycle>,
    id: String,
}

impl LeaseGuard {
    /// 前提：`id` 已经在表里（通常是与抢占同一个临界区里插入的）。
    pub fn hold(owner: std::sync::Arc<JobLifecycle>, id: &str) -> Self {
        LeaseGuard {
            owner,
            id: id.to_string(),
        }
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        self.owner.lock().remove(&self.id);
    }
}

/// 翻译任务的运行时状态：生命周期锁 + worker 健康。
///
/// P1.2.4 之前 worker 还不存在，`health` 一直是 `idle`——但查询命令已经能回答
/// 「现在有没有在跑」，前端不用等 worker 落地才接线。
pub struct JobRuntime {
    pub lifecycle: std::sync::Arc<JobLifecycle>,
    health: std::sync::Mutex<WorkerStatus>,
    /// 每个活跃任务一份控制块（暂停 / 取消）。跟着租约一起登记与销毁。
    controls: std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<JobControl>>>,
    /// worker 的「有事做了」信号。用代数而不是 `bool`：worker 在 wait 之前
    /// 就收到通知时，代数已经变了，它醒来后不会把「已经发生过的事」再等一遍。
    signal: std::sync::Mutex<u64>,
    wake: std::sync::Condvar,
    /// 同时执行的任务数上限。默认 1：本机 7B 并发两路只会互相抢显存。
    max_concurrency: std::sync::atomic::AtomicUsize,
    /// 数据库级故障后置位：所有 worker 线程停止取新任务。
    halted: std::sync::atomic::AtomicBool,
}

/// 暂停与取消是两件事，所以是两个旗子，不是一个「停」。
///
/// 旗子只用来**提前打断等待**（退避的 6 秒、队列空时的轮询）。真正的状态判断
/// 永远读库——旗子丢了（比如 worker 还没登记、命令已经落了库）也不会漏，
/// 因为批次边界那次条件 `UPDATE ... WHERE status='running'` 会落空。
pub struct JobControl {
    pause: std::sync::atomic::AtomicBool,
    cancel: std::sync::atomic::AtomicBool,
}

impl JobControl {
    pub fn new() -> Self {
        JobControl {
            pause: std::sync::atomic::AtomicBool::new(false),
            cancel: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn request_pause(&self) {
        self.pause.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn request_cancel(&self) {
        self.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn pause_requested(&self) -> bool {
        self.pause.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn cancel_requested(&self) -> bool {
        self.cancel.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 清掉两个旗子。**「继续」必须调它**。
    ///
    /// 场景：用户在批次还在飞的时候点暂停（旗子置上，worker 正在等网络），
    /// 十秒内又点继续。命令层把库改回 `queued`，但 worker 手里那个 `Arc<JobControl>`
    /// 还是同一份——旗子不清，它一进循环就把刚恢复的任务又停了，
    /// 用户看到的是「点了继续，一秒后又变回已暂停」。
    pub fn clear(&self) {
        self.pause.store(false, std::sync::atomic::Ordering::SeqCst);
        self.cancel
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Default for JobControl {
    fn default() -> Self {
        JobControl::new()
    }
}

impl JobRuntime {
    pub fn new() -> Self {
        JobRuntime {
            lifecycle: std::sync::Arc::new(JobLifecycle::new()),
            health: std::sync::Mutex::new(WorkerStatus::idle()),
            controls: std::sync::Mutex::new(std::collections::HashMap::new()),
            signal: std::sync::Mutex::new(0),
            wake: std::sync::Condvar::new(),
            max_concurrency: std::sync::atomic::AtomicUsize::new(1),
            halted: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn status(&self) -> WorkerStatus {
        self.health
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn set_status(&self, status: WorkerStatus) {
        match self.health.lock() {
            Ok(mut s) => *s = status,
            Err(e) => *e.into_inner() = status,
        }
    }

    /// 当前允许同时跑几个任务。永远落在 1..=MAX_CONCURRENCY。
    pub fn max_concurrency(&self) -> usize {
        self.max_concurrency
            .load(std::sync::atomic::Ordering::Relaxed)
            .clamp(1, MAX_CONCURRENCY)
    }

    /// 改并发上限并叫醒休眠的 worker。调低不会中断在跑的任务，
    /// 只是不再抢新的，等租约降到上限以下。
    pub fn set_max_concurrency(&self, n: usize) {
        self.max_concurrency.store(
            n.clamp(1, MAX_CONCURRENCY),
            std::sync::atomic::Ordering::Relaxed,
        );
        self.notify();
    }

    /// 当前持租约（正在跑）的任务数。
    pub fn active_jobs(&self) -> usize {
        self.lifecycle.lock().len()
    }

    pub fn is_halted(&self) -> bool {
        self.halted.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 数据库级故障：所有 worker 一起停，不再取新任务。
    pub fn mark_halted(&self) {
        self.halted
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // 叫醒睡着的线程，让它们看到 halted 后退出
        self.notify();
    }

    /// 一个 worker 收工后刷新健康态：还有别的任务在跑时保持 running。
    /// 多 worker 下，一个任务结束不能把面板写成「翻译停了」。
    pub fn refresh_idle(&self) {
        // 已经停机就保持 halted：别的 worker 收尾不能把状态覆盖回 idle
        if self.is_halted() {
            return;
        }
        let leases = self.lifecycle.lock();
        if leases.is_empty() {
            self.set_status(WorkerStatus::idle());
            return;
        }
        self.set_status(WorkerStatus {
            state: WorkerState::Running,
            job_id: leases.keys().next().cloned(),
            reason: None,
            message: None,
        });
    }

    /// 登记控制块。**必须与「抢到任务」在同一个生命周期临界区里**，
    /// 否则用户在这两步之间点暂停，旗子会落进一个还不存在的控制块。
    pub fn install_control(&self, id: &str, control: std::sync::Arc<JobControl>) {
        match self.controls.lock() {
            Ok(mut m) => {
                m.insert(id.to_string(), control);
            }
            Err(e) => {
                e.into_inner().insert(id.to_string(), control);
            }
        }
    }

    pub fn control_of(&self, id: &str) -> Option<std::sync::Arc<JobControl>> {
        match self.controls.lock() {
            Ok(m) => m.get(id).cloned(),
            Err(e) => e.into_inner().get(id).cloned(),
        }
    }

    pub fn drop_control(&self, id: &str) {
        match self.controls.lock() {
            Ok(mut m) => {
                m.remove(id);
            }
            Err(e) => {
                e.into_inner().remove(id);
            }
        }
    }

    /// 清掉所有控制块。备份恢复后旧任务的暂停/取消旗子必须一起消失，
    /// 否则恢复进来的是新库里的任务，旗子却还挂着旧会话的状态。
    pub fn clear_controls(&self) {
        match self.controls.lock() {
            Ok(mut m) => m.clear(),
            Err(e) => e.into_inner().clear(),
        }
    }

    /// 叫醒 worker（新建任务、点继续、点重试之后）。
    pub fn notify(&self) {
        match self.signal.lock() {
            Ok(mut g) => {
                *g = g.wrapping_add(1);
            }
            Err(e) => {
                let mut g = e.into_inner();
                *g = g.wrapping_add(1);
            }
        }
        self.wake.notify_all();
    }

    /// 当前的信号代数。**取它必须在「检查有没有活」之前**，见 [`JobRuntime::wait_since`]。
    pub fn generation(&self) -> u64 {
        match self.signal.lock() {
            Ok(g) => *g,
            Err(e) => *e.into_inner(),
        }
    }

    /// 等到「代数变了」或超时。
    ///
    /// 为什么不是「先等、醒了再说」：`notify` 只需要信号量，不看有没有人在等。
    /// 如果 worker 先查库（没活）→ 用户这时新建任务并 notify → worker 才开始等，
    /// 这一次通知就丢了，新任务要等满 30 秒轮询才被发现。
    /// 所以调用方在**查库之前**取 `generation()`，这里先比一次：已经变了就立刻返回。
    pub fn wait_since(&self, before: u64, dur: std::time::Duration) -> bool {
        let generation = match self.signal.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if *generation != before {
            return true;
        }
        let (generation, _) = match self.wake.wait_timeout(generation, dur) {
            Ok(pair) => pair,
            Err(e) => e.into_inner(),
        };
        *generation != before
    }

    /// 最多等 `dur`。返回 `true` 表示被叫醒过（可能是新任务，也可能是空通知）。
    pub fn wait_for(&self, dur: std::time::Duration) -> bool {
        self.wait_since(self.generation(), dur)
    }
}

impl Default for JobRuntime {
    fn default() -> Self {
        JobRuntime::new()
    }
}

/* ---------------- 存取 ---------------- */

type Leases = std::collections::HashMap<String, std::time::Instant>;

/// `create`：建任务 + 建批次，或命中既有任务。
///
/// 三条规则都在这个函数里：
///
/// 1. **幂等**：同书 + 同类型 + 同范围 + 同 `config_hash` 已有活跃任务 → 返回它，不报错。
///    用户连点两次「翻译本章」，期望是「看到那一章在跑」，不是「已经存在」的红字。
/// 2. **墓碑三分支**：有墓碑且**持租约** → 返回 `cancelling`，不删不建（worker 还在用它）；
///    有墓碑但没租约 → 删掉再建；没墓碑 → 直接建。
/// 3. **批次同事务**：任务行与所有批次要么全进、要么全不进。半截任务的表现是
///    「进度条 0/0、worker 也永远跑不完」。
pub fn create(conn: &Connection, leases: &Leases, input: CreateInput) -> Result<CreateOutcome> {
    validate_new_batches(&input.batches)?;
    ensure_book(conn, &input.book_id)?;

    let config_hash = config_hash(&input.config);
    let scope_key = input.scope.key();
    let task_type = input.task_type.as_str();

    if let Some((id, deleted_at)) =
        find_job(conn, &input.book_id, task_type, &scope_key, &config_hash)?
    {
        if deleted_at.is_none() {
            return Ok(CreateOutcome {
                job: summary(conn, &id)?,
                created: false,
                cancelling: false,
            });
        }
        if leases.contains_key(&id) {
            // worker 还在网络请求里，行不能动。前端据此提示「上一轮正在收尾」。
            return Ok(CreateOutcome {
                job: summary(conn, &id)?,
                created: false,
                cancelling: true,
            });
        }
        conn.execute("DELETE FROM translation_jobs WHERE id = ?1", params![id])?;
    }

    let id = crate::util::new_id();
    let now = now_secs();
    let total = input.batches.len() as i64;
    let snapshot = serde_json::to_string(&ConfigSnapshot::from(&input.config))?;

    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO translation_jobs
           (id, book_id, task_type, status, scope_key, config_hash, config_json,
            prompt_version, total_batches, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
        params![
            id,
            input.book_id,
            task_type,
            scope_key,
            config_hash,
            snapshot,
            PROMPT_VERSION,
            total,
            now
        ],
    )?;
    for (seq, batch) in input.batches.iter().enumerate() {
        tx.execute(
            "INSERT INTO translation_job_batches
               (job_id, seq, status, chapter_ref, block_index, source_hash, source_text, updated_at)
             VALUES (?1, ?2, 'pending', ?3, ?4, ?5, ?6, ?7)",
            params![
                id,
                seq as i64,
                batch.chapter_ref,
                batch.block_index,
                sha16(&batch.source_text),
                batch.source_text,
                now
            ],
        )?;
    }
    tx.commit()?;

    Ok(CreateOutcome {
        job: summary(conn, &id)?,
        created: true,
        cancelling: false,
    })
}

/// 一个批次的原文与译文。**单独一条命令取**，不塞进 `JobDetail`：
/// 一章 15 批的文本合起来是几百 KB 到 1.8 MB，跟着列表/进度一起传会让
/// 每次进度事件都变成一次大传输。
#[derive(Debug, Clone, Serialize)]
pub struct BatchText {
    pub seq: i64,
    pub status: String,
    pub chapter_ref: Option<String>,
    pub block_index: Option<i64>,
    pub error_class: Option<String>,
    pub last_error: Option<String>,
    /// 与译文逐条对齐；未完成的批次译文为空数组
    pub source: Vec<String>,
    pub translated: Vec<String>,
}

/// 某一章当前应显示的译文：任务 id + 该章的批次。
///
/// 正文内嵌按章取，而不是整本书只认一个任务：每章是独立任务，
/// 翻第 2 章时不能让第 1 章的译文整体消失。
#[derive(Debug, Clone, Serialize)]
pub struct ChapterTranslation {
    pub job_id: String,
    pub batches: Vec<BatchText>,
}

/// 某任务（可选限定某章）的批次文本。
fn batches_between(
    conn: &Connection,
    job_id: &str,
    chapter_ref: Option<&str>,
    since_seq: Option<i64>,
) -> Result<Vec<BatchText>> {
    let mut stmt = conn.prepare(
        "SELECT seq, status, chapter_ref, block_index, error_class, last_error,
                source_text, translated_text
           FROM translation_job_batches
          WHERE job_id = ?1
            AND (?2 IS NULL OR chapter_ref = ?2)
            AND seq > ?3
          ORDER BY seq",
    )?;
    let rows = stmt.query_map(
        params![job_id, chapter_ref, since_seq.unwrap_or(i64::MIN)],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        },
    )?;

    let mut out = Vec::new();
    for row in rows {
        let (seq, status, chapter_ref, block_index, error_class, last_error, source, translated) =
            row?;
        out.push(BatchText {
            seq,
            status,
            chapter_ref,
            block_index,
            error_class,
            last_error,
            source: lenient_array(&source),
            translated: translated.as_deref().map(lenient_array).unwrap_or_default(),
        });
    }
    Ok(out)
}

/// 取一个任务的批次文本（按 seq 升序）。
///
/// `since_seq` 只返回序号更大的批次：正文内嵌译文每译完一批就要重取一次，
/// 整本几百批时全量传输会把 IPC 变成瓶颈。
///
/// 解析失败的行给空数组而不是整条报错：库里存的是当初写入的 JSON，
/// 真坏了也应当让别的批次照常读出来，而不是整本书的译文一起打不开。
pub fn job_text(
    conn: &Connection,
    job_id: &str,
    since_seq: Option<i64>,
) -> Result<Vec<BatchText>> {
    // 不存在要报错，而不是返回空列表（前端会显示成「还没有译文」）
    read_status(conn, job_id)?;
    batches_between(conn, job_id, None, since_seq)
}

/// 正文内嵌要显示的译文：**该章最新的、至少译完一批的、配置匹配的任务**。
///
/// 选择规则（与前端显示同一套语义）：
///
/// 1. 只看这本书、未删除、仍可能产生译文的四个状态；
/// 2. 必须在该 `chapter_ref` 上已有 `completed` 批次——新任务刚建还没译完时，
///    继续显示上一份，而不是让整章译文消失；
/// 3. 按 `created_at DESC, id DESC` 取最新；
/// 4. 若调用方给了 `target / kind / mode`，只取配置相同的任务。用户切到英文后，
///    内嵌不该继续显示旧中文；要读旧译文请去任务面板。
///
/// `since_seq` 只裁剪返回的批次，不参与“选哪个任务”。
pub fn chapter_text(
    conn: &Connection,
    book_id: &str,
    chapter_ref: &str,
    target: Option<&str>,
    kind: Option<&str>,
    mode: Option<&str>,
    since_seq: Option<i64>,
) -> Result<Option<ChapterTranslation>> {
    let mut stmt = conn.prepare(
        "SELECT j.id, j.config_json
           FROM translation_jobs j
          WHERE j.book_id = ?1 AND j.deleted_at IS NULL
            AND j.status IN ('queued', 'running', 'paused', 'completed')
            AND EXISTS (
                  SELECT 1 FROM translation_job_batches b
                   WHERE b.job_id = j.id
                     AND b.chapter_ref = ?2
                     AND b.status = 'completed')
          ORDER BY j.created_at DESC, j.id DESC",
    )?;
    let rows = stmt.query_map(params![book_id, chapter_ref], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;

    for row in rows {
        let (id, config) = row?;
        let snap: ConfigSnapshot = match serde_json::from_str(&config) {
            Ok(s) => s,
            // 一条坏快照不该让整本书的内嵌译文都读不出来
            Err(_) => continue,
        };
        if !config_matches(&snap, target, kind, mode) {
            continue;
        }
        let batches = batches_between(conn, &id, Some(chapter_ref), since_seq)?;
        return Ok(Some(ChapterTranslation {
            job_id: id,
            batches,
        }));
    }
    Ok(None)
}

fn lenient_array(raw: &str) -> Vec<String> {
    match serde_json::from_str::<Vec<serde_json::Value>>(raw) {
        Ok(items) => items
            .into_iter()
            .map(|v| match v {
                serde_json::Value::String(s) => s,
                other => other.to_string(),
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

pub fn get(conn: &Connection, id: &str) -> Result<JobDetail> {
    let job = summary(conn, id)?;
    let mut stmt = conn.prepare(
        "SELECT seq, status, chapter_ref, block_index, attempts, manual_retries,
                error_class, last_error, updated_at
           FROM translation_job_batches WHERE job_id = ?1 ORDER BY seq",
    )?;
    let rows = stmt.query_map(params![id], |r| {
        Ok(BatchMeta {
            seq: r.get(0)?,
            status: r.get(1)?,
            chapter_ref: r.get(2)?,
            block_index: r.get(3)?,
            attempts: r.get(4)?,
            manual_retries: r.get(5)?,
            error_class: r.get(6)?,
            last_error: r.get(7)?,
            updated_at: r.get(8)?,
        })
    })?;
    let mut batches = Vec::new();
    for row in rows {
        batches.push(row?);
    }
    Ok(JobDetail { job, batches })
}

/// 任务列表。默认不含墓碑（用户已经点过删除的行）。
///
/// 计数与任务行在**同一条 SQL** 里聚合：原来每个任务再查一次 `summary`
/// （里面还有两个相关子查询），N 个任务就是 N+1 次查询。
pub fn list(conn: &Connection, book_id: Option<&str>) -> Result<Vec<JobSummary>> {
    let mut stmt = conn.prepare(
        "SELECT j.id, j.book_id, j.task_type, j.status, j.scope_key, j.total_batches,
                j.created_at, j.updated_at, j.started_at, j.finished_at,
                j.last_error, j.error_class,
                COALESCE(c.completed, 0), COALESCE(c.failed, 0)
           FROM translation_jobs j
           LEFT JOIN (
                 SELECT job_id,
                        SUM(CASE WHEN status = 'completed' THEN 1 ELSE 0 END) AS completed,
                        SUM(CASE WHEN status = 'failed' THEN 1 ELSE 0 END) AS failed
                   FROM translation_job_batches
                  GROUP BY job_id
           ) c ON c.job_id = j.id
          WHERE j.deleted_at IS NULL AND (?1 IS NULL OR j.book_id = ?1)
          ORDER BY j.created_at DESC, j.id DESC",
    )?;
    let rows = stmt.query_map(params![book_id], summary_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?.into_summary()?);
    }
    Ok(out)
}

/// 暂停 / 继续 / 取消。三者都只改任务行——批次怎么处置由动作本身决定，
/// 而这三个动作不需要动批次（暂停、取消都保留现场）。
pub fn simple_action(conn: &Connection, id: &str, action: JobAction) -> Result<JobSummary> {
    apply_action(conn, id, action)?;
    summary(conn, id)
}

/// 重试：任务状态回 `queued`，`failed` 批次回 `pending`。
///
/// **必须同一个事务**。分成两步的话，中间崩一次就得到「任务在排队、批次还是 failed」——
/// worker 一批都选不中，进度条永远停在原地，而用户会以为点了重试。
///
/// `attempts` 清零、`manual_retries + 1`（设计 5.4）：不清零的话，因为 `attempts = 3`
/// 而失败的批次永远不会被重新选中。
pub fn retry(conn: &Connection, id: &str) -> Result<JobSummary> {
    let tx = conn.unchecked_transaction()?;
    apply_action(&tx, id, JobAction::Retry)?;
    tx.execute(
        "UPDATE translation_job_batches
            SET status = 'pending', attempts = 0, error_class = NULL,
                manual_retries = manual_retries + 1, updated_at = ?1
          WHERE job_id = ?2 AND status = 'failed'",
        params![now_secs(), id],
    )?;
    // 任务级的上一次失败原因也清掉：任务已经回队列了，留着会让界面显示
    // 「排队中 · 上次失败：模型服务连不上」，用户以为它还在失败。
    tx.execute(
        "UPDATE translation_jobs SET error_class = NULL, last_error = NULL,
                finished_at = NULL, updated_at = ?1
          WHERE id = ?2",
        params![now_secs(), id],
    )?;
    let s = summary(&tx, id)?;
    tx.commit()?;
    Ok(s)
}

/// 删除任务。
///
/// **判据是租约，不是 `status`**（设计 5.1.1）：写库失败停机后库里会留着 `running`，
/// 而租约已经随 `LeaseGuard` 释放。按状态判会把一个死任务当成活的，永远删不掉。
pub fn delete(conn: &Connection, leases: &Leases, id: &str) -> Result<DeleteOutcome> {
    // 不存在要报错，而不是「删了 0 行 = 成功」
    read_status(conn, id)?;

    if !leases.contains_key(id) {
        conn.execute("DELETE FROM translation_jobs WHERE id = ?1", params![id])?;
        return Ok(DeleteOutcome {
            deleted: true,
            cancelling: false,
        });
    }

    conn.execute(
        "UPDATE translation_jobs SET deleted_at = ?1, updated_at = ?1
          WHERE id = ?2 AND deleted_at IS NULL",
        params![now_secs(), id],
    )?;
    Ok(DeleteOutcome {
        deleted: false,
        cancelling: true,
    })
}

/* ---------------- 删书的闸门 ---------------- */

/// 这本书里**不能被静默级联掉**的任务：活跃状态或墓碑。
///
/// 只看「持租约」是不够的：create 与删书并发时，如果 create 先赢，新任务还是
/// `queued`、没有租约，闸门看不见它 → `DELETE books` 外键级联把刚建的任务一起卷走。
/// 用户看到的是「提交了翻译，什么也没发生」。
///
/// 持租约与否由调用方（命令层）再判：持租约的置墓碑等 `deleted` 事件，
/// 其余当场删，但本次仍返回 cancelling 让前端重试一次，绝不本次就删书。
pub fn active_jobs_of_book(conn: &Connection, book_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT id FROM translation_jobs
          WHERE book_id = ?1
            AND (deleted_at IS NOT NULL OR status IN ('queued', 'running', 'paused'))",
    )?;
    let ids = stmt.query_map(params![book_id], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for id in ids {
        out.push(id?);
    }
    Ok(out)
}

/// 给这些任务置墓碑（幂等）。worker 在批次边界看到墓碑后会自己删掉自己，
/// 并发出 `deleted` 事件——行永远不在 worker 背后消失。
pub fn mark_deleting(conn: &Connection, ids: &[String]) -> Result<()> {
    let now = now_secs();
    for id in ids {
        conn.execute(
            "UPDATE translation_jobs SET deleted_at = COALESCE(deleted_at, ?1), updated_at = ?1
              WHERE id = ?2",
            params![now, id],
        )?;
    }
    Ok(())
}

/* ---------------- 内部工具 ---------------- */

fn ensure_book(conn: &Connection, book_id: &str) -> Result<()> {
    let exists: Option<i64> = conn
        .query_row("SELECT 1 FROM books WHERE id = ?1", params![book_id], |r| {
            r.get(0)
        })
        .optional()?;
    if exists.is_none() {
        return Err(AppError::Other("这本书不在书架上了".to_string()));
    }
    Ok(())
}

fn find_job(
    conn: &Connection,
    book_id: &str,
    task_type: &str,
    scope_key: &str,
    config_hash: &str,
) -> Result<Option<(String, Option<i64>)>> {
    /*
     * 只看两种行：**活跃任务**与**墓碑**。
     *
     * 终态（completed / failed / cancelled）不算「已有的活儿」——用户翻完一章再翻一遍，
     * 或者失败后不想重试而是重新建一个，都应该得到新任务。把它们也捞出来，
     * 用户会看到一个「创建成功」却什么都没发生：create 返回了上周那个已完成的任务。
     * 唯一索引的谓词也是这三个活跃状态，这里跟它对齐。
     */
    let row = conn
        .query_row(
            "SELECT id, deleted_at FROM translation_jobs
              WHERE book_id = ?1 AND task_type = ?2 AND scope_key = ?3 AND config_hash = ?4
                AND (deleted_at IS NOT NULL OR status IN ('queued','running','paused'))
              ORDER BY created_at DESC LIMIT 1",
            params![book_id, task_type, scope_key, config_hash],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?)),
        )
        .optional()?;
    Ok(row)
}

/* ---------------- 启动恢复 ---------------- */

/// 启动恢复的账。日志里打一行，出问题时能看出上次是怎么结束的。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct RecoveryReport {
    /// 上个进程没删干净的墓碑
    pub tombstones: usize,
    /// 在途批次里请求次数已用尽的（改判 failed）
    pub exhausted: usize,
    /// 在途批次回待办的
    pub requeued: usize,
    /// 从 `running` 回到 `queued` 的任务数
    pub jobs: usize,
}

/// 进程重启后把「在途」抹平（设计 6.3）。
///
/// **必须在 worker 线程创建之前调**：反过来的话，前端会先看到一个僵尸 `running`，
/// 而且 worker 可能在恢复之前就捞起一条本该被清掉的墓碑。
///
/// 顺序不是随手排的：先删墓碑，它们根本没机会进队列；再把「次数已用尽」的批次判失败
/// （它们已经发过 3 次请求，不能再回待办），剩下的回待办；最后任务回 `queued`。
///
/// 一句话说清代价：**在途那一批会重发一次**。重复一次翻译可以接受，
/// 假装成功、丢一批结果不可接受。
pub fn recover_after_restart(conn: &Connection) -> Result<RecoveryReport> {
    let now = now_secs();
    let tx = conn.unchecked_transaction()?;

    let tombstones = tx.execute(
        "DELETE FROM translation_jobs WHERE deleted_at IS NOT NULL",
        [],
    )?;
    let exhausted = tx.execute(
        "UPDATE translation_job_batches
            SET status = 'failed', error_class = COALESCE(error_class, 'retryable'),
                last_error = '进程中断，请求次数已用尽', updated_at = ?1
          WHERE status = 'running' AND attempts >= 3",
        params![now],
    )?;
    let requeued = tx.execute(
        "UPDATE translation_job_batches SET status = 'pending', updated_at = ?1
          WHERE status = 'running' AND attempts < 3",
        params![now],
    )?;
    let jobs = tx.execute(
        "UPDATE translation_jobs SET status = 'queued', updated_at = ?1
          WHERE status = 'running' AND deleted_at IS NULL",
        params![now],
    )?;

    tx.commit()?;
    Ok(RecoveryReport {
        tombstones,
        exhausted,
        requeued,
        jobs,
    })
}

/// 从 `config_json` 还原发请求要用的配置，并从系统凭据补上 Key。
///
/// Key 不在快照里（设计 4.1），所以只能在这里补：任务跑了两个小时，用户中途改了 Key，
/// 后续批次用的是新 Key——这是想要的，旧 Key 失效时任务不该卡死。
pub fn config_of(
    conn: &Connection,
    id: &str,
    data_dir: &std::path::Path,
) -> Result<TranslateConfig> {
    let raw: String = conn.query_row(
        "SELECT config_json FROM translation_jobs WHERE id = ?1",
        params![id],
        |r| r.get(0),
    )?;
    let snapshot: ConfigSnapshot = serde_json::from_str(&raw)
        .map_err(|e| AppError::Other(format!("任务的配置快照坏了：{e}")))?;
    Ok(TranslateConfig {
        endpoint: snapshot.endpoint,
        model: snapshot.model,
        target: snapshot.target,
        api_key: crate::secrets::get(data_dir).unwrap_or_default(),
        kind: snapshot.kind,
        mode: snapshot.mode,
    })
}

/// `JobSummary` 的原始列。状态先按字符串取，再统一 `parse`，
/// 这样同一条映射既能给单任务用，也能给列表用。
struct SummaryRow {
    id: String,
    book_id: String,
    task_type: String,
    status: String,
    scope_key: String,
    total: i64,
    created_at: i64,
    updated_at: i64,
    started_at: Option<i64>,
    finished_at: Option<i64>,
    last_error: Option<String>,
    error_class: Option<String>,
    completed: i64,
    failed: i64,
}

impl SummaryRow {
    fn into_summary(self) -> Result<JobSummary> {
        Ok(JobSummary {
            id: self.id,
            book_id: self.book_id,
            task_type: self.task_type,
            status: JobStatus::parse(&self.status)?,
            scope_key: self.scope_key,
            total: self.total,
            created_at: self.created_at,
            updated_at: self.updated_at,
            started_at: self.started_at,
            finished_at: self.finished_at,
            last_error: self.last_error,
            error_class: self.error_class,
            completed: self.completed,
            failed: self.failed,
        })
    }
}

/// 列顺序必须与 `summary` / `list` 的 SELECT 完全一致。
fn summary_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SummaryRow> {
    Ok(SummaryRow {
        id: r.get(0)?,
        book_id: r.get(1)?,
        task_type: r.get(2)?,
        status: r.get(3)?,
        scope_key: r.get(4)?,
        total: r.get(5)?,
        created_at: r.get(6)?,
        updated_at: r.get(7)?,
        started_at: r.get(8)?,
        finished_at: r.get(9)?,
        last_error: r.get(10)?,
        error_class: r.get(11)?,
        completed: r.get(12)?,
        failed: r.get(13)?,
    })
}

pub(crate) fn summary(conn: &Connection, id: &str) -> Result<JobSummary> {
    let row = conn
        .query_row(
            "SELECT j.id, j.book_id, j.task_type, j.status, j.scope_key, j.total_batches,
                    j.created_at, j.updated_at, j.started_at, j.finished_at,
                    j.last_error, j.error_class,
                    (SELECT COUNT(*) FROM translation_job_batches b
                      WHERE b.job_id = j.id AND b.status = 'completed'),
                    (SELECT COUNT(*) FROM translation_job_batches b
                      WHERE b.job_id = j.id AND b.status = 'failed')
               FROM translation_jobs j WHERE j.id = ?1",
            params![id],
            summary_row,
        )
        .optional()?
        .ok_or_else(|| AppError::Other("任务不存在".to_string()))?;

    row.into_summary()
}

/// 落进 `config_json` 的快照：**没有 `api_key`**。
/// 配置快照是为了「任务跑到一半用户改了设置也照旧」，不是为了备份凭据。
#[derive(Serialize, Deserialize)]
struct ConfigSnapshot {
    endpoint: String,
    model: String,
    target: String,
    kind: Kind,
    mode: Mode,
}

impl From<&TranslateConfig> for ConfigSnapshot {
    fn from(cfg: &TranslateConfig) -> Self {
        ConfigSnapshot {
            endpoint: cfg.endpoint.trim().to_string(),
            model: normalize_model(&cfg.model),
            target: normalize_target(&cfg.target),
            kind: cfg.kind,
            mode: cfg.mode,
        }
    }
}

/// 内嵌译文只看「翻成什么样」，不看「谁翻的」：endpoint / model 换过之后
/// 继续读旧译文是正常用法；目标语言、场景、风格不同则是另一份译文。
fn config_matches(
    snap: &ConfigSnapshot,
    target: Option<&str>,
    kind: Option<&str>,
    mode: Option<&str>,
) -> bool {
    target.is_none_or(|t| snap.target == t.trim())
        && kind.is_none_or(|k| snap.kind.as_str() == k)
        && mode.is_none_or(|m| snap.mode.as_str() == m)
}

/// 导出双语 EPUB 时的配置身份：决定「哪些任务的译文能混进同一本书」。
///
/// 只按 `target / kind / mode / prompt_version`——它们是「翻成什么样」。
/// **不含 endpoint / model / api_key**：那些是「谁翻的」。同一本书换了推理模型后
/// 继续翻下一章是正常用法，硬隔离会让用户拿到缺章的书。
/// 同一块被多个同配置任务翻过时，按任务创建时间先到先得（确定性）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportConfig {
    pub target: String,
    pub kind: String,
    pub mode: String,
    pub prompt_version: i64,
}

/// 读一个任务的配置身份。用户点导出时以它所在的 job_id 为基准。
pub fn export_config_of(conn: &Connection, job_id: &str) -> Result<ExportConfig> {
    let (config, prompt_version): (String, i64) = conn.query_row(
        "SELECT config_json, prompt_version FROM translation_jobs WHERE id = ?1",
        params![job_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let snap: ConfigSnapshot = serde_json::from_str(&config)
        .map_err(|e| AppError::Other(format!("任务的配置快照损坏：{e}")))?;
    Ok(ExportConfig {
        target: snap.target,
        kind: snap.kind.as_str().to_string(),
        mode: snap.mode.as_str().to_string(),
        prompt_version,
    })
}

/// 这本书里与基准配置一致的任务 id，按创建时间 + id 排。
/// 不同目标语言 / 场景 / 风格 / 提示词版本的任务一律排除。
pub fn export_job_ids(
    conn: &Connection,
    book_id: &str,
    base: &ExportConfig,
) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT id, config_json, prompt_version FROM translation_jobs
          WHERE book_id = ?1 ORDER BY created_at, id",
    )?;
    let rows = stmt.query_map(params![book_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, config, prompt_version) = row?;
        let snap: ConfigSnapshot = match serde_json::from_str(&config) {
            Ok(s) => s,
            Err(_) => continue, // 一条坏快照不该让整本书都导不出来
        };
        if prompt_version == base.prompt_version
            && snap.target == base.target
            && snap.kind.as_str() == base.kind
            && snap.mode.as_str() == base.mode
        {
            out.push(id);
        }
    }
    Ok(out)
}

fn sha16(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher
        .finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::translate::{Kind, Mode};

    fn cfg() -> TranslateConfig {
        TranslateConfig {
            endpoint: "http://127.0.0.1:5001/v1/chat/completions".into(),
            model: "qwen2.5:7b".into(),
            target: "简体中文".into(),
            api_key: String::new(),
            kind: Kind::Prose,
            mode: Mode::Fluent,
        }
    }

    #[test]
    fn same_config_same_hash() {
        assert_eq!(config_hash(&cfg()), config_hash(&cfg()));
        assert_eq!(config_hash(&cfg()).len(), 16, "与 hash_text 的截断规则一致");
    }

    /// 首尾空白不是「另一份配置」。用户在设置页多敲一个空格就变成新任务，很荒唐。
    #[test]
    fn trims_surrounding_whitespace() {
        let mut a = cfg();
        let mut b = cfg();
        a.target = " 简体中文 ".into();
        b.model = " qwen2.5:7b\t".into();
        assert_eq!(config_hash(&a), config_hash(&b));
    }

    /// 空目标语言 / 空模型名落到默认值——设置页清空后仍能算出稳定的身份。
    #[test]
    fn empty_fields_fall_back_to_defaults() {
        let mut a = cfg();
        a.target = String::new();
        a.model = String::new();
        let mut b = cfg();
        b.target = DEFAULT_TARGET.into();
        b.model = DEFAULT_MODEL.into();
        assert_eq!(config_hash(&a), config_hash(&b));
    }

    /// 换风格 / 换场景 / 换目标语言 / 换模型 = 另一份译文，必须是另一个身份。
    #[test]
    fn semantic_differences_produce_distinct_hashes() {
        let base = config_hash(&cfg());

        let mut literary = cfg();
        literary.mode = Mode::Literary;
        assert_ne!(base, config_hash(&literary));

        let mut bubble = cfg();
        bubble.kind = Kind::Bubble;
        assert_ne!(base, config_hash(&bubble));

        let mut english = cfg();
        english.target = "英语".into();
        assert_ne!(base, config_hash(&english));

        let mut bigger = cfg();
        bigger.model = "qwen2.5:14b".into();
        assert_ne!(base, config_hash(&bigger));
    }

    /// 同 host:port 不同路径是两个服务（设计 4.1.2）。这里认错，缓存会互串、
    /// 「换了个服务再翻同一章」会被当成重复任务直接返回旧的。
    #[test]
    fn endpoint_path_is_part_of_identity() {
        let mut a = cfg();
        a.endpoint = "http://localhost:5000/service-a/v1/chat/completions".into();
        let mut b = cfg();
        b.endpoint = "http://localhost:5000/service-b/v1/chat/completions".into();
        assert_ne!(config_hash(&a), config_hash(&b));

        // 凭据类 query 不算区别（值连名字一起被丢）
        let mut c = cfg();
        c.endpoint = "http://127.0.0.1:5001/v1/chat/completions?key=sk-1".into();
        assert_eq!(config_hash(&cfg()), config_hash(&c));

        // 但**路由类** query 算区别：`?api-version=` / `?model=` 决定上游，
        // 把它们并成一个，就成了「以为换了部署，其实还在用旧的」
        let mut v2 = cfg();
        v2.endpoint = "http://127.0.0.1:5001/v1/chat/completions?api-version=2024-10-21".into();
        assert_ne!(config_hash(&cfg()), config_hash(&v2));
    }

    /// 换一把 Key 不该产生新任务：Key 不是「这份译文长什么样」的一部分。
    /// 顺带守住「Key 不进哈希」——否则两把 Key 的哈希差一位，
    /// 排查时会被误读成「配置变了」。
    #[test]
    fn api_key_does_not_affect_hash() {
        let mut a = cfg();
        a.api_key = "sk-something".into();
        assert_eq!(config_hash(&cfg()), config_hash(&a));
    }

    /// 提示词版本进哈希：改了提示词措辞（版本 +1），旧任务不该被新的 `create` 复用。
    #[test]
    fn prompt_version_is_part_of_identity() {
        let raw = format!(
            "{HASH_VERSION}|简体中文|http://127.0.0.1:5001/v1/chat/completions|qwen2.5:7b|prose|fluent|{}",
            PROMPT_VERSION
        );
        let mut hasher = Sha256::new();
        hasher.update(raw.as_bytes());
        let expect: String = hasher
            .finalize()
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            config_hash(&cfg()),
            expect,
            "字段顺序与版本号必须与设计文档一致"
        );
    }

    /* ---------- 状态机 ---------- */

    fn conn_with_book(book: &str) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        crate::db::init(&conn).unwrap();
        conn.execute(
            "INSERT INTO books (id, type, format, path, size, mtime, title, added_at)
             VALUES (?1, 'novel', 'txt', ?2, 1, 0, '书', 0)",
            params![book, format!("/tmp/{book}.txt")],
        )
        .unwrap();
        conn
    }

    fn add_job(conn: &Connection, id: &str, book: &str, status: JobStatus, hash: &str) {
        conn.execute(
            "INSERT INTO translation_jobs
               (id, book_id, task_type, status, scope_key, config_hash, config_json,
                prompt_version, total_batches, created_at, updated_at)
             VALUES (?1, ?2, 'novel', ?3, 'all', ?4, '{}', 2, 1, 0, 0)",
            params![id, book, status.as_str(), hash],
        )
        .unwrap();
    }

    /// 一章一条任务 + 至少一批，用来验「按章节选任务」。
    fn add_chapter_job(
        conn: &Connection,
        id: &str,
        book: &str,
        status: JobStatus,
        created_at: i64,
        target: &str,
        chapter_ref: &str,
        completed: bool,
    ) {
        let config = serde_json::json!({
            "endpoint": "http://127.0.0.1:5001/v1/chat/completions",
            "model": "m",
            "target": target,
            "kind": "prose",
            "mode": "fluent",
        })
        .to_string();
        conn.execute(
            "INSERT INTO translation_jobs
               (id, book_id, task_type, status, scope_key, config_hash, config_json,
                prompt_version, total_batches, created_at, updated_at)
             VALUES (?1, ?2, 'novel', ?3, 'all', ?4, ?5, 3, 1, ?6, ?6)",
            params![id, book, status.as_str(), id, config, created_at],
        )
        .unwrap();
        add_chapter_batch(conn, id, 0, chapter_ref, completed);
    }

    fn add_chapter_batch(
        conn: &Connection,
        job: &str,
        seq: i64,
        chapter_ref: &str,
        completed: bool,
    ) {
        let translated = if completed { Some("[\"译文\"]") } else { None };
        conn.execute(
            "INSERT INTO translation_job_batches
               (job_id, seq, status, chapter_ref, block_index, source_hash,
                source_text, translated_text, updated_at)
             VALUES (?1, ?2, ?3, ?4, 0, ?5, '[\"原文\"]', ?6, 0)",
            params![
                job,
                seq,
                if completed { "completed" } else { "pending" },
                chapter_ref,
                format!("{job}-{seq}"),
                translated
            ],
        )
        .unwrap();
    }

    fn batch(text: &str) -> NewBatch {
        NewBatch {
            chapter_ref: None,
            block_index: None,
            source_text: text.to_string(),
        }
    }

    fn input(book: &str, target: &str, batches: Vec<NewBatch>) -> CreateInput {
        CreateInput {
            book_id: book.into(),
            task_type: TaskType::Novel,
            scope: Scope::All,
            config: TranslateConfig {
                endpoint: "http://127.0.0.1:5001/v1/chat/completions".into(),
                model: "m".into(),
                target: target.into(),
                api_key: "sk-should-not-be-stored".into(),
                kind: Kind::Prose,
                mode: Mode::Fluent,
            },
            batches,
        }
    }

    fn no_leases() -> Leases {
        Leases::new()
    }

    fn leases_with(ids: &[&str]) -> Leases {
        ids.iter()
            .map(|id| (id.to_string(), std::time::Instant::now()))
            .collect()
    }

    /// 六态 × 四动作 = 24 格，逐格对照设计文档 2.2 的转换图。
    ///
    /// 用一张字面表而不是「重算一遍 allowed_from」，是因为两边都从同一段逻辑推导时，
    /// 逻辑写错测试也会跟着错——测试要当独立的第二份真相。
    #[test]
    fn transition_matrix_is_exactly_the_documented_one() {
        fn expected(from: JobStatus, action: JobAction) -> bool {
            use JobAction::*;
            use JobStatus::*;
            matches!(
                (from, action),
                (Running, Pause)
                    | (Paused, Resume)
                    | (Queued, Cancel)
                    | (Running, Cancel)
                    | (Paused, Cancel)
                    | (Failed, Retry)
            )
        }

        let all = [
            JobStatus::Queued,
            JobStatus::Running,
            JobStatus::Paused,
            JobStatus::Completed,
            JobStatus::Failed,
            JobStatus::Cancelled,
        ];
        let actions = [
            JobAction::Pause,
            JobAction::Resume,
            JobAction::Cancel,
            JobAction::Retry,
        ];

        for from in all {
            for action in actions {
                assert_eq!(
                    action.can_apply(from),
                    expected(from, action),
                    "{} 状态下「{}」的合法性判断错了",
                    from.as_str(),
                    action.label()
                );
            }
        }
    }

    /// 终态的出口按文档 2.2 收口：`completed` / `cancelled` 没有任何出口，
    /// `failed` 只有一个（重试）。
    ///
    /// `failed` 仍算「终态」——意思是 worker 不会再自己动它；但用户可以把它拉回队列。
    /// 这两件事不矛盾，混为一谈就会出现「failed 不能重试」或「failed 会自动重跑」两种错。
    #[test]
    fn terminal_states_only_have_the_documented_exits() {
        for from in [JobStatus::Completed, JobStatus::Cancelled] {
            for action in [
                JobAction::Pause,
                JobAction::Resume,
                JobAction::Cancel,
                JobAction::Retry,
            ] {
                assert!(
                    !action.can_apply(from),
                    "{} 不该接受「{}」",
                    from.as_str(),
                    action.label()
                );
            }
        }

        assert!(JobAction::Retry.can_apply(JobStatus::Failed));
        for action in [JobAction::Pause, JobAction::Resume, JobAction::Cancel] {
            assert!(!action.can_apply(JobStatus::Failed));
        }
    }

    /// 合法动作真的落到库里，并且目标状态就是文档写的那一个。
    #[test]
    fn legal_actions_move_the_row() {
        let conn = conn_with_book("b1");
        let cases = [
            (JobStatus::Running, JobAction::Pause, JobStatus::Paused),
            (JobStatus::Paused, JobAction::Resume, JobStatus::Queued),
            (JobStatus::Queued, JobAction::Cancel, JobStatus::Cancelled),
            (JobStatus::Running, JobAction::Cancel, JobStatus::Cancelled),
            (JobStatus::Failed, JobAction::Retry, JobStatus::Queued),
        ];

        for (i, (from, action, to)) in cases.iter().enumerate() {
            let id = format!("j{i}");
            add_job(&conn, &id, "b1", *from, &format!("h{i}"));
            let got = apply_action(&conn, &id, *action).unwrap();
            assert_eq!(got, *to);
            assert_eq!(read_status(&conn, &id).unwrap(), *to);
        }
    }

    /// 非法动作：返回 `Err`，且**一行都不改**——包括 `updated_at`。
    /// 「写了但没生效」比报错更难查，所以这条要钉死。
    #[test]
    fn illegal_action_is_rejected_without_touching_the_row() {
        let conn = conn_with_book("b1");
        add_job(&conn, "done", "b1", JobStatus::Completed, "h1");

        let before: (String, i64) = conn
            .query_row(
                "SELECT status, updated_at FROM translation_jobs WHERE id='done'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();

        for action in [
            JobAction::Pause,
            JobAction::Resume,
            JobAction::Cancel,
            JobAction::Retry,
        ] {
            let err = apply_action(&conn, "done", action).unwrap_err();
            assert!(
                err.to_string().contains("已完成"),
                "错误信息要说明当前状态，实际是：{err}"
            );
        }

        let after: (String, i64) = conn
            .query_row(
                "SELECT status, updated_at FROM translation_jobs WHERE id='done'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(before, after, "被拒的动作不能留下任何痕迹");
    }

    /// 连续点两次「暂停」：第二次必须报错，而不是把 `paused` 又写一遍。
    /// 这正是不做「先读再无条件 UPDATE」的原因。
    #[test]
    fn second_click_is_rejected() {
        let conn = conn_with_book("b1");
        add_job(&conn, "j1", "b1", JobStatus::Running, "h1");

        assert_eq!(
            apply_action(&conn, "j1", JobAction::Pause).unwrap(),
            JobStatus::Paused
        );
        assert!(apply_action(&conn, "j1", JobAction::Pause).is_err());
        assert_eq!(read_status(&conn, "j1").unwrap(), JobStatus::Paused);
    }

    #[test]
    fn action_on_missing_job_errors() {
        let conn = conn_with_book("b1");
        let err = apply_action(&conn, "nope", JobAction::Cancel).unwrap_err();
        assert!(err.to_string().contains("任务不存在"));
        assert!(read_status(&conn, "nope").is_err());
    }

    /// 库里的字符串与枚举必须严格对应；未知值报错而不是兜底成 `queued`。
    #[test]
    fn status_strings_round_trip_and_reject_unknown() {
        for s in [
            JobStatus::Queued,
            JobStatus::Running,
            JobStatus::Paused,
            JobStatus::Completed,
            JobStatus::Failed,
            JobStatus::Cancelled,
        ] {
            assert_eq!(JobStatus::parse(s.as_str()).unwrap(), s);
        }
        assert!(JobStatus::parse("").is_err());
        assert!(
            JobStatus::parse("Running").is_err(),
            "大小写不同就是另一个值"
        );
        assert!(
            JobStatus::parse("halting").is_err(),
            "未知状态不能被猜成 queued"
        );
    }

    /// `is_active` 与 `db.rs` 里 `idx_jobs_active` 的谓词必须逐字一致。
    /// 两处不一致的后果：多算一个 → 用户的第二个目标语言被挡；少算一个 → 同一配置两个活跃任务。
    #[test]
    fn active_statuses_match_unique_index() {
        let conn = conn_with_book("b1");
        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='index' AND name='idx_jobs_active'",
                [],
                |r| r.get(0),
            )
            .unwrap();

        for s in [
            JobStatus::Queued,
            JobStatus::Running,
            JobStatus::Paused,
            JobStatus::Completed,
            JobStatus::Failed,
            JobStatus::Cancelled,
        ] {
            let in_index = sql.contains(&format!("'{}'", s.as_str()));
            assert_eq!(
                in_index,
                s.is_active(),
                "{} 在索引里的出现情况与 is_active() 不一致（索引：{sql}）",
                s.as_str()
            );
        }
    }

    /* ---------- 批次不变式 ---------- */

    #[test]
    fn empty_plan_is_rejected() {
        let err = validate_new_batches(&[]).unwrap_err();
        assert!(err.to_string().contains("没有可翻译的文本"));
    }

    /// 空批、非数组、数组里混进数字——三种都在建任务前拦住。
    #[test]
    fn plan_rejects_empty_or_malformed_batches() {
        assert!(validate_new_batches(&[batch("[]")])
            .unwrap_err()
            .to_string()
            .contains("第 1 批是空的"));
        assert!(validate_new_batches(&[batch("hello")]).is_err());
        assert!(validate_new_batches(&[NewBatch {
            chapter_ref: Some("href:c1.xhtml".into()),
            block_index: Some(0),
            source_text: r#"["ok", 42]"#.into(),
        }])
        .is_err());
    }

    #[test]
    fn plan_accepts_wellformed_batches() {
        let batches = [
            NewBatch {
                chapter_ref: Some("href:c1.xhtml".into()),
                block_index: Some(0),
                source_text: r#"["第一段","第二段"]"#.into(),
            },
            NewBatch {
                chapter_ref: Some("href:c2.xhtml".into()),
                block_index: Some(0),
                source_text: r#"["第三段"]"#.into(),
            },
        ];
        assert!(validate_new_batches(&batches).is_ok());
    }

    /// 少一条 / 多一条都拒。少一条会让后续每一行的对应关系错位，
    /// 那种错误在界面上看不出来，只会让译文整体串行。
    #[test]
    fn translated_pair_must_match_in_length() {
        assert_eq!(
            validate_translated(r#"["a","b"]"#, r#"["甲","乙"]"#).unwrap(),
            2
        );
        assert!(validate_translated(r#"["a","b"]"#, r#"["甲"]"#).is_err());
        assert!(validate_translated(r#"["a"]"#, r#"["甲","乙"]"#).is_err());
        assert!(validate_translated(r#"["a"]"#, r#"[1]"#).is_err());
        assert!(validate_translated(r#"{"a":1}"#, r#"["甲"]"#).is_err());
    }

    /* ---------- 任务 API（P1.2.3） ---------- */

    /// 连点两次「翻译本章」：第二次返回同一个任务，不是报错。
    #[test]
    fn create_is_idempotent_for_same_config() {
        let conn = conn_with_book("b1");
        let leases = no_leases();

        let first = create(
            &conn,
            &leases,
            input("b1", "简体中文", vec![batch(r#"["甲"]"#)]),
        )
        .unwrap();
        assert!(first.created);

        let second = create(
            &conn,
            &leases,
            input("b1", "简体中文", vec![batch(r#"["甲"]"#)]),
        )
        .unwrap();
        assert!(!second.created, "同配置第二次不能再建一条");
        assert!(!second.cancelling);
        assert_eq!(second.job.id, first.job.id);
        assert_eq!(second.job.total, 1);
    }

    /// 换个目标语言 = 另一份译文 = 另一个任务，两个可以同时排队。
    #[test]
    fn create_allows_a_second_job_for_a_different_config() {
        let conn = conn_with_book("b1");
        let leases = no_leases();

        let a = create(&conn, &leases, input("b1", "简体中文", vec![batch("[]")])).unwrap_err();
        assert!(a.to_string().contains("第 1 批是空的"));

        let zh = create(
            &conn,
            &leases,
            input("b1", "简体中文", vec![batch(r#"["x"]"#)]),
        )
        .unwrap();
        let en = create(&conn, &leases, input("b1", "英语", vec![batch(r#"["x"]"#)])).unwrap();
        assert!(en.created);
        assert_ne!(en.job.id, zh.job.id);
        assert_eq!(list(&conn, Some("b1")).unwrap().len(), 2);
    }

    /// 终态不算「已有的活儿」：翻完一章再翻一遍、失败后不想重试而是重建，都该得到**新任务**。
    /// 如果把终态也当成「命中」，用户会看到界面上什么都没发生。
    #[test]
    fn create_after_terminal_status_starts_a_new_job() {
        let conn = conn_with_book("b1");
        let first = create(
            &conn,
            &no_leases(),
            input("b1", "简体中文", vec![batch(r#"["x"]"#)]),
        )
        .unwrap();

        for done in [
            JobStatus::Completed,
            JobStatus::Failed,
            JobStatus::Cancelled,
        ] {
            conn.execute(
                "UPDATE translation_jobs SET status = ?1 WHERE id = ?2",
                params![done.as_str(), first.job.id],
            )
            .unwrap();

            let out = create(
                &conn,
                &no_leases(),
                input("b1", "简体中文", vec![batch(r#"["x"]"#)]),
            )
            .unwrap();
            assert!(out.created, "{} 之后应当能建新任务", done.as_str());
            assert_ne!(out.job.id, first.job.id);

            // 清掉新任务，保证下一轮仍是「第一个已终态」的场景
            conn.execute(
                "DELETE FROM translation_jobs WHERE id = ?1",
                params![out.job.id],
            )
            .unwrap();
        }
    }

    #[test]
    fn create_rejects_missing_book_and_empty_plan() {
        let conn = conn_with_book("b1");
        let leases = no_leases();

        assert!(create(
            &conn,
            &leases,
            input("nope", "简体中文", vec![batch(r#"["x"]"#)])
        )
        .unwrap_err()
        .to_string()
        .contains("不在书架上"));
        assert!(create(&conn, &leases, input("b1", "简体中文", Vec::new())).is_err());
    }

    /// 批次落库：seq 从 0 连续、状态 pending、原文原样存、哈希 16 位。
    /// 另外验证配置快照里**没有** api_key——那是凭据，不该跟着任务进数据库。
    #[test]
    fn create_persists_batches_and_omits_api_key() {
        let conn = conn_with_book("b1");
        let leases = no_leases();
        let out = create(
            &conn,
            &leases,
            input(
                "b1",
                "简体中文",
                vec![batch(r#"["一"]"#), batch(r#"["二","三"]"#)],
            ),
        )
        .unwrap();

        let detail = get(&conn, &out.job.id).unwrap();
        assert_eq!(detail.batches.len(), 2);
        assert_eq!(
            detail.batches.iter().map(|b| b.seq).collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert!(detail.batches.iter().all(|b| b.status == "pending"));
        assert_eq!(detail.job.status, JobStatus::Queued);

        let (text, hash): (String, String) = conn
            .query_row(
                "SELECT source_text, source_hash FROM translation_job_batches
                  WHERE job_id = ?1 AND seq = 1",
                params![out.job.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(text, r#"["二","三"]"#);
        assert_eq!(hash.len(), 16);

        let snapshot: String = conn
            .query_row(
                "SELECT config_json FROM translation_jobs WHERE id = ?1",
                params![out.job.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !snapshot.contains("sk-should-not-be-stored"),
            "配置快照里出现了 Key：{snapshot}"
        );
        assert!(snapshot.contains("简体中文"));
    }

    /// 墓碑三分支之一：墓碑仍被 worker 持着 → 不删不建，返回 `cancelling`。
    #[test]
    fn create_returns_cancelling_while_a_tombstone_is_leased() {
        let conn = conn_with_book("b1");
        let first = create(
            &conn,
            &no_leases(),
            input("b1", "简体中文", vec![batch(r#"["x"]"#)]),
        )
        .unwrap();

        conn.execute(
            "UPDATE translation_jobs SET deleted_at = 1 WHERE id = ?1",
            params![first.job.id],
        )
        .unwrap();

        let out = create(
            &conn,
            &leases_with(&[first.job.id.as_str()]),
            input("b1", "简体中文", vec![batch(r#"["x"]"#)]),
        )
        .unwrap();

        assert!(!out.created, "worker 还在用它，不能新建");
        assert!(out.cancelling, "要告诉前端「上一轮正在收尾」");
        assert_eq!(out.job.id, first.job.id);
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM translation_jobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1, "墓碑不能被删");
    }

    /// 三分支之二：墓碑没有租约（上一个进程留下的）→ 清掉再建。
    #[test]
    fn create_replaces_an_unleased_tombstone() {
        let conn = conn_with_book("b1");
        let first = create(
            &conn,
            &no_leases(),
            input("b1", "简体中文", vec![batch(r#"["x"]"#)]),
        )
        .unwrap();
        conn.execute(
            "UPDATE translation_jobs SET deleted_at = 1 WHERE id = ?1",
            params![first.job.id],
        )
        .unwrap();

        let out = create(
            &conn,
            &no_leases(),
            input("b1", "简体中文", vec![batch(r#"["x"]"#)]),
        )
        .unwrap();

        assert!(out.created);
        assert_ne!(out.job.id, first.job.id);
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM translation_jobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1, "旧墓碑该被清掉");
    }

    /// 有租约 → 软删；没租约 → 硬删。
    #[test]
    fn delete_is_hard_without_lease_and_soft_with_lease() {
        let conn = conn_with_book("b1");
        let free = create(
            &conn,
            &no_leases(),
            input("b1", "简体中文", vec![batch(r#"["x"]"#)]),
        )
        .unwrap();
        let out = delete(&conn, &no_leases(), &free.job.id).unwrap();
        assert!(out.deleted && !out.cancelling);
        assert!(read_status(&conn, &free.job.id).is_err(), "行应当消失");

        let busy = create(
            &conn,
            &no_leases(),
            input("b1", "英语", vec![batch(r#"["x"]"#)]),
        )
        .unwrap();
        let out = delete(&conn, &leases_with(&[busy.job.id.as_str()]), &busy.job.id).unwrap();
        assert!(!out.deleted && out.cancelling);
        assert_eq!(read_status(&conn, &busy.job.id).unwrap(), JobStatus::Queued);
        let tomb: Option<i64> = conn
            .query_row(
                "SELECT deleted_at FROM translation_jobs WHERE id = ?1",
                params![busy.job.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(tomb.is_some(), "运行中的删除只置墓碑");
    }

    /// **停机场景**：写库失败后 worker 停了、租约释放了，但库里还是 `running`。
    /// 这时用户删任务必须当场删掉——按 `status` 判会永远删不掉。
    #[test]
    fn delete_of_a_halted_running_job_succeeds() {
        let conn = conn_with_book("b1");
        add_job(&conn, "stuck", "b1", JobStatus::Running, "h1");

        let out = delete(&conn, &no_leases(), "stuck").unwrap();
        assert!(out.deleted, "没有租约就是没有执行者，硬删");
        assert!(read_status(&conn, "stuck").is_err());
    }

    #[test]
    fn delete_of_missing_job_errors() {
        let conn = conn_with_book("b1");
        assert!(delete(&conn, &no_leases(), "nope").is_err());
    }

    /// 重试：任务回队列，`failed` 批次回 pending、`attempts` 清零、`manual_retries+1`，
    /// `completed` 批次一根汗毛都不动；任务级的上次失败原因也要清掉。
    #[test]
    fn retry_resets_failed_batches_only() {
        let conn = conn_with_book("b1");
        let out = create(
            &conn,
            &no_leases(),
            input(
                "b1",
                "简体中文",
                vec![batch(r#"["a"]"#), batch(r#"["b"]"#), batch(r#"["c"]"#)],
            ),
        )
        .unwrap();
        let id = out.job.id;

        conn.execute_batch(&format!(
            "UPDATE translation_job_batches SET status='completed', translated_text='[\"甲\"]'
              WHERE job_id='{id}' AND seq=0;
             UPDATE translation_job_batches SET status='failed', attempts=3, error_class='retryable',
                    last_error='连不上' WHERE job_id='{id}' AND seq IN (1,2);
             UPDATE translation_jobs SET status='failed', error_class='retryable',
                    last_error='连不上', finished_at=99 WHERE id='{id}';"
        ))
        .unwrap();

        let s = retry(&conn, &id).unwrap();
        assert_eq!(s.status, JobStatus::Queued);
        assert_eq!(s.failed, 0);
        assert_eq!(s.completed, 1);
        assert!(s.last_error.is_none(), "回队列后不该还挂着上次的失败原因");
        assert!(s.finished_at.is_none());

        let rows: Vec<(i64, String, i64, i64, Option<String>)> = conn
            .prepare(
                "SELECT seq, status, attempts, manual_retries, error_class
                   FROM translation_job_batches WHERE job_id=?1 ORDER BY seq",
            )
            .unwrap()
            .query_map(params![id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();

        assert_eq!(rows[0].1, "completed", "已完成批次不能被重试清空");
        assert_eq!(rows[1].1, "pending");
        assert_eq!(rows[1].2, 0, "attempts 必须清零，否则永远选不中");
        assert_eq!(rows[1].3, 1, "manual_retries 记这一轮手动重试");
        assert!(rows[1].4.is_none());
        assert_eq!(rows[2].1, "pending");
    }

    /// 文档点名的两条拒绝：`pause` 一个 `queued`、`resume` 一个 `failed`。
    #[test]
    fn pause_and_resume_reject_wrong_states() {
        let conn = conn_with_book("b1");
        let out = create(
            &conn,
            &no_leases(),
            input("b1", "简体中文", vec![batch(r#"["x"]"#)]),
        )
        .unwrap();

        assert!(simple_action(&conn, &out.job.id, JobAction::Pause).is_err());
        assert!(simple_action(&conn, &out.job.id, JobAction::Resume).is_err());

        conn.execute(
            "UPDATE translation_jobs SET status='failed' WHERE id=?1",
            params![out.job.id],
        )
        .unwrap();
        assert!(simple_action(&conn, &out.job.id, JobAction::Resume).is_err());
        assert_eq!(
            simple_action(&conn, &out.job.id, JobAction::Retry)
                .unwrap()
                .status,
            JobStatus::Queued
        );
    }

    /// 列表默认不含墓碑，且能按书过滤。
    #[test]
    fn list_hides_tombstones_and_filters_by_book() {
        let conn = conn_with_book("b1");
        add_job(&conn, "b2book", "b1", JobStatus::Completed, "h2");
        conn.execute(
            "INSERT INTO books (id, type, format, path, size, mtime, title, added_at)
             VALUES ('b2','novel','txt','/tmp/b2.txt',1,0,'另一本',0)",
            [],
        )
        .unwrap();

        let a = create(
            &conn,
            &no_leases(),
            input("b1", "简体中文", vec![batch(r#"["x"]"#)]),
        )
        .unwrap();
        let b = create(
            &conn,
            &no_leases(),
            input("b2", "简体中文", vec![batch(r#"["y"]"#)]),
        )
        .unwrap();
        conn.execute(
            "UPDATE translation_jobs SET deleted_at = 1 WHERE id = ?1",
            params![b.job.id],
        )
        .unwrap();

        assert_eq!(
            list(&conn, None).unwrap().len(),
            2,
            "两本书各剩一条（含预置）"
        );
        assert_eq!(list(&conn, Some("b1")).unwrap().len(), 2);
        assert_eq!(list(&conn, Some("b2")).unwrap().len(), 0, "墓碑不出现");
        assert!(get(&conn, &a.job.id).is_ok());
    }

    /// 列表的聚合计数必须与单任务 `summary` 完全一致：前者是 JOIN，后者是相关子查询。
    #[test]
    fn list_counts_match_per_job_summary() {
        let conn = conn_with_book("b1");
        add_job(&conn, "j1", "b1", JobStatus::Completed, "h1");
        add_job(&conn, "j2", "b1", JobStatus::Running, "h2");
        conn.execute(
            "UPDATE translation_jobs SET total_batches = 2 WHERE id IN ('j1', 'j2')",
            [],
        )
        .unwrap();
        seed_batch(&conn, "j1", 0, "completed", 1);
        seed_batch(&conn, "j1", 1, "failed", 1);
        seed_batch(&conn, "j2", 0, "completed", 1);
        seed_batch(&conn, "j2", 1, "pending", 0);

        let rows = list(&conn, Some("b1")).unwrap();
        assert_eq!(rows.len(), 2);
        for row in &rows {
            let one = summary(&conn, &row.id).unwrap();
            assert_eq!(row.total, one.total);
            assert_eq!(row.completed, one.completed);
            assert_eq!(row.failed, one.failed);
        }
        let j1 = rows.iter().find(|j| j.id == "j1").unwrap();
        assert_eq!((j1.completed, j1.failed), (1, 1));
        let j2 = rows.iter().find(|j| j.id == "j2").unwrap();
        assert_eq!((j2.completed, j2.failed), (1, 0));
    }

    /// 删书闸门：**查询不过滤 `deleted_at`**，墓碑也是这本书的任务，必须参与判定。
    /// 上一版就是因为过滤了它，第二次删书会绕过墓碑直接级联。
    #[test]
    fn book_gate_counts_tombstones_and_is_idempotent() {
        let conn = conn_with_book("b1");
        let out = create(
            &conn,
            &no_leases(),
            input("b1", "简体中文", vec![batch(r#"["x"]"#)]),
        )
        .unwrap();
        conn.execute(
            "UPDATE translation_jobs SET deleted_at = 1 WHERE id = ?1",
            params![out.job.id],
        )
        .unwrap();

        // 墓碑是这本书的任务，第二次调用也必须看得见——上一版就在这里绕过闸门
        let busy = active_jobs_of_book(&conn, "b1").unwrap();
        assert_eq!(busy, vec![out.job.id.clone()]);
        let busy2 = active_jobs_of_book(&conn, "b1").unwrap();
        assert_eq!(busy2, busy);

        // 终态且没有墓碑的任务不参与闸门
        add_job(&conn, "done", "b1", JobStatus::Completed, "hdone");
        let busy3 = active_jobs_of_book(&conn, "b1").unwrap();
        assert_eq!(busy3, vec![out.job.id.clone()]);

        // 置墓碑可以重复调用，不覆盖原有时间
        mark_deleting(&conn, &[out.job.id.clone()]).unwrap();
        let at: i64 = conn
            .query_row(
                "SELECT deleted_at FROM translation_jobs WHERE id = ?1",
                params![out.job.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(at, 1, "COALESCE 保留第一次的墓碑时间");
    }

    /// 删书的完整两步（命令层按这个顺序走）：
    /// 第一次因为持租约只置墓碑、**书行与任务行都还在**；worker 收工后再删才能真正删掉。
    #[test]
    fn book_gate_blocks_until_the_worker_finishes() {
        let conn = conn_with_book("b1");
        let out = create(
            &conn,
            &no_leases(),
            input("b1", "简体中文", vec![batch(r#"["x"]"#)]),
        )
        .unwrap();

        // 第一次：有活跃任务（哪怕还没被 worker 抢到）
        let busy = active_jobs_of_book(&conn, "b1").unwrap();
        assert_eq!(busy.len(), 1);
        mark_deleting(&conn, &busy).unwrap();

        let books: i64 = conn
            .query_row("SELECT COUNT(*) FROM books", [], |r| r.get(0))
            .unwrap();
        assert_eq!(books, 1, "第一次不能删书");
        assert_eq!(read_status(&conn, &out.job.id).unwrap(), JobStatus::Queued);

        // 第二次：worker 看到墓碑后自删，闸门才放行
        conn.execute("DELETE FROM translation_jobs WHERE id = ?1", [&out.job.id])
            .unwrap();
        let busy = active_jobs_of_book(&conn, "b1").unwrap();
        assert!(busy.is_empty());
        {
            // 命令层此时才删任务行，再删书（外键级联兜底）
            conn.execute("DELETE FROM translation_jobs WHERE book_id = 'b1'", [])
                .unwrap();
            conn.execute("DELETE FROM books WHERE id = 'b1'", [])
                .unwrap();
        }
        let jobs: i64 = conn
            .query_row("SELECT COUNT(*) FROM translation_jobs", [], |r| r.get(0))
            .unwrap();
        let batches: i64 = conn
            .query_row("SELECT COUNT(*) FROM translation_job_batches", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!((jobs, batches), (0, 0));
    }

    /* ---------------- 信号（P1.2.4） ---------------- */

    /// 「查完没活 → 用户新建任务 → worker 才开始等」这条时间线上通知不能丢。
    /// 丢了的表现是新任务要等满一个 30 秒的轮询周期，用户以为点了没反应。
    #[test]
    fn a_notification_arriving_before_the_wait_is_not_lost() {
        let rt = JobRuntime::new();
        let generation = rt.generation();
        rt.notify();

        let start = std::time::Instant::now();
        assert!(rt.wait_since(generation, std::time::Duration::from_secs(5)));
        assert!(start.elapsed() < std::time::Duration::from_millis(500));
    }

    #[test]
    fn a_notification_arriving_during_the_wait_wakes_it_up() {
        let rt = std::sync::Arc::new(JobRuntime::new());
        let generation = rt.generation();
        let waker = std::sync::Arc::clone(&rt);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            waker.notify();
        });

        let start = std::time::Instant::now();
        assert!(rt.wait_since(generation, std::time::Duration::from_secs(5)));
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
        handle.join().unwrap();
    }

    /* ---------------- 读译文（P1.4） ---------------- */

    #[test]
    fn job_text_returns_pairs_in_seq_order() {
        let conn = conn_with_book("b1");
        add_job(&conn, "j1", "b1", JobStatus::Completed, "h1");
        seed_batch(&conn, "j1", 0, "completed", 1);
        seed_batch(&conn, "j1", 1, "failed", 3);
        conn.execute(
            "UPDATE translation_job_batches
                SET translated_text = '[\"译文甲\",\"译文乙\"]'
              WHERE job_id = 'j1' AND seq = 0",
            [],
        )
        .unwrap();

        let rows = job_text(&conn, "j1", None).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].seq, 0);
        assert_eq!(rows[0].source, vec!["原文".to_string()]);
        assert_eq!(
            rows[0].translated,
            vec!["译文甲".to_string(), "译文乙".to_string()]
        );
        // 没译出来的批次给空数组，前端据此显示「这一批没翻出来」
        assert_eq!(rows[1].translated.len(), 0);
        assert_eq!(rows[1].error_class.as_deref(), None);

        // 增量读：只拿 seq 更大的批次
        let tail = job_text(&conn, "j1", Some(0)).unwrap();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].seq, 1);
    }

    /// 内嵌译文按章选任务：翻下一章时，上一章的索引不能被整本书的“最新任务”覆盖。
    #[test]
    fn chapter_text_prefers_latest_job_that_completed_this_chapter() {
        let conn = conn_with_book("b1");
        let href = "href:c1.xhtml";
        add_chapter_job(&conn, "old", "b1", JobStatus::Completed, 10, "简体中文", href, true);
        // 更新的任务刚建、还没译完：不能让整章译文消失
        add_chapter_job(&conn, "new-empty", "b1", JobStatus::Running, 30, "简体中文", href, false);

        let got = chapter_text(
            &conn,
            "b1",
            href,
            Some("简体中文"),
            Some("prose"),
            Some("fluent"),
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(got.job_id, "old", "没有已完成批次的新任务不该顶掉旧译文");

        // 新任务译完第一批后接管
        add_chapter_job(&conn, "new", "b1", JobStatus::Running, 20, "简体中文", href, true);
        let got = chapter_text(&conn, "b1", href, Some("简体中文"), None, None, None)
            .unwrap()
            .unwrap();
        assert_eq!(got.job_id, "new");
    }

    /// 目标语言不同就是另一份译文：切到英文后内嵌不能继续显示旧中文。
    #[test]
    fn chapter_text_isolates_target_language() {
        let conn = conn_with_book("b1");
        let href = "href:c1.xhtml";
        add_chapter_job(&conn, "zh", "b1", JobStatus::Completed, 10, "简体中文", href, true);
        add_chapter_job(&conn, "en", "b1", JobStatus::Completed, 20, "English", href, true);

        let zh = chapter_text(&conn, "b1", href, Some("简体中文"), None, None, None)
            .unwrap()
            .unwrap();
        assert_eq!(zh.job_id, "zh");
        let en = chapter_text(&conn, "b1", href, Some("English"), None, None, None)
            .unwrap()
            .unwrap();
        assert_eq!(en.job_id, "en");
        // 不传配置时取最新
        let any = chapter_text(&conn, "b1", href, None, None, None, None)
            .unwrap()
            .unwrap();
        assert_eq!(any.job_id, "en");
    }

    #[test]
    fn chapter_text_ignores_failed_jobs_and_supports_since_seq() {
        let conn = conn_with_book("b1");
        let href = "href:c1.xhtml";
        add_chapter_job(&conn, "ok", "b1", JobStatus::Completed, 10, "简体中文", href, true);
        add_chapter_batch(&conn, "ok", 1, href, true);
        // 更晚但已失败：不能遮蔽已完成的那份
        add_chapter_job(&conn, "bad", "b1", JobStatus::Failed, 30, "简体中文", href, true);

        let got = chapter_text(
            &conn,
            "b1",
            href,
            Some("简体中文"),
            Some("prose"),
            Some("fluent"),
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(got.job_id, "ok");
        assert_eq!(got.batches.len(), 2);

        let tail = chapter_text(
            &conn,
            "b1",
            href,
            Some("简体中文"),
            Some("prose"),
            Some("fluent"),
            Some(0),
        )
        .unwrap()
        .unwrap();
        assert_eq!(tail.job_id, "ok");
        assert_eq!(tail.batches.len(), 1);
        assert_eq!(tail.batches[0].seq, 1);

        // 没有任务时返回 None，而不是报错
        assert!(chapter_text(&conn, "b1", "href:missing.xhtml", None, None, None, None)
            .unwrap()
            .is_none());
    }

    /* ---------------- 启动恢复（P1.2.4） ---------------- */

    fn seed_batch(conn: &Connection, job: &str, seq: i64, status: &str, attempts: i64) {
        conn.execute(
            "INSERT INTO translation_job_batches
               (job_id, seq, status, source_hash, source_text, attempts, updated_at)
             VALUES (?1, ?2, ?3, 'h', '[\"原文\"]', ?4, 0)",
            params![job, seq, status, attempts],
        )
        .unwrap();
    }

    #[test]
    fn recovery_requeues_interrupted_jobs_and_clears_tombstones() {
        let conn = conn_with_book("b1");
        add_job(&conn, "j1", "b1", JobStatus::Running, "h1");
        seed_batch(&conn, "j1", 0, "completed", 1);
        seed_batch(&conn, "j1", 1, "running", 1);
        seed_batch(&conn, "j1", 2, "running", 3);

        // 上个进程留下的墓碑
        add_job(&conn, "j2", "b1", JobStatus::Running, "h2");
        conn.execute(
            "UPDATE translation_jobs SET deleted_at = 1 WHERE id = 'j2'",
            [],
        )
        .unwrap();
        // 暂停的任务不该被恢复叫醒
        add_job(&conn, "j3", "b1", JobStatus::Paused, "h3");

        let report = recover_after_restart(&conn).unwrap();
        assert_eq!(report.tombstones, 1);
        assert_eq!(report.requeued, 1);
        assert_eq!(report.exhausted, 1);
        assert_eq!(report.jobs, 1);

        assert_eq!(read_status(&conn, "j1").unwrap(), JobStatus::Queued);
        // 次数没用完 → 回待办，重发一次
        let st: String = conn
            .query_row(
                "SELECT status FROM translation_job_batches WHERE job_id='j1' AND seq=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(st, "pending");
        // 次数用尽 → 判失败，不能再发第 4 次
        let (st, class): (String, String) = conn
            .query_row(
                "SELECT status, error_class FROM translation_job_batches
                  WHERE job_id='j1' AND seq=2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((st.as_str(), class.as_str()), ("failed", "retryable"));

        assert!(read_status(&conn, "j2").is_err(), "墓碑应当被清掉");
        assert_eq!(read_status(&conn, "j3").unwrap(), JobStatus::Paused);
    }

    #[test]
    fn recovery_is_idempotent() {
        let conn = conn_with_book("b1");
        add_job(&conn, "j1", "b1", JobStatus::Running, "h1");
        seed_batch(&conn, "j1", 0, "running", 1);
        recover_after_restart(&conn).unwrap();
        let second = recover_after_restart(&conn).unwrap();
        assert_eq!(second, RecoveryReport::default(), "第二遍什么也不该动");
    }

    #[test]
    fn a_batch_over_the_request_limit_is_rejected_at_creation() {
        // 一批一次请求是重试计数成立的前提：21 行会被拆成两次请求，共用一份 attempts
        let items: Vec<String> = (0..crate::translate::CHUNK + 1)
            .map(|i| format!("第{i}段"))
            .collect();
        let batch = NewBatch {
            chapter_ref: None,
            block_index: None,
            source_text: serde_json::to_string(&items).unwrap(),
        };
        let err = validate_new_batches(&[batch]).unwrap_err().to_string();
        assert!(err.contains("超过单次请求上限"), "实际错误：{err}");
    }

    /* ---------------- P1.2.5：删书闸门与恢复 ---------------- */

    #[test]
    fn book_gate_with_mixed_states_keeps_only_the_leased_job() {
        let conn = conn_with_book("b1");
        add_job(&conn, "q", "b1", JobStatus::Queued, "hq");
        add_job(&conn, "p", "b1", JobStatus::Paused, "hp");
        add_job(&conn, "r", "b1", JobStatus::Running, "hr");
        add_job(&conn, "f", "b1", JobStatus::Failed, "hf");

        // 只有持租约的那条参与「等等再删」；其余由命令层直接删
        let all = active_jobs_of_book(&conn, "b1").unwrap();
        // failed 是终态且没租约，不参与闸门；其余三条都在
        assert_eq!(all.len(), 3);
        // 只有持租约的那条需要等 worker；其余当场删
        let busy: Vec<String> = all
            .into_iter()
            .filter(|id| leases_with(&["r"]).contains_key(id))
            .collect();
        assert_eq!(busy, vec!["r".to_string()]);
        mark_deleting(&conn, &busy).unwrap();

        // 第二次调用不能因为墓碑而「看不见」它（上一版就是这里绕过闸门）
        let again = active_jobs_of_book(&conn, "b1").unwrap();
        assert_eq!(again.len(), 3);
        let at1: i64 = conn
            .query_row(
                "SELECT deleted_at FROM translation_jobs WHERE id = 'r'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        mark_deleting(&conn, &again).unwrap();
        let at2: i64 = conn
            .query_row(
                "SELECT deleted_at FROM translation_jobs WHERE id = 'r'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(at1, at2, "墓碑时间不该被重复置位覆盖");

        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM translation_jobs WHERE book_id = 'b1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 4, "闸门阶段谁都不能删行");
    }

    /// 两种合法交错都必须成立：要么 create 先、闸门看得见新任务；
    /// 要么闸门先、create 撞外键失败。绝不出现「创建成功又被静默级联」。
    #[test]
    fn create_and_book_gate_never_silently_cascade() {
        for round in 0..20 {
            let conn = std::sync::Arc::new(std::sync::Mutex::new(conn_with_book("b1")));
            let runtime = std::sync::Arc::new(JobRuntime::new());
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));

            let a_conn = std::sync::Arc::clone(&conn);
            let a_runtime = std::sync::Arc::clone(&runtime);
            let a_barrier = std::sync::Arc::clone(&barrier);
            let creator = std::thread::spawn(move || {
                a_barrier.wait();
                let leases = a_runtime.lifecycle.lock();
                let c = a_conn.lock().unwrap();
                create(
                    &c,
                    &leases,
                    input("b1", "简体中文", vec![batch(r#"["x"]"#)]),
                )
                .map(|o| o.created)
                .ok()
            });

            let b_conn = std::sync::Arc::clone(&conn);
            let b_runtime = std::sync::Arc::clone(&runtime);
            let b_barrier = std::sync::Arc::clone(&barrier);
            let deleter = std::thread::spawn(move || {
                b_barrier.wait();
                let leases = b_runtime.lifecycle.lock();
                let c = b_conn.lock().unwrap();
                let active = active_jobs_of_book(&c, "b1").unwrap();
                if active.is_empty() {
                    c.execute("DELETE FROM books WHERE id = 'b1'", []).unwrap();
                    true
                } else {
                    for job in &active {
                        if leases.contains_key(job) {
                            mark_deleting(&c, std::slice::from_ref(job)).unwrap();
                        } else {
                            c.execute("DELETE FROM translation_jobs WHERE id = ?1", [job])
                                .unwrap();
                        }
                    }
                    // 本次绝不删书；前端重试一次才删（设计 5.1.2 的两步）
                    false
                }
            });

            let created = creator.join().unwrap();
            let book_deleted = deleter.join().unwrap();
            assert!(
                !(created == Some(true) && book_deleted),
                "第 {round} 轮：创建成功又被静默级联"
            );
        }
    }

    /// 崩溃在「译文写完但状态还没提交」：恢复后回待办，已写的文本与 attempts 都保留。
    #[test]
    fn recovery_preserves_text_written_before_the_crash() {
        let conn = conn_with_book("b1");
        add_job(&conn, "j1", "b1", JobStatus::Running, "h1");
        seed_batch(&conn, "j1", 0, "running", 2);
        conn.execute(
            "UPDATE translation_job_batches SET translated_text = '[\"甲\"]'
              WHERE job_id = 'j1' AND seq = 0",
            [],
        )
        .unwrap();

        let report = recover_after_restart(&conn).unwrap();
        assert_eq!(report.requeued, 1);
        let (status, attempts, text): (String, i64, Option<String>) = conn
            .query_row(
                "SELECT status, attempts, translated_text FROM translation_job_batches
                  WHERE job_id = 'j1' AND seq = 0",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "pending");
        assert_eq!(attempts, 2, "已经计入的请求数不能因为崩溃清零");
        assert_eq!(text.as_deref(), Some(r#"["甲"]"#), "已写的译文不能被抹掉");
    }

    #[test]
    fn clearing_the_cache_does_not_touch_job_results() {
        let conn = conn_with_book("b1");
        add_job(&conn, "j1", "b1", JobStatus::Completed, "h1");
        seed_batch(&conn, "j1", 0, "completed", 1);
        conn.execute(
            "UPDATE translation_job_batches SET translated_text = '[\"甲\"]'
              WHERE job_id = 'j1'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO translation_cache
               (src_hash, src_lang, tgt_lang, provider, prompt_version, kind, mode,
                target, created_at)
             VALUES ('h', '', '简体中文', 'ep2|x|local', 2, 'prose', 'fluent', '甲', 0)",
            [],
        )
        .unwrap();

        conn.execute("DELETE FROM translation_cache", []).unwrap();

        let (status, text): (String, Option<String>) = conn
            .query_row(
                "SELECT status, translated_text FROM translation_job_batches WHERE job_id = 'j1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "completed");
        assert_eq!(text.as_deref(), Some(r#"["甲"]"#));
    }

    #[test]
    fn concurrency_defaults_to_one_and_clamps() {
        let rt = JobRuntime::new();
        assert_eq!(rt.max_concurrency(), 1, "默认必须串行，本机模型并发只会抢显存");
        rt.set_max_concurrency(0);
        assert_eq!(rt.max_concurrency(), 1);
        rt.set_max_concurrency(99);
        assert_eq!(rt.max_concurrency(), MAX_CONCURRENCY);
    }
}
