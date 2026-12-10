# MCP Server（`phadmin-cli mcp`）

`phadmin-cli mcp` 以 stdio 启动 MCP server，让 Claude Code、Codex、Cursor 等客户端直接读取项目、创建计划，并在拿到用户审批 token 后执行。

- 与 CLI 共用同一个 SQLite 数据库和 service 层；
- stdout 只输出协议消息，诊断信息写 stderr；
- 不需要网络端口，由客户端以子进程方式启动。

## 启动

```powershell
C:\path\to\phadmin-cli.exe mcp
```

需要桌面端至少启动过一次（SQLite 与 schema 已存在），也可用 `PHADMIN_DB` 指定数据库路径。

## 客户端配置

桌面端「设置 → MCP 接入」可以复制各客户端的配置命令；顶栏 MCP 按钮可运行一次自检（initialize + tools/list）。下面是等价的手工配置。

### Claude Code

```powershell
claude mcp add phadmin -- "C:\Users\<user>\AppData\Roaming\cn.gu19.phadmin.desktop\bin\phadmin-cli.exe" mcp
```

或项目内 `.mcp.json`：

```json
{
  "mcpServers": {
    "phadmin": {
      "command": "C:\\Users\\<user>\\AppData\\Roaming\\cn.gu19.phadmin.desktop\\bin\\phadmin-cli.exe",
      "args": ["mcp"]
    }
  }
}
```

### Cursor（`.cursor/mcp.json`）

```json
{
  "mcpServers": {
    "phadmin": {
      "command": "C:\\Users\\<user>\\AppData\\Roaming\\cn.gu19.phadmin.desktop\\bin\\phadmin-cli.exe",
      "args": ["mcp"]
    }
  }
}
```

### Codex（`~/.codex/config.toml`）

```toml
[mcp_servers.phadmin]
command = 'C:\Users\<user>\AppData\Roaming\cn.gu19.phadmin.desktop\bin\phadmin-cli.exe'
args = ['mcp']
```

### OpenCode（V2）

```sh
opencode mcp add phadmin --global -- "C:\Users\<user>\AppData\Roaming\cn.gu19.phadmin.desktop\bin\phadmin-cli.exe" mcp
```

或全局配置 `~/.config/opencode/opencode.jsonc`：

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "phadmin": {
        "type": "local",
        "command": [
          "C:\\Users\\<user>\\AppData\\Roaming\\cn.gu19.phadmin.desktop\\bin\\phadmin-cli.exe",
          "mcp",
        ],
      },
    },
  },
}
```

用 `opencode mcp list` 查看连接状态。

旧版 OpenCode（如 1.19.x）的 CLI 不支持 `--global`，也不会真正写入配置；直接编辑 `~/.config/opencode/opencode.jsonc` 的 `mcp.servers`（桌面端顶栏 MCP 帮助里的「运行」会自动处理）。

### DeepSeek Harness

在 profile 的 patch 文件（如 `$DSH_HOME/profiles/web/cordis.patch.yml`）里加一个 MCP client 条目：

```yaml
- insert:
    - id: mcp-phadmin
      name: '@deepseek-ai/dsh-mcp-client'
      config:
        serverName: phadmin
        transport: stdio
        command: 'C:\Users\<user>\AppData\Roaming\cn.gu19.phadmin.desktop\bin\phadmin-cli.exe'
        args: ['mcp']
```

不同 DSH 版本对 patch 结构（`- insert:` 或普通列表项）可能不同，用 `dsh web --dump-config` 验证。工具名会以 `mcp__phadmin__<tool>` 出现。

## 工具

| 工具 | 类型 | 说明 |
| --- | --- | --- |
| `projects` | 只读 | 项目、服务器、状态、远程路径、部署 ID |
| `diagnose` | 只读 | HTTP / 容器 / 应用·PHP·Nginx 日志 / 本地规则 |
| `migration_status` | 只读 | 各模块迁移版本与待执行版本 |
| `migration_plan` | 只读 | 待执行迁移文件与高风险写法 |
| `config_status` | 只读 | 本地生成配置 vs 线上文件 |
| `release_list` | 只读 | 发布记录 |
| `plan_create` | 计划 | 创建 AI 计划（只写本地 SQLite）；策略开启 `autoApproveAi` 时同时返回一次性 token |
| `plan_create_sequence` | 计划 | 在一个事务里创建整串计划，任一失败全部回滚 |
| `plan_list` | 只读 | 计划列表 |
| `plan_show` | 只读 | 单个计划 |
| `apply_plan` | 执行 | 执行已批准计划，必须带一次性审批 token |

参数名使用 `project`（项目名或部署 ID）、`planId`、`approval`。

## 资源

| URI | 内容 |
| --- | --- |
| `phadmin://projects` | 项目与部署列表 |
| `phadmin://plans/pending` | 待审批计划 |

## 进度通知

客户端在 `tools/call` 的 `params._meta.progressToken` 里带一个 token 时，server 会在长任务执行期间发送 `notifications/progress`（`progress` 递增，`message` 为当前阶段）。不带 token 则不发通知。

## 安全边界

- 只读工具直接执行；`plan_create` 只写本地 SQLite；
- `apply_plan` 必须带桌面端审批后的一次性 token，token 由 GUI 生成，MCP 不能自批；
- 每次会话最多执行 10 次 `apply_plan`（`PHADMIN_MCP_MAX_WRITES` 可调，0 表示不限）；超限不会消费 token；
- 不暴露任意 shell、任意 SQL、任意文件读写；
- 工具结果沿用底层 service 的脱敏规则。

### 自动审批（仅测试环境）

当部署策略 `autoApproveAi=true` 时，`plan_create` 的结果会带 `approvalToken`。AI 必须先向用户说明本次操作意图并得到确认，再调用 `apply_plan`。

该策略默认关闭，生产部署不要开启：开启后本地进程可以自行批准计划。可用 `phadmin-cli policy set <项目> --auto-approve-ai true` 开启。

## 当前限制

- 高危工具组还没有独立开关，目前只通过 `annotations`（`readOnlyHint` / `destructiveHint`）标注；
- 长任务还没有 MCP 进度通知，调用会阻塞到完成；
- 仅实现 stdio 传输。
