import { useEffect, useState } from "react";
import { canUseTauri, diagnosticCliInfo, mcpClientSetup } from "../api/workspace";
import { copyText } from "../lib/clipboard";
import { Icon } from "./Icon";
import mcpDoc from "../../docs/mcp.md?raw";

/// MCP 面板里的帮助内容：各客户端接入命令（可运行/复制）、示例提问与完整文档。
export function McpHelpContent() {
  const [cliPath, setCliPath] = useState("phadmin-cli");
  const [copied, setCopied] = useState("");
  const [runningKey, setRunningKey] = useState<string | null>(null);
  const [runResult, setRunResult] = useState<{
    key: string;
    message: string;
    ok: boolean;
  } | null>(null);
  const [showDoc, setShowDoc] = useState(false);

  useEffect(() => {
    if (!canUseTauri()) return;
    let cancelled = false;
    void diagnosticCliInfo()
      .then((info) => {
        if (cancelled || !info.available) return;
        const path = info.command.replace(/^"|"$/g, "");
        if (path) setCliPath(path);
      })
      .catch(() => {
        // 用 PATH 里的 phadmin-cli 作为占位
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const snippets = [
    {
      key: "opencode-v2",
      label: "OpenCode V2（支持 --global）",
      text: `opencode mcp add phadmin --global -- "${cliPath}" mcp`,
    },
    {
      key: "opencode-v1",
      label: "OpenCode V1（1.19.x，直接写配置）",
      text: JSON.stringify(
        {
          mcp: {
            servers: {
              phadmin: { type: "local", command: [cliPath, "mcp"] },
            },
          },
        },
        null,
        2,
      ),
    },
    {
      key: "claude",
      label: "Claude Code",
      text: `claude mcp add phadmin -s user -- "${cliPath}" mcp`,
    },
    {
      key: "cursor",
      label: "Cursor（~/.cursor/mcp.json）",
      text: JSON.stringify(
        { mcpServers: { phadmin: { command: cliPath, args: ["mcp"] } } },
        null,
        2,
      ),
    },
    {
      key: "codex",
      label: "Codex（~/.codex/config.toml）",
      text: `[mcp_servers.phadmin]\ncommand = '${cliPath}'\nargs = ['mcp']`,
    },
    {
      key: "deepseek",
      label: "DeepSeek Harness（profile patch）",
      text: `- insert:\n    - id: mcp-phadmin\n      name: '@deepseek-ai/dsh-mcp-client'\n      config:\n        serverName: phadmin\n        transport: stdio\n        command: '${cliPath}'\n        args: ['mcp']`,
    },
  ];

  const prompts = [
    "列出我的项目，并检查 vbox3 的迁移状态",
    "为 vbox3 创建一个 deploy 计划，先不要执行",
    "对比本地生成配置和线上文件，告诉我差异",
    "执行已批准的计划 plan-xxx，token 是 <token>",
  ];

  const copy = async (label: string, text: string) => {
    const ok = await copyText(text);
    setCopied(ok ? `${label} 已复制` : "复制失败");
    window.setTimeout(() => setCopied(""), 2500);
  };

  const runSnippet = async (snippet: (typeof snippets)[number]) => {
    setRunningKey(snippet.key);
    setRunResult(null);
    try {
      const result = await mcpClientSetup(snippet.key);
      setRunResult({ key: snippet.key, message: result.message, ok: true });
    } catch (reason) {
      setRunResult({
        key: snippet.key,
        message: reason instanceof Error ? reason.message : String(reason),
        ok: false,
      });
    } finally {
      setRunningKey(null);
    }
  };

  return (
    <div className="mcp-help-content">
      <div className="mcp-help-heading">
        <strong>在其他 AI 工具中使用</strong>
        <span className="muted-caption">
          先安装 phadmin-cli（上方「安装 CLI」）
        </span>
      </div>
      {snippets.map((snippet) => (
        <div className="mcp-help-item" key={snippet.key}>
          <div className="mcp-help-label">
            <span>{snippet.label}</span>
            <div className="mcp-help-buttons">
              <button
                type="button"
                className="mini-button"
                disabled={runningKey !== null}
                onClick={() => void runSnippet(snippet)}
              >
                <Icon name="play" size={11} />
                {runningKey === snippet.key ? "运行中…" : "运行"}
              </button>
              <button
                type="button"
                className="mini-button"
                onClick={() => void copy(snippet.label, snippet.text)}
              >
                <Icon name="copy" size={11} />
                复制
              </button>
            </div>
          </div>
          <pre className="mcp-help-code">{snippet.text}</pre>
          {runResult?.key === snippet.key && (
            <div
              className={`mcp-status-result ${runResult.ok ? "ok" : "error"}`}
            >
              {runResult.message}
            </div>
          )}
        </div>
      ))}
      <div className="mcp-help-heading">
        <strong>示例提问</strong>
      </div>
      <ul className="mcp-help-prompts">
        {prompts.map((prompt) => (
          <li key={prompt}>{prompt}</li>
        ))}
      </ul>
      <button
        type="button"
        className="text-button"
        onClick={() => setShowDoc((shown) => !shown)}
      >
        <Icon name="file-text" size={12} />
        {showDoc ? "收起完整文档" : "查看完整文档 docs/mcp.md"}
      </button>
      {showDoc && <pre className="mcp-doc">{mcpDoc}</pre>}
      {copied && <div className="mcp-status-result ok">{copied}</div>}
    </div>
  );
}
