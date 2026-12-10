import { useEffect, useState } from "react";
import { save } from "@tauri-apps/plugin-dialog";
import {
  applyPlan,
  approvePlan,
  canUseTauri,
  createRollbackPlan,
  listAuditEvents,
  listDeployPolicies,
  listPlans,
  loadWorkspace,
  rejectPlan,
  saveDeployPolicy,
  writeExportFile,
  type AuditRecord,
  type DeployPolicy,
  type DeploymentPolicyView,
  type PlanRecord,
} from "../api/workspace";
import { Icon } from "./Icon";

type PlanTab = "pending" | "active" | "history" | "audit" | "policy";
const PLAN_TABS = ["pending", "active", "history"] as const;
type PlanStatusTab = (typeof PLAN_TABS)[number];

interface PlanApprovalModalProps {
  onClose: () => void;
  onNotify: (message: string) => void;
}

function messageOf(reason: unknown): string {
  return reason instanceof Error ? reason.message : String(reason);
}

/// 24 字节随机 token；批准后交给 AI 执行 `phadmin-cli apply`。
function makeToken(): string {
  const bytes = new Uint8Array(24);
  crypto.getRandomValues(bytes);
  return Array.from(bytes, (value) => value.toString(16).padStart(2, "0")).join(
    "",
  );
}

function prettyPayload(raw: string): string {
  try {
    return JSON.stringify(JSON.parse(raw), null, 2);
  } catch {
    return raw;
  }
}

function expiryText(epoch: number): string {
  if (!epoch) return "不过期";
  return new Date(epoch * 1000).toLocaleString("zh-CN", { hour12: false });
}

const PLAN_STATUS: Record<string, string> = {
  pending: "待审批",
  approved: "已批准",
  running: "执行中",
  succeeded: "成功",
  failed: "失败",
  rejected: "已拒绝",
  expired: "已过期",
};

/// 把计划翻译成人类能看懂的具体动作；未知类型退回 payload。
function planSteps(plan: PlanRecord): string[] {
  if (plan.kind === "db.migrate") {
    let modules: string[] = [];
    let versions: string[] = [];
    let high = 0;
    let medium = 0;
    try {
      const payload = JSON.parse(plan.payloadJson) as {
        module?: unknown;
        modules?: unknown;
        versions?: unknown;
        riskSummary?: { high?: unknown; medium?: unknown };
      };
      if (typeof payload.module === "string") modules = [payload.module];
      if (Array.isArray(payload.modules)) {
        modules = payload.modules.filter(
          (item): item is string => typeof item === "string",
        );
      }
      if (Array.isArray(payload.versions)) {
        versions = payload.versions.filter(
          (item): item is string => typeof item === "string",
        );
      }
      if (typeof payload.riskSummary?.high === "number") {
        high = payload.riskSummary.high;
      }
      if (typeof payload.riskSummary?.medium === "number") {
        medium = payload.riskSummary.medium;
      }
    } catch {
      // payload 不是 JSON 时按全量迁移展示
    }
    return [
      "1. 备份数据库到本地 backups/<deployment>/",
      modules.length > 0
        ? `2. 逐模块迁移：${modules.map((item) => `--m=${item}`).join(", ")}`
        : "2. docker compose exec -T php php artisan migration r",
      versions.length > 0
        ? `3. 待执行版本：${versions.join(", ")}`
        : "3. 待执行版本：未指定",
      `4. 风险提示：high ${high} / medium ${medium}`,
      "5. 任一 scope 失败则计划失败（备份保留）",
    ];
  }
  if (plan.kind === "db.restore") {
    let backup = "";
    try {
      const payload = JSON.parse(plan.payloadJson) as { backup?: unknown };
      if (typeof payload.backup === "string") backup = payload.backup;
    } catch {
      // payload 不是 JSON 时显示占位符
    }
    return [
      `1. 读取本地备份 ${backup || "<backup>"}（.sql / .sql.gz）`,
      "2. 恢复前先对当前线上数据库做快照备份",
      "3. 通过 mysql 容器执行 SQL 恢复",
      "4. 失败时保留快照，可再次恢复",
    ];
  }
  if (plan.kind === "db.push") {
    let file = "";
    let tables: string[] = [];
    let statements = 0;
    try {
      const payload = JSON.parse(plan.payloadJson) as {
        file?: unknown;
        tables?: unknown;
        statements?: unknown;
      };
      if (typeof payload.file === "string") file = payload.file;
      if (Array.isArray(payload.tables)) {
        tables = payload.tables.filter(
          (item): item is string => typeof item === "string",
        );
      }
      if (typeof payload.statements === "number") statements = payload.statements;
    } catch {
      // payload 不是 JSON 时显示占位符
    }
    return [
      `1. 读取本地 SQL：${file || "<file>"}，重新计算 sha256 与计划比对`,
      `2. 表白名单：${tables.join(", ") || "<tables>"}（只允许 INSERT / REPLACE）`,
      `3. 在一个事务里执行 ${statements || "?"} 条语句，失败自动回滚`,
    ];
  }
  if (plan.kind === "db.seed") {
    return [
      "1. 上传本机 db/<deployment>/*.sql 到服务器 src/db/",
      "2. docker compose exec -T php php artisan db:seed --dir=/var/www/db",
    ];
  }
  if (plan.kind === "db.backup") {
    return ["mysqldump → gzip → 本地 backups/<deployment>/<时间戳>.sql.gz"];
  }
  if (plan.kind === "sync") {
    let items: string[] = [];
    try {
      const payload = JSON.parse(plan.payloadJson) as { items?: unknown };
      if (Array.isArray(payload.items)) {
        items = payload.items.filter((item): item is string => typeof item === "string");
      }
    } catch {
      // payload 不是 JSON 时按全部同步项展示
    }
    return [
      items.length > 0
        ? `1. 按顺序同步指定项：${items.join(", ")}`
        : "1. 按 sort 顺序同步全部同步项",
      "2. git pull / git bundle / scp，任一项失败即中止",
      "3. 每项写入 runs 记录",
    ];
  }
  if (plan.kind === "deploy") {
    let restartPhp = true;
    let config = true;
    let preflight = true;
    let postflight = true;
    try {
      const payload = JSON.parse(plan.payloadJson) as {
        restartPhp?: unknown;
        config?: unknown;
        preflight?: unknown;
        postflight?: unknown;
      };
      if (typeof payload.restartPhp === "boolean") restartPhp = payload.restartPhp;
      if (typeof payload.config === "boolean") config = payload.config;
      if (typeof payload.preflight === "boolean") preflight = payload.preflight;
      if (typeof payload.postflight === "boolean") postflight = payload.postflight;
    } catch {
      // 默认全部执行
    }
    return [
      preflight
        ? "1. 预检：必需密钥、域名、部署目录可写、磁盘空间"
        : "1. 跳过预检",
      "2. 准备运行目录（日志 / storage / 容器配置示例）",
      config
        ? "3. 生成并上传配置（逐文件回读校验，失败自动回滚）"
        : "3. 跳过配置生成与上传",
      "4. 确保项目 Docker 网络存在 → docker compose up -d",
      `5. 容器内 nginx -s reload${restartPhp ? " → docker compose restart php" : ""}`,
      "6. 健康检查（curl 127.0.0.1:<nginx_port>）",
      postflight
        ? "7. 后检：compose 声明的服务必须全部运行"
        : "7. 跳过后检",
      "8. 写入发布记录；失败按部署策略回滚本次配置",
    ];
  }
  if (plan.kind === "config") {
    let backup = true;
    try {
      const payload = JSON.parse(plan.payloadJson) as { backup?: unknown };
      if (typeof payload.backup === "boolean") backup = payload.backup;
    } catch {
      // payload 不是 JSON 时按默认备份展示
    }
    return [
      "1. 本地渲染 .env / nginx.conf / docker-compose.yaml / config.php / 容器配置 / 自定义模板",
      "2. 应用文件预览中保存的覆盖内容",
      backup
        ? "3. 上传前把线上原文件备份为 .bak-<时间戳>"
        : "3. 不备份线上原文件（直接覆盖）",
      "4. 逐个上传并回读校验",
      "5. 任一步失败：恢复本次已覆盖的文件并中止",
    ];
  }
  if (plan.kind === "release.promote") {
    let releaseId = "";
    let source = "";
    let commit = "";
    try {
      const payload = JSON.parse(plan.payloadJson) as {
        releaseId?: unknown;
        sourceDeploymentId?: unknown;
        commit?: unknown;
      };
      if (typeof payload.releaseId === "string") releaseId = payload.releaseId;
      if (typeof payload.sourceDeploymentId === "string") {
        source = payload.sourceDeploymentId;
      }
      if (typeof payload.commit === "string") commit = payload.commit;
    } catch {
      // 显示占位符
    }
    return [
      `1. 校验发布 ${releaseId || "<releaseId>"} 属于来源部署 ${source || "<source>"}`,
      "2. 确认来源与目标部署属于同一项目",
      `3. 目标主仓库 git reset --hard ${commit ? commit.slice(0, 7) : "<commit>"}`,
      "4. 重新部署目标环境（容器、nginx、php、健康检查）",
      "5. 在目标部署记录一条 promoted 发布",
    ];
  }
  if (plan.kind === "release.rollback") {
    let releaseId = "";
    try {
      const payload = JSON.parse(plan.payloadJson) as { releaseId?: unknown };
      if (typeof payload.releaseId === "string") releaseId = payload.releaseId;
    } catch {
      // 显示占位符
    }
    return [
      `1. git reset --hard <commit>（发布 ${releaseId || "<releaseId>"}）`,
      "2. 重新执行部署（容器、nginx、php、健康检查）",
      "3. 记录一条 rolled_back 发布",
    ];
  }
  return [`payload: ${plan.payloadJson}`];
}

export function PlanApprovalModal({
  onClose,
  onNotify,
}: PlanApprovalModalProps) {
  const [plans, setPlans] = useState<PlanRecord[]>([]);
  const [tab, setTab] = useState<PlanTab>("pending");
  const [auditEvents, setAuditEvents] = useState<AuditRecord[]>([]);
  const [auditLoading, setAuditLoading] = useState(false);
  const [auditError, setAuditError] = useState<string | null>(null);
  const [policies, setPolicies] = useState<DeploymentPolicyView[]>([]);
  const [policyLoading, setPolicyLoading] = useState(false);
  const [policyError, setPolicyError] = useState<string | null>(null);
  const [savingPolicy, setSavingPolicy] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [creatingRollback, setCreatingRollback] = useState<string | null>(null);
  const [applying, setApplying] = useState<string | null>(null);
  const [tokens, setTokens] = useState<
    Record<string, { token: string; risk: string; kind: string }>
  >({});
  const [results, setResults] = useState<
    Record<string, { ok: boolean; text: string }>
  >({});
  const [deploymentNames, setDeploymentNames] = useState<Record<string, string>>(
    {},
  );
  const [reloadKey, setReloadKey] = useState(0);

  useEffect(() => {
    if (!canUseTauri()) {
      setError("计划审批只在 Tauri 窗口中可用。");
      return;
    }
    let cancelled = false;
    setLoading(true);
    setError(null);
    void listPlans()
      .then((data) => {
        if (!cancelled) setPlans(data);
      })
      .catch((reason: unknown) => {
        if (!cancelled) setError(messageOf(reason));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [reloadKey]);

  useEffect(() => {
    if (tab !== "audit" || !canUseTauri()) return;
    let cancelled = false;
    setAuditLoading(true);
    setAuditError(null);
    void listAuditEvents(undefined, undefined, 100)
      .then((data) => {
        if (!cancelled) setAuditEvents(data);
      })
      .catch((reason: unknown) => {
        if (!cancelled) setAuditError(messageOf(reason));
      })
      .finally(() => {
        if (!cancelled) setAuditLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [tab, reloadKey]);

  useEffect(() => {
    if (tab !== "policy" || !canUseTauri()) return;
    let cancelled = false;
    setPolicyLoading(true);
    setPolicyError(null);
    void listDeployPolicies()
      .then((data) => {
        if (!cancelled) setPolicies(data);
      })
      .catch((reason: unknown) => {
        if (!cancelled) setPolicyError(messageOf(reason));
      })
      .finally(() => {
        if (!cancelled) setPolicyLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [tab, reloadKey]);

  useEffect(() => {
    if (!canUseTauri()) return;
    let cancelled = false;
    void loadWorkspace()
      .then((data) => {
        if (cancelled) return;
        const names: Record<string, string> = {};
        for (const deployment of data.deployments) {
          const project = data.projects.find(
            (item) => item.id === deployment.projectId,
          );
          names[deployment.id] = project?.name ?? deployment.projectId;
        }
        setDeploymentNames(names);
      })
      .catch(() => {
        // 名称只是展示辅助，失败时退回 deployment id
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const copy = async (text: string) => {
    try {
      await navigator.clipboard.writeText(text);
      onNotify("token 已复制");
    } catch {
      onNotify("复制失败，请手动选择 token");
    }
  };

  const handleApprove = async (plan: PlanRecord) => {
    setBusyId(plan.id);
    try {
      const token = makeToken();
      await approvePlan(plan.id, token);
      setTokens((current) => ({
        ...current,
        [plan.id]: { token, risk: plan.risk, kind: plan.kind },
      }));
      onNotify("已批准；可交给 AI 执行，或直接在弹窗内执行");
      setReloadKey((value) => value + 1);
    } catch (reason) {
      onNotify(messageOf(reason));
    } finally {
      setBusyId(null);
    }
  };

  const handleReject = async (plan: PlanRecord) => {
    setBusyId(plan.id);
    try {
      await rejectPlan(plan.id);
      onNotify("已拒绝该计划");
      setReloadKey((value) => value + 1);
    } catch (reason) {
      onNotify(messageOf(reason));
    } finally {
      setBusyId(null);
    }
  };

  const handleApply = async (planId: string, token: string, risk: string) => {
    if (
      risk !== "low" &&
      !window.confirm(`执行 ${planId}？该操作会修改线上数据。`)
    ) {
      return;
    }
    setApplying(planId);
    try {
      const result = await applyPlan(planId, token);
      setResults((current) => ({
        ...current,
        [planId]: { ok: true, text: result.result },
      }));
      onNotify("计划执行完成");
    } catch (reason) {
      setResults((current) => ({
        ...current,
        [planId]: { ok: false, text: messageOf(reason) },
      }));
      onNotify("计划执行失败");
    } finally {
      setApplying(null);
    }
  };

  const byTab: Record<PlanStatusTab, PlanRecord[]> = {
    pending: plans.filter((plan) => plan.status === "pending"),
    active: plans.filter(
      (plan) => plan.status === "approved" || plan.status === "running",
    ),
    history: plans.filter(
      (plan) => !["pending", "approved", "running"].includes(plan.status),
    ),
  };
  const visiblePlans: PlanRecord[] =
    tab === "pending" || tab === "active" || tab === "history"
      ? byTab[tab]
      : [];

  const handleRollback = async (plan: PlanRecord) => {
    if (!window.confirm(`为 ${plan.deploymentId} 创建回滚计划？创建后仍需批准。`)) {
      return;
    }
    setCreatingRollback(plan.id);
    try {
      const created = await createRollbackPlan(plan.deploymentId);
      onNotify(`已创建回滚计划 ${created.id}，请在待审批中批准`);
      setTab("pending");
      setReloadKey((value) => value + 1);
    } catch (reason) {
      onNotify(messageOf(reason));
    } finally {
      setCreatingRollback(null);
    }
  };

  const updatePolicy = (deploymentId: string, patch: Partial<DeployPolicy>) => {
    setPolicies((current) =>
      current.map((row) =>
        row.deploymentId === deploymentId
          ? { ...row, policy: { ...row.policy, ...patch } }
          : row,
      ),
    );
  };

  const savePolicy = async (row: DeploymentPolicyView) => {
    setSavingPolicy(row.deploymentId);
    try {
      await saveDeployPolicy(row.deploymentId, row.policy);
      onNotify(`已保存 ${row.projectName} 的策略`);
    } catch (reason) {
      onNotify(messageOf(reason));
    } finally {
      setSavingPolicy(null);
    }
  };

  const exportAudit = async () => {
    if (!canUseTauri()) return;
    try {
      const path = await save({
        defaultPath: "phadmin-audit.json",
        filters: [{ name: "JSON", extensions: ["json"] }],
      });
      if (!path) return;
      await writeExportFile(path, JSON.stringify(auditEvents, null, 2));
      onNotify(`已导出：${path}`);
    } catch (reason) {
      onNotify(messageOf(reason));
    }
  };

  return (
    <div className="modal-backdrop" role="presentation" onMouseDown={onClose}>
      <div
        className="modal runs-modal plan-modal"
        role="dialog"
        aria-modal="true"
        onMouseDown={(event) => event.stopPropagation()}
      >
        <div className="modal-header">
          <div>
            <span className="section-kicker">AI Plans</span>
            <h2>AI 操作中心</h2>
            <p className="runs-subtitle">
              查看待审批、执行中与历史计划；批准后生成一次性 token，可交给 AI
              执行，也可直接在弹窗内执行。
            </p>
          </div>
          <button
            type="button"
            className="icon-button subtle"
            onClick={onClose}
            aria-label="关闭"
          >
            <Icon name="close" size={16} />
          </button>
        </div>

        <div className="runs-toolbar">
          <span className="muted-caption">
            计划不可变；执行时校验指纹与 token，重复使用会被拒绝。
          </span>
          <button
            type="button"
            className="mini-button"
            onClick={() => setReloadKey((value) => value + 1)}
            disabled={loading}
          >
            <Icon name="refresh" size={12} />
            刷新
          </button>
        </div>

        <div className="plan-tabs">
          {(
            [
              ["pending", `待审批 ${byTab.pending.length}`],
              ["active", `执行中 ${byTab.active.length}`],
              ["history", `历史 ${byTab.history.length}`],
              ["audit", "审计"],
              ["policy", "策略"],
            ] as [PlanTab, string][]
          ).map(([value, label]) => (
            <button
              key={value}
              type="button"
              className={`plan-tab${tab === value ? " active" : ""}`}
              onClick={() => setTab(value)}
            >
              {label}
            </button>
          ))}
        </div>

        {Object.keys(tokens).length > 0 && (
          <div className="plan-tokens">
            {Object.entries(tokens).map(([planId, entry]) => {
              const command = `phadmin-cli apply ${planId} --approval ${entry.token}`;
              const result = results[planId];
              return (
                <div className="plan-token" key={planId}>
                  <div className="plan-token-main">
                    <span className="muted-caption">
                      已批准 · {planId} · {entry.kind}
                    </span>
                    <code>{entry.token}</code>
                    <code className="plan-command">{command}</code>
                    {result && (
                      <pre className={`plan-result ${result.ok ? "ok" : "error"}`}>
                        {result.text}
                      </pre>
                    )}
                  </div>
                  <div className="plan-token-actions">
                    <button
                      type="button"
                      className="mini-button"
                      onClick={() => void copy(entry.token)}
                    >
                      <Icon name="copy" size={11} />
                      复制 token
                    </button>
                    <button
                      type="button"
                      className="mini-button"
                      onClick={() => void copy(command)}
                    >
                      <Icon name="copy" size={11} />
                      复制命令
                    </button>
                    <button
                      type="button"
                      className="mini-button"
                      disabled={applying === planId}
                      onClick={() =>
                        void handleApply(planId, entry.token, entry.risk)
                      }
                    >
                      <Icon name="play" size={11} />
                      {applying === planId ? "执行中…" : "在本机执行"}
                    </button>
                  </div>
                </div>
              );
            })}
          </div>
        )}

        <div className="runs-body">
          {tab === "policy" ? (
            <>
              {policyLoading && (
                <div className="runs-empty">正在读取部署策略…</div>
              )}
              {!policyLoading && policyError && (
                <div className="runs-empty error">{policyError}</div>
              )}
              {!policyLoading && !policyError && policies.length === 0 && (
                <div className="runs-empty">还没有部署。</div>
              )}
              {!policyLoading &&
                !policyError &&
                policies.some((row) => row.policy.autoApproveAi) && (
                  <div className="database-notice">
                    autoApproveAi 已开启：仅用于测试 / 虚拟机部署，AI
                    可在无需 GUI 点击的情况下取得一次性 token。
                  </div>
                )}
              {!policyLoading &&
                !policyError &&
                policies.map((row) => (
                  <div className="plan-card" key={row.deploymentId}>
                    <div className="plan-head">
                      <strong>{row.projectName}</strong>
                      <span className="run-id">{row.serverName}</span>
                    </div>
                    <div className="plan-meta">
                      <span>部署：{row.deploymentId}</span>
                    </div>
                    <label className="policy-row">
                      <input
                        type="checkbox"
                        checked={row.policy.rollbackConfigOnFailure}
                        onChange={(event) =>
                          updatePolicy(row.deploymentId, {
                            rollbackConfigOnFailure: event.target.checked,
                          })
                        }
                      />
                      <span>部署失败时回滚本次上传的配置</span>
                    </label>
                    <label className="policy-row">
                      <input
                        type="checkbox"
                        checked={row.policy.autoApproveAi}
                        onChange={(event) =>
                          updatePolicy(row.deploymentId, {
                            autoApproveAi: event.target.checked,
                          })
                        }
                      />
                      <span>
                        允许 AI 自动批准计划并获取一次性 token（仅测试 /
                        虚拟机）
                      </span>
                    </label>
                    <label className="policy-row">
                      <input
                        type="checkbox"
                        checked={row.policy.allowAiApply}
                        onChange={(event) =>
                          updatePolicy(row.deploymentId, {
                            allowAiApply: event.target.checked,
                          })
                        }
                      />
                      <span>允许执行该部署的计划（allowAiApply）</span>
                    </label>
                    <label className="policy-row">
                      <input
                        type="checkbox"
                        checked={row.policy.frozen}
                        onChange={(event) =>
                          updatePolicy(row.deploymentId, {
                            frozen: event.target.checked,
                          })
                        }
                      />
                      <span>变更冻结：拒绝所有 apply（frozen）</span>
                    </label>
                    <label className="policy-row">
                      <span>维护窗口</span>
                      <input
                        className="input mono"
                        placeholder="HH:MM-HH:MM（留空不限）"
                        value={row.policy.maintenanceWindow}
                        onChange={(event) =>
                          updatePolicy(row.deploymentId, {
                            maintenanceWindow: event.target.value,
                          })
                        }
                      />
                    </label>
                    <div className="plan-actions">
                      <button
                        type="button"
                        className="mini-button"
                        disabled={savingPolicy === row.deploymentId}
                        onClick={() => void savePolicy(row)}
                      >
                        <Icon name="check" size={11} />
                        {savingPolicy === row.deploymentId
                          ? "保存中…"
                          : "保存策略"}
                      </button>
                    </div>
                  </div>
                ))}
            </>
          ) : tab === "audit" ? (
            <>
              <div className="plan-actions">
                <button
                  type="button"
                  className="mini-button"
                  disabled={auditEvents.length === 0}
                  onClick={() => void exportAudit()}
                >
                  <Icon name="download" size={11} />
                  导出 JSON
                </button>
              </div>
              {auditLoading && <div className="runs-empty">正在读取审计事件…</div>}
              {!auditLoading && auditError && (
                <div className="runs-empty error">{auditError}</div>
              )}
              {!auditLoading && !auditError && auditEvents.length === 0 && (
                <div className="runs-empty">还没有审计事件。</div>
              )}
              {!auditLoading &&
                !auditError &&
                auditEvents.map((event) => (
                  <div className="plan-card" key={event.id}>
                    <div className="plan-head">
                      <strong>{event.action}</strong>
                      <span className="run-id">{event.id}</span>
                    </div>
                    <div className="plan-meta">
                      <span>执行者：{event.actor}</span>
                      <span>
                        项目：
                        {event.deploymentId
                          ? deploymentNames[event.deploymentId] ??
                            event.deploymentId
                          : "全局"}
                      </span>
                      <span>时间：{event.createdAt}</span>
                      {event.planId && <span>计划：{event.planId}</span>}
                      {event.runId && <span>任务：{event.runId}</span>}
                    </div>
                    {event.detailJson !== "{}" && (
                      <pre className="plan-payload">
                        {prettyPayload(event.detailJson)}
                      </pre>
                    )}
                  </div>
                ))}
            </>
          ) : (
            <>
          {loading && <div className="runs-empty">正在读取计划…</div>}
          {!loading && error && <div className="runs-empty error">{error}</div>}
          {!loading && !error && visiblePlans.length === 0 && (
            <div className="runs-empty">
              {tab === "pending"
                ? "暂无待审批计划。AI 可用 `phadmin-cli plan create` 创建。"
                : tab === "active"
                  ? "没有已批准或执行中的计划。"
                  : "还没有历史计划。"}
            </div>
          )}
          {!loading &&
            !error &&
            visiblePlans.map((plan) => (
              <div className={`plan-card status-${plan.status}`} key={plan.id}>
                <div className="plan-head">
                  <strong>{plan.kind}</strong>
                  <span className="run-id">{plan.id}</span>
                </div>
                <div className="plan-meta">
                  <span>项目：{deploymentNames[plan.deploymentId] ?? plan.deploymentId}</span>
                  <span>风险：{plan.risk}</span>
                  <span>创建：{plan.createdAt}</span>
                  <span>过期：{expiryText(plan.expiresAt)}</span>
                  <span>指纹：{plan.diffHash}</span>
                </div>
                <ul className="plan-steps">
                  {planSteps(plan).map((step) => (
                    <li key={step}>{step}</li>
                  ))}
                </ul>
                <pre className="plan-payload">{prettyPayload(plan.payloadJson)}</pre>
                {plan.result && (
                  <pre
                    className={`plan-result ${plan.status === "failed" ? "error" : "ok"}`}
                  >
                    {plan.result}
                  </pre>
                )}
                <div className="plan-actions">
                  {plan.status === "pending" ? (
                    <>
                      <button
                        type="button"
                        className="mini-button"
                        disabled={busyId === plan.id}
                        onClick={() => void handleApprove(plan)}
                      >
                        <Icon name="check" size={11} />
                        {busyId === plan.id ? "处理中…" : "批准并生成 token"}
                      </button>
                      <button
                        type="button"
                        className="mini-button danger"
                        disabled={busyId === plan.id}
                        onClick={() => void handleReject(plan)}
                      >
                        <Icon name="close" size={11} />
                        拒绝
                      </button>
                    </>
                  ) : (
                    <>
                      <span className={`release-status ${plan.status}`}>
                        {PLAN_STATUS[plan.status] ?? plan.status}
                      </span>
                      {plan.kind === "deploy" && plan.status === "succeeded" && (
                        <button
                          type="button"
                          className="mini-button"
                          disabled={creatingRollback === plan.id}
                          onClick={() => void handleRollback(plan)}
                        >
                          <Icon name="refresh" size={11} />
                          {creatingRollback === plan.id
                            ? "创建中…"
                            : "回滚到上一版本"}
                        </button>
                      )}
                    </>
                  )}
                </div>
              </div>
            ))}
            </>
          )}
        </div>

        <div className="modal-footer">
          <span className="muted-caption">
            执行示例：`phadmin-cli apply &lt;plan_id&gt; --approval &lt;token&gt;`
          </span>
          <button type="button" className="button primary" onClick={onClose}>
            关闭
          </button>
        </div>
      </div>
    </div>
  );
}
