# dcc-mcp-cli PR #30 复审证据

- 结论 `changes_requested`。范围为 `dccmcp setup` 安装引导与 `dccmcp events` 生命周期事件流。
- PR head `b71a5b3b6dbf3738627fed968728483723407d25`，base `046536bb6b1ba02c072d15da3bd37eddd260eb68`，差异指纹 `b5aa1ad100b25aff68744f7f9479a9a2924b32bdc8ef5bc9e2153bfec302d886`，复核时间 `2026-12-08T04:25:59Z`。GitHub compare 的 12 个完整 patch 按 UTF-8 字节序逐行排序后计算 SHA-256；同算法复算上一轮与存档一致。
- PR 开放，可干净合并。当前 head 的 7 项 CI 均通过，Linux 日志包含模拟网关的旧版拒绝、多行 JSON 输出测试。另已执行 `git diff --check` 与 PowerShell AST 检查。实际分发网关和 DCC 安装尚未验收。 [Linux 测试日志](https://github.com/dcc-mcp/dcc-mcp-cli/actions/runs/47978207727/job/147180800264)
- GitHub 会话评论及 4 次 review 均来自 CodeRabbit，未见人工评论。研发交接记录确认本次优先复核上一轮修复和默认网关依赖。

## 上游依赖

Core `v0.22.5` 对应提交早于 Core #3055，且仍是最新正式版本。`setup --yes` 无覆盖时安装该版本。`events` 从 OpenAPI 读取版本，确认低于 `0.22.6` 即失败。模拟网关验证了清晰报错，但默认安装完成后依然无法使用本 PR 的生命周期事件功能。包含 #3055 的资产发布后，更新默认版本，并验证新装环境和已有旧网关时的实际选用版本及逐行事件输出。 [Core 版本差异](https://github.com/dcc-mcp/dcc-mcp-core/compare/v0.22.5...3c2da5f1b1a6e291b3824e9a1545c2a438fc82e8) · [默认二进制解析](https://github.com/dcc-mcp/dcc-mcp-cli/blob/b71a5b3b6dbf3738627fed968728483723407d25/crates/dcc-mcp-cli/src/application/gateway_discovery.rs#L28-L40) · [版本检查](https://github.com/dcc-mcp/dcc-mcp-cli/blob/b71a5b3b6dbf3738627fed968728483723407d25/crates/dcc-mcp-cli/src/presentation/setup_cmd.rs#L514-L553)

## CodeRabbit 逐条裁决

| 线程 | 裁决 | 当前提交证据 |
| --- | --- | --- |
| [4811963792](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963792) | `already_addressed` | 安装失败退出码在 `--select` 前保留，输出报告后按非零状态退出。 |
| [4811963796](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963796) | `already_addressed` | 事件分支直接返回，stdout 不追加摘要。 |
| [4811963798](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963798) | `already_addressed` | 安装走严格 resolver，找不到正式服务端时报告失败。 |
| [4811963800](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963800) | `already_addressed` | 安装请求传递目标的可执行文件，路径优先级的剩余边界见下方新线程。 |
| [4811963804](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963804) | `confirmed` · P1 | 旧版 SSE 路由存在，但缺生命周期事件。已修复静默连接已知旧版本的问题，默认交付路径仍不满足功能验收。 |
| [4811963806](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963806) | `already_addressed` | 读取每批数据后拒绝超过 1 MiB 的未终止单行。 |
| [4820872354](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4820872354) | `already_addressed` | DCC 类型先过已知类型验证，生成命令使用 shell 参数引用。 |
| [4820872357](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4820872357) | `already_addressed` | 含通配符的筛选由客户端执行。 |
| [4820872362](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4820872362) | `already_addressed` | 无 JSON topic 时回退 SSE 事件名，`lag` 保持可见。 |
| [4834873176](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4834873176) | `already_addressed` | 相对路径及符号链接路径在比较前规范化。盘符根目录及 POSIX 反斜杠的剩余边界见下方新线程。 |
| [4834873188](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4834873188) | `already_addressed` | 整帧数据累计上限为 4 MiB，空行终止帧并清空计数。 |
| [4834873192](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4834873192) | `already_addressed` | 只输出解析成功的 JSON 对象，紧凑序列化后每事件占一行。 |
| [4835552613](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4835552613) | `confirmed` · P2 | PowerShell AST 将未引用的 `@custom` 解析为 `VariableExpressionAst`，`Splatted=true`，单引号形式解析为字符串。计划命令可能丢失或替换操作员路径。应用 PowerShell 引用规则保护开头的 `@` 并回归验证。 |
| [4835552618](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4835552618) | `confirmed` · P2 | POSIX 上 `comparable_path` 同样把反斜杠换成 `/`，目录 `a\b` 与 `a/b` 混淆。两边同时存在时，按路径排序可能让未指定的宿主胜出。保留路径组件的原生语义。 |
| [4835552623](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4835552623) | `confirmed` · P2 | Windows 根目录规范化为 `c:/` 后，后代前缀被拼成 `c://`，`c:/…` 都失去显式路径优先级。应按原生路径组件比较，并测试盘符根目录。 |
| [4835552629](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4835552629) | `confirmed` · P3 | 旧网关拒绝测试继承 `DCC_MCP_ALLOW_UNVERSIONED_EVENTS_GATEWAY`。父进程启用变量时，CLI 绕过版本检查，测试误报。给该测试的子进程清除此变量。 |
