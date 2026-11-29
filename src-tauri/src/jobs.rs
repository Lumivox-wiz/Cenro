//! 翻译任务的数据层。
//!
//! P1.2.1 只落两件事：两张表的建表语句（在 `db::SCHEMA` 里）与**配置身份**
//! （[`config_hash`]）。状态机是 P1.2.2，命令与生命周期锁是 P1.2.3，worker 是 P1.2.4。
//!
//! 为什么配置身份要单独算：任务表的唯一索引里有 `config_hash`，
//! 目的是「同一本书、同一范围、同一份配置，同时只能有一个活跃任务」。
//! 这里算错的两个方向都有代价——算宽了，用户换目标语言会被无理由挡住；
//! 算窄了，同一章被翻两遍、结果两份。

// P1.2.1 只落结构，消费者（命令层 P1.2.3、worker P1.2.4）还没接上来，
// 所以这一模块在生产构建里暂时是「死代码」。**P1.2.3 接上 `create` 时删掉这行**，
// 让 dead_code 恢复成真实信号——它挡住过不少「以为在用、其实没人调」的函数。
#![allow(dead_code)]

use sha2::{Digest, Sha256};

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
}
