//! 本机翻译服务探测。
//!
//! 三条硬约束（见 `docs/TRANSLATION_VERIFY.md` 第二节）：
//!
//! 1. **只探固定白名单，不扫端口段**。扫端口会被用户当成入侵行为，而且 `/24` 上
//!    随便一个 Web 服务都可能回 200，探出来也用不了。
//! 2. **只读健康检查**：`GET /v1/models` 或 `GET /api/tags`。不发正文、不带 Key，
//!    所以探测结果不会把任何隐私带出本机。
//! 3. **用户触发才探**。这个模块没有任何「启动时跑一次」的调用点——
//!    开机就对七个端口发请求，既慢又像恶意软件。
//!
//! 手机上直接跳过：`127.0.0.1` 在手机上指手机自己，探出「没找到」是必然的假阴性，
//! 还会让用户以为电脑上的服务坏了。

use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceKind {
    /// koboldcpp 默认端口，模型名通常被忽略
    Koboldcpp,
    /// Ollama：模型名必须是真名（`qwen2.5:7b`），所以要回传一个可用模型
    Ollama,
    LmStudio,
    /// 其余 OpenAI 兼容服务
    Compatible,
}

impl ServiceKind {
    fn label(self) -> &'static str {
        match self {
            ServiceKind::Koboldcpp => "koboldcpp",
            ServiceKind::Ollama => "Ollama",
            ServiceKind::LmStudio => "LM Studio",
            ServiceKind::Compatible => "OpenAI 兼容服务",
        }
    }

    fn priority(self) -> u8 {
        match self {
            ServiceKind::Koboldcpp => 0,
            ServiceKind::Ollama => 1,
            ServiceKind::LmStudio => 2,
            ServiceKind::Compatible => 3,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeHit {
    pub kind: ServiceKind,
    /// 给用户看的中文/产品名
    pub label: String,
    pub host: &'static str,
    pub port: u16,
    /// 点「使用」时写进 prefs 的 chat/completions 地址
    pub endpoint: String,
    /// 服务报告的模型，最多 8 个（只是给人认，不是完整列表）
    pub models: Vec<String>,
    /// 写进 prefs 的模型名。Ollama 必须填真名，其余填 `local` 即可
    pub suggested_model: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeReport {
    pub hits: Vec<ProbeHit>,
    /// `Some("mobile")` 表示这一端不该探；`None` 表示探过了
    pub skipped_reason: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct Target {
    host: &'static str,
    port: u16,
    kind: ServiceKind,
}

/*
 * 七个目标，写死。
 *
 * 为什么 `localhost:8080` 不在里面：8080 是前端开发服务器最常用的端口，
 * localhost:8080 探到一个 Vite / webpack 的默认页会被解析失败挡掉，
 * 但白白多花一次请求；127.0.0.1:8080 留着，是因为少数网关确实挂在那里。
 *
 * 127.0.0.1 与 localhost 同名端口会重复（多数系统上 localhost 就解析到 127.0.0.1），
 * 结果按「端口 + 模型列表」去重，优先保留 127.0.0.1 那条。
 */
const TARGETS: [Target; 7] = [
    Target {
        host: "127.0.0.1",
        port: 5001,
        kind: ServiceKind::Koboldcpp,
    },
    Target {
        host: "127.0.0.1",
        port: 11434,
        kind: ServiceKind::Ollama,
    },
    Target {
        host: "127.0.0.1",
        port: 1234,
        kind: ServiceKind::LmStudio,
    },
    Target {
        host: "127.0.0.1",
        port: 8080,
        kind: ServiceKind::Compatible,
    },
    Target {
        host: "localhost",
        port: 5001,
        kind: ServiceKind::Koboldcpp,
    },
    Target {
        host: "localhost",
        port: 11434,
        kind: ServiceKind::Ollama,
    },
    Target {
        host: "localhost",
        port: 1234,
        kind: ServiceKind::LmStudio,
    },
];

/// 探一次。七个目标并发，最坏 ~1.2 秒而不是 7 × 1.2 秒。
pub fn probe_all(mobile: bool) -> ProbeReport {
    if mobile {
        return ProbeReport {
            hits: Vec::new(),
            skipped_reason: Some("mobile".to_string()),
        };
    }

    let handles: Vec<_> = TARGETS
        .iter()
        .copied()
        .map(|t| std::thread::spawn(move || probe_one(&t)))
        .collect();

    let mut hits: Vec<ProbeHit> = handles
        .into_iter()
        .filter_map(|h| h.join().ok().flatten())
        .collect();

    // 相邻项才好去重：先按端口，同端口让 127.0.0.1 排在 localhost 前
    hits.sort_by(|a, b| {
        a.port
            .cmp(&b.port)
            .then((a.host == "localhost").cmp(&(b.host == "localhost")))
    });
    hits.dedup_by(|a, b| a.port == b.port && a.models == b.models);
    // 再去重后的稳定排序：koboldcpp → Ollama → LM Studio → 其它
    hits.sort_by_key(|h| h.kind.priority());

    ProbeReport {
        hits,
        skipped_reason: None,
    }
}

fn probe_one(target: &Target) -> Option<ProbeHit> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(1200))
        .connect_timeout(Duration::from_millis(600))
        .build()
        .ok()?;

    let health_url = if target.kind == ServiceKind::Ollama {
        format!("http://{}:{}/api/tags", target.host, target.port)
    } else {
        format!("http://{}:{}/v1/models", target.host, target.port)
    };
    let resp = client.get(&health_url).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.text().ok()?;

    // 解析不出来不算命中：8080 上常见的是前端开发服务器，它的 200 不代表翻译服务
    let mut models = if target.kind == ServiceKind::Ollama {
        parse_ollama_models(&body)?
    } else {
        parse_openai_models(&body)?
    };
    models.truncate(8);

    let suggested_model = if target.kind == ServiceKind::Ollama {
        // Ollama 不认 `local`：model 填错会 404，所以直接用它自己报的名字
        models.first().cloned().unwrap_or_default()
    } else {
        // koboldcpp / LM Studio 会忽略 model 字段，填 `local` 就行
        "local".to_string()
    };

    Some(ProbeHit {
        kind: target.kind,
        label: target.kind.label().to_string(),
        host: target.host,
        port: target.port,
        endpoint: format!("http://{}:{}/v1/chat/completions", target.host, target.port),
        models,
        suggested_model,
    })
}

/// OpenAI 兼容服务的 `/v1/models`：`{"data":[{"id":"..."}]}`
fn parse_openai_models(body: &str) -> Option<Vec<String>> {
    let v: Value = serde_json::from_str(body).ok()?;
    let rows = v.get("data")?.as_array()?;
    Some(
        rows.iter()
            .filter_map(|r| r.get("id").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .collect(),
    )
}

/// Ollama 的 `/api/tags`：`{"models":[{"name":"qwen2.5:7b"}]}`
fn parse_ollama_models(body: &str) -> Option<Vec<String>> {
    let v: Value = serde_json::from_str(body).ok()?;
    let rows = v.get("models")?.as_array()?;
    Some(
        rows.iter()
            .filter_map(|r| r.get("name").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitelist_has_seven_fixed_targets() {
        assert_eq!(TARGETS.len(), 7);
        let ports: Vec<u16> = TARGETS.iter().map(|t| t.port).collect();
        assert_eq!(ports, vec![5001, 11434, 1234, 8080, 5001, 11434, 1234]);
        // 不扫端口段：地址必须全是回环
        assert!(TARGETS
            .iter()
            .all(|t| t.host == "127.0.0.1" || t.host == "localhost"));
    }

    #[test]
    fn parses_openai_model_list() {
        let models = parse_openai_models(
            r#"{"object":"list","data":[{"id":"local","object":"model"},{"id":"gpt-4o"}]}"#,
        )
        .unwrap();
        assert_eq!(models, vec!["local", "gpt-4o"]);
    }

    #[test]
    fn parses_ollama_tag_list() {
        let models =
            parse_ollama_models(r#"{"models":[{"name":"qwen2.5:7b"},{"name":"llama3.2"}]}"#)
                .unwrap();
        assert_eq!(models, vec!["qwen2.5:7b", "llama3.2"]);
    }

    #[test]
    fn wrong_json_shape_is_not_a_hit() {
        // Vite 的默认页也回 200，但没有 data / models 字段——不能算探到服务
        assert!(parse_openai_models("<html>hi</html>").is_none());
        assert!(parse_openai_models(r#"{"data":"not-an-array"}"#).is_none());
        assert!(parse_ollama_models(r#"{"models":[]}"#) == Some(Vec::new()));
    }

    #[test]
    fn mobile_skips_without_any_probe() {
        let report = probe_all(true);
        assert!(report.hits.is_empty());
        assert_eq!(report.skipped_reason.as_deref(), Some("mobile"));
    }

    #[test]
    fn loopback_ip_hit_is_kept_over_localhost() {
        let hit = |host: &'static str, models: Vec<String>| ProbeHit {
            kind: ServiceKind::Koboldcpp,
            label: "koboldcpp".into(),
            host,
            port: 5001,
            endpoint: format!("http://{host}:5001/v1/chat/completions"),
            models,
            suggested_model: "local".into(),
        };
        let mut hits = vec![
            hit("localhost", vec!["m".into()]),
            hit("127.0.0.1", vec!["m".into()]),
        ];
        hits.sort_by(|a, b| {
            a.port
                .cmp(&b.port)
                .then((a.host == "localhost").cmp(&(b.host == "localhost")))
        });
        hits.dedup_by(|a, b| a.port == b.port && a.models == b.models);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].host, "127.0.0.1");
    }
}
