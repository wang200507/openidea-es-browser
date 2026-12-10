# ES Browser for OpenIDEA

OpenIDEA 的 Elasticsearch 只读浏览器。浏览集群与索引、查看 Mapping/Settings、执行 Search DSL，并给 IDE 内置 AI Agent 提供只读查询工具。

- 插件 ID：`wang200507.es-browser`
- 版本：0.2.3（SDK `openidea-plugin v0.1.58` / plugin API 1.21，manifest engines `^1.19`）
- License：MIT

## 功能

1. **ES 工具窗口（多连接）**：每套 ES 一个分组（连接名、集群、版本、健康状态），索引挂在分组下（文档数、磁盘占用）；支持单个/全部展开与收起（按钮状态同步）；连接节点可右键重命名（持久化，留空恢复默认）。
2. **索引节点点击即用**：Mapping / Settings / Search 预览（match_all 前 5 条），点击节点直接执行，结果进 Output。
3. **查询构建器**：可视化组装查询——选连接与索引、增删改查询条件（10 种操作符）、AND/OR 组合、DSL 实时预览与高级模式（直接编辑 JSON），执行后表格 / JSON 双视图展示结果与错误提示。
4. **Run Search DSL**：编辑器选中一段查询 JSON → 右键（或命令面板）→ 选择索引执行。也可以在索引节点右键直接执行。
5. **添加连接**：工具栏「＋ 添加连接」输入地址 → 校验规范化并复制到剪贴板 → 跳转设置完成授权。
6. **MCP 工具（只读）**：`es_list_indices` / `es_search` 挂到 IDE 内置 MCP Server，AI Agent 可直接查 ES（size 上限 100，防拖全量）。
7. **关于页**：连接状态摘要、使用说明与安全边界。

**只读设计**：插件只发 `GET` 与 `POST _search`，没有任何写/删操作。

## 配置

1. 打开 **Settings › Plugins › ES Browser**，配置一到三套 ES 服务：
   - `ES 连接 1`（es.url，必填）、`ES 连接 2`（es.url2）、`ES 连接 3`（es.url3）：如 `http://10.0.0.1:9200`（bare host 也可以，默认补 `http://`）。每个地址应用时都会弹窗确认允许访问（明文 HTTP 会额外提示）。
   - 工具窗口中每个连接一个分组，可分别展开索引。
   - `Request timeout`：默认 15 秒（所有连接共用）。
2. （可选，多连接共用）认证：在插件权限区填入 **Authorization header** 密钥 —— 完整头值，如 `Basic <base64(user:pass)>` 或 `ApiKey <key>`。密钥存系统钥匙串，插件不可读取，仅由 IDE 以占位符注入请求头。
3. 打开右侧 **ES** 工具窗口，自动连接全部已配置的服务（某个连接失败不影响其他连接，错误显示在该分组内）。

> 多连接说明：插件 API 的设置派生授权是一个 string 设置对应一个主机，因此多服务通过 3 个独立设置键实现（最多 3 套）。

## 能力与安全说明

| 能力 | 风险 | 用途 |
|---|---|---|
| `net:setting:es.url` / `es.url2` / `es.url3` | 中 | 向各连接地址发起 HTTPS 请求（设置派生授权，一址一授权） |
| `net.http:setting:es.url` / `es.url2` / `es.url3` | 中 | 各连接地址的明文 HTTP；应用设置时默认拒绝，需显式确认 |
| `secrets` | 低 | Authorization 头由 IDE 钥匙串注入（`{{secret:es.auth}}`），插件无法读取 |
| `storage` | 低 | 记住最近使用的索引 |

- 索引名经过路径穿越校验（拒绝 `/ ? # ..` 与控制字符）。
- MCP `es_search` 的 `size` 被强制限制在 1–100。
- 响应体超过 64K 字符在 Output 中截断显示。

## 构建

```bash
cargo test                      # 单元测试
openidea-plugin build .         # 构建 dist/plugin.wasm
openidea-plugin check .         # 宿主校验
openidea-plugin link .          # 开发模式加载到本地 OpenIDEA
```

## 为什么只有 ES、没有 Redis / MongoDB？

OpenIDEA 的插件 API 不提供裸 TCP socket（`ipc:` 明确 "never grants TCP"，网络能力只有 HTTP fetch 与 WebSocket），Redis 的 RESP 与 MongoDB 的 wire protocol 都是二进制 TCP 协议，原生实现不可能；ES 是 HTTP + JSON，恰好完全落在插件网络能力之内。

## 已知限制

- 单次响应上限 16 MiB（IDE `host::fetch` 限制）；超大聚合结果建议缩小 size / 加 `_source` 过滤。
- Basic 认证需要用户自行计算 base64(user:password) 填入密钥（或直接用 ApiKey）。
