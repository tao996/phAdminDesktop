import { useCallback, useEffect, useState, type MouseEvent as ReactMouseEvent } from "react";
import type { Project } from "../data/mock";
import {
  canUseTauri,
  deleteFtpEntry,
  downloadFtpEntry,
  getLocalRepoPath,
  listLocalFtpDir,
  listRemoteFtpDir,
  uploadFtpEntry,
  type FtpEntry,
  type FtpListing,
} from "../api/workspace";
import { Icon } from "./Icon";

interface FtpBrowserProps {
  project: Project;
  onClose: () => void;
}

interface PaneState {
  path: string;
  parent: string | null;
  entries: FtpEntry[];
  loading: boolean;
  error: string | null;
}

const EMPTY_PANE: PaneState = {
  path: "",
  parent: null,
  entries: [],
  loading: false,
  error: null,
};

function messageOf(reason: unknown): string {
  return reason instanceof Error ? reason.message : String(reason);
}

function formatSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}

function applyListing(listing: FtpListing): PaneState {
  return {
    path: listing.path,
    parent: listing.parent,
    entries: listing.entries,
    loading: false,
    error: null,
  };
}

function normalizePath(value: string): string {
  const trimmed = value.trim().replace(/\\/g, "/");
  if (!trimmed) return "";
  const stripped = trimmed.replace(/\/+$/, "");
  return stripped || "/";
}

/**
 * 本地仓库与部署目录是同一个项目的两份映射：
 * 左栏在本地仓库内的相对路径，对应右栏部署目录下的同一相对路径。
 */
function mapLocalToRemote(
  localPath: string,
  localRoot: string,
  remoteRoot: string,
): string | null {
  const root = normalizePath(localRoot);
  const current = normalizePath(localPath);
  const base = normalizePath(remoteRoot);
  if (!root || !current || !base) return null;

  const rootPrefix = root.endsWith("/") ? root : `${root}/`;
  const relative = (() => {
    if (current.toLowerCase() === root.toLowerCase()) return "";
    if (!current.toLowerCase().startsWith(rootPrefix.toLowerCase())) return null;
    return current.slice(rootPrefix.length);
  })();
  if (relative === null) return null;

  const remoteBase = base.replace(/\/+$/, "");
  return relative ? `${remoteBase}/${relative}` : base;
}

interface FilePaneProps {
  title: string;
  hint: string;
  pane: PaneState;
  selectedPath?: string | null;
  onNavigate: (path: string) => void;
  onRefresh: () => void;
  onSelect?: (entry: FtpEntry) => void;
  onContextMenu?: (entry: FtpEntry, event: ReactMouseEvent) => void;
}

function FilePane({
  title,
  hint,
  pane,
  selectedPath,
  onNavigate,
  onRefresh,
  onSelect,
  onContextMenu,
}: FilePaneProps) {
  const [draft, setDraft] = useState(pane.path);

  useEffect(() => {
    setDraft(pane.path);
  }, [pane.path]);

  return (
    <section className="ftp-pane">
      <div className="ftp-pane-head">
        <div className="ftp-pane-title">
          <strong>{title}</strong>
          <span>{hint}</span>
        </div>
        <div className="ftp-toolbar">
          <button
            type="button"
            className="icon-button subtle"
            title="上一级"
            aria-label="上一级"
            disabled={!pane.parent}
            onClick={() => pane.parent && onNavigate(pane.parent)}
          >
            ↑
          </button>
          <button
            type="button"
            className="icon-button subtle"
            title="刷新"
            aria-label="刷新"
            onClick={onRefresh}
          >
            <Icon name="refresh" size={13} />
          </button>
        </div>
      </div>

      <form
        className="ftp-path"
        onSubmit={(event) => {
          event.preventDefault();
          const next = draft.trim();
          if (next) onNavigate(next);
        }}
      >
        <Icon name="folder" size={12} />
        <input
          value={draft}
          onChange={(event) => setDraft(event.target.value)}
          spellCheck={false}
          aria-label={`${title}路径`}
          placeholder="输入绝对路径后回车"
        />
      </form>

      <div className="ftp-list">
        {pane.loading && <div className="ftp-empty">读取中…</div>}
        {!pane.loading && pane.error && <div className="ftp-error">{pane.error}</div>}
        {!pane.loading && !pane.error && pane.entries.length === 0 && (
          <div className="ftp-empty">空目录</div>
        )}
        {!pane.loading &&
          pane.entries.map((entry) => (
            <button
              key={entry.path}
              type="button"
              className={`ftp-entry ${entry.isDir ? "dir" : "file"} ${
                selectedPath === entry.path ? "selected" : ""
              }`}
              onClick={() => {
                if (entry.isDir) {
                  onNavigate(entry.path);
                } else {
                  onSelect?.(entry);
                }
              }}
              onContextMenu={(event) => {
                if (!onContextMenu) return;
                event.preventDefault();
                event.stopPropagation();
                onContextMenu(entry, event);
              }}
            >
              <Icon name={entry.isDir ? "folder" : "file-text"} size={13} />
              <span className="ftp-entry-name">{entry.name}</span>
              {!entry.isDir && <span className="ftp-entry-size">{formatSize(entry.size)}</span>}
            </button>
          ))}
      </div>
    </section>
  );
}

export function FtpBrowser({ project, onClose }: FtpBrowserProps) {
  const [local, setLocal] = useState<PaneState>(EMPTY_PANE);
  const [remote, setRemote] = useState<PaneState>(EMPTY_PANE);
  const [selected, setSelected] = useState<FtpEntry | null>(null);
  const [busy, setBusy] = useState<"upload" | "download" | "delete" | null>(null);
  const [status, setStatus] = useState("");
  const [statusError, setStatusError] = useState(false);
  const [syncBrowsing, setSyncBrowsing] = useState(true);
  const [localRoot, setLocalRoot] = useState("");
  const [contextMenu, setContextMenu] = useState<{
    x: number;
    y: number;
    entry: FtpEntry;
    pane: "local" | "remote";
  } | null>(null);

  const loadLocal = useCallback(async (path: string) => {
    setLocal({ path, parent: null, entries: [], loading: true, error: null });
    try {
      setLocal(applyListing(await listLocalFtpDir(path)));
    } catch (reason) {
      setLocal({
        path,
        parent: null,
        entries: [],
        loading: false,
        error: messageOf(reason),
      });
    }
  }, []);

  const loadRemote = useCallback(
    async (path: string) => {
      setRemote({ path, parent: null, entries: [], loading: true, error: null });
      try {
        setRemote(applyListing(await listRemoteFtpDir(project.id, path)));
      } catch (reason) {
        setRemote({
          path,
          parent: null,
          entries: [],
          loading: false,
          error: messageOf(reason),
        });
      }
    },
    [project.id],
  );

  useEffect(() => {
    if (!canUseTauri()) {
      setLocal((current) => ({
        ...current,
        error: "FTP 面板仅在桌面应用中可用",
      }));
      setRemote((current) => ({
        ...current,
        error: "FTP 面板仅在桌面应用中可用",
      }));
      return;
    }

    let cancelled = false;
    void getLocalRepoPath()
      .then((path) => {
        if (cancelled) return;
        if (path && path.trim()) {
          setLocalRoot(path.trim());
          void loadLocal(path.trim());
        } else {
          setLocal((current) => ({
            ...current,
            error: "未配置本地仓库：请在设置中填写「本地仓库」，或在路径栏直接输入。",
          }));
        }
      })
      .catch((reason: unknown) => {
        if (!cancelled) {
          setLocal((current) => ({ ...current, error: messageOf(reason) }));
        }
      });

    void loadRemote(project.path);

    return () => {
      cancelled = true;
    };
  }, [loadLocal, loadRemote, project.path]);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      if (contextMenu) {
        setContextMenu(null);
        return;
      }
      onClose();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [contextMenu, onClose]);

  useEffect(() => {
    if (!contextMenu) return;
    const close = () => setContextMenu(null);
    window.addEventListener("mousedown", close);
    window.addEventListener("blur", close);
    return () => {
      window.removeEventListener("mousedown", close);
      window.removeEventListener("blur", close);
    };
  }, [contextMenu]);

  const navigateLocal = useCallback(
    (path: string) => {
      void loadLocal(path);
      if (syncBrowsing) {
        const mapped = mapLocalToRemote(path, localRoot, project.path);
        if (mapped) void loadRemote(mapped);
      }
    },
    [loadLocal, loadRemote, localRoot, project.path, syncBrowsing],
  );

  const toggleSyncBrowsing = (checked: boolean) => {
    setSyncBrowsing(checked);
    if (checked && local.path) {
      const mapped = mapLocalToRemote(local.path, localRoot, project.path);
      if (mapped) void loadRemote(mapped);
    }
  };

  const uploadEntry = async (entry: FtpEntry) => {
    if (busy || !remote.path) return;
    setSelected(entry);
    setContextMenu(null);
    setBusy("upload");
    setStatusError(false);
    setStatus(`正在上传 ${entry.name} → ${remote.path}`);
    try {
      const summary = await uploadFtpEntry(project.id, entry.path, remote.path);
      const skipped =
        summary.skipped > 0 ? `，跳过 ${summary.skipped} 个内容相同的文件` : "";
      setStatus(`已上传 ${summary.uploaded} 个文件${skipped} → ${summary.destination}`);
      await loadRemote(remote.path);
    } catch (reason) {
      setStatusError(true);
      setStatus(`上传失败：${messageOf(reason)}`);
    } finally {
      setBusy(null);
    }
  };

  const uploadSelected = () => {
    if (selected) void uploadEntry(selected);
  };

  const downloadEntry = async (entry: FtpEntry) => {
    if (busy || !local.path) return;
    setContextMenu(null);
    setBusy("download");
    setStatusError(false);
    setStatus(`正在下载 ${entry.name} …`);
    try {
      const destination = await downloadFtpEntry(
        project.id,
        entry.path,
        local.path,
        entry.isDir,
      );
      setStatus(`已下载：${destination}`);
      await loadLocal(local.path);
    } catch (reason) {
      setStatusError(true);
      setStatus(`下载失败：${messageOf(reason)}`);
    } finally {
      setBusy(null);
    }
  };

  const deleteEntry = async (entry: FtpEntry) => {
    if (busy) return;
    const label = entry.isDir ? "目录" : "文件";
    if (
      !window.confirm(
        `确定删除远程${label}？\n${entry.path}\n\n删除后不可恢复。`,
      )
    ) {
      return;
    }
    setContextMenu(null);
    setBusy("delete");
    setStatusError(false);
    setStatus(`正在删除 ${entry.path} …`);
    try {
      await deleteFtpEntry(project.id, entry.path, entry.isDir);
      setStatus(`已删除：${entry.path}`);
      if (selected?.path === entry.path) setSelected(null);
      await loadRemote(remote.path);
    } catch (reason) {
      setStatusError(true);
      setStatus(`删除失败：${messageOf(reason)}`);
    } finally {
      setBusy(null);
    }
  };

  return (
    <div className="modal-backdrop" role="presentation" onMouseDown={onClose}>
      <div
        className="modal ftp-modal"
        role="dialog"
        aria-modal="true"
        aria-label="FTP 文件上传"
        onMouseDown={(event) => event.stopPropagation()}
      >
        <div className="modal-header">
          <div>
            <span className="section-kicker">FTP</span>
            <h2>文件上传 · {project.name}</h2>
            <small className="ftp-subtitle">
              左侧本地文件，右侧线上目录；右键可上传、下载或删除。
            </small>
          </div>
          <div className="ftp-header-actions">
            <div className="ftp-sync">
              <span>同步浏览</span>
              <label className="switch" title="左栏进入子目录时，右栏同步到部署目录的对应位置">
                <input
                  type="checkbox"
                  checked={syncBrowsing}
                  onChange={(event) => toggleSyncBrowsing(event.target.checked)}
                />
                <span className="switch-track" />
              </label>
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
        </div>

        <div className="ftp-columns">
          <FilePane
            title="本地文件"
            hint="默认：设置 · 本地仓库"
            pane={local}
            selectedPath={selected?.path ?? null}
            onNavigate={navigateLocal}
            onRefresh={() => local.path && void loadLocal(local.path)}
            onSelect={(entry) => {
              setSelected(entry);
              setStatus("");
              setStatusError(false);
            }}
            onContextMenu={(entry, event) => {
              setSelected(entry);
              setStatus("");
              setStatusError(false);
              setContextMenu({
                x: Math.min(event.clientX, window.innerWidth - 150),
                y: Math.min(event.clientY, window.innerHeight - 70),
                entry,
                pane: "local",
              });
            }}
          />
          <FilePane
            title="线上文件"
            hint="默认：项目部署目录"
            pane={remote}
            onNavigate={(path) => void loadRemote(path)}
            onRefresh={() => remote.path && void loadRemote(remote.path)}
            onContextMenu={(entry, event) => {
              setContextMenu({
                x: Math.min(event.clientX, window.innerWidth - 150),
                y: Math.min(event.clientY, window.innerHeight - 90),
                entry,
                pane: "remote",
              });
            }}
          />
        </div>

        <div className="ftp-footer">
          <div className={`ftp-status ${statusError ? "error" : ""}`}>
            {status ||
              (selected
                ? `已选：${selected.path}`
                : "在左侧选择一个文件，然后上传到右侧当前目录。")}
          </div>
          <div className="heading-actions">
            <button type="button" className="button secondary" onClick={onClose}>
              关闭
            </button>
            <button
              type="button"
              className="button primary"
              disabled={!selected || selected.isDir || busy !== null || !remote.path}
              onClick={uploadSelected}
            >
              <Icon name="upload" size={13} />
              {busy === "upload" ? "上传中…" : "上传"}
            </button>
          </div>
        </div>

        {contextMenu && (
          <div
            className="ftp-context-menu"
            style={{ left: contextMenu.x, top: contextMenu.y }}
            onMouseDown={(event) => event.stopPropagation()}
          >
            {contextMenu.pane === "local" ? (
              <button
                type="button"
                disabled={busy !== null || !remote.path}
                onClick={() => void uploadEntry(contextMenu.entry)}
              >
                <Icon name="upload" size={12} />
                上传
              </button>
            ) : (
              <>
                <button
                  type="button"
                  disabled={busy !== null || !local.path}
                  onClick={() => void downloadEntry(contextMenu.entry)}
                >
                  <Icon name="download" size={12} />
                  下载
                </button>
                <button
                  type="button"
                  className="danger"
                  disabled={busy !== null}
                  onClick={() => void deleteEntry(contextMenu.entry)}
                >
                  <Icon name="trash" size={12} />
                  删除
                </button>
              </>
            )}
          </div>
        )}
      </div>
    </div>
  );
}
