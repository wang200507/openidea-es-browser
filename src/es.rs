//! Elasticsearch HTTP 客户端封装。
//!
//! 全部请求走 `host::fetch`（IDE 宿主代理），支持的能力边界由 manifest 声明：
//! `net:setting:es.url`（HTTPS）与 `net.http:setting:es.url`（明文 HTTP）。
//! 认证头使用 `{{secret:es.auth}}` 占位符，由 IDE 从系统钥匙串注入，
//! 本插件任何时刻都无法读取凭据。**只读设计**：只发 GET 与 POST _search/_count。

use openidea_plugin::{host, Error, HttpRequest};
use serde_json::Value;

/// ES 地址的设置键（manifest 中 `net.*:setting:<key>` 引用同一批键）。
/// 支持最多 3 套 ES 服务；API 限制：一个 string 设置只能派生一个主机的授权。
pub const URL_SETTINGS: [&str; 3] = ["es.url", "es.url2", "es.url3"];
/// 超时秒数设置键。
pub const TIMEOUT_SETTING: &str = "es.timeoutSeconds";
/// Authorization 头的密钥名（[[contributes.secrets]]）。
pub const AUTH_SECRET: &str = "es.auth";

/// 从设置读取并规范化的 ES 基地址。
#[derive(Debug, Clone, PartialEq)]
pub struct EsBase {
    /// 形如 `http://host:9200`（无尾斜杠）。
    pub url: String,
}

impl EsBase {
    /// 规范化用户输入：补默认 scheme（无 scheme 视为 http，符合内网 ES 惯例）、
    /// 去尾斜杠、去掉路径部分（只保留 scheme://host[:port]）。
    pub fn normalize(input: &str) -> Result<Self, Error> {
        let s = input.trim();
        if s.is_empty() {
            return Err(Error::Failed(
                "请在 Settings › Plugins › ES Browser 中填写 Elasticsearch 地址（如 http://10.0.0.1:9200）"
                    .into(),
            ));
        }
        let with_scheme = if s.starts_with("http://") || s.starts_with("https://") {
            s.to_string()
        } else {
            format!("http://{s}")
        };
        // 只保留 scheme://authority；忽略用户误填的路径/查询。
        let (scheme, rest) = with_scheme
            .split_once("://")
            .ok_or_else(|| Error::Failed(format!("无法解析的 ES 地址：{s}")))?;
        let authority = rest
            .split(['/', '?', '#'])
            .next()
            .unwrap_or_default()
            .trim_end_matches('/');
        if authority.is_empty() {
            return Err(Error::Failed(format!("ES 地址缺少主机：{s}")));
        }
        Ok(Self {
            url: format!("{scheme}://{authority}"),
        })
    }
}

/// 读取全部连接槽位：返回 (设置键, 结果) 列表；空白键被跳过。
pub fn slots_from_settings() -> Vec<(&'static str, Result<EsBase, String>)> {
    URL_SETTINGS
        .iter()
        .filter_map(|key| {
            let raw = host::setting_string(key).unwrap_or_default();
            if raw.trim().is_empty() {
                return None; // 未填写的槽位直接不出现
            }
            Some((*key, EsBase::normalize(&raw).map_err(|e| format!("{key}: {e}"))))
        })
        .collect()
}

/// 是否至少配置了一个连接。
pub fn any_configured() -> bool {
    URL_SETTINGS
        .iter()
        .any(|k| !host::setting_string(k).unwrap_or_default().trim().is_empty())
}

/// 一个只读 ES 请求上下文（基地址 + 超时）。
pub struct EsClient {
    pub base: EsBase,
    timeout_ms: u32,
}

impl EsClient {
    pub fn new(base: EsBase) -> Result<Self, Error> {
        let timeout = host::setting_number(TIMEOUT_SETTING)
            .unwrap_or(15.0)
            .clamp(1.0, 120.0) as u32
            * 1000;
        Ok(Self {
            base,
            timeout_ms: timeout,
        })
    }

    /// 构造带认证占位符与超时的请求。
    ///
    /// 注意：ES 6.0+ 严格校验内容类型，带 body 的请求缺 `Content-Type`
    /// 会直接返回 HTTP 406，因此 body 存在时必须显式声明。
    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> HttpRequest {
        let mut req = HttpRequest {
            method: method.into(),
            url: format!("{}{}", self.base.url, path),
            headers: Vec::new(),
            body: body.map(|b| b.to_string().into_bytes()),
            timeout_ms: Some(self.timeout_ms),
        };
        if body.is_some() {
            req.headers
                .push(("Content-Type".into(), "application/json".into()));
        }
        req.headers.push(("Accept".into(), "application/json".into()));
        if host::secret_is_set(AUTH_SECRET) {
            req.headers
                .push(("Authorization".into(), "{{secret:es.auth}}".into()));
        }
        req
    }

    /// 执行请求并解析 JSON；非 2xx 时把 ES 的 error.reason 透传成可读错误。
    pub fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, Error> {
        let resp = host::fetch(&self.request(method, path, body))?;
        let text = resp.text();
        if !(200..300).contains(&resp.status) {
            return Err(Error::Failed(describe_http_error(resp.status, &text)));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text)
            .map_err(|e| Error::Failed(format!("响应不是合法 JSON（HTTP {}）：{e}", resp.status)))
    }

    /// 集群信息：GET /。
    pub fn cluster_info(&self) -> Result<Value, Error> {
        self.call("GET", "/", None)
    }

    /// 集群健康：GET /_cluster/health。
    pub fn health(&self) -> Result<Value, Error> {
        self.call("GET", "/_cluster/health", None)
    }

    /// 索引列表：GET /_cat/indices?format=json&h=*。
    pub fn indices(&self) -> Result<Vec<IndexInfo>, Error> {
        let v = self.call(
            "GET",
            "/_cat/indices?format=json&h=index,health,status,docs.count,store.size,uuid&bytes=b",
            None,
        )?;
        Ok(parse_indices(&v))
    }

    /// Mapping：GET /{index}/_mapping。
    pub fn mapping(&self, index: &str) -> Result<Value, Error> {
        self.call("GET", &format!("/{}/_mapping", encode_index(index)?), None)
    }

    /// 索引设置：GET /{index}/_settings。
    pub fn index_settings(&self, index: &str) -> Result<Value, Error> {
        self.call("GET", &format!("/{}/_settings", encode_index(index)?), None)
    }

    /// 只读检索：POST /{index}/_search（绝不写）。
    pub fn search(&self, index: &str, body: &Value) -> Result<Value, Error> {
        self.call(
            "POST",
            &format!("/{}/_search", encode_index(index)?),
            Some(body),
        )
    }
}

/// 索引名只允许出现在 URL path 段：拒绝路径穿越与控制字符。
pub fn encode_index(index: &str) -> Result<&str, Error> {
    let name = index.trim();
    if name.is_empty()
        || name.len() > 255
        || name.contains('/')
        || name.contains('?')
        || name.contains('#')
        || name.contains("..")
        || name.chars().any(|c| c.is_control())
    {
        return Err(Error::Failed(format!("非法索引名：{index}")));
    }
    Ok(name)
}

/// 把 HTTP 状态码 + ES 错误体转成一句话错误。
pub fn describe_http_error(status: u16, body: &str) -> String {
    let reason = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("error").and_then(|e| {
                // 现代格式：error.reason 或 error[{type,reason}][0]
                e.get("reason")
                    .and_then(|r| r.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| {
                        e.as_array()
                            .and_then(|a| a.first())
                            .and_then(|e| e.get("reason"))
                            .and_then(|r| r.as_str())
                            .map(|s| s.to_string())
                    })
            })
        })
        .unwrap_or_default();
    let hint = match status {
        401 | 403 => "（认证/权限失败：检查 Settings › Plugins › ES Browser 中的 Authorization 密钥）",
        404 => "（索引不存在或地址有误）",
        406 => "（内容类型不被接受：插件已默认补发 Content-Type，若仍出现请检查 ES 版本兼容性）",
        503 => "（集群不可用）",
        _ => "",
    };
    if reason.is_empty() {
        format!("ES 返回 HTTP {status}{hint}")
    } else {
        format!("ES 返回 HTTP {status}{hint}：{reason}")
    }
}

/// 解析 /_cat/indices 的 JSON 数组；字段缺失时优雅降级。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IndexInfo {
    pub name: String,
    pub health: String,
    pub status: String,
    /// 文档数（原始字符串，保留 "-" 占位）。
    pub docs: String,
    /// 存储字节数字符串。
    pub store: String,
}

pub fn parse_indices(v: &Value) -> Vec<IndexInfo> {
    let arr = match v {
        Value::Array(a) => a.clone(),
        _ => return Vec::new(),
    };
    arr.iter()
        .filter_map(|item| {
            let name = item.get("index")?.as_str()?.to_string();
            Some(IndexInfo {
                name,
                health: str_field(item, "health"),
                status: str_field(item, "status"),
                docs: str_field(item, "docs.count"),
                store: str_field(item, "store.size"),
            })
        })
        .collect()
}

fn str_field(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// 人类可读的索引行：`name (docs, size)`。
pub fn format_index_row(i: &IndexInfo) -> String {
    let docs = if i.docs.is_empty() || i.docs == "-" {
        "?".to_string()
    } else {
        i.docs.clone()
    };
    let size = if i.store.is_empty() || i.store == "-" {
        "?".to_string()
    } else {
        format_store(&i.store)
    };
    format!("{docs} docs · {size}")
}

/// 字节数字符串转人类可读（输入是 bytes=b 下的纯数字）。
pub fn format_store(raw: &str) -> String {
    let bytes: f64 = match raw.parse() {
        Ok(b) => b,
        Err(_) => return raw.to_string(),
    };
    const KB: f64 = 1024.0;
    if bytes < KB {
        format!("{bytes} B")
    } else if bytes < KB * KB {
        format!("{:.1} KB", bytes / KB)
    } else if bytes < KB * KB * KB {
        format!("{:.1} MB", bytes / (KB * KB))
    } else {
        format!("{:.1} GB", bytes / (KB * KB * KB))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_urls() {
        assert_eq!(
            EsBase::normalize("10.0.0.1:9200").unwrap().url,
            "http://10.0.0.1:9200"
        );
        assert_eq!(
            EsBase::normalize("https://es.example.com/").unwrap().url,
            "https://es.example.com"
        );
        assert_eq!(
            EsBase::normalize(" http://1.2.3.4:9200/some/path ").unwrap().url,
            "http://1.2.3.4:9200"
        );
        assert!(EsBase::normalize("").is_err());
        assert!(EsBase::normalize("http://").is_err());
    }

    #[test]
    fn rejects_bad_index_names() {
        assert!(encode_index("logs-2026").is_ok());
        assert!(encode_index("a/b").is_err());
        assert!(encode_index("a?b").is_err());
        assert!(encode_index("..").is_err());
        assert!(encode_index("").is_err());
    }

    #[test]
    fn parses_cat_indices() {
        let v: Value = serde_json::from_str(
            r#"[
            {"index":"logs-2026","health":"green","status":"open","docs.count":"1234","store.size":"5242880","uuid":"abc"},
            {"index":".kibana","health":"yellow","status":"open","docs.count":"-","store.size":"-","uuid":"def"}
        ]"#,
        )
        .unwrap();
        let idx = parse_indices(&v);
        assert_eq!(idx.len(), 2);
        assert_eq!(idx[0].name, "logs-2026");
        assert_eq!(idx[0].docs, "1234");
        assert_eq!(format_index_row(&idx[0]), "1234 docs · 5.0 MB");
        assert_eq!(format_index_row(&idx[1]), "? docs · ?");
        assert!(parse_indices(&Value::Null).is_empty());
    }

    #[test]
    fn formats_store_sizes() {
        assert_eq!(format_store("512"), "512 B");
        assert_eq!(format_store("1024"), "1.0 KB");
        assert_eq!(format_store("1048576"), "1.0 MB");
        assert_eq!(format_store("notanumber"), "notanumber");
    }

    #[test]
    fn describes_errors() {
        let body = r#"{"error":{"root_cause":[],"type":"index_not_found_exception","reason":"no such index [foo]"},"status":404}"#;
        assert_eq!(
            describe_http_error(404, body),
            "ES 返回 HTTP 404（索引不存在或地址有误）：no such index [foo]"
        );
        assert_eq!(describe_http_error(500, "not json"), "ES 返回 HTTP 500");
        let legacy = r#"{"error":[{"type":"x","reason":"boom"}],"status":500}"#;
        assert!(describe_http_error(500, legacy).contains("boom"));
    }
}
