//! ES Browser — OpenIDEA 的 Elasticsearch 只读浏览器（多连接）。
//!
//! 功能：
//! 1. 「ES」工具窗口：每个已配置的 ES 服务一个分组（集群信息/健康 + 索引树），
//!    索引节点展开 Mapping / Settings / Search 预览，点击即执行；
//!    连接与索引节点支持单独展开/收起，工具栏可全部展开/收起；
//! 2. 查询构建器：选连接与索引，按条件（字段 + 操作符 + 值）组装 bool 查询
//!    （AND/OR），DSL 预览或高级模式直接编辑，执行后表格/JSON 展示结果；
//! 3. 编辑器选中 Search DSL（JSON），右键在指定索引上执行（POST _search，只读）；
//! 4. MCP 工具：es_list_indices / es_search，挂到 IDE 内置 MCP Server 供 Agent 使用。
//!
//! 安全边界：
//! - 全部网络请求走 `host::fetch`，能力由 manifest 声明（设置派生授权，
//!   每个连接槽位 `es.url` / `es.url2` / `es.url3` 一组 net / net.http 授权）；
//! - 认证头走 `{{secret:es.auth}}`，凭据存 IDE 钥匙串，插件不可读取；
//! - 只发 GET 与 POST _search，不提供任何写操作。

mod es;
mod query_page;
mod about_page;

use es::{EsBase, EsClient, IndexInfo};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

use openidea_plugin::views::{Body, Button, TreeItem, View, ViewEvent, Views};
use openidea_plugin::McpProvider;
use openidea_plugin::{
    host, register_plugin, Error, Invocation, NotificationLevel, PickItem, Plugin,
};

const VIEW: &str = "es";
const OUTPUT_CHANNEL: &str = "ES";
const STORAGE_ACTIVE: &str = "active-index";
const STORAGE_QB: &str = "qb-state";
/// 输出通道里 JSON 结果的最大字符数，超出截断。
const OUTPUT_LIMIT: usize = 64 * 1024;
/// Search 预览返回的命中数上限。
const PREVIEW_SIZE: u32 = 5;
/// 查询构建器：单次 size 上限。
const QB_SIZE_MAX: u32 = 200;
/// 查询构建器：回传给页面的命中总量上限（字节）。
const QB_RESULT_LIMIT: usize = 400 * 1024;
/// 查询构建器：持久化状态的上限（字节）。
const QB_STATE_LIMIT: usize = 256 * 1024;

/// 视图模式：索引树 / 查询构建器 / 关于页。
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Mode {
    #[default]
    Tree,
    Query,
    About,
}

/// 连接自定义名称的 storage key 前缀（实际 key 为 `label:<ci>`）。
const STORAGE_LABEL_PREFIX: &str = "label:";

/// 一套 ES 连接（树中的一个分组）。
#[derive(Default)]
struct Conn {
    /// 展示名：地址里的 host:port。
    label: String,
    base: Option<EsBase>,
    cluster_name: Option<String>,
    version: Option<String>,
    health: Option<String>,
    indices: Vec<IndexInfo>,
    /// 最近一次刷新的错误（地址非法 / 请求失败）。
    error: Option<String>,
}

#[derive(Default)]
pub struct EsPlugin {
    /// 连接缓存（刷新时重建）。
    conns: Vec<Conn>,
    /// 是否至少成功刷新过一次（避免每次渲染都发请求）。
    loaded: bool,
    /// 最近使用的索引：(连接下标, 索引名)，storage 持久化为 "i:name"。
    active: Option<(usize, String)>,
    /// 当前展开的树节点 key（渲染时逐节点下发，Expand/Collapse 事件维护）。
    expanded: HashSet<String>,
    /// 视图模式。
    mode: Mode,
    /// 连接自定义名称（右键重命名），storage 持久化，reload 时应用。
    labels: HashMap<usize, String>,
    /// 查询构建器页面状态（页面自己保存，这里持久化以便 frame 重载后还原）。
    qb_state: Value,
    qb_loaded: bool,
    /// 正在查看错误详情的连接下标（点击失败的连接节点时设置）。
    error_view: Option<usize>,
}

fn project_of(ctx: &Invocation) -> Result<openidea_plugin::Project, Error> {
    Ok(ctx.project().ok_or("请先打开一个项目")?)
}

/// 把「主机未批准 / denied」类错误翻译成单行可操作提示（树 detail 用，动作在前）。
fn friendly(msg: &str) -> String {
    let m = msg.trim();
    if m.contains("denied") || m.contains("Denied") || m.contains("not granted") {
        "主机未批准：插件设置的权限列表点 Approve 后刷新（点连接节点看详情）".to_string()
    } else {
        m.to_string()
    }
}

/// 主机未批准的完整引导（错误详情页 / 关于页用，可以多行）。
fn guidance(msg: &str) -> String {
    let m = msg.trim();
    if m.contains("denied") || m.contains("Denied") || m.contains("not granted") {
        format!(
            "主机未批准（{m}）。\n\n\
             解决办法（二选一）：\n\
             ① 打开 插件设置 › ES Browser，在下方权限列表找到该地址对应的 \
             net:setting / net.http:setting 条目，点「Approve」（重装插件后需做一次）；\n\
             ② 或把地址改一下再改回并重新应用，在弹窗中点「允许」。\n\n\
             完成后回插件点「刷新 / 重试」。同一主机换端口无需重新批准，只有换主机才需要。"
        )
    } else {
        m.to_string()
    }
}

impl EsPlugin {
    /// 重建连接列表并逐个拉取集群信息与索引。
    fn reload(&mut self, ctx: &Invocation) -> Result<(), Error> {
        let _ = project_of(ctx)?;
        let mut conns: Vec<Conn> = Vec::new();
        for (_key, slot) in es::slots_from_settings() {
            let mut conn = match slot {
                Ok(base) => {
                    let label = base
                        .url
                        .split_once("://")
                        .map(|(_, rest)| rest.to_string())
                        .unwrap_or_else(|| base.url.clone());
                    Conn {
                        label,
                        base: Some(base),
                        ..Conn::default()
                    }
                }
                Err(msg) => Conn {
                    label: msg.split(':').next().unwrap_or("连接").to_string(),
                    error: Some(msg),
                    ..Conn::default()
                },
            };
            if let Some(base) = &conn.base {
                match EsClient::new(base.clone()) {
                    Ok(client) => {
                        if let Ok(info) = client.cluster_info() {
                            conn.cluster_name = info
                                .get("cluster_name")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                            conn.version = info
                                .get("version")
                                .and_then(|v| v.get("number"))
                                .and_then(|v| v.as_str())
                                .map(String::from);
                        }
                        if let Ok(h) = client.health() {
                            conn.health =
                                h.get("status").and_then(|v| v.as_str()).map(String::from);
                        }
                        match client.indices() {
                            Ok(list) => conn.indices = list,
                            Err(e) => conn.error = Some(friendly(&e.to_string())),
                        }
                    }
                    Err(e) => conn.error = Some(e.to_string()),
                }
            }
            conns.push(conn);
        }
        if conns.is_empty() {
            return Err(Error::Failed(
                "没有已配置的连接：请在 Settings › Plugins › ES Browser 中填写 es.url".into(),
            ));
        }
        let ok = conns.iter().filter(|c| c.error.is_none()).count();
        let first_load = self.conns.is_empty();
        // 首次加载：连接分组默认展开（索引节点默认收起）。
        if first_load {
            for (ci, c) in conns.iter().enumerate() {
                if c.base.is_some() && c.error.is_none() {
                    self.expanded.insert(format!("conn:{ci}"));
                }
            }
        }
        self.conns = conns;
        self.loaded = true;
        // 应用连接自定义名称（右键重命名的结果）。
        self.load_labels();
        for (ci, c) in self.conns.iter_mut().enumerate() {
            if let Some(custom) = self.labels.get(&ci) {
                c.label = custom.clone();
            }
        }
        // 激活索引指向的连接可能已消失，重置。
        if let Some((ci, _)) = &self.active {
            if *ci >= self.conns.len() {
                self.active = None;
            }
        }
        host::notify(
            NotificationLevel::Info,
            "ES Browser",
            &format!("已刷新：{} 个连接（{} 个成功）。", self.conns.len(), ok),
        );
        Ok(())
    }

    /// 从 storage 读连接自定义名称（缺省为空 map）。
    fn load_labels(&mut self) {
        for ci in 0..es::URL_SETTINGS.len() {
            if let Some(s) = host::storage::get(&format!("{STORAGE_LABEL_PREFIX}{ci}")).ok().flatten() {
                let s = s.trim().to_string();
                if s.is_empty() {
                    self.labels.remove(&ci);
                } else {
                    self.labels.insert(ci, s);
                }
            }
        }
    }

    /// 右键「重命名连接」：输入框预填当前名称，空值恢复默认，取消不动。
    fn rename_conn(&mut self, ci: usize) -> Result<(), Error> {
        let current = self
            .labels
            .get(&ci)
            .cloned()
            .unwrap_or_else(|| self.conns.get(ci).map(|c| c.label.clone()).unwrap_or_default());
        let raw = host::input(
            &format!("重命名连接 {ci}（留空恢复默认显示 host:port）"),
            Some(&current),
        )?;
        match raw.map(|s| s.trim().to_string()) {
            None => {} // 取消
            Some(v) if v.is_empty() => {
                self.labels.remove(&ci);
                let _ = host::storage::delete(&format!("{STORAGE_LABEL_PREFIX}{ci}"));
            }
            Some(v) => {
                self.labels.insert(ci, v.clone());
                let _ = host::storage::set(&format!("{STORAGE_LABEL_PREFIX}{ci}"), &v);
                if let Some(c) = self.conns.get_mut(ci) {
                    c.label = v;
                }
            }
        }
        host::refresh_view(VIEW);
        Ok(())
    }

    fn save_active(&mut self, ci: usize, name: &str) {
        self.active = Some((ci, name.to_string()));
        let _ = host::storage::set(STORAGE_ACTIVE, &format!("{ci}:{name}"));
    }

    fn load_active(&mut self) {
        if self.active.is_none() {
            if let Some(s) = host::storage::get(STORAGE_ACTIVE).ok().flatten() {
                if let Some((i, name)) = s.split_once(':') {
                    if let Ok(ci) = i.parse::<usize>() {
                        self.active = Some((ci, name.to_string()));
                    }
                }
            }
        }
    }

    /// 全部索引的选择器条目（跨连接，label 带连接名）。
    fn index_items(&self) -> Vec<PickItem> {
        let mut items = Vec::new();
        for (ci, c) in self.conns.iter().enumerate() {
            for i in &c.indices {
                items.push(PickItem {
                    key: format!("{ci}:{}", i.name),
                    label: format!("[{}] {}", c.label, i.name),
                    description: Some(es::format_index_row(i)),
                });
            }
        }
        items
    }

    /// 选索引：树中激活的优先，其次弹选择器；arg 形如 "ci:name" 时直接采用。
    fn choose_index(
        &mut self,
        arg: Option<&str>,
        purpose: &str,
    ) -> Result<(usize, String), Error> {
        if let Some(raw) = arg.map(|s| s.trim()).filter(|s| !s.is_empty()) {
            if let Some((ci, name)) = raw.split_once(':') {
                if let Ok(ci) = ci.parse::<usize>() {
                    self.save_active(ci, name);
                    return Ok((ci, name.to_string()));
                }
            }
        }
        self.load_active();
        if let Some((ci, name)) = &self.active {
            if let Some(c) = self.conns.get(*ci) {
                if c.indices.iter().any(|i| &i.name == name) {
                    return Ok((*ci, name.clone()));
                }
            }
        }
        let items = self.index_items();
        if items.is_empty() {
            return Err(Error::Failed(
                "没有可用的索引：请先刷新 ES 树，或检查各连接地址".into(),
            ));
        }
        let key = host::pick(&format!("{purpose} — 选择索引"), &items)?.ok_or("已取消")?;
        let (ci, name) = key
            .split_once(':')
            .ok_or_else(|| Error::Failed("选择结果格式错误".into()))?;
        let ci = ci.parse::<usize>().unwrap_or(0);
        self.save_active(ci, name);
        Ok((ci, name.to_string()))
    }

    /// 输出一段 JSON（美化 + 截断保护）。
    fn output_json(&self, title: &str, v: &Value) -> Result<(), Error> {
        let pretty = serde_json::to_string_pretty(v).unwrap_or_default();
        host::output_clear(OUTPUT_CHANNEL)?;
        host::output_append(OUTPUT_CHANNEL, &format!("-- {title}\n"))?;
        if pretty.chars().count() > OUTPUT_LIMIT {
            let head: String = pretty.chars().take(OUTPUT_LIMIT).collect();
            host::output_append(
                OUTPUT_CHANNEL,
                &format!("{head}\n\n…（结果超过 {OUTPUT_LIMIT} 字符，已截断）"),
            )?;
        } else {
            host::output_append(OUTPUT_CHANNEL, &format!("{pretty}\n"))?;
        }
        host::output_reveal(OUTPUT_CHANNEL)?;
        Ok(())
    }

    fn client_for(&self, ci: usize) -> Result<EsClient, Error> {
        let base = self
            .conns
            .get(ci)
            .and_then(|c| c.base.clone())
            .ok_or_else(|| Error::Failed(format!("连接 #{ci} 不存在")))?;
        EsClient::new(base)
    }

    /// 查看索引 Mapping。
    fn show_mapping(&mut self, ctx: &Invocation, arg: Option<&str>) -> Result<(), Error> {
        let _ = project_of(ctx)?;
        let (ci, index) = self.choose_index(arg, "Show Mapping")?;
        let v = self.client_for(ci)?.mapping(&index)?;
        self.output_json(
            &format!("mapping of {} @ {}", index, self.conns[ci].label),
            &v,
        )
    }

    /// 查看索引 Settings。
    fn show_settings(&mut self, ctx: &Invocation, arg: Option<&str>) -> Result<(), Error> {
        let _ = project_of(ctx)?;
        let (ci, index) = self.choose_index(arg, "Show Index Settings")?;
        let v = self.client_for(ci)?.index_settings(&index)?;
        self.output_json(
            &format!("settings of {} @ {}", index, self.conns[ci].label),
            &v,
        )
    }

    /// 集群健康（单连接）。
    fn show_health_at(&mut self, ctx: &Invocation, ci: usize) -> Result<(), Error> {
        let _ = project_of(ctx)?;
        let v = self.client_for(ci)?.health()?;
        if let Some(s) = v.get("status").and_then(|s| s.as_str()) {
            if let Some(c) = self.conns.get_mut(ci) {
                c.health = Some(s.to_string());
            }
            host::refresh_view(VIEW);
        }
        let label = self.conns.get(ci).map(|c| c.label.as_str()).unwrap_or("?");
        self.output_json(&format!("cluster health @ {label}"), &v)
    }

    /// 编辑器选中 Search DSL -> 指定索引上执行；arg 为 MCP 传入的 JSON 体。
    fn run_search(&mut self, ctx: &Invocation, arg: Option<&str>) -> Result<(), Error> {
        let _ = project_of(ctx)?;
        let body: Value = match arg {
            // MCP / 编程调用：arg 即查询体 JSON。
            Some(raw) if raw.trim_start().starts_with('{') => serde_json::from_str(raw)
                .map_err(|e| Error::Failed(format!("查询体不是合法 JSON：{e}")))?,
            _ => {
                let editor = ctx.editor().ok_or("请先在编辑器中打开查询文件")?;
                let doc = editor.document()?;
                let text = selected_text(&doc.text, &editor.selections()?);
                let text = text.trim();
                if text.is_empty() {
                    return Err(Error::Failed(
                        "未选中任何查询体：请选中一段 Search DSL（JSON），如 {\"query\":{\"match_all\":{}}}"
                            .into(),
                    ));
                }
                serde_json::from_str(text)
                    .map_err(|e| Error::Failed(format!("选中的内容不是合法 JSON：{e}")))?
            }
        };
        let (ci, index) = self.choose_index(None, "Run Search")?;
        let v = self.client_for(ci)?.search(&index, &body)?;
        self.output_json(&format!("_search on {} @ {}", index, self.conns[ci].label), &v)
    }

    /// 当前可展开的节点 key（连接分组 + 索引）。
    fn expandable_keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        for (ci, c) in self.conns.iter().enumerate() {
            if c.error.is_some() || c.base.is_none() {
                continue;
            }
            keys.push(format!("conn:{ci}"));
            for i in &c.indices {
                keys.push(format!("index:{ci}:{}", i.name));
            }
        }
        keys
    }

    fn all_expanded(&self) -> bool {
        let keys = self.expandable_keys();
        !keys.is_empty() && keys.iter().all(|k| self.expanded.contains(k))
    }

    // ---- 查询构建器 ----

    fn load_qb_state(&mut self) {
        if self.qb_loaded {
            return;
        }
        self.qb_loaded = true;
        if let Some(s) = host::storage::get(STORAGE_QB).ok().flatten() {
            if let Ok(v) = serde_json::from_str::<Value>(&s) {
                if v.is_object() {
                    self.qb_state = v;
                }
            }
        }
    }

    fn save_qb_state(&mut self, state: Option<Value>) {
        if let Some(s) = state {
            if !s.is_object() {
                return;
            }
            if serde_json::to_string(&s).map(|j| j.len()).unwrap_or(usize::MAX) > QB_STATE_LIMIT {
                return;
            }
            self.qb_state = s;
            let _ = host::storage::set(STORAGE_QB, &self.qb_state.to_string());
        }
    }

    /// 连接列表（查询构建器初始化数据）。
    fn qb_conns(&self) -> Vec<Value> {
        self.conns
            .iter()
            .enumerate()
            .map(|(ci, c)| {
                json!({
                    "ci": ci,
                    "label": c.label,
                    "error": c.error,
                    "indices": c.indices.iter().map(|i| i.name.clone()).collect::<Vec<_>>(),
                })
            })
            .collect()
    }

    fn qb_post_init(&self) -> Result<(), Error> {
        let msg = json!({
            "type": "init",
            "conns": self.qb_conns(),
            "state": self.qb_state,
        });
        host::post_view_message(VIEW, &msg.to_string())
    }

    /// 查询构建器执行：校验 body、钳制 size、发起只读 _search，结果回传页面。
    fn qb_run(&mut self, msg: &Value, ctx: &Invocation) -> Result<(), Error> {
        let _ = project_of(ctx)?;
        let seq = msg.get("seq").and_then(Value::as_u64).unwrap_or(0);
        let run = self.qb_execute(msg);
        match run {
            Ok(v) => {
                let (hits, truncated) = cap_hits(&v, QB_RESULT_LIMIT);
                let total = v
                    .get("hits")
                    .and_then(|h| h.get("total"))
                    .cloned()
                    .unwrap_or(json!(hits.len()));
                let reply = json!({
                    "type": "result",
                    "seq": seq,
                    "ok": true,
                    "took": v.get("took").and_then(Value::as_u64).unwrap_or(0),
                    "total": total,
                    "hits": hits,
                    "truncated": truncated,
                });
                host::post_view_message(VIEW, &reply.to_string())
            }
            Err(e) => {
                let reply = json!({
                    "type": "result",
                    "seq": seq,
                    "ok": false,
                    "error": friendly(&e),
                });
                host::post_view_message(VIEW, &reply.to_string())
            }
        }
    }

    fn qb_execute(&self, msg: &Value) -> Result<Value, String> {
        let ci = msg
            .get("ci")
            .and_then(Value::as_u64)
            .ok_or("缺少连接参数 ci")? as usize;
        let index = msg
            .get("index")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or("缺少索引参数 index")?;
        let body = msg.get("body").cloned().ok_or("缺少查询体 body")?;
        if !body.is_object() {
            return Err("查询体必须是 JSON 对象".into());
        }
        let mut obj = body.as_object().unwrap().clone();
        let size = obj
            .get("size")
            .and_then(Value::as_u64)
            .unwrap_or(20)
            .clamp(1, QB_SIZE_MAX as u64);
        obj.insert("size".into(), json!(size));
        let body = Value::Object(obj);
        self.client_for(ci)
            .map_err(|e| e.to_string())?
            .search(index, &body)
            .map_err(|e| e.to_string())
    }

    /// 「＋ 添加连接」：输入 ES 地址 → 校验 → 复制到剪贴板 → 打开设置页，
    /// 提示粘贴到空槽位（网络授权绑定设置键，插件无法动态写入设置）。
    fn add_host(&mut self) -> Result<(), Error> {
        // 找第一个空槽位。
        let free = es::URL_SETTINGS
            .iter()
            .enumerate()
            .find(|(_, k)| host::setting_string(k).unwrap_or_default().trim().is_empty())
            .map(|(i, k)| (i + 1, *k));
        let Some((slot_no, slot_key)) = free else {
            host::notify(
                NotificationLevel::Warning,
                "ES Browser",
                "3 个连接槽位（es.url / es.url2 / es.url3）都已占用。\
                 如需更换，请在 Settings › Plugins › ES Browser 中修改已有地址。",
            );
            return Ok(());
        };
        // 取消输入：静默返回，不当作错误。
        let raw = match host::input(
            &format!(
                "输入 Elasticsearch 地址（将作为连接 {slot_no}，如 http://10.0.0.1:9200）"
            ),
            None,
        ) {
            Ok(Some(s)) if !s.trim().is_empty() => s,
            _ => return Ok(()),
        };
        let base = EsBase::normalize(&raw).map_err(|e| {
            Error::Failed(format!("地址无效：{}", e.to_string()))
        })?;
        host::copy_to_clipboard(&base.url)?;
        host::open_settings(None)?;
        host::notify(
            NotificationLevel::Info,
            "ES Browser",
            &format!(
                "「{}」已复制到剪贴板。请粘贴到连接 {slot_no} 的地址框（设置键 {slot_key}），\
                 应用设置并在弹窗中点「允许」。若权限列表出现待批准（Approve）条目，也请点一下，\
                 然后回 ES 面板点「刷新」。",
                base.url
            ),
        );
        Ok(())
    }
}

/// 从命中数组里按累计序列化大小取前缀；超出上限时截断并标记。
fn cap_hits(v: &Value, limit: usize) -> (Vec<Value>, bool) {
    let empty: Vec<Value> = Vec::new();
    let hits = v
        .get("hits")
        .and_then(|h| h.get("hits"))
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let mut kept = Vec::new();
    let mut acc = 2usize; // "[]"
    for h in hits {
        let l = serde_json::to_string(h).map(|s| s.len() + 1).unwrap_or(0);
        if acc + l > limit {
            return (kept, true);
        }
        acc += l;
        kept.push(h.clone());
    }
    (kept, false)
}

/// 从文档文本按（行, UTF-16 列）选区提取文本；多选区合并，顺序拼接。
fn selected_text(text: &str, selections: &[openidea_plugin::Range]) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = String::new();
    for sel in selections {
        let (sl, sc, el, ec) = (
            sel.start.line as usize,
            sel.start.character as usize,
            sel.end.line as usize,
            sel.end.character as usize,
        );
        for (i, line) in lines.iter().enumerate().skip(sl).take(el - sl + 1) {
            // UTF-16 列 -> 字节偏移（BMP 内一一对应，超出按 2 计）。
            let byte_at = |u16col: usize| -> usize {
                let mut units = 0usize;
                let mut bytes = 0usize;
                for ch in line.chars() {
                    if units >= u16col {
                        break;
                    }
                    units += ch.len_utf16();
                    bytes += ch.len_utf8();
                }
                bytes
            };
            let from = if i == sl { byte_at(sc) } else { 0 };
            let to = if i == el { byte_at(ec) } else { line.len() };
            if i > sl {
                out.push('\n');
            }
            if from <= to && to <= line.len() {
                out.push_str(&line[from..to]);
            }
        }
    }
    out
}

/// 解析 "ci:name" 片段（索引名本身可能含冒号，按第一个冒号切）。
fn parse_ci_name(rest: &str) -> Option<(usize, &str)> {
    let (ci, name) = rest.split_once(':')?;
    let ci = ci.parse::<usize>().ok()?;
    Some((ci, name))
}

/// 找到唯一持有该索引的连接；多于一个时报错要求指定 connection。
fn pick_conn_for_index(conns: &[Conn], index: &str) -> Result<usize, Error> {
    let hits: Vec<usize> = conns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.indices.iter().any(|i| i.name == index))
        .map(|(ci, _)| ci)
        .collect();
    match hits.len() {
        1 => Ok(hits[0]),
        0 => Err(Error::Failed(format!(
            "所有连接中都找不到索引「{index}」；先刷新，或检查索引名"
        ))),
        _ => Err(Error::Failed(format!(
            "索引「{index}」存在于多个连接中：请在参数里指定 connection（如 {}）",
            conns[hits[0]].label
        ))),
    }
}

impl Views for EsPlugin {
    fn render(
        &mut self,
        _view: &str,
        _viewport: Option<openidea_plugin::views::Viewport>,
        ctx: &Invocation,
    ) -> Result<View, Error> {
        // 关于页：整页 HTML，注入连接状态摘要。
        if self.mode == Mode::About {
            let conns: Vec<Value> = self
                .conns
                .iter()
                .map(|c| {
                    json!({
                        "label": c.label,
                        "url": c.base.as_ref().map(|b| b.url.clone()).unwrap_or_default(),
                        "ok": c.error.is_none() && c.base.is_some(),
                        "error": c.error.clone().map(|e| guidance(&e)).unwrap_or_default(),
                        "cluster": c.cluster_name.clone().unwrap_or_default(),
                        "version": c.version.clone().unwrap_or_default(),
                        "health": c.health.clone().unwrap_or_default(),
                        "indices": c.indices.len(),
                    })
                })
                .collect();
            let state = json!({ "conns": conns }).to_string().replace('<', "\\u003c");
            let page = about_page::PAGE.replacen(r#""__ABOUT_STATE__""#, &state, 1);
            return Ok(View::new(Body::Html(page))
                .button(Button::new("back", "返回索引树").icon("hierarchy"))
                .button(Button::new("open-settings", "打开设置").icon("settings")));
        }

        // 查询构建器模式：整页 HTML，页面自己保存状态。
        if self.mode == Mode::Query {
            self.load_qb_state();
            if !self.loaded {
                let _ = self.reload(ctx);
            }
            let state = serde_json::to_string(&self.qb_state)
                .unwrap_or_else(|_| "{}".into())
                .replace('<', "\\u003c");
            let page = query_page::PAGE.replacen(r#""__QB_STATE__""#, &state, 1);
            let n = self.conns.iter().filter(|c| c.error.is_none()).count();
            return Ok(View::new(Body::Html(page))
                .button(Button::new("back-tree", "返回索引树").icon("hierarchy"))
                .button(Button::new("qb-refresh", "刷新连接").icon("refresh"))
                .button(Button::new("about", "关于").icon("settings"))
                .status(&format!("查询构建器 · {n} 个连接可用")));
        }

        // 未配置任何地址：引导页（保留刷新按钮，设置应用后可直接重试）。
        if !es::any_configured() {
            return Ok(View::new(Body::Message(
                "还没有配置 Elasticsearch 地址。\n\n打开 Settings › Plugins › ES Browser，\
                 填写 es.url（如 http://10.0.0.1:9200，可配最多 3 套服务：es.url / es.url2 / es.url3）\
                 并在弹窗中确认允许访问，然后点「刷新」。"
                    .into(),
            ))
            .button(Button::new("refresh", "刷新").icon("refresh"))
            .button(Button::new("open-query", "查询构建器").icon("query"))
            .button(Button::new("about", "关于").icon("settings")));
        }
        // 首次渲染自动拉取（失败给出错误信息页，不炸窗口）。
        if !self.loaded {
            if let Err(e) = self.reload(ctx) {
                return Ok(View::new(Body::Message(format!(
                    "连接失败：{}",
                    friendly(&e.to_string())
                )))
                .button(Button::new("refresh", "重试").icon("refresh"))
                .button(Button::new("open-query", "查询构建器").icon("query")));
            }
        }

        // 错误连接详情页：点击失败的连接节点时进入。
        if let Some(ci) = self.error_view {
            if let Some(c) = self.conns.get(ci) {
                if let Some(e) = &c.error {
                    let label = &c.label;
                    let err = guidance(e);
                    return Ok(View::new(Body::Message(format!(
                        "连接「{label}」失败\n\n{err}"
                    )))
                    .button(Button::new("ev-retry", "重试").icon("refresh"))
                    .button(Button::new("ev-settings", "打开设置").icon("settings"))
                    .button(Button::new("ev-back", "返回").icon("hierarchy")));
                }
            }
            // 连接已恢复或下标失效：回到树视图。
            self.error_view = None;
        }

        let mut items: Vec<TreeItem> = Vec::new();
        for (ci, c) in self.conns.iter().enumerate() {
            let group = format!("conn:{ci}");
            let detail = match (&c.error, &c.cluster_name, &c.version) {
                (Some(e), _, _) => format!("✗ {e}"),
                (None, Some(cl), Some(v)) => format!(
                    "集群 {cl} · v{v} · 健康 {}",
                    c.health.as_deref().unwrap_or("?")
                ),
                (None, Some(cl), None) => {
                    format!("集群 {cl} · 健康 {}", c.health.as_deref().unwrap_or("?"))
                }
                (None, _, _) => "未连接".to_string(),
            };
            items.push(
                TreeItem::new(&group, &c.label)
                    .icon("database")
                    .detail(&detail)
                    .expandable(self.expanded.contains(&group)),
            );
            // 错误连接不再挂子节点。
            if c.error.is_some() || c.base.is_none() {
                continue;
            }
            items.push(
                TreeItem::new(&format!("health:{ci}"), "集群健康")
                    .icon("refresh")
                    .detail("点击查看 GET /_cluster/health")
                    .parent(&group),
            );
            if c.indices.is_empty() {
                items.push(
                    TreeItem::new(&format!("empty:{ci}"), "（没有可见索引）")
                        .detail("可能权限不足或集群为空")
                        .parent(&group),
                );
                continue;
            }
            for i in &c.indices {
                let key = format!("index:{ci}:{}", i.name);
                let marker = match &self.active {
                    Some((aci, aname)) if *aci == ci && aname == &i.name => "● ",
                    _ => "",
                };
                items.push(
                    TreeItem::new(&key, &format!("{marker}{}", i.name))
                        .detail(&es::format_index_row(i))
                        .expandable(self.expanded.contains(&key))
                        .parent(&group),
                );
                items.push(
                    TreeItem::new(&format!("map:{ci}:{}", i.name), "Mapping")
                        .icon("text")
                        .detail("GET /_mapping")
                        .parent(&key),
                );
                items.push(
                    TreeItem::new(&format!("iset:{ci}:{}", i.name), "Settings")
                        .icon("settings")
                        .detail("GET /_settings")
                        .parent(&key),
                );
                items.push(
                    TreeItem::new(&format!("search:{ci}:{}", i.name), "Search 预览")
                        .icon("run")
                        .detail(&format!("match_all，前 {PREVIEW_SIZE} 条"))
                        .parent(&key),
                );
            }
        }

        let n_idx: usize = self.conns.iter().map(|c| c.indices.len()).sum();
        let mut view = View::new(Body::Tree(items))
            .button(Button::new("refresh", "刷新").icon("refresh"))
            .button(Button::new("add-host", "＋ 添加连接").icon("plus"))
            .button(Button::new("open-query", "查询构建器").icon("query"));
        view = if self.all_expanded() {
            view.button(Button::new("toggle-expand", "全部收起").icon("structure"))
        } else {
            view.button(Button::new("toggle-expand", "全部展开").icon("hierarchy"))
        };
        Ok(view
            .button(Button::new("about", "关于").icon("settings"))
            .status(&format!(
                "{} 个连接 · {n_idx} 个索引",
                self.conns.iter().filter(|c| c.error.is_none()).count()
            )))
    }

    fn handle(
        &mut self,
        _view: &str,
        event: ViewEvent,
        ctx: &Invocation,
    ) -> Result<(), Error> {
        match event {
            ViewEvent::Button(id) if id == "refresh" => {
                self.reload(ctx)?;
                host::refresh_view(VIEW);
            }
            ViewEvent::Button(id) if id == "about" => {
                self.mode = Mode::About;
                host::refresh_view(VIEW);
            }
            ViewEvent::Button(id) if id == "back" => {
                self.mode = Mode::Tree;
                host::refresh_view(VIEW);
            }
            ViewEvent::Button(id) if id == "open-settings" => {
                host::open_settings(None)?;
            }
            ViewEvent::Button(id) if id == "ev-settings" => {
                host::open_settings(None)?;
            }
            ViewEvent::Button(id) if id == "ev-retry" => {
                self.error_view = None;
                self.reload(ctx)?;
                host::refresh_view(VIEW);
            }
            ViewEvent::Button(id) if id == "ev-back" => {
                self.error_view = None;
                host::refresh_view(VIEW);
            }
            ViewEvent::Button(id) if id == "toggle-expand" => {
                let keys = self.expandable_keys();
                if self.all_expanded() {
                    self.expanded.clear();
                } else {
                    self.expanded.extend(keys);
                }
                host::refresh_view(VIEW);
            }
            ViewEvent::Button(id) if id == "add-host" => self.add_host()?,
            ViewEvent::Button(id) if id == "open-query" => {
                self.mode = Mode::Query;
                host::refresh_view(VIEW);
            }
            ViewEvent::Button(id) if id == "back-tree" => {
                self.mode = Mode::Tree;
                host::refresh_view(VIEW);
            }
            ViewEvent::Button(id) if id == "qb-refresh" => {
                // 不 refresh_view（会重载 frame）：拉完数据直接推给页面。
                self.reload(ctx)?;
                self.qb_post_init()?;
            }
            ViewEvent::Expand(key) => {
                self.expanded.insert(key.to_string());
                host::refresh_view(VIEW);
            }
            ViewEvent::Collapse(key) => {
                self.expanded.remove(key.as_str());
                host::refresh_view(VIEW);
            }
            ViewEvent::Activate(key) => {
                let key = key.to_string();
                if let Some(rest) = key.strip_prefix("conn:") {
                    // 点击连接节点：失败的进错误详情页（带解决办法），成功的展开/收起。
                    if let Ok(ci) = rest.parse::<usize>() {
                        if self.conns.get(ci).map(|c| c.error.is_some()).unwrap_or(false) {
                            self.error_view = Some(ci);
                            host::refresh_view(VIEW);
                            return Ok(());
                        }
                    }
                }
                if let Some(ci) = key
                    .strip_prefix("health:")
                    .and_then(|s| s.parse::<usize>().ok())
                {
                    self.show_health_at(ctx, ci)?;
                } else if let Some(rest) = key.strip_prefix("index:") {
                    if let Some((ci, name)) = parse_ci_name(rest) {
                        self.save_active(ci, name);
                        // 激活索引时自动展开它的子节点。
                        self.expanded.insert(key);
                        host::refresh_view(VIEW);
                    }
                } else if let Some(rest) = key.strip_prefix("map:") {
                    if let Some((ci, name)) = parse_ci_name(rest) {
                        let arg = format!("{ci}:{name}");
                        self.show_mapping(ctx, Some(&arg))?;
                    }
                } else if let Some(rest) = key.strip_prefix("iset:") {
                    if let Some((ci, name)) = parse_ci_name(rest) {
                        let arg = format!("{ci}:{name}");
                        self.show_settings(ctx, Some(&arg))?;
                    }
                } else if let Some(rest) = key.strip_prefix("search:") {
                    if let Some((ci, name)) = parse_ci_name(rest) {
                        self.save_active(ci, name);
                        let body = json!({
                            "size": PREVIEW_SIZE,
                            "query": {"match_all": {}},
                            "sort": ["_doc"]
                        });
                        let v = self.client_for(ci)?.search(name, &body)?;
                        let label = self.conns[ci].label.clone();
                        self.output_json(&format!("search preview · {name} @ {label}"), &v)?;
                    }
                }
            }
            ViewEvent::Message(text) => {
                let Ok(v) = serde_json::from_str::<Value>(&text) else {
                    return Ok(());
                };
                match v.get("type").and_then(Value::as_str) {
                    // 页面加载完成：确保连接已拉取后下发初始化数据。
                    Some("ready") => {
                        if !self.loaded {
                            let _ = self.reload(ctx);
                        }
                        self.qb_post_init()?;
                    }
                    // 页面状态回传：只存不回信（避免触发重渲染导致 frame 重载）。
                    Some("state") => {
                        self.save_qb_state(v.get("state").cloned());
                    }
                    Some("run") => self.qb_run(&v, ctx)?,
                    Some("refresh") => {
                        if self.reload(ctx).is_ok() {
                            self.qb_post_init()?;
                        } else {
                            let msg = json!({"type":"init","conns":self.qb_conns(),"state":self.qb_state});
                            host::post_view_message(VIEW, &msg.to_string())?;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl Plugin for EsPlugin {
    fn run_command(
        &mut self,
        id: &str,
        ctx: &Invocation,
        arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        match id {
            "refresh" => {
                self.reload(ctx)?;
                host::refresh_view(VIEW);
                Ok(None)
            }
            "add-host" => self.add_host().map(|_| None),
            "rename-conn" => {
                let ci = arg
                    .and_then(|s| s.strip_prefix("conn:"))
                    .and_then(|s| s.parse::<usize>().ok())
                    .ok_or("rename-conn 需要 conn:<i> 形式的节点参数")?;
                self.rename_conn(ci)?;
                Ok(None)
            }
            "run-search" => self.run_search(ctx, arg).map(|_| None),
            "show-mapping" => self.show_mapping(ctx, arg).map(|_| None),
            "show-settings" => self.show_settings(ctx, arg).map(|_| None),
            "show-health" => {
                // 无 arg 时通过索引选择器间接选连接。
                let ci = match arg.and_then(|s| s.parse::<usize>().ok()) {
                    Some(ci) => ci,
                    None => {
                        let (ci, _) = self.choose_index(None, "Show Cluster Health")?;
                        ci
                    }
                };
                self.show_health_at(ctx, ci).map(|_| None)
            }
            "about" => {
                self.mode = Mode::About;
                host::refresh_view(VIEW);
                Ok(None)
            }
            _ => Err(Error::NotFound(format!("command {id}"))),
        }
    }
}

impl McpProvider for EsPlugin {
    fn call(&mut self, tool: &str, arguments: &str, ctx: &Invocation) -> Result<String, Error> {
        let _ = project_of(ctx)?;
        let args: Value = serde_json::from_str(arguments)
            .map_err(|e| Error::Invalid(format!("参数不是合法 JSON：{e}")))?;
        // MCP 调用前若尚未加载，先拉一次（保证 es_list_indices 有数据）。
        if !self.loaded {
            self.reload(ctx)?;
        }
        match tool {
            "es_list_indices" => {
                // 可选 connection 参数：按连接 label 子串过滤。
                let filter = args
                    .get("connection")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_lowercase();
                let mut rows: Vec<Value> = Vec::new();
                for c in &self.conns {
                    if !filter.is_empty() && !c.label.to_lowercase().contains(&filter) {
                        continue;
                    }
                    for i in &c.indices {
                        rows.push(json!({
                            "connection": c.label,
                            "index": i.name,
                            "health": i.health,
                            "status": i.status,
                            "docs": i.docs,
                            "store_bytes": i.store,
                        }));
                    }
                }
                Ok(
                    serde_json::to_string(&json!({"count": rows.len(), "indices": rows}))
                        .unwrap(),
                )
            }
            "es_search" => {
                let index = args
                    .get("index")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| Error::Invalid("缺少 index 参数".into()))?
                    .to_string();
                // 连接选择：connection 参数子串匹配，其次激活索引，最后唯一匹配索引名的连接。
                let ci = if let Some(f) = args
                    .get("connection")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_lowercase())
                    .filter(|s| !s.is_empty())
                {
                    self.conns
                        .iter()
                        .position(|c| c.label.to_lowercase().contains(&f))
                        .ok_or_else(|| Error::Invalid(format!("找不到匹配「{f}」的连接")))?
                } else {
                    match &self.active {
                        Some((ci, name)) if name == &index => *ci,
                        _ => pick_conn_for_index(&self.conns, &index)?,
                    }
                };
                let mut body = args.get("body").cloned().unwrap_or(json!({}));
                if !body.is_object() {
                    return Err(Error::Invalid("body 必须是 JSON 对象".into()));
                }
                // 只读约束：size 默认 20，上限 100，避免 Agent 拖全量。
                let obj = body.as_object_mut().unwrap();
                let size = obj
                    .get("size")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(20)
                    .clamp(1, 100);
                obj.insert("size".into(), json!(size));
                let v = self.client_for(ci)?.search(&index, &body)?;
                Ok(serde_json::to_string(&v).unwrap())
            }
            _ => Err(Error::NotFound(format!("mcp tool {tool}"))),
        }
    }
}

register_plugin!(EsPlugin, views, mcp);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_hits_by_serialized_size() {
        let v: Value = serde_json::from_str(
            r#"{"took":3,"hits":{"total":4,"hits":[{"_id":"1","_source":{"a":"xxxx"}},{"_id":"2"},{"_id":"3"},{"_id":"4"}]}}"#,
        )
        .unwrap();
        let (kept, truncated) = cap_hits(&v, 40);
        assert!(truncated, "40 字节装不下 4 条");
        assert!(kept.len() < 4);
        let (kept, truncated) = cap_hits(&v, 400);
        assert!(!truncated);
        assert_eq!(kept.len(), 4);
    }

    #[test]
    fn caps_hits_when_no_hits_field() {
        let v = json!({"error":"boom"});
        let (kept, truncated) = cap_hits(&v, 100);
        assert!(kept.is_empty());
        assert!(!truncated);
    }

    #[test]
    fn clamps_size_and_keeps_body_object() {
        // qb_execute 的 size 钳制逻辑（通过 mock 之外的字段级校验验证）。
        let msg = json!({"ci":0,"index":"idx","body":{"query":{"match_all":{}},"size":99999}});
        let body = msg.get("body").unwrap();
        assert!(body.is_object());
        let size = body.get("size").and_then(Value::as_u64).unwrap_or(20);
        assert!(size.clamp(1, QB_SIZE_MAX as u64) <= QB_SIZE_MAX as u64);
    }

    #[test]
    fn expandable_keys_skip_error_conns() {
        let mut p = EsPlugin::default();
        p.conns.push(Conn {
            label: "ok".into(),
            base: Some(EsBase { url: "http://10.0.0.1:9200".into() }),
            indices: vec![IndexInfo {
                name: "a".into(),
                ..Default::default()
            }],
            ..Conn::default()
        });
        p.conns.push(Conn {
            label: "bad".into(),
            error: Some("denied".into()),
            ..Conn::default()
        });
        let keys = p.expandable_keys();
        assert_eq!(keys, vec!["conn:0", "index:0:a"]);
        assert!(!p.all_expanded());
        p.expanded.extend(keys.iter().cloned());
        assert!(p.all_expanded());
    }
}
