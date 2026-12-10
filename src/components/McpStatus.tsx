import { useEffect, useState } from "react";
import {
  addDiagnosticCliToPath,
  canUseTauri,
  diagnosticCliStatus,
  mcpSelfCheck,
  type DiagnosticCliStatus,
} from "../api/workspace";
import { Icon } from "./Icon";
import { McpHelpContent } from "./McpHelp";

/// 顶栏 MCP 状态：CLI 版本 / PATH / 安装 / 自检。
export function McpStatus() {
  const [status, setStatus] = useState<DiagnosticCliStatus | null>(null);
  const [open, setOpen] = useState(false);
  const [installing, setInstalling] = useState(false);
  const [running, setRunning] = useState(false);
  const [showHelp, setShowHelp] = useState(false);
  const [result, setResult] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const load = async () => {
    if (!canUseTauri()) return;
    try {
      setStatus(await diagnosticCliStatus());
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
    }
  };

  useEffect(() => {
    void load();
  }, []);

  useEffect(() => {
    if (!open) return;
    const close = () => setOpen(false);
    window.addEventListener("click", close);
    return () => window.removeEventListener("click", close);
  }, [open]);

  const install = async () => {
    if (installing) return;
    setInstalling(true);
    setError(null);
    setResult(null);
    try {
      setStatus(await addDiagnosticCliToPath());
      setResult("phadmin-cli 已安装并加入用户 PATH");
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
    } finally {
      setInstalling(false);
    }
  };

  const run = async () => {
    if (!status?.installed && !status?.command) {
      setError("请先安装 phadmin-cli");
      setResult(null);
      return;
    }
    setRunning(true);
    setError(null);
    setResult(null);
    try {
      setResult(await mcpSelfCheck());
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
    } finally {
      setRunning(false);
    }
  };

  const ready = status?.installed ?? false;
  return (
    <div className="mcp-status-wrap" onClick={(event) => event.stopPropagation()}>
      <button
        type="button"
        className="button secondary small mcp-status-button"
        aria-haspopup="dialog"
        aria-expanded={open}
        title={ready ? "MCP 可用，点击查看状态" : "MCP 未安装"}
        onClick={() => setOpen((value) => !value)}
      >
        <span className={`status-dot ${ready ? "online" : "offline"}`} />
        MCP
      </button>
      {open && (
        <div className="mcp-status-popover" role="dialog">
          <div className="mcp-status-line">
            <span className={`status-dot ${ready ? "online" : "offline"}`} />
            <span>
              {status
                ? ready
                  ? "phadmin-cli 已安装"
                  : "phadmin-cli 未安装"
                : "正在检测…"}
            </span>
          </div>
          {status && (
            <div className="mcp-status-meta">
              <span className={status.versionMatches ? "" : "mcp-version-mismatch"}>
                版本：{status.cliVersion || "未知"}
                {status.versionMatches
                  ? "（与应用一致）"
                  : `（应用 ${status.appVersion}）`}
              </span>
              <span>PATH：{status.onPath ? "已加入" : "未加入"}</span>
              <code className="mcp-status-command">{status.command}</code>
            </div>
          )}
          <div className="mcp-status-actions">
            {(!status?.installed || !status?.onPath) && (
              <button
                type="button"
                className="button small primary"
                disabled={installing}
                onClick={() => void install()}
              >
                <Icon name="plus" size={12} />
                {installing
                  ? "安装中…"
                  : status?.installed
                    ? "加入 PATH"
                    : "安装 CLI"}
              </button>
            )}
            <button
              type="button"
              className="button small secondary"
              aria-expanded={showHelp}
              onClick={() => setShowHelp((value) => !value)}
            >
              <Icon name="help" size={12} />
              帮助
            </button>
            <button
              type="button"
              className={`button small ${ready ? "primary" : "secondary"}`}
              disabled={running}
              onClick={() => void run()}
            >
              <Icon name="play" size={12} />
              {running ? "运行中…" : "运行自检"}
            </button>
          </div>
          {showHelp && <McpHelpContent />}
          {result && <div className="mcp-status-result ok">{result}</div>}
          {error && <div className="mcp-status-result error">{error}</div>}
        </div>
      )}
    </div>
  );
}
