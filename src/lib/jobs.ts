/**
 * 翻译任务的前端状态。
 *
 * 后端每处理完一批就发一个 `translate-job` 事件；这里把它归一成一份任务列表。
 * 三条规则：
 *
 * 1. **事件只用来打补丁，不用来建状态**。收到不认识的 `job_id` 才去拉全量——
 *    否则新建任务与事件到达的先后顺序会决定列表里有没有它。
 * 2. **终态与 halted 之后拉一次全量**。事件里没有 `finished_at` / `last_error` /
 *    删除后的消失，这些只有查库才有。
 * 3. **查不到也不报错**。浏览器 dev 模式没有 Tauri，面板显示空列表比一片红字有用。
 */
import { listen } from "@tauri-apps/api/event";
import { useCallback, useEffect, useRef, useState } from "react";
import {
  errorText,
  jobApi,
  type JobScope,
  type JobStatus,
  type JobSummary,
  type TaskType,
  type WorkerStatus,
} from "../api";

export const JOB_EVENT = "translate-job";

/** 与 `jobs_worker::JobEvent` 一一对应 */
export interface JobEvent {
  job_id: string | null;
  /** queued / running / paused / cancelled / completed / failed / deleted / halted */
  status: string;
  total: number;
  completed: number;
  failed: number;
  /** 刚处理完的批次序号 */
  seq: number | null;
  message: string | null;
}

const TERMINAL: ReadonlySet<string> = new Set(["completed", "failed", "cancelled"]);

export const JOB_STATUS_LABEL: Record<JobStatus, string> = {
  queued: "排队中",
  running: "翻译中",
  paused: "已暂停",
  completed: "已完成",
  failed: "有批次失败",
  cancelled: "已取消",
};

export function isActiveJob(job: JobSummary): boolean {
  return job.status === "queued" || job.status === "running" || job.status === "paused";
}

/** 进度百分比。0 批的任务不该出现，但真出现了不能除零。 */
export function jobPercent(job: JobSummary): number {
  if (job.total <= 0) return 0;
  // 失败的也算「处理过」——进度条停在那儿比倒退好解释
  return Math.min(100, Math.round(((job.completed + job.failed) / job.total) * 100));
}

/** 把 `scope_key` 说成人话。四种形态与 Rust 侧 `Scope::key()` 一一对应。 */
export function scopeLabel(key: string): string {
  if (key === "all") return "整本";
  if (key.startsWith("ch:")) {
    const [a, b] = key.slice(3).split("-");
    return a === b ? `第 ${a} 章` : `第 ${a}–${b} 章`;
  }
  if (key.startsWith("pg:")) {
    const [a, b] = key.slice(3).split("-");
    return `第 ${a}–${b} 页`;
  }
  if (key.startsWith("href:")) return "本章";
  return key;
}

export interface NewChapterJob {
  bookId: string;
  taskType: TaskType;
  scope: JobScope;
  /** 落进批次的 `chapter_ref`，导出时用来定位 */
  chapterRef: string;
  paragraphs: string[];
  /** 场景：正文用 prose，漫画气泡用 bubble。缺省 prose */
  kind?: "prose" | "plain" | "bubble";
}

/** 一批最多多少行。**必须与 `translate::CHUNK` 一致**，超了后端会直接拒。 */
export const BATCH_ITEMS = 20;

/**
 * 单批字符预算。**必须与 `translate::CHUNK_CHARS` 一致**。
 *
 * 20 条长段落合起来可能有 4 万字，小上下文模型会整批失败；
 * 3000 字给输入、输出与提示词都留了余量。**不拆单段**：块与译文一一对应。
 */
export const BATCH_CHARS = 3000;

/** 把一章切成批次。空段（纯空白）丢掉，否则模型会回一个空串占位。 */
export function toBatches(
  paragraphs: string[],
  chapterRef: string,
): { chapterRef: string; blockIndex: number; sourceText: string }[] {
  const items = paragraphs.map((p) => p.trim()).filter((p) => p.length > 0);
  const out: { chapterRef: string; blockIndex: number; sourceText: string }[] = [];
  let start = 0;
  while (start < items.length) {
    let end = start;
    let chars = 0;
    while (end < items.length && end - start < BATCH_ITEMS) {
      const len = items[end].length;
      // 首条无论多长都单独成批，绝不从中间切开
      if (end > start && chars + len > BATCH_CHARS) break;
      chars += len;
      end += 1;
    }
    out.push({
      chapterRef,
      blockIndex: start,
      sourceText: JSON.stringify(items.slice(start, end)),
    });
    start = end;
  }
  return out;
}

export function useTranslationJobs() {
  const [jobs, setJobs] = useState<JobSummary[]>([]);
  const [worker, setWorker] = useState<WorkerStatus | null>(null);
  const [error, setError] = useState<string | null>(null);
  const alive = useRef(true);
  const known = useRef<Set<string>>(new Set());

  const refresh = useCallback(async () => {
    try {
      const [list, status] = await Promise.all([jobApi.list(), jobApi.worker()]);
      if (!alive.current) return;
      known.current = new Set(list.map((j) => j.id));
      setJobs(list);
      setWorker(status);
      setError(null);
    } catch (e) {
      if (alive.current) setError(errorText(e));
    }
  }, []);

  useEffect(() => {
    alive.current = true;
    void refresh();

    let unlisten: (() => void) | null = null;
    void (async () => {
      try {
        unlisten = await listen<JobEvent>(JOB_EVENT, ({ payload: ev }) => {
          if (!alive.current) return;

          if (ev.status === "halted") {
            // 停机没有对应的任务状态（任务是「最后提交的样子」），只能记在 worker 上
            setWorker((prev) => ({
              state: "halted",
              job_id: ev.job_id,
              reason: prev?.reason ?? null,
              message: ev.message,
            }));
            void refresh();
            return;
          }

          if (ev.status === "deleted") {
            if (ev.job_id) known.current.delete(ev.job_id);
            setJobs((list) => list.filter((j) => j.id !== ev.job_id));
            return;
          }

          if (!ev.job_id) return;
          if (!known.current.has(ev.job_id)) {
            // 新建的任务还没进列表（事件比 create 的返回先到）：拉一次全量
            void refresh();
            return;
          }

          setJobs((list) =>
            list.map((j) =>
              j.id === ev.job_id
                ? {
                    ...j,
                    status: ev.status as JobStatus,
                    total: ev.total,
                    completed: ev.completed,
                    failed: ev.failed,
                  }
                : j,
            ),
          );
          // 终态要拿 finished_at / last_error，本地补不出来
          if (TERMINAL.has(ev.status)) void refresh();
        });
      } catch {
        /* 浏览器 dev 模式没有 Tauri 事件系统，面板会显示空列表 */
      }
    })();

    return () => {
      alive.current = false;
      unlisten?.();
    };
  }, [refresh]);

  return { jobs, worker, error, refresh };
}
