//! 翻译任务的执行器：单线程、进程内唯一。
//!
//! 这一层只做「取任务 → 逐批发请求 → 写回结果」，所有状态规则都在 `jobs.rs`。
//! 之所以要拆开：`jobs.rs` 是纯数据层（拿 `&Connection` 干活，好测），
//! 而这里是唯一会阻塞几十秒的地方。混在一起，单元测试就会被网络拖住。
//!
//! 三条定死的选择（设计第三节）：
//!
//! 1. **单 worker 串行**。7B 本地模型并发两路只会互相抢显存，输出质量还随上下文竞争下降。
//!    多任务排队，不并行。
//! 2. **锁粒度 = 一次读写**。网络请求期间数据库必须是放开的——否则一章 15 批跑起来，
//!    书架、进度、标注全都拿不到锁。这是整个设计的第一约束。
//! 3. **在途请求允许跑完**。已经发出去的 socket 读中断不了（`reqwest::blocking`），
//!    结果丢弃比中断更省事：批次的 `attempts` 已经记过账，重发也不会超限。
//!
//! 取消与暂停只到**批次边界**，最坏等一个 90 秒的超时。这一点写进文档了，
//! 不要在外面宣传成「立即停止」。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::jobs::{self, JobControl, JobRuntime, JobStatus, LeaseGuard, WorkerState, WorkerStatus};
use crate::translate::{self, FailureClass, TranslateConfig};

/// 事件名。前端 `listen("translate-job")` 与它对应（P1.4 接线）。
pub const EVENT_NAME: &str = "translate-job";

/// 一个批次一个自动周期内最多发几次请求（首发 1 + 自动重试 2）。
/// 与设计 6.2 的数字一致；改这里就要改文档，两处对不上会让「最多 3 次」变成一句空话。
const MAX_ATTEMPTS: i64 = 3;

/// 队列空时的轮询间隔。`create` / `resume` 会主动叫醒 worker，这个间隔只是兜底
/// （比如另一个进程写了库，或者叫醒信号恰好落在两次检查之间）。
const IDLE_POLL: Duration = Duration::from_secs(30);

/// 进度事件。**不携带译文**：它只用来推进度条，正文走 `get_translation_job`。
///
/// 为什么不带：一章 15 批、每批 20 行，一次事件塞 1.8 MB 会让 IPC 成为新的瓶颈，
/// 而前端此刻只需要知道「第几批好了」。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct JobEvent {
    /// `halted` 时可能没有（停机发生在取任务之前）
    pub job_id: Option<String>,
    /// queued / running / paused / cancelled / completed / failed / deleted / halted
    pub status: String,
    pub total: i64,
    pub completed: i64,
    pub failed: i64,
    /// 刚处理完的批次序号。只有批次级事件有
    pub seq: Option<i64>,
    pub message: Option<String>,
}

/// 事件出口。抽成 trait 是为了让测试能用一个收集器接住事件——
/// 直接依赖 `AppHandle` 的话，执行器的每条路径都得跑起一个 Tauri 应用才能测。
pub trait EventSink: Send + Sync {
    fn emit(&self, event: &JobEvent);
}

impl EventSink for tauri::AppHandle {
    fn emit(&self, event: &JobEvent) {
        if let Err(e) = tauri::Emitter::emit(self, EVENT_NAME, event.clone()) {
            crate::logging::warn("translate", format!("进度事件发不出去：{e}"));
        }
    }
}

/// 停机原因。只有两种情况会停：数据库写不进去，或者程序自己的 bug。
#[derive(Debug, Clone)]
struct Halt {
    reason: &'static str,
    message: String,
}

impl Halt {
    fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Halt {
            reason,
            message: message.into(),
        }
    }

    fn db(e: &rusqlite::Error) -> Self {
        // 只记错误码与 SQL 摘要，不记正文：日志会被用户贴到 issue 里
        Halt::new("database_write_failed", format!("数据库写入失败：{e}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tick {
    /// 跑了一个任务（或尝试过，但状态被用户抢先改了）
    Worked,
    /// 队列空
    Idle,
    /// worker 已停，不再取任务
    Halted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wake {
    Timeout,
    Signalled,
    Cancelled,
    Paused,
}

/// 退避表。测试用毫秒级，生产用秒级——不是为了让测试好看，
/// 是因为「重试策略」与「等待多久」是两件事，测试要验的是前者。
#[derive(Debug, Clone, Copy)]
struct Backoff {
    retryable: [Duration; 2],
    rate_limited: [Duration; 2],
}

impl Default for Backoff {
    fn default() -> Self {
        Backoff {
            retryable: [Duration::from_secs(2), Duration::from_secs(6)],
            rate_limited: [Duration::from_secs(10), Duration::from_secs(30)],
        }
    }
}

pub struct JobWorker {
    db: Arc<Mutex<Connection>>,
    runtime: Arc<JobRuntime>,
    sink: Arc<dyn EventSink>,
    /// `config_json` 里没有 Key，每批都从系统凭据补一次
    data_dir: PathBuf,
    backoff: Backoff,
}

impl JobWorker {
    pub fn new(
        db: Arc<Mutex<Connection>>,
        runtime: Arc<JobRuntime>,
        sink: Arc<dyn EventSink>,
        data_dir: PathBuf,
    ) -> Self {
        JobWorker {
            db,
            runtime,
            sink,
            data_dir,
            backoff: Backoff::default(),
        }
    }

    /// 起一组后台线程（上限见 [`crate::jobs::MAX_CONCURRENCY`]）。
    ///
    /// 线程随进程一起结束——没有「优雅停机」这一说：在途请求打断不了，
    /// 而状态全在库里，下次启动的恢复会接着跑。实际同时跑几个任务由
    /// `JobRuntime::max_concurrency()` 决定，默认 1，线程多也不代表并发高。
    pub fn spawn(worker: Arc<JobWorker>) -> std::io::Result<Vec<std::thread::JoinHandle<()>>> {
        let mut handles = Vec::with_capacity(crate::jobs::MAX_CONCURRENCY);
        for i in 0..crate::jobs::MAX_CONCURRENCY {
            let w = Arc::clone(&worker);
            handles.push(
                std::thread::Builder::new()
                    .name(format!("translate-worker-{i}"))
                    .spawn(move || w.run_forever())?,
            );
        }
        Ok(handles)
    }

    fn run_forever(&self) {
        loop {
            if self.runtime.is_halted() {
                return;
            }
            // 先记代数再查库：反过来的话，「查完没活 → 用户新建任务 → 才开始等」
            // 这一次通知会丢，新任务得等满一个轮询周期
            let generation = self.runtime.generation();
            match self.tick() {
                Tick::Worked => continue,
                Tick::Idle => {
                    // 空闲态要显式写回：上一轮跑完任务后 health 还停在 running，
                    // 用户查状态会以为有任务在跑。多 worker 下还有别人在跑时保持 running。
                    self.runtime.refresh_idle();
                    self.runtime.wait_since(generation, IDLE_POLL);
                }
                Tick::Halted => return,
            }
        }
    }

    /// 取一个任务并跑到它交出控制权（完成 / 失败 / 暂停 / 取消 / 被删）。
    ///
    /// 单独暴露是为了测试：测试直接调它，不用等 30 秒的轮询，也不用起线程。
    fn tick(&self) -> Tick {
        if self.runtime.is_halted() {
            return Tick::Halted;
        }
        // 没有空位就不查库：多 worker 共用同一个并发上限
        if self.runtime.active_jobs() >= self.runtime.max_concurrency() {
            return Tick::Idle;
        }

        let job_id = match self.db(|c| pick_queued(c)) {
            Ok(Some(id)) => id,
            Ok(None) => return Tick::Idle,
            Err(h) => return self.halt(None, h),
        };

        /*
         * 抢占 + 登记租约 + 登记控制块，**必须在同一个生命周期临界区里**。
         *
         * 分开做的话，中间那一瞬数据库已经是 running、租约还没有：
         * `delete` 判空租约 → 硬删 → worker 接着往一个不存在的任务里写。
         * `create` 同理，会把墓碑清掉。
         */
        let control = Arc::new(JobControl::new());
        let claimed = {
            let mut leases = self.runtime.lifecycle.lock();
            // 两个线程可能同时通过上面的快速检查，抢之前再确认一次
            if leases.len() >= self.runtime.max_concurrency() {
                return Tick::Idle;
            }
            match self.db(|c| claim(c, &job_id)) {
                Ok(1) => {
                    /*
                     * 测试专用交错点：数据库已经是 running、租约还没登记。
                     * 真实命令拿的是同一把生命周期锁，不可能观察到这个瞬间；
                     * 但只有把这一瞬钉住，才能证明「命令会阻塞在锁上而不是硬删任务」。
                     * 生产构建里是空函数，多一点调用开销都没有。
                     */
                    #[cfg(test)]
                    after_claim_hook(&job_id);
                    leases.insert(job_id.clone(), Instant::now());
                    self.runtime.install_control(&job_id, Arc::clone(&control));
                    true
                }
                // 0 行 = 用户在这两步之间暂停/取消/删除了它。放弃，不报错
                Ok(_) => false,
                Err(h) => {
                    drop(leases);
                    return self.halt(None, h);
                }
            }
        };
        if !claimed {
            return Tick::Worked;
        }

        // 从这里开始，无论走哪条路径（含 `?` 早退）租约都会释放
        let _hold = HoldGuard::new(Arc::clone(&self.runtime), &job_id);

        self.runtime.set_status(WorkerStatus {
            state: WorkerState::Running,
            job_id: Some(job_id.clone()),
            reason: None,
            message: None,
        });
        if let Err(h) = self.emit_state(&job_id, None, None) {
            return self.halt(Some(&job_id), h);
        }

        let outcome = self.run_job(&job_id, &control);
        // 先释放自己的租约，再刷新健康态；否则 refresh_idle 会把自己也算成「还在跑」
        drop(_hold);
        match outcome {
            Ok(()) => {
                // 别的 worker 可能还在跑，不能直接写 idle
                self.runtime.refresh_idle();
                Tick::Worked
            }
            Err(h) => self.halt(Some(&job_id), h),
        }
    }

    fn run_job(&self, job_id: &str, control: &JobControl) -> std::result::Result<(), Halt> {
        loop {
            /*
             * 每一批开始前都重新读库，不信任内存里的旗子。
             *
             * 旗子会丢（命令在 worker 登记控制块之前就落了库），
             * 而数据库状态不会——这才是「用户点了暂停」的可靠来源。
             */
            let Some((status, deleted)) = self.db(|c| read_gate(c, job_id))? else {
                // 行没了。只可能是上一条路径自己删的，正常退出
                return Ok(());
            };
            if deleted {
                // 墓碑：worker 自己删自己，行永远不在 worker 背后消失
                self.db(|c| {
                    c.execute(
                        "DELETE FROM translation_jobs WHERE id = ?1",
                        params![job_id],
                    )
                    .map(|_| ())
                })?;
                self.emit_deleted(job_id);
                return Ok(());
            }
            if control.cancel_requested() || status == JobStatus::Cancelled.as_str() {
                self.close(job_id, JobStatus::Cancelled, None)?;
                return Ok(());
            }
            if control.pause_requested() || status == JobStatus::Paused.as_str() {
                self.close(job_id, JobStatus::Paused, None)?;
                return Ok(());
            }
            if status == JobStatus::Queued.as_str() {
                /*
                 * 用户在我们还跑着的时候点了「继续」（暂停后十秒内又恢复）。
                 *
                 * 库里的状态已经被命令层改回 `queued`，但租约还在我们手上——
                 * 这时候退出会让任务停在「排队中」，要等下一个 tick 重新抢。
                 * 直接把它提回 `running` 接着跑：状态与事实一致，少一次反复。
                 */
                self.db(|c| reclaim(c, job_id))?;
            }

            let Some(batch) = self.db(|c| pick_batch(c, job_id))? else {
                self.finish(job_id)?;
                return Ok(());
            };

            let cfg = self.load_config(job_id)?;
            let srcs = parse_texts(&batch.source_text)?;

            /*
             * **先查缓存，再决定要不要发请求。**
             *
             * 缓存是加速层：同一配置下重复翻同一章、取消后重建、失败后新建任务，
             * 都不该把已经翻过的段落再烧一遍推理。命中缓存不递增 `attempts`——
             * 那记的是「发过几次请求」，没发就不算。
             */
            let (hits, misses) = self.db(|c| Ok(translate::cache_lookup(c, &cfg, &srcs)))?;
            if misses.is_empty() {
                // 先把批次提到 running，但不消耗尝试次数
                if self.db(|c| begin_cached(c, job_id, batch.seq))? == 0 {
                    continue;
                }
                let texts: Vec<String> = hits.into_iter().map(|h| h.unwrap_or_default()).collect();
                let payload = serde_json::to_string(&texts)
                    .map_err(|e| Halt::new("internal", format!("译文序列化失败：{e}")))?;
                if let Err(e) = jobs::validate_translated(&batch.source_text, &payload) {
                    self.db(|c| fail_batch(c, job_id, batch.seq, "fatal", &e.to_string()))?;
                    self.emit_state(job_id, Some(batch.seq), None)?;
                    continue;
                }
                let written = self.db(|c| complete_batch(c, job_id, batch.seq, &payload))?;
                if written {
                    self.emit_state(job_id, Some(batch.seq), None)?;
                }
                continue;
            }

            /*
             * 发送**之前**就把这一笔记上。
             *
             * 如果按「失败后再 +1」，进程在请求途中被强杀时这次请求既没成功也没失败，
             * 计数没动；恢复后重发、再崩、再重发……「最多 3 次」在崩溃这条路径上就是空话。
             * 发送前自增之后，不管你杀进程还是拔电源，这一笔都已经在库里。
             */
            let started = self.db(|c| begin_attempt(c, job_id, batch.seq))?;
            if started == 0 {
                // 次数已用尽（恢复后可能撞上）：不再发送，按失败处理
                self.db(|c| {
                    c.execute(
                        "UPDATE translation_job_batches
                            SET status = 'failed', error_class = COALESCE(error_class, 'retryable'),
                                last_error = '请求次数已用尽', updated_at = ?1
                          WHERE job_id = ?2 AND seq = ?3",
                        params![now_secs(), job_id, batch.seq],
                    )
                    .map(|_| ())
                })?;
                continue;
            }
            let attempts: i64 = self.db(|c| batch_attempts(c, job_id, batch.seq))?;

            let miss_texts: Vec<String> = misses.iter().map(|&i| srcs[i].clone()).collect();

            // 网络请求：全程不持任何锁
            match translate::translate_strict(&cfg, &miss_texts) {
                Ok(out) => {
                    let mut full: Vec<String> = hits
                        .into_iter()
                        .map(|h| h.unwrap_or_default())
                        .collect();
                    for (slot, &idx) in misses.iter().enumerate() {
                        full[idx] = out.texts.get(slot).cloned().unwrap_or_default();
                    }

                    let payload = serde_json::to_string(&full)
                        .map_err(|e| Halt::new("internal", format!("译文序列化失败：{e}")))?;
                    /*
                     * 等长校验放在写库之前。
                     *
                     * `translate_strict` 已经按原文长度补齐过，正常不会不等；留着这一步是因为
                     * 它是「第 3 段的译文贴到第 4 段上」这类错误的唯一天然拦截点——
                     * 那种错误在界面上完全看不出来，只会让整章译文串行。
                     */
                    if let Err(e) = jobs::validate_translated(&batch.source_text, &payload) {
                        self.db(|c| fail_batch(c, job_id, batch.seq, "fatal", &e.to_string()))?;
                        self.emit_state(job_id, Some(batch.seq), None)?;
                        continue;
                    }
                    let written = self.db(|c| complete_batch(c, job_id, batch.seq, &payload))?;
                    if !written {
                        // 任务在这期间被删了：结果丢弃，下一轮开头看见墓碑自删
                        continue;
                    }
                    // 缓存写在事务外，且失败只记不报（设计 6.4）。只写新翻的部分。
                    let pairs: Vec<(String, String)> = misses
                        .iter()
                        .map(|&idx| (srcs[idx].clone(), full[idx].clone()))
                        .filter(|(_, dst)| !dst.trim().is_empty())
                        .collect();
                    self.cache_best_effort(&cfg, &pairs);
                    self.emit_state(job_id, Some(batch.seq), None)?;
                }
                Err(f) => {
                    self.db(|c| fail_batch(c, job_id, batch.seq, f.class.as_str(), &f.message))?;
                    self.emit_state(job_id, Some(batch.seq), None)?;

                    if f.class != FailureClass::Fatal && attempts < MAX_ATTEMPTS {
                        let wait = self.wait_for(f.class, attempts, f.retry_after);
                        match self.sleep(wait, control) {
                            Wake::Cancelled | Wake::Paused => continue,
                            Wake::Timeout | Wake::Signalled => continue,
                        }
                    }
                    // 不重试：这一批已是 failed，后续 pick 不会再选它，继续下一批
                }
            }
        }
    }

    /// 没有待办批次了：决定这个任务是完成还是失败。
    ///
    /// **判定用查询，不用计数器**。计数器与事实是两份真相，写库失败或重跑一次就会漂移，
    /// 而任务的批次数量很少，`COUNT` 的代价可以忽略。
    fn finish(&self, job_id: &str) -> std::result::Result<(), Halt> {
        let (pending, running, failed) = self.db(|c| counts(c, job_id))?;
        if pending > 0 || running > 0 {
            // 走到这里说明「没有可选的批次」与「还有未完的批次」同时成立，
            // 只可能是我们自己写坏了。停在这里比空转好。
            return Err(Halt::new(
                "internal",
                format!("任务还有 {pending} 批待办、{running} 批在途，却选不出可执行的批次"),
            ));
        }
        if failed > 0 {
            let class = self
                .db(|c| first_failed_class(c, job_id))?
                .unwrap_or_else(|| "fatal".to_string());
            self.close(
                job_id,
                JobStatus::Failed,
                Some((class, format!("{failed} 批没能翻完，已完成的译文都保留"))),
            )?;
        } else {
            self.close(job_id, JobStatus::Completed, None)?;
        }
        Ok(())
    }

    /// 收尾。条件里带 `AND status='running'`：用户在这之前点的暂停/取消不会被覆盖。
    fn close(
        &self,
        job_id: &str,
        status: JobStatus,
        err: Option<(String, String)>,
    ) -> std::result::Result<(), Halt> {
        let (class, message) = err.unwrap_or_default();
        let now = now_secs();
        let class = if class.is_empty() { None } else { Some(class) };
        let message = if message.is_empty() {
            None
        } else {
            Some(message)
        };
        self.db(|c| {
            c.execute(
                "UPDATE translation_jobs
                    SET status = ?1, finished_at = ?2, updated_at = ?2,
                        error_class = ?3, last_error = ?4
                  WHERE id = ?5 AND status = 'running'",
                params![status.as_str(), now, class, message, job_id],
            )
            .map(|_| ())
        })?;
        // 事件里的状态从库里重读：用户可能已经抢先改过，我们这一笔落空了
        self.emit_state(job_id, None, None)
    }

    fn wait_for(&self, class: FailureClass, attempts: i64, retry_after: Option<u64>) -> Duration {
        // attempts 是「已发出的请求数」，第 1 次失败后取表里的第 0 格
        let idx = (attempts - 1).clamp(0, 1) as usize;
        match class {
            FailureClass::RateLimited => retry_after
                .map(|s| Duration::from_secs(s.min(120)))
                .unwrap_or(self.backoff.rate_limited[idx]),
            _ => self.backoff.retryable[idx],
        }
    }

    /// 可被打断的等待。暂停/取消/新任务都会叫醒它，所以用户不用等满 6 秒。
    fn sleep(&self, dur: Duration, control: &JobControl) -> Wake {
        let deadline = Instant::now() + dur;
        loop {
            if control.cancel_requested() {
                return Wake::Cancelled;
            }
            if control.pause_requested() {
                return Wake::Paused;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Wake::Timeout;
            }
            if self.runtime.wait_for(left) {
                return Wake::Signalled;
            }
        }
    }

    fn cache_best_effort(&self, cfg: &TranslateConfig, pairs: &[(String, String)]) {
        let Ok(conn) = self.db.lock() else {
            // 中毒：租约表能救，缓存不值得冒险
            return;
        };
        let n = translate::cache_store(&conn, cfg, pairs);
        if n == 0 && !pairs.is_empty() {
            crate::logging::warn("translate", "译文缓存一条都没写进去（不影响任务）");
        }
    }

    fn load_config(&self, job_id: &str) -> std::result::Result<TranslateConfig, Halt> {
        let conn = match self.db.lock() {
            Ok(c) => c,
            Err(e) => e.into_inner(),
        };
        jobs::config_of(&conn, job_id, &self.data_dir)
            .map_err(|e| Halt::new("config", format!("任务的配置快照读不出来：{e}")))
    }

    /* ---------------- 事件 ---------------- */

    fn emit_state(
        &self,
        job_id: &str,
        seq: Option<i64>,
        message: Option<String>,
    ) -> std::result::Result<(), Halt> {
        let snap = self.db(|c| snapshot(c, job_id))?;
        let Some((status, total, completed, failed)) = snap else {
            self.emit_deleted(job_id);
            return Ok(());
        };
        self.sink.emit(&JobEvent {
            job_id: Some(job_id.to_string()),
            status,
            total,
            completed,
            failed,
            seq,
            message,
        });
        Ok(())
    }

    fn emit_deleted(&self, job_id: &str) {
        self.sink.emit(&JobEvent {
            job_id: Some(job_id.to_string()),
            status: "deleted".into(),
            total: 0,
            completed: 0,
            failed: 0,
            seq: None,
            message: None,
        });
    }

    fn halt(&self, job_id: Option<&str>, halt: Halt) -> Tick {
        crate::logging::warn(
            "translate",
            format!("翻译任务停机（{}）：{}", halt.reason, halt.message),
        );
        // 让所有 worker 都停下：数据库坏了，别的线程继续跑也只会再撞一次
        self.runtime.mark_halted();
        self.runtime.set_status(WorkerStatus {
            state: WorkerState::Halted,
            job_id: job_id.map(|s| s.to_string()),
            reason: Some(halt.reason.to_string()),
            message: Some(halt.message.clone()),
        });
        self.sink.emit(&JobEvent {
            job_id: job_id.map(|s| s.to_string()),
            status: "halted".into(),
            total: 0,
            completed: 0,
            failed: 0,
            seq: None,
            message: Some(halt.message),
        });
        Tick::Halted
    }

    /* ---------------- 数据库访问 ---------------- */

    /// 一次读写一个锁。**瞬时失败重试，不可恢复错误直接停机。**
    ///
    /// `SQLITE_BUSY` / `SQLITE_LOCKED` 是「另一个连接正在写」，等一会儿就好；
    /// 而 `FULL` / `IOERR` / `READONLY` / `CORRUPT` 意味着**写不进去**——
    /// 这时「把任务标成 failed」这种补救同样写不进去，能做的只有停下并说清楚。
    fn db<T>(
        &self,
        f: impl Fn(&Connection) -> rusqlite::Result<T>,
    ) -> std::result::Result<T, Halt> {
        const DELAYS: [u64; 3] = [50, 200, 500];
        for (i, ms) in DELAYS.iter().enumerate() {
            let guard = match self.db.lock() {
                Ok(g) => g,
                // 中毒：连接本身没被写坏，继续用比让整个翻译功能罢工好
                Err(e) => e.into_inner(),
            };
            match f(&guard) {
                Ok(v) => return Ok(v),
                Err(e) => {
                    let transient = is_transient(&e);
                    drop(guard);
                    if transient && i + 1 < DELAYS.len() {
                        std::thread::sleep(Duration::from_millis(*ms));
                        continue;
                    }
                    if transient {
                        return Err(Halt::new(
                            "database_busy",
                            "数据库一直被占用，翻译已暂停。稍后重开应用即可从断点继续。",
                        ));
                    }
                    return Err(Halt::db(&e));
                }
            }
        }
        unreachable!("循环里每条分支都 return 或 continue")
    }
}

/// 租约 + 控制块的 RAII 包装。
///
/* ---------------- 测试交错点 ---------------- */

/*
 * **thread_local，不是全局 static。**
 * 并行测试里几乎所有 fixture 都用 `j1` 当 id；全局钩子会让一条测试把 Barrier
 * 插进另一条测试的抢占路径，表现是整个 test binary 卡死（踩过一次）。
 * 线程局部天然隔离，钩子只在设置它的那条测试线程里生效。
 */
#[cfg(test)]
struct ClaimHook {
    job_id: String,
    f: Box<dyn Fn()>,
}

#[cfg(test)]
std::thread_local! {
    static AFTER_CLAIM: std::cell::RefCell<Option<ClaimHook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_after_claim_hook(job_id: &str, f: impl Fn() + 'static) {
    AFTER_CLAIM.with(|slot| {
        *slot.borrow_mut() = Some(ClaimHook {
            job_id: job_id.to_string(),
            f: Box::new(f),
        });
    });
}

#[cfg(test)]
pub(crate) fn clear_after_claim_hook(job_id: &str) {
    AFTER_CLAIM.with(|slot| {
        if slot.borrow().as_ref().is_some_and(|h| h.job_id == job_id) {
            *slot.borrow_mut() = None;
        }
    });
}

#[cfg(test)]
fn after_claim_hook(job_id: &str) {
    AFTER_CLAIM.with(|slot| {
        if let Some(hook) = slot.borrow().as_ref().filter(|h| h.job_id == job_id) {
            (hook.f)();
        }
    });
}

/// `LeaseGuard` 只负责租约；控制块是这一层加的，所以两者一起在 `Drop` 里清掉。
/// 少清一样的话，用户会看到「这个任务永远显示正在收尾」。
struct HoldGuard {
    runtime: Arc<JobRuntime>,
    id: String,
    _lease: LeaseGuard,
}

impl HoldGuard {
    fn new(runtime: Arc<JobRuntime>, id: &str) -> Self {
        let lease = LeaseGuard::hold(Arc::clone(&runtime.lifecycle), id);
        HoldGuard {
            runtime,
            id: id.to_string(),
            _lease: lease,
        }
    }
}

impl Drop for HoldGuard {
    fn drop(&mut self) {
        self.runtime.drop_control(&self.id);
    }
}

/* ---------------- SQL ---------------- */

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn is_transient(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(err, _)
            if matches!(
                err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

fn pick_queued(conn: &Connection) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT id FROM translation_jobs
          WHERE status = 'queued' AND deleted_at IS NULL
          ORDER BY created_at, id LIMIT 1",
        [],
        |r| r.get(0),
    )
    .optional()
}

fn claim(conn: &Connection, id: &str) -> rusqlite::Result<usize> {
    conn.execute(
        // 条件里带 status='queued'：用户刚点的暂停/取消在 SQL 里就已经赢了，
        // 不需要「检查旗子 → 再写」那种会漏的时序
        "UPDATE translation_jobs
            SET status = 'running', started_at = COALESCE(started_at, ?1), updated_at = ?1
          WHERE id = ?2 AND status = 'queued' AND deleted_at IS NULL",
        params![now_secs(), id],
    )
}

fn read_gate(conn: &Connection, id: &str) -> rusqlite::Result<Option<(String, bool)>> {
    conn.query_row(
        "SELECT status, deleted_at IS NOT NULL FROM translation_jobs WHERE id = ?1",
        params![id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
    )
    .optional()
}

/// 被用户「继续」的任务仍在 worker 手里时，把状态提回 `running`。
fn reclaim(conn: &Connection, id: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE translation_jobs SET status = 'running', updated_at = ?1
          WHERE id = ?2 AND status = 'queued' AND deleted_at IS NULL",
        params![now_secs(), id],
    )
}

struct BatchRow {
    seq: i64,
    source_text: String,
}

fn pick_batch(conn: &Connection, job_id: &str) -> rusqlite::Result<Option<BatchRow>> {
    conn.query_row(
        // fatal 不在其中：401/404 自动重试只会再撞一次，只有用户点「重试」才回 pending
        "SELECT seq, source_text FROM translation_job_batches
          WHERE job_id = ?1
            AND (status = 'pending'
                 OR (status = 'failed'
                     AND error_class IN ('retryable', 'rate_limited')
                     AND attempts < 3))
          ORDER BY seq LIMIT 1",
        params![job_id],
        |r| {
            Ok(BatchRow {
                seq: r.get(0)?,
                source_text: r.get(1)?,
            })
        },
    )
    .optional()
}

fn begin_attempt(conn: &Connection, job_id: &str, seq: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE translation_job_batches
            SET attempts = attempts + 1, status = 'running', updated_at = ?1
          WHERE job_id = ?2 AND seq = ?3 AND attempts < 3",
        params![now_secs(), job_id, seq],
    )
}

/// 缓存全命中时的“抢占”：把批次从 pending（或可重试的 failed）提到 running，
/// **不递增 attempts**——那一列记的是「发过几次请求」，没发就不算。
/// 不先做这一步，`complete_batch` 的 `WHERE status='running'` 会一直落空，
/// 同一批会被反复选中。
fn begin_cached(conn: &Connection, job_id: &str, seq: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE translation_job_batches
            SET status = 'running', updated_at = ?1
          WHERE job_id = ?2 AND seq = ?3
            AND (status = 'pending'
                 OR (status = 'failed'
                     AND error_class IN ('retryable', 'rate_limited')
                     AND attempts < 3))",
        params![now_secs(), job_id, seq],
    )
}

fn batch_attempts(conn: &Connection, job_id: &str, seq: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT attempts FROM translation_job_batches WHERE job_id = ?1 AND seq = ?2",
        params![job_id, seq],
        |r| r.get(0),
    )
}

/// 写回一批译文。返回 `false` 表示**任务已被删**，这一批结果应当丢弃。
///
/// 「任务还没被删」写在同一条 UPDATE 的条件里，而不是「先读状态再写」：
/// 两步之间有一段窗口，而 worker 此刻恰好不在锁里（刚做完网络请求）。
fn complete_batch(
    conn: &Connection,
    job_id: &str,
    seq: i64,
    translated: &str,
) -> rusqlite::Result<bool> {
    let now = now_secs();
    let tx = conn.unchecked_transaction()?;
    let n = tx.execute(
        "UPDATE translation_job_batches
            SET status = 'completed', translated_text = ?1, error_class = NULL,
                last_error = NULL, updated_at = ?2
          WHERE job_id = ?3 AND seq = ?4 AND status = 'running'
            AND EXISTS (SELECT 1 FROM translation_jobs
                         WHERE id = ?3 AND deleted_at IS NULL)",
        params![translated, now, job_id, seq],
    )?;
    if n == 0 {
        return Ok(false);
    }
    // 进度与事实同一笔：任务的 updated_at 和批次同进退
    tx.execute(
        "UPDATE translation_jobs SET updated_at = ?1 WHERE id = ?2",
        params![now, job_id],
    )?;
    tx.commit()?;
    Ok(true)
}

fn fail_batch(
    conn: &Connection,
    job_id: &str,
    seq: i64,
    class: &str,
    message: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        // 不动 attempts：它记的是「发过几次」，失败只是其中一次
        "UPDATE translation_job_batches
            SET status = 'failed', error_class = ?1, last_error = ?2, updated_at = ?3
          WHERE job_id = ?4 AND seq = ?5",
        params![class, message, now_secs(), job_id, seq],
    )
    .map(|_| ())
}

fn counts(conn: &Connection, job_id: &str) -> rusqlite::Result<(i64, i64, i64)> {
    conn.query_row(
        "SELECT
           (SELECT COUNT(*) FROM translation_job_batches WHERE job_id = ?1 AND status = 'pending'),
           (SELECT COUNT(*) FROM translation_job_batches WHERE job_id = ?1 AND status = 'running'),
           (SELECT COUNT(*) FROM translation_job_batches WHERE job_id = ?1 AND status = 'failed')",
        params![job_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
}

fn first_failed_class(conn: &Connection, job_id: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT error_class FROM translation_job_batches
          WHERE job_id = ?1 AND status = 'failed'
          ORDER BY seq LIMIT 1",
        params![job_id],
        |r| r.get(0),
    )
    .optional()
}

fn snapshot(conn: &Connection, job_id: &str) -> rusqlite::Result<Option<(String, i64, i64, i64)>> {
    conn.query_row(
        "SELECT j.status, j.total_batches,
                (SELECT COUNT(*) FROM translation_job_batches b
                  WHERE b.job_id = j.id AND b.status = 'completed'),
                (SELECT COUNT(*) FROM translation_job_batches b
                  WHERE b.job_id = j.id AND b.status = 'failed')
           FROM translation_jobs j WHERE j.id = ?1",
        params![job_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .optional()
}

fn parse_texts(raw: &str) -> std::result::Result<Vec<String>, Halt> {
    let v: Vec<serde_json::Value> = serde_json::from_str(raw)
        .map_err(|e| Halt::new("internal", format!("批次原文不是 JSON 数组：{e}")))?;
    v.into_iter()
        .map(|item| match item {
            serde_json::Value::String(s) => Ok(s),
            other => Err(Halt::new(
                "internal",
                format!("批次原文里混进了非字符串：{other}"),
            )),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::translate::{cache_store, Kind, Mode};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    /* ---------------- 夹具 ---------------- */

    /// 真文件库，不是内存库：worker 会从别的线程拿连接，
    /// 而且 `db::open` 的 WAL 与 `busy_timeout` 也是被测行为的一部分。
    struct Fixture {
        db: Arc<Mutex<Connection>>,
        runtime: Arc<JobRuntime>,
        sink: Arc<Recorder>,
        dir: PathBuf,
    }

    impl Fixture {
        fn new() -> Fixture {
            let dir = std::env::temp_dir().join(format!("cenro-jobs-{}", crate::util::new_id()));
            std::fs::create_dir_all(&dir).unwrap();
            let conn = crate::db::open(&dir.join("test.db")).unwrap();
            crate::db::init(&conn).unwrap();
            conn.execute(
                "INSERT INTO books (id, type, format, path, size, mtime, title, added_at)
                 VALUES ('b1', 'novel', 'txt', '/tmp/b1.txt', 1, 0, '书', 0)",
                [],
            )
            .unwrap();
            Fixture {
                db: Arc::new(Mutex::new(conn)),
                runtime: Arc::new(JobRuntime::new()),
                sink: Arc::new(Recorder::default()),
                dir,
            }
        }

        fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
            self.db.lock().unwrap()
        }

        /// 第二个连接：模拟命令层从别处删任务 / 改状态。
        /// 必须是真文件库，`Connection::open_in_memory()` 之间不共享数据。
        fn other_conn(&self) -> Connection {
            crate::db::open(&self.dir.join("test.db")).unwrap()
        }

        fn seed_job(&self, job_id: &str, endpoint: &str, batches: &[&[&str]]) {
            let config = serde_json::json!({
                "endpoint": endpoint,
                "model": "m",
                "target": "简体中文",
                "kind": "prose",
                "mode": "fluent",
            })
            .to_string();
            let conn = self.conn();
            conn.execute(
                "INSERT INTO translation_jobs
                   (id, book_id, task_type, status, scope_key, config_hash, config_json,
                    prompt_version, total_batches, created_at, updated_at)
                 VALUES (?1, 'b1', 'novel', 'queued', 'all', ?2, ?3, 2, ?4, 0, 0)",
                params![
                    job_id,
                    format!("hash-{job_id}"),
                    config,
                    batches.len() as i64
                ],
            )
            .unwrap();
            for (seq, b) in batches.iter().enumerate() {
                conn.execute(
                    "INSERT INTO translation_job_batches
                       (job_id, seq, status, source_hash, source_text, updated_at)
                     VALUES (?1, ?2, 'pending', 'h', ?3, 0)",
                    params![job_id, seq as i64, serde_json::to_string(b).unwrap()],
                )
                .unwrap();
            }
        }

        fn worker(&self) -> JobWorker {
            let sink: Arc<dyn EventSink> = Arc::clone(&self.sink) as Arc<dyn EventSink>;
            let mut worker = JobWorker::new(
                Arc::clone(&self.db),
                Arc::clone(&self.runtime),
                sink,
                self.dir.clone(),
            );
            // 退避压到毫秒级：被测的是「重试几次」，不是「等多久」
            worker.backoff = Backoff {
                retryable: [Duration::from_millis(1), Duration::from_millis(1)],
                rate_limited: [Duration::from_millis(1), Duration::from_millis(1)],
            };
            worker
        }

        fn job_status(&self, job_id: &str) -> String {
            self.conn()
                .query_row(
                    "SELECT status FROM translation_jobs WHERE id = ?1",
                    params![job_id],
                    |r| r.get(0),
                )
                .unwrap()
        }

        fn batch(&self, job_id: &str, seq: i64) -> (String, i64, Option<String>, Option<String>) {
            self.conn()
                .query_row(
                    "SELECT status, attempts, error_class, translated_text
                       FROM translation_job_batches WHERE job_id = ?1 AND seq = ?2",
                    params![job_id, seq],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap()
        }
    }

    #[derive(Default)]
    struct Recorder {
        events: Mutex<Vec<JobEvent>>,
        on_seq: Mutex<Option<Box<dyn Fn(i64) + Send + Sync>>>,
    }

    impl Recorder {
        fn events(&self) -> Vec<JobEvent> {
            self.events.lock().unwrap().clone()
        }

        fn statuses(&self) -> Vec<String> {
            self.events().into_iter().map(|e| e.status).collect()
        }

        /// 在「某一批写完之后」插一手，用来模拟用户在同一时刻点暂停/取消。
        fn on_batch(&self, f: impl Fn(i64) + Send + Sync + 'static) {
            *self.on_seq.lock().unwrap() = Some(Box::new(f));
        }
    }

    impl EventSink for Recorder {
        fn emit(&self, event: &JobEvent) {
            self.events.lock().unwrap().push(event.clone());
            if let Some(seq) = event.seq {
                if let Some(f) = self.on_seq.lock().unwrap().as_ref() {
                    f(seq);
                }
            }
        }
    }

    /// 最小 OpenAI 兼容服务：每次连接回一条预置响应，用完之后重复最后一条。
    struct Server {
        url: String,
        hits: Arc<AtomicUsize>,
    }

    fn server(responses: Vec<(u16, String)>) -> Server {
        server_with_delay(responses, Duration::from_millis(0))
    }

    /// 慢服务：用来把 worker 卡在网络请求里，测试「在途时用户点暂停/取消」。
    fn server_with_delay(responses: Vec<(u16, String)>, delay: Duration) -> Server {
        assert!(!responses.is_empty());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let n = counter.fetch_add(1, AtomicOrdering::SeqCst);
                let (status, body) = responses
                    .get(n)
                    .cloned()
                    .unwrap_or_else(|| responses[responses.len() - 1].clone());
                drain_request(&mut s);
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.as_bytes().len()
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(body.as_bytes());
                let _ = s.flush();
            }
        });
        Server {
            url: format!("http://127.0.0.1:{port}/v1/chat/completions"),
            hits,
        }
    }

    /// 把一次请求读干净再回响应：没读完就 close，客户端可能拿到 RST 而不是响应。
    fn drain_request(s: &mut TcpStream) {
        let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            match s.read(&mut tmp) {
                Ok(0) => return,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    let Some(head_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
                    let need = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    let total = head_end + 4 + need;
                    while buf.len() < total {
                        match s.read(&mut tmp) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    return;
                }
                Err(_) => return,
            }
        }
    }

    /// 模型正常返回：content 是一段 JSON 数组文本。
    fn ok_body(items: &[&str]) -> String {
        let content = serde_json::to_string(items).unwrap();
        serde_json::json!({ "choices": [{ "message": { "content": content } }] }).to_string()
    }

    /// 与 `Fixture::seed_job` 写进快照的配置逐项一致；缓存身份靠它对齐。
    fn job_cfg(endpoint: &str) -> TranslateConfig {
        TranslateConfig {
            endpoint: endpoint.into(),
            model: "m".into(),
            target: "简体中文".into(),
            api_key: String::new(),
            kind: Kind::Prose,
            mode: Mode::Fluent,
        }
    }

    /// 能同时接多个请求的服务器，记录「同时在途」的峰值。
    /// 第一个请求最多等 `pair_wait`，看第二个来不来——用来证明两个任务真的并发。
    struct ConcurrentServer {
        url: String,
        hits: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
    }

    fn concurrent_server(pair_wait: Duration) -> ConcurrentServer {
        use std::sync::Condvar;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let pair = Arc::new((Mutex::new(0usize), Condvar::new()));

        let (h, a, p, q) = (
            Arc::clone(&hits),
            Arc::clone(&active),
            Arc::clone(&peak),
            Arc::clone(&pair),
        );
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let (h, a, p, q) = (
                    Arc::clone(&h),
                    Arc::clone(&a),
                    Arc::clone(&p),
                    Arc::clone(&q),
                );
                std::thread::spawn(move || {
                    h.fetch_add(1, AtomicOrdering::SeqCst);
                    let now = a.fetch_add(1, AtomicOrdering::SeqCst) + 1;
                    p.fetch_max(now, AtomicOrdering::SeqCst);
                    drain_request(&mut s);

                    {
                        let (lock, cv) = &*q;
                        let mut n = lock.lock().unwrap();
                        *n += 1;
                        cv.notify_all();
                        let deadline = Instant::now() + pair_wait;
                        while *n < 2 {
                            let left = deadline.saturating_duration_since(Instant::now());
                            if left.is_zero() {
                                break;
                            }
                            let (guard, _) = cv.wait_timeout(n, left).unwrap();
                            n = guard;
                        }
                    }

                    let body = ok_body(&["乙"]);
                    let head = format!(
                        "HTTP/1.1 200 X\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        body.as_bytes().len()
                    );
                    let _ = s.write_all(head.as_bytes());
                    let _ = s.write_all(body.as_bytes());
                    let _ = s.flush();
                    a.fetch_sub(1, AtomicOrdering::SeqCst);
                });
            }
        });

        ConcurrentServer {
            url: format!("http://127.0.0.1:{port}/v1/chat/completions"),
            hits,
            peak,
        }
    }

    /* ---------------- 正常路径 ---------------- */

    #[test]
    fn completes_a_job_writes_results_and_fills_the_cache() {
        let fx = Fixture::new();
        let srv = server(vec![
            (200, ok_body(&["第一章译文"])),
            (200, ok_body(&["第二章译文"])),
        ]);
        fx.seed_job("j1", &srv.url, &[&["第一章"], &["第二章"]]);

        assert_eq!(fx.worker().tick(), Tick::Worked);

        assert_eq!(srv.hits.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(fx.job_status("j1"), "completed");
        let (status, attempts, class, text) = fx.batch("j1", 1);
        assert_eq!(status, "completed");
        assert_eq!(attempts, 1);
        assert_eq!(class, None);
        assert!(text.unwrap().contains("第二章译文"));

        // 缓存写在事务外，但必须写上：任务结果与阅读器的加速层是两份资产
        let cache: i64 = fx
            .conn()
            .query_row("SELECT COUNT(*) FROM translation_cache", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cache, 2);

        assert_eq!(fx.runtime.status().state, WorkerState::Idle);
        let statuses = fx.sink.statuses();
        assert_eq!(statuses.first().map(String::as_str), Some("running"));
        assert_eq!(statuses.last().map(String::as_str), Some("completed"));
    }

    /// 全命中缓存时不发请求、也不递增 attempts：那记的是「发过几次」。
    #[test]
    fn all_cache_hits_complete_without_network() {
        let fx = Fixture::new();
        let srv = server(vec![(200, ok_body(&["不该被请求"]))]);
        fx.seed_job("j1", &srv.url, &[&["第一章"]]);
        let cfg = job_cfg(&srv.url);
        {
            let conn = fx.conn();
            assert_eq!(
                cache_store(&conn, &cfg, &[("第一章".into(), "缓存译文".into())]),
                1
            );
        }

        assert_eq!(fx.worker().tick(), Tick::Worked);

        assert_eq!(srv.hits.load(AtomicOrdering::SeqCst), 0, "命中缓存仍发了请求");
        let (status, attempts, class, text) = fx.batch("j1", 0);
        assert_eq!(status, "completed");
        assert_eq!(attempts, 0, "没发请求不该消耗一次尝试");
        assert_eq!(class, None);
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&text.unwrap()).unwrap(),
            vec!["缓存译文"]
        );
        assert_eq!(fx.job_status("j1"), "completed");
    }

    /// 部分命中：只把未命中的那几条发出去，回来按原下标拼好。
    #[test]
    fn partial_cache_hits_send_only_misses() {
        let fx = Fixture::new();
        let srv = server(vec![(200, ok_body(&["乙译"]))]);
        fx.seed_job("j1", &srv.url, &[&["甲", "乙"]]);
        let cfg = job_cfg(&srv.url);
        {
            let conn = fx.conn();
            cache_store(&conn, &cfg, &[("甲".into(), "甲译".into())]);
        }

        assert_eq!(fx.worker().tick(), Tick::Worked);

        assert_eq!(srv.hits.load(AtomicOrdering::SeqCst), 1, "只该发未命中的一条");
        let (status, attempts, _, text) = fx.batch("j1", 0);
        assert_eq!(status, "completed");
        assert_eq!(attempts, 1);
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&text.unwrap()).unwrap(),
            vec!["甲译", "乙译"],
            "命中项与新风项必须按原下标拼回"
        );
        let cache: i64 = fx
            .conn()
            .query_row("SELECT COUNT(*) FROM translation_cache", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cache, 2);
    }

    #[test]
    fn idle_when_nothing_is_queued() {
        let fx = Fixture::new();
        assert_eq!(fx.worker().tick(), Tick::Idle);
    }

    #[test]
    fn a_paused_job_is_not_picked_up() {
        let fx = Fixture::new();
        let srv = server(vec![(200, ok_body(&["x"]))]);
        fx.seed_job("j1", &srv.url, &[&["a"]]);
        fx.conn()
            .execute(
                "UPDATE translation_jobs SET status = 'paused' WHERE id = 'j1'",
                [],
            )
            .unwrap();

        // 暂停的任务不自己恢复：只有用户点「继续」才会回 queued（设计 2.2）
        assert_eq!(fx.worker().tick(), Tick::Idle);
        assert_eq!(srv.hits.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(fx.job_status("j1"), "paused");
    }

    /* ---------------- 失败与重试 ---------------- */

    #[test]
    fn retryable_failure_uses_three_requests_then_gives_up() {
        let fx = Fixture::new();
        let srv = server(vec![(500, "{}".into())]);
        fx.seed_job("j1", &srv.url, &[&["甲"]]);

        assert_eq!(fx.worker().tick(), Tick::Worked);

        assert_eq!(
            srv.hits.load(AtomicOrdering::SeqCst),
            3,
            "一个自动周期是「首发 1 + 重试 2」"
        );
        let (status, attempts, class, text) = fx.batch("j1", 0);
        assert_eq!(status, "failed");
        assert_eq!(attempts, 3);
        assert_eq!(class.as_deref(), Some("retryable"));
        assert_eq!(text, None, "失败的批次不能留下半截译文");
        assert_eq!(fx.job_status("j1"), "failed");
    }

    #[test]
    fn fatal_failure_is_not_retried() {
        let fx = Fixture::new();
        let srv = server(vec![(401, "{}".into())]);
        fx.seed_job("j1", &srv.url, &[&["甲"]]);

        fx.worker().tick();

        assert_eq!(srv.hits.load(AtomicOrdering::SeqCst), 1);
        let (status, attempts, class, _) = fx.batch("j1", 0);
        assert_eq!(status, "failed");
        assert_eq!(attempts, 1);
        assert_eq!(class.as_deref(), Some("fatal"));
        assert_eq!(fx.job_status("j1"), "failed");
    }

    #[test]
    fn a_fatal_batch_does_not_block_the_rest() {
        let fx = Fixture::new();
        let srv = server(vec![(404, "{}".into()), (200, ok_body(&["乙译"]))]);
        fx.seed_job("j1", &srv.url, &[&["甲"], &["乙"]]);

        fx.worker().tick();

        assert_eq!(srv.hits.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(fx.batch("j1", 0).0, "failed");
        assert_eq!(fx.batch("j1", 1).0, "completed");
        // 有失败批次，任务整体算失败——但已完成的译文留在库里
        assert_eq!(fx.job_status("j1"), "failed");
    }

    #[test]
    fn rate_limited_also_retries() {
        let fx = Fixture::new();
        let srv = server(vec![(429, "{}".into()), (200, ok_body(&["甲"]))]);
        fx.seed_job("j1", &srv.url, &[&["甲"]]);

        fx.worker().tick();

        assert_eq!(srv.hits.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(fx.batch("j1", 0).0, "completed");
        assert_eq!(fx.job_status("j1"), "completed");
    }

    /* ---------------- 暂停 / 取消 ---------------- */

    #[test]
    fn pausing_after_a_batch_leaves_the_rest_pending() {
        let fx = Fixture::new();
        let srv = server(vec![(200, ok_body(&["甲"]))]);
        fx.seed_job("j1", &srv.url, &[&["a"], &["b"], &["c"]]);

        let db = Arc::clone(&fx.db);
        fx.sink.on_batch(move |_| {
            // 模拟用户在看到「第 1 批完成」的同一刻点了暂停
            let conn = db.lock().unwrap();
            let _ = conn.execute(
                "UPDATE translation_jobs SET status = 'paused' WHERE id = 'j1'",
                [],
            );
        });

        fx.worker().tick();

        assert_eq!(srv.hits.load(AtomicOrdering::SeqCst), 1, "批次边界就该停");
        assert_eq!(fx.job_status("j1"), "paused");
        assert_eq!(fx.batch("j1", 0).0, "completed");
        assert_eq!(fx.batch("j1", 1).0, "pending");
        assert_eq!(fx.batch("j1", 2).0, "pending");
    }

    #[test]
    fn cancelling_stops_at_the_batch_boundary() {
        let fx = Fixture::new();
        let srv = server(vec![(200, ok_body(&["甲"]))]);
        fx.seed_job("j1", &srv.url, &[&["a"], &["b"]]);

        let db = Arc::clone(&fx.db);
        fx.sink.on_batch(move |_| {
            let conn = db.lock().unwrap();
            let _ = conn.execute(
                "UPDATE translation_jobs SET status = 'cancelled' WHERE id = 'j1'",
                [],
            );
        });

        fx.worker().tick();

        assert_eq!(srv.hits.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(fx.job_status("j1"), "cancelled");
        assert_eq!(fx.batch("j1", 0).0, "completed");
        assert_eq!(fx.batch("j1", 1).0, "pending");
    }

    #[test]
    fn a_job_resumed_while_still_in_flight_keeps_running() {
        // 暂停后十秒内又点「继续」：命令层把状态改回 queued，但租约还在 worker 手上。
        // 它应当直接接着跑，而不是退出等下一个 tick（更不该卡在「排队中」）。
        let fx = Fixture::new();
        let srv = server(vec![(200, ok_body(&["甲"])), (200, ok_body(&["乙"]))]);
        fx.seed_job("j1", &srv.url, &[&["a"], &["b"]]);

        let db = Arc::clone(&fx.db);
        fx.sink.on_batch(move |_| {
            let conn = db.lock().unwrap();
            let _ = conn.execute(
                "UPDATE translation_jobs SET status = 'queued' WHERE id = 'j1'",
                [],
            );
        });

        fx.worker().tick();

        assert_eq!(srv.hits.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(fx.job_status("j1"), "completed");
        assert_eq!(fx.batch("j1", 1).0, "completed");
    }

    #[test]
    fn clearing_the_control_lets_a_resumed_job_continue() {
        // 旗子是「提前打断等待」用的；用户点继续时不把它清零，
        // worker 一进循环就会把刚恢复的任务再停一次。
        let control = JobControl::new();
        control.request_pause();
        assert!(control.pause_requested());
        control.clear();
        assert!(!control.pause_requested());
        assert!(!control.cancel_requested());
    }

    /* ---------------- 删除竞态 ---------------- */

    #[test]
    fn result_of_a_batch_belonging_to_a_deleted_job_is_discarded() {
        let fx = Fixture::new();
        fx.seed_job("j1", "http://127.0.0.1:1/v1/chat/completions", &[&["a"]]);
        let conn = fx.conn();
        conn.execute(
            "UPDATE translation_job_batches SET status = 'running' WHERE job_id = 'j1'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE translation_jobs SET deleted_at = 1 WHERE id = 'j1'",
            [],
        )
        .unwrap();

        // 请求回来时任务已经被删了：这一批结果必须丢弃，不能写进墓碑
        assert!(!complete_batch(&conn, "j1", 0, r#"["甲"]"#).unwrap());
        let text: Option<String> = conn
            .query_row(
                "SELECT translated_text FROM translation_job_batches WHERE job_id = 'j1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(text, None);
    }

    /* ---------------- 写库失败 ---------------- */

    #[test]
    fn unwritable_database_halts_instead_of_faking_failed() {
        let fx = Fixture::new();
        let srv = server(vec![(200, ok_body(&["甲"]))]);
        fx.seed_job("j1", &srv.url, &[&["甲"]]);
        // 只读连接：所有写操作都失败，模拟磁盘满 / 权限丢失
        fx.conn().execute_batch("PRAGMA query_only = ON").unwrap();

        assert_eq!(fx.worker().tick(), Tick::Halted);

        let status = fx.runtime.status();
        assert_eq!(status.state, WorkerState::Halted);
        assert_eq!(status.reason.as_deref(), Some("database_write_failed"));
        // 不伪装成 failed：写不进去的 failed 是假的
        assert_eq!(fx.job_status("j1"), "queued");
        assert_eq!(srv.hits.load(AtomicOrdering::SeqCst), 0, "抢任务都没成功");
        assert_eq!(
            fx.sink.statuses().last().map(String::as_str),
            Some("halted")
        );

        // 停机时 LeaseGuard 必须已经释放，否则用户会卡在「正在收尾」永远删不掉
        assert!(!fx.runtime.lifecycle.holds("j1"));
        assert!(fx.runtime.control_of("j1").is_none());
        // 先解除只读，否则这一笔删除本身也会被 query_only 挡住
        fx.conn().execute_batch("PRAGMA query_only = OFF").unwrap();
        let outcome = {
            let leases = fx.runtime.lifecycle.lock();
            jobs::delete(&fx.conn(), &leases, "j1").unwrap()
        };
        assert!(outcome.deleted, "停机遗留的 running 必须能直接硬删");
    }

    /* ---------------- P1.2.5：并发与恢复 ---------------- */

    /// 最容易出的竞态：数据库已改成 running、租约还没登记。
    /// 命令层与 worker 抢的是同一把生命周期锁，所以它**不可能**观察到这个窗口——
    /// 这条测试用钩子把那一瞬钉住，验证命令确实阻塞到租约登记之后才做判断。
    #[test]
    fn deleting_during_the_claim_window_uses_the_tombstone_instead_of_hard_delete() {
        let fx = Fixture::new();
        let srv = server(vec![(200, ok_body(&["甲"]))]);
        fx.seed_job("j1", &srv.url, &[&["a"], &["b"]]);

        let in_window = Arc::new(std::sync::Barrier::new(2));
        let seen = Arc::clone(&in_window);
        set_after_claim_hook("j1", move || {
            seen.wait();
            // 给删除线程时间撞在生命周期锁上
            std::thread::sleep(Duration::from_millis(80));
        });

        let db = Arc::clone(&fx.db);
        let runtime = Arc::clone(&fx.runtime);
        let deleter = std::thread::spawn(move || {
            in_window.wait();
            let leases = runtime.lifecycle.lock();
            let conn = db.lock().unwrap();
            jobs::delete(&conn, &leases, "j1").unwrap()
        });

        fx.worker().tick();
        let outcome = deleter.join().unwrap();
        clear_after_claim_hook("j1");

        assert!(outcome.cancelling, "命令必须看到租约：置墓碑，而不是硬删");
        let left: i64 = fx
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM translation_jobs WHERE id = 'j1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "worker 应在批次边界看到墓碑并自删");
        assert_eq!(
            fx.sink.statuses().last().map(String::as_str),
            Some("deleted")
        );
    }

    #[test]
    fn two_workers_cannot_claim_the_same_job() {
        let fx = Fixture::new();
        let srv = server_with_delay(
            vec![(200, ok_body(&["甲"])), (200, ok_body(&["乙"]))],
            Duration::from_millis(120),
        );
        fx.seed_job("j1", &srv.url, &[&["a"], &["b"]]);

        let claimed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&claimed);

        let w1 = Arc::new(fx.worker());
        let w2 = Arc::new(fx.worker());
        let first = {
            let w = Arc::clone(&w1);
            std::thread::spawn(move || {
                set_after_claim_hook("j1", move || {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    // 占住临界区，让第二个 worker 必定在第一个仍持锁时查队列
                    std::thread::sleep(Duration::from_millis(200));
                });
                let result = w.tick();
                clear_after_claim_hook("j1");
                result
            })
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !claimed.load(std::sync::atomic::Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let second = {
            let w = Arc::clone(&w2);
            std::thread::spawn(move || w.tick())
        };
        let r1 = first.join().unwrap();
        let r2 = second.join().unwrap();

        assert_eq!(srv.hits.load(AtomicOrdering::SeqCst), 2, "两批各发一次");
        assert_eq!(r1, Tick::Worked);
        assert_eq!(r2, Tick::Idle, "第二个 worker 不该抢到同一个任务");
        assert_eq!(fx.job_status("j1"), "completed");
    }

    #[test]
    fn concurrency_gate_blocks_when_slots_are_full() {
        let fx = Fixture::new();
        fx.seed_job("j1", "http://127.0.0.1:1/v1/chat/completions", &[&["a"]]);
        fx.runtime.set_max_concurrency(1);
        // 模拟另一个 worker 正持着租约
        fx.runtime
            .lifecycle
            .lock()
            .insert("held".into(), Instant::now());

        assert_eq!(fx.worker().tick(), Tick::Idle, "没有空位时不该抢任务");
        assert_eq!(fx.job_status("j1"), "queued", "任务不能被白白抢走");
    }

    /// 两个任务各一批，交给两个 worker 跑完；返回状态与服务器峰值。
    fn run_two_jobs(max: usize) -> (String, String, ConcurrentServer) {
        let fx = Fixture::new();
        let srv = concurrent_server(Duration::from_millis(1500));
        fx.seed_job("j1", &srv.url, &[&["a"]]);
        fx.seed_job("j2", &srv.url, &[&["b"]]);
        fx.runtime.set_max_concurrency(max);

        let mut threads = Vec::new();
        for _ in 0..2 {
            let w = Arc::new(fx.worker());
            threads.push(std::thread::spawn(move || {
                for _ in 0..6 {
                    if w.tick() == Tick::Halted {
                        break;
                    }
                }
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
        (fx.job_status("j1"), fx.job_status("j2"), srv)
    }

    #[test]
    fn two_jobs_run_in_parallel_when_concurrency_is_two() {
        let (s1, s2, srv) = run_two_jobs(2);
        assert_eq!(s1, "completed");
        assert_eq!(s2, "completed");
        assert_eq!(srv.hits.load(AtomicOrdering::SeqCst), 2, "两个任务各发一次");
        assert!(
            srv.peak.load(AtomicOrdering::SeqCst) >= 2,
            "并发上限 2 时两个请求应同时在途"
        );
    }

    #[test]
    fn concurrency_one_keeps_jobs_serial() {
        let (s1, s2, srv) = run_two_jobs(1);
        assert_eq!(s1, "completed");
        assert_eq!(s2, "completed");
        assert_eq!(
            srv.peak.load(AtomicOrdering::SeqCst),
            1,
            "上限 1 时不该有两个请求同时在途"
        );
    }

    #[test]
    fn lease_and_control_are_released_on_panic() {
        let runtime = Arc::new(JobRuntime::new());
        {
            let mut leases = runtime.lifecycle.lock();
            leases.insert("j1".into(), Instant::now());
        }
        runtime.install_control("j1", Arc::new(JobControl::new()));

        let rt = Arc::clone(&runtime);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _hold = HoldGuard::new(rt, "j1");
            panic!("模拟 worker 中途 panic");
        }));
        assert!(result.is_err());
        assert!(
            !runtime.lifecycle.holds("j1"),
            "租约没释放，任务会永远显示收尾中"
        );
        assert!(runtime.control_of("j1").is_none());
    }

    /// 网络还在飞的时候用户点了暂停/取消。
    /// 旧测试是在「批次完成事件里」改状态，那是批次边界之后的时序；
    /// 这里把状态改在请求途中，验证 worker 响应回来后不会启动下一批。
    fn status_change_during_request(fx: &Fixture, set_to: &'static str, expected: &str) {
        let srv = server_with_delay(
            vec![(200, ok_body(&["甲"])), (200, ok_body(&["乙"]))],
            Duration::from_millis(400),
        );
        fx.seed_job("j1", &srv.url, &[&["a"], &["b"], &["c"]]);

        // 同步点必须是「请求已经发出」，而不是「控制块已安装」——
        // 后者早于发请求，并行测试负载一高就会变成 hits==0 或 hits==2 的偶发失败。
        let hits = Arc::clone(&srv.hits);
        let conn = fx.other_conn();
        let changer = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while hits.load(AtomicOrdering::SeqCst) == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            conn.execute(
                "UPDATE translation_jobs SET status = ?1 WHERE id = 'j1'",
                params![set_to],
            )
            .unwrap();
        });

        fx.worker().tick();
        changer.join().unwrap();

        assert_eq!(srv.hits.load(AtomicOrdering::SeqCst), 1, "请求返回后就该停");
        assert_eq!(fx.job_status("j1"), expected);
        assert_eq!(fx.batch("j1", 0).0, "completed");
        assert_eq!(fx.batch("j1", 1).0, "pending");
        assert_eq!(fx.batch("j1", 2).0, "pending");
    }

    #[test]
    fn pause_during_a_request_does_not_start_the_next_batch() {
        let fx = Fixture::new();
        status_change_during_request(&fx, "paused", "paused");
    }

    #[test]
    fn cancel_during_a_request_does_not_start_the_next_batch() {
        let fx = Fixture::new();
        status_change_during_request(&fx, "cancelled", "cancelled");
    }

    /* ---------------- P1.2.5：重试与恢复 ---------------- */

    #[test]
    fn attempts_is_persisted_before_the_request_is_sent() {
        let fx = Fixture::new();
        let srv = server_with_delay(vec![(200, ok_body(&["甲"]))], Duration::from_millis(250));
        fx.seed_job("j1", &srv.url, &[&["a"]]);

        let worker = Arc::new(fx.worker());
        let w = Arc::clone(&worker);
        let handle = std::thread::spawn(move || w.tick());
        let deadline = Instant::now() + Duration::from_secs(2);
        while srv.hits.load(AtomicOrdering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            fx.batch("j1", 0).1,
            1,
            "请求还在飞时 attempts 就必须已经落库，否则崩溃后上限守不住"
        );
        handle.join().unwrap();
    }

    #[test]
    fn manual_retry_reruns_a_batch_after_automatic_attempts_are_exhausted() {
        let fx = Fixture::new();
        let srv = server(vec![
            (500, "{}".into()),
            (500, "{}".into()),
            (500, "{}".into()),
            (200, ok_body(&["甲"])),
        ]);
        fx.seed_job("j1", &srv.url, &[&["a"]]);

        let worker = fx.worker();
        assert_eq!(worker.tick(), Tick::Worked);
        assert_eq!(fx.job_status("j1"), "failed");
        let (_, attempts, class, _) = fx.batch("j1", 0);
        assert_eq!((attempts, class.as_deref()), (3, Some("retryable")));

        // 用户点「重试」：attempts 清零、manual_retries +1（设计 5.4）
        jobs::retry(&fx.conn(), "j1").unwrap();
        assert_eq!(fx.worker().tick(), Tick::Worked);

        assert_eq!(srv.hits.load(AtomicOrdering::SeqCst), 4);
        assert_eq!(fx.job_status("j1"), "completed");
        let (status, attempts, _, _) = fx.batch("j1", 0);
        assert_eq!(status, "completed");
        assert_eq!(attempts, 1, "重试后从新周期的第 1 次请求开始");
        let manual: i64 = fx
            .conn()
            .query_row(
                "SELECT manual_retries FROM translation_job_batches
                  WHERE job_id = 'j1' AND seq = 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(manual, 1, "历史次数不能被一次点击洗掉");
    }

    #[test]
    fn recovery_does_not_reexecute_a_completed_batch() {
        let fx = Fixture::new();
        let srv = server(vec![(200, ok_body(&["乙"]))]);
        fx.seed_job("j1", &srv.url, &[&["甲"], &["乙"]]);
        {
            let conn = fx.conn();
            conn.execute(
                "UPDATE translation_jobs SET status = 'running' WHERE id = 'j1'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE translation_job_batches
                    SET status = 'completed', translated_text = '[\"甲译\"]'
                  WHERE job_id = 'j1' AND seq = 0",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE translation_job_batches
                    SET status = 'running', attempts = 1
                  WHERE job_id = 'j1' AND seq = 1",
                [],
            )
            .unwrap();
        }
        jobs::recover_after_restart(&fx.conn()).unwrap();
        fx.worker().tick();

        assert_eq!(srv.hits.load(AtomicOrdering::SeqCst), 1, "只重发在途那一批");
        assert_eq!(fx.batch("j1", 0).3.as_deref(), Some(r#"["甲译"]"#));
        assert_eq!(fx.job_status("j1"), "completed");
    }
}
