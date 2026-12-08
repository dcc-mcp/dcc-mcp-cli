# PR #30 独立审核证据

结论为 `changes_requested`。审核对象是 [dcc-mcp-cli PR #30](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30) 的 setup 安装引导和 events 事件流。PR 为 OPEN、MERGEABLE/CLEAN、非 Draft。Rust 三平台、安装包两平台、VX 工具链和 CodeRabbit 共 7 项通过。会话评论和 review 均来自 CodeRabbit。 [CI 记录](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30/checks)

- Head `8f56b108e9325f161e84108f6d3ec1f0fe21d31d`
- Base `046536bb6b1ba02c072d15da3bd37eddd260eb68`
- Diff SHA-256 `0fb5a16ab9b3052fa0d5c378d834d3e92bb6d8837242a49b1bf29a340b2bef1a`，基于 GitHub compare 的 11 个完整 patch，按 C 排序后计算。用同一方法复算上轮指纹并与历史记录比对一致。

## 五条未解决线程

| 线程 | 裁决 | 当前提交的证据与修复点 |
| --- | --- | --- |
| [安装退出码](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963792) | `already_addressed`，不阻塞 | `setup_cmd.rs:237–282` 汇总网关、组件和适配器失败，`cli.rs:349–355` 先保留退出码再执行 `--select` 和输出。有失败时进程非零退出，计划模式仍为零。 |
| [默认网关兼容性](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963804) | `confirmed`，P1 阻塞 | 路由缺失已修复，生命周期订阅仍缺失。`build.rs` 用 Core SDK tag 指定默认下载版本。Core `v0.22.5` 的 `events.rs:151–209` 只订阅 `events_tx`，Core #3055 才接入 `public_events`。CLI 的 `setup_cmd.rs:340–358` 只验证状态码和 SSE（服务端推送事件）响应头，旧网关会通过校验。请依赖包含 #3055 的正式网关发布版，以实际分发资产验证至少一条生命周期事件。 |
| [生成命令的 DCC 类型](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4820872354) | `confirmed`，P2 阻塞 | `SetupArgs` 接受任意字符串，`setup_cmd.rs:138–140` 直接把值拼入可复制执行的命令。Shell 元字符可改变命令含义。请限制为受支持的类型，并使用与目标 Shell 一致的参数表示。 |
| [通配符过滤](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4820872357) | `confirmed`，P2 阻塞 | `setup_cmd.rs:331–332,415–416` 直接下发通配符。Core `v0.22.5` 在 `events.rs:97` 仅按精确名称过滤，CLI 还没收到匹配事件就已被丢弃，带 `--limit` 的订阅也可能一直等不到事件。请对仅支持精确匹配的网关在本地做完整通配符过滤，或确保受支持的网关都提供通配符过滤。 |
| [事件流中断提示](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4820872362) | `confirmed`，P2 阻塞 | Core `events.rs:155–158` 把丢事件提示放在 SSE `event: lag`，JSON 内无 `topic` 或 `type`。`setup_cmd.rs:442–457` 丢弃 `event:`，因此启用任意 topic 筛选时会静默丢掉提示。应保留 SSE 消息名作为回退，并验证带过滤的流仍能报告中断。 |

[Core v0.22.5 源码](https://github.com/dcc-mcp/dcc-mcp-core/blob/v0.22.5/crates/dcc-mcp-gateway/src/gateway/admin/application/events.rs) · [正式网关资产](https://github.com/dcc-mcp/dcc-mcp-core/releases/tag/v0.22.5) · [Core #3055](https://github.com/dcc-mcp/dcc-mcp-core/pull/3055)

## 仍需修复的自定义宿主选择

P2。单个同类宿主的路径现在能传给安装服务。两个同类宿主并存时，`setup_cmd.rs:210` 会将两项都标记为选中，而 `setup_cmd.rs:173–179,273–274` 只取发现结果的首项。`dcc_discovery.rs:154–158` 按类型和可执行路径排序。如果标准安装的路径排序在用户通过 `--path` 指定的安装前面，执行时会选中标准安装。请在计划和执行里使用同一个明确安装目标，并覆盖标准路径与自定义路径并存的情形。 [当前实现](https://github.com/dcc-mcp/dcc-mcp-cli/blob/8f56b108e9325f161e84108f6d3ec1f0fe21d31d/crates/dcc-mcp-cli/src/presentation/setup_cmd.rs#L172-L179)

## 测试覆盖

四条已解决线程涉及纯 NDJSON、网关安装回退、自定义路径传递和 SSE 缓冲。当前代码已短路通用结果写入器，严格安装解析器跳过 CLI 自身回退，按完整行解码 UTF-8 并限制未终止行大小。自定义路径的多安装歧义见上文。CodeRabbit 总评里的分块 UTF-8 问题已修复，并有逐字节单测。

核对了 GitHub 三平台构建测试步骤和本地 `git diff --check`。现有事件测试使用模拟网关，通配符用例只检查请求所带查询参数，模拟服务仍返回所有样本。响应校验用例只检查 404 和非 SSE 响应。真实网关事件、丢事件提示和多宿主安装尚未执行验收。 [事件测试](https://github.com/dcc-mcp/dcc-mcp-cli/blob/8f56b108e9325f161e84108f6d3ec1f0fe21d31d/crates/dcc-mcp-cli/tests/cli_events_e2e.rs#L195)