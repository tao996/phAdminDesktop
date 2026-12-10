# AI 发布控制面开发计划

> 目标：让 AI（Claude Code / Codex / Cursor / 内置助手）能够**安全地同步更新线上代码与数据库**。
> 范围：PhAdmin Desktop + `phadmin-cli` + MCP；不含业务后台功能。
> 测试环境：本地 VirtualBox 虚拟机 `vbox`、`vbox3`（可随意操作，破坏性测试前必须打快照）。
> 关联文档：[current-state.md](current-state.md) · [architecture.md](architecture.md) · [ai-diagnostics.md](ai-diagnostics.md) · [roadmap.md](roadmap.md)
>
> **实施进度（2026-12-09）**
>
> - ✅ M0 部分完成：跨进程 `deployment_locks`、日志/参数脱敏、`audit_events` 与部署审计、
>   `plans`/`approvals`/`releases`/`deployment_policies` 表、`settings.schema_version=2`、
>   共享 service 层（`services/containers.rs`、`services/database.rs`）、
>   `phadmin-cli schema|db backups|db backup`；
> - ✅ M1 部分完成：`plan.rs`（创建/列表/审批/一次性消费/完成/拒绝）、
>   `phadmin-cli plan create|list|show`、`phadmin-cli apply`（支持 `db.backup` / `db.migrate` / `sync` / `deploy` / `config` / `release.rollback`）、
>   Tauri 审批命令 `list_pending_plans` / `approve_plan` / `reject_plan` / `apply_plan`、
>   命令面板「AI 操作审批」UI（批准生成一次性 token、可复制命令、可在桌面端直接执行）；
> - ✅ 执行前先拿跨进程 deployment 锁，再消费审批；锁冲突不会烧掉 token；
> - ✅ release 记录：sync / deploy 成功后写入 commit；`release list/show`；`release.rollback` 计划（git reset + 重新部署）。
> - ✅ 配置生成/上传纳入计划：`services/config.rs` 共享给 GUI、CLI 与计划执行器；`config` 计划上传失败自动回滚本次已覆盖文件；`phadmin-cli config generate|status` 只读本地/线上对照。
> - ✅ GUI 同步命令收口：bundle/ftp 命令复用 `services::sync`，git 流式执行只保留执行方式，路径与参数由服务层统一计算。
> - ✅ M2 部分完成：`deploy` 计划包含预检（密钥/域名/目录/磁盘）、配置生成上传、部署步骤、后检（服务运行）与发布记录；部署/后检失败按策略回滚配置（`deployment_policies.policy_json`，`phadmin-cli policy show|set`）；发布记录写入配置指纹与镜像标签，`release diff` 可对比任意两条记录；概览页展示当前版本。
> - ✅ M3 部分完成：计划支持 `db.backup` / `db.migrate` / `db.restore`（恢复前快照）/ `db.seed` / `db.push`；`db status`（迁移版本/待执行）、`db plan`（文件清单/高风险写法）、`db pull`（只读导出 + 脱敏）、`db push-plan`（checksum + 表白名单）、`db import`（导入本机 MySQL）、`db local-dump`（本地 MySQL → seed/patch SQL）已接入 CLI；GUI 数据库面板可查看迁移状态。
> - ✅ M4 开始：`phadmin-cli mcp` stdio MCP server（10 个工具 + 2 个资源，只读/计划/执行注解），客户端接入文档见 `docs/mcp.md`；GUI「AI 操作中心」支持待审批 / 执行中 / 历史 / 审计 / 策略与回滚计划，计划结果写回 `plans.result`（schema 4）；测试环境可通过策略 `autoApproveAi` 让 AI 取得一次性 token，执行前仍需向用户确认；MCP 支持 `progressToken` 进度通知与 `plan_create_sequence` 原子批量建计划；顶栏 MCP 菜单显示版本 / PATH 并可自检，帮助菜单可运行或复制各客户端配置。
> - ✅ M5 开始：策略执行约束（`allowAiApply` / `frozen` / `maintenanceWindow`）在计划执行前生效，被拒绝不消耗 token；MCP 每会话 `apply_plan` 次数上限（默认 10）；审计事件可导出（CLI + GUI）；计划结束时可通过 webhook 通知；`release.promote` 支持同项目的 staging → prod 晋级；桌面端轮询计划状态并弹系统通知。
> - ✅ vbox 旧环境回归通过，并修复部署前容器网络对齐；GUI 部署增加必需密码强校验；新增本地备份保留命令；部署失败会回滚配置并重建容器恢复服务；临时 phpMyAdmin / SSH 隧道状态在重启后可恢复显示。

---

## 0. 目标与总体验收

AI 应能完成闭环：

```text
读取上下文 → 生成计划 → 用户审批 → 执行 → 验证 → 失败回滚 → 审计
```

总体验收标准：

- [ ] AI 无法在**没有用户审批**的情况下执行写操作；
- [ ] 同一 deployment 在 GUI 与 CLI 并发时**只有一个写任务**；
- [ ] 每次发布可回答“线上是什么版本”，并可一键回滚；
- [ ] 数据库迁移前自动快照，失败可恢复；
- [ ] 所有 AI 操作有审计记录（谁、什么计划、什么 diff、结果）；
- [ ] AI 输出与日志中**不出现密码、token、私钥**；
- [ ] `vbox3`（干净环境）完成一次 AI 发起的代码同步 + 迁移 + 部署 + 回滚；
- [ ] `vbox`（旧环境）完成兼容性回归。

---

## 1. 前提与约束

### 1.1 已有执行内核（复用，不重写）

- `deploy.rs`：compose up、nginx reload、PHP 重启、健康检查；
- `config_apply.rs` / `render.rs`：配置生成、上传、回读、备份、恢复；
- `db_ops.rs` / `database.rs`：migration、seed、mysqldump、恢复前快照；
- `runner.rs` / `runs`：命令执行、流式日志、取消；
- `db.rs`：SQLite 事实源、deployment 模型；
- `diagnostics.rs` / `cli.rs`：只读诊断 CLI。

### 1.2 硬约束

1. SQLite 是唯一可写事实源；GUI 与 CLI 读写同一个库。
2. GUI 与 CLI/MCP 必须复用同一 Rust service 层，禁止两套逻辑。
3. 每个 deployment 单写锁必须是**跨进程锁**，不能只用内存 mutex。
4. AI 不接触原始 SSH、原始 SQL、任意 shell。
5. 默认干跑（dry-run）；写操作必须审批。
6. 计划不可变：执行时校验 `plan_id + diff_hash`。
7. 审批只能由 GUI 用户产生；CLI 不能自批。
8. 破坏性测试前对 `vbox` / `vbox3` 打 VirtualBox 快照。

### 1.3 安全前置（M0 必须解决）

- 日志脱敏：`run_command` 目前可能保存原始 argv，AI 读日志前必须脱敏；
- SQLite 中的 SSH 密码/口令：加密存储，或限制 AI 只能通过 MCP 访问；
- approval token 不可由 CLI 自行生成；
- MCP server 只暴露白名单工具，不暴露任意命令执行。

---

## 2. 里程碑总览

| 里程碑 | 目标 | 规模 | 依赖 |
|---|---|---|---|
| M0 | 安全与基础设施：跨进程锁、脱敏、共享 service 层、计划/审批/审计表 | L | 无 |
| M1 | CLI 写入口：plan / diff / approve / apply / run 查询 | L | M0 |
| M2 | 发布单元：release、预检、后检、回滚 | M | M1 |
| M3 | 数据库：status / plan / migrate / backup / restore / seed / pull | L | M1 |
| M4 | MCP Server + 上下文包 + GUI AI 操作中心 | M | M1–M3 |
| M5 | 治理：策略、晋级、通知、内置助手 | M | M4 |

建议顺序：**M0 → M1 → M2/M3 并行 → M4 → M5**。

---

## 3. M0：安全与基础设施

### 任务

- [ ] 抽取共享 service 层（Rust）：部署、同步、数据库、配置从 Tauri command 下沉，CLI 可直接调用；
- [ ] SQLite 迁移：`plans`、`approvals`、`releases`、`audit_events`、`policies`、`deployment_locks`；
- [ ] 跨进程写锁：`BEGIN IMMEDIATE` + 锁行（owner、run_id、expires_at），GUI/CLI 共用；
- [ ] CLI schema 版本检查：与桌面端版本不一致时拒绝写操作；
- [ ] 日志脱敏：argv、stdout/stderr 中的 password/token/secret/authorization；
- [ ] 统一 JSON 输出约定与退出码（`0` 成功、`2` 参数错误、`3` 需要审批、`4` 锁冲突、`5` 执行失败）；
- [ ] 审计服务：记录 actor、action、plan、run、结果；
- [ ] VM 测试脚手架：快照/恢复、SSH 连通检查、测试库重置脚本。

### 验收

- [ ] 两个进程同时 apply 同一 deployment，一个成功、一个返回锁冲突；
- [ ] 日志里不出现测试用密码/token；
- [ ] CLI 能安全打开读写库，不会自动跑 migration；
- [ ] `cargo test`、`clippy -D warnings`、`npm run typecheck` 全绿。

---

## 4. M1：CLI 写入口与计划/审批

### 任务

- [ ] `phadmin-cli context <project>`：脱敏的部署上下文；
- [ ] `phadmin-cli sync plan <project>`：git ahead/behind、commit、文件摘要、bundle/FTP 差异；
- [ ] `phadmin-cli deploy plan <project>`：配置 diff、容器变化、预计重启服务、健康检查地址；
- [ ] `phadmin-cli plan list|show <plan_id>`；
- [ ] `phadmin-cli apply <plan_id> --approval <token>`；
- [ ] `phadmin-cli run status|logs|cancel <run_id>`；
- [ ] GUI：待审批列表 + diff 查看 + 批准/拒绝；
- [ ] 一次性 approval token：哈希入库、绑定 plan/diff/deployment、短期有效、用后失效；
- [ ] 审计事件写入并在 GUI 展示。

### 验收（vbox3）

- [ ] AI 只创建计划时，线上无任何变化；
- [ ] 未审批 apply → 拒绝（退出码 3）；
- [ ] 审批后可完成一次代码同步；
- [ ] 计划内容被修改 → hash 不匹配 → 拒绝；
- [ ] token 过期/复用 → 拒绝；
- [ ] GUI 与 CLI 并发写 → 串行或锁冲突。

---

## 5. M2：Release、预检、后检、回滚

### 任务

- [ ] `releases` 记录：commit、bundle hash、config hash、migration version、镜像 tag、时间、状态；
- [ ] 部署成功后写入 release；`release list|diff|rollback`；
- [ ] 预检：工作区状态、分支、项目可配置的测试/构建命令、环境检测、必需密钥、磁盘、端口、域名、数据库连通；
- [ ] 后检：HTTP 健康检查、应用日志新增 error、容器状态、数据库连接与迁移版本；
- [ ] 失败策略：仅报告 / 自动回滚配置 / 自动回滚代码 /（可选）恢复数据库快照；
- [ ] 部署任务与 release 关联，GUI 显示“当前版本”。

### 验收（vbox3）

- [ ] 正常发布 → release 记录完整；
- [ ] 故意写坏配置 → 自动回滚配置，站点恢复；
- [ ] 故意让迁移失败 → 按策略恢复数据库快照；
- [ ] `release rollback` 回到上一版本并健康检查通过；
- [ ] `vbox` 旧环境回归同步与部署（兼容旧 git/旧镜像）。

---

## 6. M3：数据库计划与数据同步

### 任务

- [ ] `phadmin-cli db status <project>`：本地 migration 版本 vs 线上版本、待执行列表；
- [ ] `phadmin-cli db plan <project>`：migration 文件、涉及表、风险标注（DROP / 大表 ALTER / NOT NULL 无默认值 / 唯一索引）；
- [ ] `db migrate --plan <id>`：执行前快照，执行后表结构与行数对比；
- [ ] `db backup` / `db restore --plan <id>`（双审批）；
- [ ] `db seed plan`：待导入 SQL、涉及表、行数；
- [ ] `db pull`：生产 → 本地，只读、表白名单、limit、脱敏；
- [ ] `db push`：本地 → 生产，表白名单、事务、checksum、审批；
- [ ] 禁止 AI 执行任意 SQL。

### 验收（vbox3）

- [ ] 新增列迁移：plan 显示风险，执行成功，回滚快照可用；
- [ ] 恢复快照后数据与迁移前一致；
- [ ] seed 计划显示文件与行数，执行后可查；
- [ ] `db pull` 不修改线上；
- [ ] `db push` 未审批 → 拒绝；审批后校验 checksum；
- [ ] `vbox` 旧 MySQL 版本上重复验证。

---

## 7. M4：MCP Server、上下文包与 GUI AI 操作中心

### 任务

- [ ] `phadmin mcp`（stdio）：只读 / 计划 / 执行 / 高危四组工具；
- [ ] MCP 与 CLI 共用同一 service 层和 JSON Schema；
- [ ] 工具注解：`readOnlyHint`、`destructiveHint`；
- [ ] 资源：部署上下文、当前 release、最近日志；
- [ ] 进度通知：长任务返回 `run_id` 并推送进度；
- [ ] GUI「AI 操作中心」：待审批、执行中、历史、diff、回滚；
- [ ] 客户端接入文档：Claude Code / Codex / Cursor 配置示例。

### 验收

- [ ] 从 MCP 客户端完成 `context → plan → approve → apply → status`；
- [ ] 未经审批的工具调用被拒绝；
- [ ] 客户端重启后工具仍可用；
- [ ] GUI 与 MCP 同时写 → 锁生效；
- [ ] `vbox3` 上完成端到端演示。

---

## 8. M5：治理与增强

- [ ] 按 deployment 配置能力白名单与审批策略（staging 可自动、prod 必须人工）；
- [ ] 维护窗口 / 变更冻结；
- [ ] staging → prod 晋级（同一 release）；
- [ ] 通知：桌面通知、Webhook；
- [ ] 每会话写操作次数限制；
- [ ] 内置 AI 助手（可选）：聊天 + 工具调用 + 计划确认；
- [ ] 审计导出与回放。

---

## 9. 测试策略：vbox / vbox3

### 9.1 角色

| 环境 | 角色 |
|---|---|
| `vbox3` | 干净环境：新功能主战场、全新部署、迁移、回滚 |
| `vbox` | 旧环境：兼容性回归（旧 git、旧镜像、已有数据） |

### 9.2 每次测试流程

```text
1. VirtualBox 打快照（或恢复基线快照）
2. 确认 SSH / docker / compose / git 可用
3. 准备测试库与测试订单/数据
4. 执行测试
5. 采集日志、DB 状态、HTTP 状态
6. 恢复快照（破坏性测试必须）
```

### 9.3 测试矩阵

| 场景 | vbox | vbox3 | 预期 |
|---|---|---|---|
| 并发 GUI + CLI 写 | ✓ | ✓ | 只有一个成功 |
| 未审批 apply | ✓ | ✓ | 拒绝 |
| 过期/复用 token | ✓ | ✓ | 拒绝 |
| 计划 hash 漂移 | ✓ | ✓ | 拒绝 |
| 同步失败中止 | ✓ | ✓ | 不继续部署 |
| 配置错误自动回滚 | ✓ | ✓ | 站点恢复 |
| 迁移失败恢复快照 | ✓ | ✓ | 数据回到迁移前 |
| 部署中杀死 CLI | ✓ | ✓ | 锁释放/可恢复，无半配置 |
| 网络中断 | ✓ | ✓ | 明确失败，可重试 |
| release 回滚 | ✓ | ✓ | 回到上一版本 |
| 旧 git 同步 | ✓ | - | 兼容 |
| 全新部署 | - | ✓ | HTTP 200 |

### 9.4 故障注入

- apply 过程中强杀进程；
- 上传一半配置；
- migration 中途失败；
- 数据库快照损坏；
- approval token 伪造；
- 两个 CLI 同时 apply；
- AI 传入错误 project / plan id；
- 磁盘空间不足（可选）。

---

## 10. 模块拆分（实施时）

```text
src-tauri/src/
  services/
    deploy_service.rs
    sync_service.rs
    db_service.rs
    plan_service.rs
    release_service.rs
    approval_service.rs
    audit_service.rs
  lock.rs
  mcp.rs
  cli.rs
  db/migrations/...
```

前端：

```text
src/components/
  AiOperationsPanel.tsx
  PlanDiffViewer.tsx
  ApprovalDialog.tsx
  ReleasePage.tsx
  PolicySettings.tsx
```

CLI 子命令：

```text
context / plan / apply / run / release / db / mcp
```

---

## 11. 风险与对策

| 风险 | 对策 |
|---|---|
| AI 越权执行 | 默认干跑、审批门、能力白名单、无裸 shell |
| 凭据泄漏给 AI | 日志脱敏、SQLite 敏感字段加密或 MCP 隔离 |
| GUI/CLI 并发写坏配置 | SQLite 跨进程锁 + 单写队列 |
| 迁移不可逆 | 迁移前快照、风险分级、双审批 |
| AI 选错环境 | plan 中显示服务器/域名/环境，审批时再次展示 |
| 计划与执行不一致 | 不可变计划 + diff hash |
| CLI 与 GUI 版本不一致 | sidecar 同版本 + schema 版本检查 |
| VM 与生产差异 | vbox/vbox3 双环境回归，生产仍需人工确认 |
| AI 生成错误代码 | 预检测试/构建门禁 |

---

## 12. Definition of Done（每个里程碑）

- [ ] 代码 + 单元/集成测试；
- [ ] 文档更新（本文件、`data-model.md`、`architecture.md`、`ai-diagnostics.md` 按需）；
- [ ] `cargo fmt --check`、`cargo clippy -- -D warnings`、`cargo test`；
- [ ] `npm run typecheck`、`npm run build`；
- [ ] vbox/vbox3 对应场景回归；
- [ ] 写操作具备：dry-run、审批、审计、回滚验证；
- [ ] 无新增明文密钥/日志泄漏。

---

## 13. 建议的首批任务（M0 开工清单）

1. 抽取 deploy/db/sync 共享 service 层；
2. 增加 plans / approvals / releases / audit_events / deployment_locks 迁移；
3. 实现 SQLite 跨进程写锁并补并发测试；
4. 实现日志脱敏并补测试；
5. 定义 CLI JSON 输出与退出码规范；
6. 为 `phadmin-cli` 增加读写库模式与 schema 版本检查；
7. 在 `vbox3` 建立基线快照与测试库；
8. 用 `vbox` 验证旧环境 SSH / docker / git 兼容性。
