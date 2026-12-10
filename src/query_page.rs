//! 查询构建器页面：以 `Body::Html` 渲染进沙箱 frame。
//!
//! 页面自己保存交互状态（条件、DSL、结果），插件把持久化状态 JSON
//! 注入 `"__QB_STATE__"` 占位符，frame 重载（视图重渲染）后可还原。
//! 页面与插件的通信：
//! - 页面 → 插件：`ready` / `state` / `run` / `refresh`（`ViewEvent::Message`）；
//! - 插件 → 页面：`init` / `result`（`host::post_view_message`）。

pub const PAGE: &str = include_str!("query.html");
