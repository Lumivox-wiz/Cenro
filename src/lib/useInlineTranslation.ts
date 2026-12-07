import { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { jobApi, type JobBatchText } from "../api";
import { JOB_EVENT, type JobEvent } from "./jobs";
import { indexTranslations, type TranslationIndex } from "./inlineTranslation";

/**
 * 当前书的译文索引，供正文内嵌用。
 *
 * 只取**最近一条有译完批次的**任务：同一本书可能翻过好几次，
 * 全混进来会让同一段出现两份译文，且说不清哪份是新的。
 * 任务列表里 `created_at` 是秒，同秒时按 id 兜底——顺序要与后端
 * `export_job_ids` 的「创建时间 + id」一致。
 *
 * 每译完一批就**增量**取新批次（`sinceSeq`）并合并：整本几百批时
 * 全量重传会把 IPC 变成翻译本身的瓶颈。
 *
 * 加载失败一律当「没有译文」：译文是加速阅读的附加层，不能因为它
 * 读不出来就把正文弄成错误页。
 */
export function useInlineTranslation(bookId: string, enabled: boolean): TranslationIndex | null {
  const [index, setIndex] = useState<TranslationIndex | null>(null);
  const [token, setToken] = useState(0);
  const timer = useRef<number | null>(null);
  /** 索引属于哪本书：换书才清空，事件刷新不清 */
  const bookRef = useRef<string | null>(null);
  /** 当前索引对应的任务；换任务时必须全量重建 */
  const jobRef = useRef<string | null>(null);
  /** 已合并到的最大批次序号 */
  const maxSeqRef = useRef(-1);
  /**
   * 事件里出现过的最小序号。失败批次重试后序号不变，
   * 只按「大于最大序号」增量取会永远漏掉它——这里记下重试点，从它重新取。
   */
  const sinceFloorRef = useRef<number | null>(null);
  const indexRef = useRef<TranslationIndex | null>(null);

  useEffect(() => {
    const switched = bookRef.current !== bookId || !enabled;
    if (switched) {
      // 换书 / 关掉内嵌：旧索引不能带过去
      bookRef.current = enabled ? bookId : null;
      jobRef.current = null;
      maxSeqRef.current = -1;
      sinceFloorRef.current = null;
      indexRef.current = null;
      setIndex(null);
    }
    if (!enabled) return;

    let alive = true;
    void (async () => {
      try {
        const jobs = await jobApi.list(bookId);
        const withText = jobs.filter((j) => j.completed > 0);
        // 失败/取消的任务也留着译完的批次，但只要有正常的任务就先用正常的
        const healthy = withText.filter((j) => j.status !== "failed" && j.status !== "cancelled");
        const recent = (healthy.length ? healthy : withText).sort(
          (a, b) => b.created_at - a.created_at || b.id.localeCompare(a.id),
        )[0];
        if (!recent) {
          if (alive) setIndex(null);
          return;
        }

        const sameJob = jobRef.current === recent.id;
        const floor = sinceFloorRef.current;
        // 正常事件只需取新批次；重试事件（序号 ≤ 已合并的最大值）从重试点重取
        const since = sameJob
          ? floor != null
            ? Math.min(floor - 1, maxSeqRef.current)
            : maxSeqRef.current
          : undefined;
        const batches: JobBatchText[] = await jobApi.text(recent.id, since);
        if (!alive) return;
        if (sameJob && batches.length === 0) return;

        const merged = indexTranslations(batches, sameJob ? indexRef.current : null);
        jobRef.current = recent.id;
        sinceFloorRef.current = null;
        for (const batch of batches) {
          maxSeqRef.current = Math.max(maxSeqRef.current, batch.seq);
        }
        indexRef.current = merged;
        setIndex(merged);
      } catch {
        // 读不出来就维持上一份：附加层失败不该把正文变成错误页
        if (alive && switched) setIndex(null);
      }
    })();

    return () => {
      alive = false;
    };
  }, [bookId, enabled, token]);

  // 每译完一批就重取一次，但合并 1.5 秒内的事件：
  // 译文可能很大，逐批重传 IPC 会拖慢翻译本身。
  useEffect(() => {
    if (!enabled) return;
    let unlisten: (() => void) | null = null;
    void (async () => {
      try {
        unlisten = await listen<JobEvent>(JOB_EVENT, ({ payload }) => {
          // 别的书的翻译事件不该改写本任务的重试点
          const current = jobRef.current;
          if (current != null && payload?.job_id === current && typeof payload.seq === "number") {
            const floor = payload.seq;
            sinceFloorRef.current =
              sinceFloorRef.current == null
                ? floor
                : Math.min(sinceFloorRef.current, floor);
          }
          if (timer.current != null) window.clearTimeout(timer.current);
          timer.current = window.setTimeout(() => setToken((n) => n + 1), 1500);
        });
      } catch {
        /* 浏览器 dev 模式没有 Tauri 事件系统 */
      }
    })();
    return () => {
      unlisten?.();
      if (timer.current != null) window.clearTimeout(timer.current);
    };
  }, [enabled]);

  return enabled ? index : null;
}
