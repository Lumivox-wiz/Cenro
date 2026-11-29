//! 翻译任务的数据层。
//!
//! P1.2.1 落了建表语句（在 `db::SCHEMA` 里）与**配置身份**（[`config_hash`]）。
//! P1.2.2 加**状态机**：六态、四种用户动作的合法起点、批次不变式。
//! 命令层与生命周期锁是 P1.2.3，worker 是 P1.2.4。
//!
//! 为什么配置身份要单独算：任务表的唯一索引里有 `config_hash`，
//! 目的是「同一本书、同一范围、同一份配置，同时只能有一个活跃任务」。
//! 这里算错的两个方向都有代价——算宽了，用户换目标语言会被无理由挡住；
//! 算窄了，同一章被翻两遍、结果两份。

// P1.2.1/P1.2.2 只落结构与规则，消费者（命令层 P1.2.3、worker P1.2.4）还没接上来，
// 所以这一模块在生产构建里暂时是「死代码」。**P1.2.3 接上 `create` 时删掉这行**，
// 让 dead_code 恢复成真实信号——它挡住过不少「以为在用、其实没人调」的函数。
#![allow(dead_code)]

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{AppError, Result};
use crate::translate::{endpoint_key, TranslateConfig, PROMPT_VERSION};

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
    pub fn is_active(self) -> bool {
        matches!(
            self,
            JobStatus::Queued | JobStatus::Running | JobStatus::Paused
        )
    }

    /// 终态：不会再自己动，也不接受任何动作（重来就是新建任务）。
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
#[derive(Debug, Clone)]
pub struct NewBatch<'a> {
    /// 'href:...' 或 'txt:12000-18400'，导出时定位用
    pub chapter_ref: Option<&'a str>,
    /// 该批在本章内的起始块序号
    pub block_index: Option<i64>,
    /// 整批原文，JSON 字符串数组（与请求体同形）
    pub source_text: &'a str,
}

/// 创建前的校验。`total_batches` 就是 `batches.len()`，所以「空任务」在这里被拒。
///
/// 校验放在建任务之前，而不是让 worker 跑到一半发现第 7 批是空的：
/// 那时用户已经等了十几分钟，错误还只能显示成「有一批失败了」。
pub fn validate_new_batches(batches: &[NewBatch<'_>]) -> Result<()> {
    if batches.is_empty() {
        return Err(AppError::Other("这个范围里没有可翻译的文本".to_string()));
    }
    for (i, batch) in batches.iter().enumerate() {
        let items = parse_text_array(batch.source_text)
            .map_err(|e| AppError::Other(format!("第 {} 批的原文有问题：{e}", i + 1)))?;
        if items.is_empty() {
            return Err(AppError::Other(format!("第 {} 批是空的", i + 1)));
        }
    }
    Ok(())
}

/// 一批译文写回前的校验：与原文**等长**，且每项都是字符串。
///
/// 模型最常见的两种坏输出——少一条、多一条——都在这里拦住。少一条会让后面所有行的
/// 对应关系错位（第 3 段的译文贴到第 4 段上），比整批失败难查得多。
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
        let empty = NewBatch {
            chapter_ref: None,
            block_index: None,
            source_text: "[]",
        };
        assert!(validate_new_batches(&[empty])
            .unwrap_err()
            .to_string()
            .contains("第 1 批是空的"));

        let not_array = NewBatch {
            chapter_ref: None,
            block_index: None,
            source_text: "hello",
        };
        assert!(validate_new_batches(&[not_array]).is_err());

        let mixed = NewBatch {
            chapter_ref: Some("href:c1.xhtml"),
            block_index: Some(0),
            source_text: r#"["ok", 42]"#,
        };
        assert!(validate_new_batches(&[mixed]).is_err());
    }

    #[test]
    fn plan_accepts_wellformed_batches() {
        let batches = [
            NewBatch {
                chapter_ref: Some("href:c1.xhtml"),
                block_index: Some(0),
                source_text: r#"["第一段","第二段"]"#,
            },
            NewBatch {
                chapter_ref: Some("href:c2.xhtml"),
                block_index: Some(0),
                source_text: r#"["第三段"]"#,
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
}
