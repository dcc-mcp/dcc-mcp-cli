# dcc-mcp-cli PR #30 独立审核证据

- 结论为 `changes_requested`。审核提交 `fe37d8f889cdf2dcc761271a4d6cd89781965d72`，比较基线 `046536bb6b1ba02c072d15da3bd37eddd260eb68`。
- 差异指纹 `93d7f50f6a40c13b387d2722de753d34202d8f216ca61efed8bfa749a3083d30`。GitHub compare 的五个完整 patch，按 C 字节序排序后计算 SHA-256。
- PR 为 OPEN、MERGEABLE/CLEAN。Rust 三平台、验证安装包两平台、VX 工具链及 CodeRabbit 共 7 项通过。GitHub 评论及 review 仅来自 CodeRabbit，Monica 无历史评论。 [CI](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30/checks)

| 六条未解决线程 | 裁决与证据 |
| --- | --- |
| [安装退出码](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963792) | P2 · confirmed · `cli.rs:347–350`。下载错误和非零 adapter 退出码只写入报告，顶层序列化成功后退出 0。应在 `--select` 裁剪前确定退出码。 |
| [stdout 契约](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963796) | P2 · confirmed · `cli.rs:432,1198`。达到 `--limit` 或正常关闭后，通用 writer 把摘要加入事件流。 |
| [gateway 安装状态](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963798) | P2 · confirmed · `setup_cmd.rs:142–145`。下载失败时 `gateway_discovery.rs:41–70` 回退到当前 CLI，setup 把回退当 server 安装成功。 |
| [自定义 DCC 路径](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963800) | P2 · confirmed · `setup_cmd.rs:110–135,154–164`。发现结果显示自定义路径，生成的 apply 命令未保留 `--path`，执行时也始终传 `dcc_path: None`。安装服务支持按显式路径解析该宿主的解释器。 |
| [默认 gateway 兼容性](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963804) | P1 · confirmed · `setup_cmd.rs:185–199`。下载版本来自 `build.rs` 读取的 Core SDK tag，锁定 `v0.22.2`（`696e96494ecb779b6052f0dd4bf5e90dd6bf324b`）。该 tag 的路由没有 `/v1/events`，仅改 `topics` 参数无法修复。 |
| [未终止行的缓冲区](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963806) | P3 · confirmed · `setup_cmd.rs:203–205`。未收到换行时无限积累，`--limit` 仅计已输出事件。 |

CodeRabbit 总评另有一项 UTF-8 问题，裁决为 **P2 · confirmed**。`setup_cmd.rs:204` 按网络分块调用 `String::from_utf8_lossy`。本地从审核提交提取该行，用 `rustc` 探针将 JSON 中的中文字符拆至两个块，断言收到替换字符。 [PR 审核记录](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30)

Core #3055 已合并到 `3c2da5f1b1a6e291b3824e9a1545c2a438fc82e8`。`GET /v1/events` 以 SSE（服务端推送事件）返回单行 JSON `data:`，`topics` 支持逗号分隔、精确匹配和 `prefix.*`。生命周期事件与观测事件共用该路由，事件名在外层 `topic`，生命周期事件的 `schema/event/ts_ms/data` 在外层 `data`。Core `v0.22.5` 有同名路由，源码仍未订阅生命周期事件。 [Core #3055](https://github.com/dcc-mcp/dcc-mcp-core/pull/3055)

PR 新增测试只覆盖 headless 判定。本地执行了 UTF-8 探针，端到端安装和事件流验收尚未执行。新提交复审时用实际分发的 gateway 验证事件与筛选，覆盖输出条数、分块 UTF-8、失败退出码、自定义宿主路径及默认计划模式。