/**
 * 译文入口。
 *
 * 走到模型的路只有一条：**OpenAI 兼容端点**，走后端 reqwest。
 * 前端直连会被 CSP 的 `connect-src` 拦掉，改 CSP 等于开一个任意出网的口子。
 *
 * 曾经还有第二条：系统内置 `Translator` API（Chrome 138+ / Edge 148+ 桌面）。
 * 实测在 WebView2 里 `ja→zh` / `en→zh` **全部 `unavailable`**（同一语言对在 Edge
 * 浏览器里是 `downloadable`）——WebView2 不装 Chromium 那套语言包组件。
 * 探针只能证明「接口存在」，不能证明「能力可用」，所以只保留探测与如实告知，
 * 不把它当 Provider。
 *
 * 提示词两维：`kind`（场景：气泡 / 正文 / 文档）由调用方按格式决定，
 * `mode`（风格：直译 / 通顺 / 文学）由用户在设置里选。
 */
import { invoke } from "@tauri-apps/api/core";
import {
  DEFAULT_PREFS,
  dropLegacyApiKey,
  loadPrefs,
  peekLegacyApiKey,
  type TranslateMode,
} from "./prefs";

/** 内容场景。与 Rust 侧 `translate::Kind` 的 serde 值一一对应 */
export type TranslateKind = "bubble" | "prose" | "plain";

export type TranslateConfig = {
  endpoint: string;
  model: string;
  target: string;
  /** 场景。缺省按正文处理——宁可把漫画翻成段落，也不要让小说被压成对话体 */
  kind: TranslateKind;
  mode: TranslateMode;
};

/**
 * 配置就住在 `Prefs` 里（和字号、主题同一套存储与「恢复默认」），
 * 不再单独开一个 localStorage 键——两处存同一件事，迟早对不上。
 *
 * 注意这里**没有 apiKey**：Key 由 Rust 侧 `secrets` 模块保管，
 * 前端只在设置页做「保存 / 清除」，任何一次翻译请求都不带明文。
 */
export function loadConfig(kind: TranslateKind = "prose"): TranslateConfig {
  const p = loadPrefs();
  return {
    endpoint: p.translateEndpoint || DEFAULT_PREFS.translateEndpoint,
    model: p.translateModel || DEFAULT_PREFS.translateModel,
    target: p.translateTarget || DEFAULT_PREFS.translateTarget,
    kind,
    mode: p.translateMode ?? DEFAULT_PREFS.translateMode,
  };
}

export type TranslateOutcome = { texts: string[]; batches: number };

/** 一批译文。返回与输入等长，空字符串表示模型没给这一行（前端退回原文）。 */
export async function translateBatch(
  texts: string[],
  cfg: TranslateConfig = loadConfig(),
): Promise<TranslateOutcome> {
  return invoke<TranslateOutcome>("translate_texts", { texts, config: cfg });
}

/**
 * 同样的翻译请求，但**绕过译文缓存**。
 *
 * 只给设置页「测试连接」用：缓存里有 `hello` 不代表服务现在活着。
 * 绕过时后端也不写缓存，避免测试句混进用户正文的译文里。
 */
export async function translateBatchUncached(
  texts: string[],
  cfg: TranslateConfig = loadConfig(),
): Promise<TranslateOutcome> {
  return invoke<TranslateOutcome>("translate_texts", {
    texts,
    config: cfg,
    useCache: false,
  });
}

/* ---------------- 本机服务探测 ---------------- */

/** 与 Rust 侧 `probe::ServiceKind` 的 serde 值一致 */
export type ProbeServiceKind = "koboldcpp" | "ollama" | "lm_studio" | "compatible";

export interface ProbeHit {
  kind: ProbeServiceKind;
  label: string;
  host: string;
  port: number;
  /** 点「使用」写进 prefs 的 chat/completions 地址 */
  endpoint: string;
  /** 最多 8 个，只是让人认出是哪个服务 */
  models: string[];
  /** Ollama 必须是真模型名，其余填 local 即可 */
  suggested_model: string;
}

export interface ProbeReport {
  hits: ProbeHit[];
  /** "mobile" 表示这一端跳过了探测；null 表示探过 */
  skipped_reason: "mobile" | null;
}

/**
 * 探本机服务。后端只走固定白名单 + 只读健康检查，不发正文、不带 Key。
 * **只在用户点按钮时调用**——启动时静默探测既慢又像恶意软件。
 */
export const probeLocalServices = (): Promise<ProbeReport> =>
  invoke<ProbeReport>("probe_translation_services");

export type SecretState = {
  /** 后端是否已存有 Key */
  configured: boolean;
  /** `dpapi`（Windows，密文与账户绑定）/ `private-file`（私有目录 + 0600） */
  backend: string;
};

/** Key 的存取。前端拿不到明文，只能写、只能问「配没配」。 */
export const secretApi = {
  state: () => invoke<SecretState>("secret_state"),
  set: (value: string) => invoke<SecretState>("secret_set", { value }),
  clear: () => invoke<SecretState>("secret_clear"),
};

/**
 * 把 1.0.x 留在 localStorage 里的明文 Key 迁到后端凭据存储。
 *
 * 顺序不能反：**先存成、再删旧**。存失败就原样留在 localStorage 并返回 false，
 * 下次启动再试——宁可多留一轮明文，也不要升级一次就把用户的 Key 弄丢。
 *
 * 幂等：没有遗留值、或已经迁过，直接返回 true。
 */
let migration: Promise<boolean> | null = null;

export function migrateLegacyApiKey(): Promise<boolean> {
  if (migration) return migration;
  migration = (async () => {
    const legacy = peekLegacyApiKey();
    if (!legacy) return true;
    try {
      const st = await secretApi.set(legacy);
      if (!st.configured) return false;
      dropLegacyApiKey();
      return true;
    } catch {
      return false;
    }
  })();
  return migration;
}

export type SystemTranslatorState =
  | { kind: "absent" }
  | { kind: "unavailable"; reason: string }
  | { kind: "ready" };

/**
 * 探一下系统 Translator。
 *
 * 只做探测、不发起下载：`Translator.create()` 要求用户手势，
 * 在打开页面时静默初始化会直接抛 `NotAllowedError`。
 * 结果只用于在设置页解释「为什么内置翻译用不了」，不参与 Provider 选择。
 */
export async function probeSystemTranslator(
  source: string,
  target: string,
): Promise<SystemTranslatorState> {
  const api = (self as unknown as {
    Translator?: {
      availability?: (o: { sourceLanguage: string; targetLanguage: string }) => Promise<string>;
    };
  }).Translator;
  if (!api?.availability) return { kind: "absent" };
  try {
    const state = await api.availability({ sourceLanguage: source, targetLanguage: target });
    if (state === "available" || state === "downloadable" || state === "downloading") {
      return { kind: "ready" };
    }
    return { kind: "unavailable", reason: state };
  } catch (e) {
    return { kind: "unavailable", reason: e instanceof Error ? e.message : String(e) };
  }
}
