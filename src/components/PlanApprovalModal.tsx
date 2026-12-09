import { useEffect, useState } from "react";
import {
  applyPlan,
  approvePlan,
  canUseTauri,
  listPendingPlans,
  loadWorkspace,
  rejectPlan,
  type PlanRecord,
} from "../api/workspace";
import { Icon } from "./Icon";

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

/// 把计划翻译成人类能看懂的具体动作；未知类型退回 payload。
function planSteps(plan: PlanRecord): string[] {
  if (plan.kind === "db.migrate") {
    let module = "";
    try {
      const payload = JSON.parse(plan.payloadJson) as { module?: unknown };
      if (typeof payload.module === "string") module = payload.module;
    } catch {
      // payload 不是 JSON 时按全量迁移展示
    }
    return [
      "1. 备份数据库到本地 backups/<deployment>/",
      `2. docker compose exec -T php php artisan migration r${
        module ? ` --m=${module}` : ""
      }`,
      "3. 任一 scope 失败则计划失败（备份保留）",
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
    try {
      const payload = JSON.parse(plan.payloadJson) as { restartPhp?: unknown };
      if (typeof payload.restartPhp === "boolean") restartPhp = payload.restartPhp;
    } catch {
      // 默认重启 php
    }
    return [
      "1. 确保项目 Docker 网络存在",
      "2. docker compose up -d",
      "3. 容器内 nginx -s reload",
      restartPhp ? "4. docker compose restart php" : "4. 不重启 php",
      "5. 健康检查（curl 127.0.0.1:<nginx_port>）",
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
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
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
    void listPendingPlans()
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
            <h2>AI 操作审批</h2>
            <p className="runs-subtitle">
              批准后生成一次性 token：可交给 AI 执行，也可直接在弹窗内执行。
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
          {loading && <div className="runs-empty">正在读取待审批计划…</div>}
          {!loading && error && <div className="runs-empty error">{error}</div>}
          {!loading && !error && plans.length === 0 && (
            <div className="runs-empty">
              暂无待审批计划。AI 可用 `phadmin-cli plan create` 创建。
            </div>
          )}
          {!loading &&
            !error &&
            plans.map((plan) => (
              <div className="plan-card" key={plan.id}>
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
                <div className="plan-actions">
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
                </div>
              </div>
            ))}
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
