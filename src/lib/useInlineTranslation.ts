import { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { jobApi, type JobBatchText } from "../api";
import { JOB_EVENT } from "./jobs";
import { indexTranslations, type TranslationIndex } from "./inlineTranslation";

/**
 * 当前书的译文索引，供正文内嵌用。
 *
 * 只取**最近一条有译完批次的**任务：同一本书可能翻过好几次，
 * 全混进来会让同一段出现两份译文，且说不清哪份是新的。
 * 任务列表里 `created_at` 是秒，同秒时按 id 兜底——顺序要与后端
 * `export_job_ids` 的「创建时间 + id」一致。
 *
 * 加载失败一律当「没有译文」：译文是加速阅读的附加层，不能因为它
 * 读不出来就把正文弄成错误页。
 */
export function useInlineTranslation(bookId: string, enabled: boolean): TranslationIndex | null {
  const [index, setIndex] = useState<TranslationIndex | null>(null);
  const [token, setToken] = useState(0);
  const timer = useRef<number | null>(null);

  useEffect(() => {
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
        const batches: JobBatchText[] = await jobApi.text(recent.id);
        if (alive) setIndex(indexTranslations(batches));
      } catch {
        if (alive) setIndex(null);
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
        unlisten = await listen(JOB_EVENT, () => {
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
