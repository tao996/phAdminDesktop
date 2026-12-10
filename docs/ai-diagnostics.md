# AI 诊断命令（phadmin-cli）

`phadmin-cli` 是 PhAdmin Desktop 的只读诊断命令行，供本机 Claude Code、Codex、Cursor 等能执行 shell 的 AI 调用。

## 前提

- 桌面端至少启动过一次，SQLite 数据库已存在；
- CLI 与桌面端读取同一数据库：
  - Windows: `%APPDATA%\cn.gu19.phadmin.desktop\phadmin.db`
  - 可用 `PHADMIN_DB` 覆盖路径；
- CLI 执行 SSH 时复用桌面端保存的密码/私钥配置；
- 仅读取，不修改服务器、数据库或项目文件。

## 构建

```bash
cargo build --manifest-path src-tauri/Cargo.toml --bin phadmin-cli
```

产物：

```text
src-tauri/target/debug/phadmin-cli.exe
```

仓库根目录的 `phadmin-cli.cmd` 会自动选择 debug/release 产物。

## 命令

```powershell
.\phadmin-cli.cmd projects

# 数据库 schema 版本（与桌面端是否一致）
.\phadmin-cli.cmd schema

# 本地备份列表 / 立即备份（只写本地备份文件，不改线上）
.\phadmin-cli.cmd db backups yihe
.\phadmin-cli.cmd db backup yihe

# 各模块迁移版本与待执行版本 / 待执行文件与高风险写法（只读）
.\phadmin-cli.cmd db status yihe
.\phadmin-cli.cmd db plan yihe
# 按待执行版本生成 db.migrate 计划（仍需桌面端审批）
.\phadmin-cli.cmd db migrate-plan yihe --module tao
# 批量创建计划：一个事务，任一失败全部回滚
.\phadmin-cli.cmd plan create-sequence yihe --items '[{"kind":"sync","risk":"medium"},{"kind":"config","risk":"medium"},{"kind":"deploy","risk":"medium"}]'
# 本地 MySQL 导出为 seed（REPLACE，幂等）或 patch（INSERT）
.\phadmin-cli.cmd db local-dump yihe --tables tao_system_menu,tao_system_config --mode seed --output seed/menu.sql
# 拉取生产数据到本地（只读，敏感列脱敏，默认每表 100 行）
.\phadmin-cli.cmd db pull yihe --tables tao_system_user --limit 100
# 用拉取出的 SQL 创建 push 计划（checksum + 表白名单；执行仍需审批）
.\phadmin-cli.cmd db push-plan yihe --file pull/<时间戳>/tao_system_user.sql --tables tao_system_user --risk high
# 本机 MySQL 配置与导入（只写本地，不经过审批）
.\phadmin-cli.cmd db local yihe
.\phadmin-cli.cmd db local-set yihe --database yihe_local
.\phadmin-cli.cmd db import yihe --file pull/<时间戳>/tao_system_user.sql --tables tao_system_user

# AI 计划：创建 → 查看 → （桌面端审批）→ 执行
.\phadmin-cli.cmd plan create yihe db.backup --risk low
.\phadmin-cli.cmd plan create yihe db.migrate --risk medium
# 只迁移指定模块（避免其它模块的数据库配置问题阻塞）
.\phadmin-cli.cmd plan create yihe db.migrate --risk medium --payload '{"module":"tao"}'
# 恢复本地备份（恢复前自动快照；备份名来自 `db backups`）
.\phadmin-cli.cmd plan create yihe db.restore --risk high --payload '{"backup":"1793008807288.sql.gz"}'
# 上传 db/<deployment>/*.sql 并执行 seed
.\phadmin-cli.cmd plan create yihe db.seed --risk medium
# 同步代码（items 为空表示全部同步项）
.\phadmin-cli.cmd plan create yihe sync --risk medium
.\phadmin-cli.cmd plan create yihe sync --risk medium --payload '{"items":["sync-item-id"]}'
# 预检 → 上传配置 → 启动 / 更新容器、重载 nginx、重启 php、健康检查 → 后检
.\phadmin-cli.cmd plan create yihe deploy --risk medium
.\phadmin-cli.cmd plan create yihe deploy --risk medium --payload '{"restartPhp":false}'
# 只跑容器步骤：不动配置、跳过预检/后检
.\phadmin-cli.cmd plan create yihe deploy --risk medium --payload '{"config":false,"preflight":false,"postflight":false}'
# 部署策略：失败后是否回滚本次上传的配置（默认 true）
.\phadmin-cli.cmd policy show yihe
.\phadmin-cli.cmd policy set yihe --rollback-config false
# 仅测试/虚拟机：允许 AI 创建计划后自动拿到一次性 token（执行前仍应向用户确认）
.\phadmin-cli.cmd policy set yihe --auto-approve-ai true
.\phadmin-cli.cmd plan create yihe db.backup --risk low --auto-approve
# 变更冻结 / 维护窗口 / 关闭执行
.\phadmin-cli.cmd policy set yihe --frozen true
.\phadmin-cli.cmd policy set yihe --maintenance-window "22:00-06:00"
.\phadmin-cli.cmd policy set yihe --allow-ai-apply false
# 生成并上传配置（payload 可写 {"backup":false} 关闭上传前备份）
.\phadmin-cli.cmd plan create yihe config --risk medium
# 只生成到本地目录 / 对比线上文件（不修改）
.\phadmin-cli.cmd config generate yihe
.\phadmin-cli.cmd config status yihe
.\phadmin-cli.cmd plan list --status pending
.\phadmin-cli.cmd plan show <plan_id>
.\phadmin-cli.cmd apply <plan_id> --approval <token>

# 发布记录 / 回滚（latest 表示最近一条发布）
.\phadmin-cli.cmd release list yihe
.\phadmin-cli.cmd release show <release_id>
# 与上一条（或指定 release）对比 commit / 配置指纹 / 镜像
.\phadmin-cli.cmd release diff <release_id>
.\phadmin-cli.cmd release diff <release_id> --against <older_release_id>
.\phadmin-cli.cmd plan create yihe release.rollback --risk high --payload '{"releaseId":"latest"}'
# 晋级：把来源部署的发布部署到目标部署（计划归属目标，仍需审批）
.\phadmin-cli.cmd release promote-plan yihe latest --to yihe-staging

# 审计事件 / 导出
.\phadmin-cli.cmd audit list --limit 20
.\phadmin-cli.cmd audit export --deployment yihe --format markdown --output audit.md

# Webhook 通知（URL 存系统凭据管理器；计划结束时 POST）
.\phadmin-cli.cmd notify show
.\phadmin-cli.cmd notify set --webhook https://example.com/hook
.\phadmin-cli.cmd notify test
.\phadmin-cli.cmd notify clear

# 给 AI 用的结构化输出
.\phadmin-cli.cmd error yihe --format json

# 人看的 markdown
.\phadmin-cli.cmd diagnose yihe

# 导出报告
.\phadmin-cli.cmd export yihe --output yihe-diagnose.md

# 单独查看某类日志
.\phadmin-cli.cmd logs yihe --source php
.\phadmin-cli.cmd logs yihe --source app --output app.log

# MCP server（stdio）：供 Claude Code / Codex / Cursor 接入，见 mcp.md
.\phadmin-cli.cmd mcp
```

`error` 是 `diagnose` 的别名。

## JSON 内容

- 项目、服务器、部署 ID；
- HTTP 状态；
- 容器状态；
- 本地规则发现（1045 / Parse error / Redis DNS / 502 / 容器退出等）；
- 最近任务；
- 应用/php/nginx/nginx-error 日志（已截断、已脱敏）；
- 采集失败项。

规则只分析最近 120 分钟日志；完整日志在 `logs` 字段中。

## 推荐给 AI 的指令

在项目目录中对 Claude Code / Codex 说：

```text
线上项目 yihe 出现异常。请先执行：
.\phadmin-cli.cmd error yihe --format json

根据 JSON 中的 findings、httpStatus、containers、logs 定位原因。
需要更多信息时可以执行：
.\phadmin-cli.cmd logs yihe --source php
.\phadmin-cli.cmd containers yihe

不要自动执行修复命令，先给出证据、根因和分步修复方案。
```

如果 AI 在 PowerShell 中运行，注意使用 `.\`；如果已经将 CLI 加入 PATH，可直接用 `phadmin-cli`。

## 安全边界

- 输出前脱敏 `password/passwd/token/secret/authorization/cookie/Bearer`；
- 不输出 `.env` 内容、SSH 密码、私钥；
- CLI 没有任意 shell / 任意 SQL 命令；写操作只能通过计划 + GUI 审批（`apply`），或只写本地 SQLite / 本地备份文件；
- `db backup` 只读取线上数据库并写本地备份文件，不修改服务器或数据库；
- `apply` 必须带桌面端审批后的一次性 token；当前支持 `db.backup`、`db.migrate`、`db.restore`、`db.seed`、`sync`、`deploy`、`config`、`release.rollback`；
- `db.migrate` 会先自动备份数据库，再执行 `php artisan migration r`；
- 修复仍由用户在桌面端或终端确认后执行。

## 当前限制

- AI 必须能执行本地命令；网页版聊天窗口不适用，可先用 `export` 导出报告再粘贴；
- CLI 尚未由安装包自动加入 PATH；
- Windows 发布包需要把 `phadmin-cli.exe` 作为 sidecar 一并分发。
## 桌面端集成
- 日志页「故障诊断」卡片提供：
  - 复制 AI 指令；
  - 导出 JSON 报告；
  - 安装 CLI（复制到应用数据目录，提示词使用完整路径）。
- 安装 CLI 后，AI 指令会使用类似：
  ```text
  "C:\Users\<user>\AppData\Roaming\cn.gu19.phadmin.desktop\bin\phadmin-cli.exe" error yihe --format json
  ```
## 发布包 sidecar

- `tauri.conf.json` 的 `bundle.externalBin` 包含 `binaries/phadmin-cli`；
- 构建前脚本 `scripts/build-cli-sidecar.mjs` 会编译 release CLI 并复制为 `binaries/phadmin-cli-<target-triple>.exe`；
- 开发启动时使用 `--debug` 版本，保证 Tauri dev 能通过 sidecar 校验；
- `src-tauri/binaries/` 为生成目录，不提交 git。
## PATH 设置

- 设置页会检查用户 PATH 是否包含：
  `%APPDATA%\cn.gu19.phadmin.desktop\bin`
- 添加时直接修改 `HKCU\Environment\Path`，保留原有的 `REG_SZ/REG_EXPAND_SZ` 类型，不使用 setx，避免 1024 字符截断；
- 修改后广播 `WM_SETTINGCHANGE`，新开的终端可识别 `phadmin-cli`。
