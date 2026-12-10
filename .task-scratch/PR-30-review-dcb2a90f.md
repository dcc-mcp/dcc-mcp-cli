# dcc-mcp-cli PR #30 复审证据

结论为 `changes_requested`。范围为 `dccmcp setup` 安装引导和 `dccmcp events` 生命周期事件流。PR 开放、可干净合并。 [PR #30](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30)

- Head `dcb2a90f09bd095e8d50c852bb004a3a08267c4b`
- PR base `e2cf3e34ae3606de7b4825d9c981ac32ef5f2c14`
- Merge base `046536bb6b1ba02c072d15da3bd37eddd260eb68`
- Diff SHA-256 `c943e10e0e7f5a11378e24db9b2e497ba13320f2e8ce0be377546b883f223256`。使用 GitHub compare 的 16 个 patch，逐行按 C 字节序排序。用同一算法复算上一轮指纹，与 Monica 存档吻合。

## 阻塞项

1. **P1 · 默认网关无法提供生命周期事件。** `Cargo.toml:14` 仍绑定 Core `v0.22.5`，最新正式版也是该 tag。这个版本只订阅内部事件，Core #3055 合并后才有生命周期订阅。`setup_cmd.rs:53–69` 新增了版本提示，但默认安装仍使用旧版，`setup_cmd.rs:596–612` 仍会拒绝连接报告旧版本的网关。绕过检查不会增加网关能力。请接入包含 #3055 的正式资产，并用实际分发的二进制验证生命周期事件可输出为逐行 JSON。 [Core 最新正式版本](https://github.com/dcc-mcp/dcc-mcp-core/releases/tag/v0.22.5) · [Core #3055](https://github.com/dcc-mcp/dcc-mcp-core/pull/3055)
2. **P2 · 安装输出可误报实际选用的网关支持事件。** `setup_cmd.rs:500` 使用下载目标版本生成 `events_readiness`，并不读取实际结果中的网关版本。安装解析器在读取下载版本前优先返回同目录二进制。设置一个满足版本门槛的下载目标，同时保留同目录 `v0.22.5`，即可出现网关路径指向旧版而 `events_available=true`。请按实际选用的网关报告能力，或明确区分下载目标和已验证的网关能力，覆盖新装、复用旧网关及下载失败。 [安装解析器](https://github.com/dcc-mcp/dcc-mcp-cli/blob/dcb2a90f09bd095e8d50c852bb004a3a08267c4b/crates/dcc-mcp-cli/src/application/gateway_discovery.rs#L99-L124) · [安装输出](https://github.com/dcc-mcp/dcc-mcp-cli/blob/dcb2a90f09bd095e8d50c852bb004a3a08267c4b/crates/dcc-mcp-cli/src/presentation/setup_cmd.rs#L492-L505)
3. **P2 · 待合并内容包含内部资料。** PR 三点差异新增 `PR-30-review.md`、`PR-30-review-8f56b108.md`、`test-final.log` 和 `test-output.log`，来自 `11d4bb2`、`1255fdf`。两份 Markdown 是历史内部审核记录，两份日志包含本机绝对路径。请确保后续提交及合并变更均不带入这些文件或其内容。 [PR 文件列表](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30/files)

## CodeRabbit 逐条裁决

当前有 16 条行内审查线程，其中 7 条仍开放。会话评论和四份 review 均来自 CodeRabbit。各条按当前代码裁决。

| 意见 | 裁决 | 证据 |
| --- | --- | --- |
| [4811963792](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963792) 安装失败退出码 | already_addressed | 输出字段筛选前保留安装退出码，由 CLI 进程返回。 |
| [4811963796](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963796) 输出夹带摘要 | already_addressed | 事件流绕过通用输出器。 |
| [4811963798](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963798) 网关回退 | already_addressed | 严格安装解析器没有当前 CLI 回退。 |
| [4811963800](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963800) 自定义宿主传参 | already_addressed | 安装请求使用选定可执行路径。 |
| [4811963804](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963804) 默认网关不兼容 | confirmed | 旧版提供路由，但没有生命周期事件订阅。 |
| [4811963806](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4811963806) 未终止行 | already_addressed | 解码器限制单行缓冲。 |
| [4820872354](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4820872354) DCC 类型参数 | already_addressed | 类型通过目录校验后再生成命令。 |
| [4820872357](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4820872357) 通配符 | already_addressed | CLI 对含通配符的筛选执行本地匹配。 |
| [4820872362](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4820872362) 丢事件提示 | already_addressed | SSE 事件名用于回退，lag 保持可见。 |
| [4834873176](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4834873176) 自定义根优先 | already_addressed | 比较前规范化发现结果与自定义根。 |
| [4834873188](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4834873188) 帧大小 | already_addressed | 累计帧有独立上限。 |
| [4834873192](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4834873192) 多行 JSON | already_addressed | 解析后紧凑序列化为逐行 JSON。 |
| [4835552613](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4835552613) PowerShell 前导 @ | already_addressed | PowerShell 对前导 @ 参数强制加单引号。 |
| [4835552618](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4835552618) POSIX 反斜杠 | already_addressed | POSIX 保留反斜杠，Windows 独立折叠分隔符。 |
| [4835552623](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4835552623) Windows 盘符根 | already_addressed | 按路径组件判定前缀。 |
| [4835552629](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#discussion_r4835552629) 继承测试变量 | already_addressed | 负例清除继承值，独立正例验证显式绕过。 |
| [总评](https://github.com/dcc-mcp/dcc-mcp-cli/pull/30#pullrequestreview-6204328299) UTF-8 分块 | already_addressed | 以字节缓存完整行后解码，模拟事件流测试覆盖。 |

## 验证

GitHub 6 项成功，包括 Rust 三平台、验证安装包两平台与 VX 工具链。CodeRabbit 本次跳过。Linux Rust 任务日志确认路径比较、PowerShell 引用和 9 项模拟网关端到端测试均通过。本地对当前 PR 差异执行 `git diff --check` 通过。实际分发网关与真实 DCC 安装本轮未执行。 [CI 日志](https://github.com/dcc-mcp/dcc-mcp-cli/actions/runs/47989530385/job/147218133445)