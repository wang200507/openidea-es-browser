//! 关于页：以 `Body::Html` 渲染进沙箱 frame。
//!
//! 纯静态展示页：插件信息 + 连接状态摘要（由插件注入 `__ABOUT_STATE__`），
//! 无交互消息，不与插件通信。

pub const PAGE: &str = include_str!("about.html");
