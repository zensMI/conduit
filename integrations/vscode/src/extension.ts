import * as vscode from "vscode";
import { execFile, spawn } from "child_process";
import { promisify } from "util";

const execFileAsync = promisify(execFile);

interface CacheStats {
  mcp_tools_count: number;
  mcp_servers_count: number;
  skills_count: number;
  fts_rows_count: number;
}

interface ProjectLinkSummary {
  path: string;
  project?: string | null;
  skills?: string[];
  mcps?: string[];
}

interface ConduitStatusPayload {
  config_path: string;
  config_present: boolean;
  project_link?: ProjectLinkSummary | null;
  skills_found: number;
  mcp_servers: number;
  cache_db: string;
  cache_stats: CacheStats;
}

interface DaemonStatusPayload {
  running: boolean;
  socket_exists: boolean;
  socket_path: string;
}

interface SearchResult {
  id: string;
  kind: "skill" | "mcp_tool" | "mcp_server" | string;
  score: number;
  pinned: boolean;
  summary: string;
  server?: string;
}

function getBinaryPath(): string {
  const cfg = vscode.workspace.getConfiguration("conduit");
  return cfg.get<string>("binaryPath", "conduit") || "conduit";
}

function getWorkspaceCwd(): string | undefined {
  const folders = vscode.workspace.workspaceFolders;
  return folders && folders.length > 0 ? folders[0].uri.fsPath : undefined;
}

async function runConduitJson<T>(args: string[]): Promise<T> {
  const bin = getBinaryPath();
  const cwd = getWorkspaceCwd();
  const { stdout } = await execFileAsync(bin, args, {
    cwd,
    timeout: 15000,
    maxBuffer: 4 * 1024 * 1024,
  });
  return JSON.parse(stdout) as T;
}

async function runConduitText(args: string[]): Promise<string> {
  const bin = getBinaryPath();
  const cwd = getWorkspaceCwd();
  const { stdout, stderr } = await execFileAsync(bin, args, {
    cwd,
    timeout: 15000,
    maxBuffer: 4 * 1024 * 1024,
  });
  return (stdout || stderr).trim();
}

class ConduitTreeItem extends vscode.TreeItem {
  constructor(
    label: string,
    collapsibleState: vscode.TreeItemCollapsibleState,
    description?: string,
    tooltip?: string,
    iconId?: string,
    public readonly children: ConduitTreeItem[] = []
  ) {
    super(label, collapsibleState);
    this.description = description;
    this.tooltip = tooltip;
    if (iconId) {
      this.iconPath = new vscode.ThemeIcon(iconId);
    }
  }
}

class ConduitTreeProvider implements vscode.TreeDataProvider<ConduitTreeItem> {
  private readonly _onDidChangeTreeData = new vscode.EventEmitter<
    ConduitTreeItem | undefined | void
  >();
  readonly onDidChangeTreeData = this._onDidChangeTreeData.event;

  private statusData: ConduitStatusPayload | null = null;
  private daemonData: DaemonStatusPayload | null = null;
  private mcpServers: SearchResult[] = [];
  private lastError: string | null = null;

  async refresh(): Promise<void> {
    try {
      const [status, daemon, mcps] = await Promise.all([
        runConduitJson<ConduitStatusPayload>(["status", "--json"]),
        runConduitJson<DaemonStatusPayload>(["daemon", "status", "--json"]),
        runConduitJson<SearchResult[]>(["search", "", "--kind", "mcp", "--limit", "100", "--json"]),
      ]);
      this.statusData = status;
      this.daemonData = daemon;
      this.mcpServers = mcps.filter((item) => item.kind === "mcp_server");
      this.lastError = null;
    } catch (err) {
      this.lastError = err instanceof Error ? err.message : String(err);
    }
    this._onDidChangeTreeData.fire();
  }

  getLatestStatus(): {
    status: ConduitStatusPayload | null;
    daemon: DaemonStatusPayload | null;
    error: string | null;
  } {
    return {
      status: this.statusData,
      daemon: this.daemonData,
      error: this.lastError,
    };
  }

  getTreeItem(element: ConduitTreeItem): vscode.TreeItem {
    return element;
  }

  getChildren(element?: ConduitTreeItem): ConduitTreeItem[] {
    if (element) {
      return element.children;
    }

    if (this.lastError) {
      return [
        new ConduitTreeItem(
          "Conduit unavailable",
          vscode.TreeItemCollapsibleState.None,
          "check binaryPath",
          this.lastError,
          "error"
        ),
      ];
    }

    const items: ConduitTreeItem[] = [];

    if (this.daemonData) {
      const running = this.daemonData.running;
      items.push(
        new ConduitTreeItem(
          "Daemon",
          vscode.TreeItemCollapsibleState.None,
          running ? "running" : "stopped",
          this.daemonData.socket_path,
          running ? "vm-running" : "vm-outline"
        )
      );
    }

    if (this.statusData) {
      const pl = this.statusData.project_link;
      if (pl) {
        const plChildren: ConduitTreeItem[] = [];
        for (const skill of pl.skills ?? []) {
          plChildren.push(
            new ConduitTreeItem(
              skill,
              vscode.TreeItemCollapsibleState.None,
              "pinned skill",
              undefined,
              "book"
            )
          );
        }
        for (const mcp of pl.mcps ?? []) {
          plChildren.push(
            new ConduitTreeItem(
              mcp,
              vscode.TreeItemCollapsibleState.None,
              "project MCP",
              undefined,
              "server"
            )
          );
        }
        items.push(
          new ConduitTreeItem(
            `Project: ${pl.project || "unnamed"}`,
            plChildren.length > 0
              ? vscode.TreeItemCollapsibleState.Expanded
              : vscode.TreeItemCollapsibleState.None,
            pl.path,
            pl.path,
            "folder-active",
            plChildren
          )
        );
      }

      const cs = this.statusData.cache_stats;
      const catalogChildren = [
        new ConduitTreeItem(
          "Skills Indexed",
          vscode.TreeItemCollapsibleState.None,
          `${this.statusData.skills_found} discovered / ${cs.skills_count} cached`,
          undefined,
          "book"
        ),
        new ConduitTreeItem(
          "Cached Tools",
          vscode.TreeItemCollapsibleState.None,
          `${cs.mcp_tools_count} tools across ${cs.mcp_servers_count} server(s)`,
          undefined,
          "tools"
        ),
      ];
      items.push(
        new ConduitTreeItem(
          "Catalog",
          vscode.TreeItemCollapsibleState.Expanded,
          `${this.statusData.skills_found} skills, ${this.statusData.mcp_servers} MCPs`,
          this.statusData.cache_db,
          "database",
          catalogChildren
        )
      );
    }

    const serverNodes = this.mcpServers.map(
      (srv) =>
        new ConduitTreeItem(
          srv.id,
          vscode.TreeItemCollapsibleState.None,
          srv.pinned ? "pinned" : "lazy",
          srv.summary,
          srv.pinned ? "star-full" : "plug"
        )
    );

    items.push(
      new ConduitTreeItem(
        "Configured MCP Servers",
        serverNodes.length > 0
          ? vscode.TreeItemCollapsibleState.Expanded
          : vscode.TreeItemCollapsibleState.None,
        `${serverNodes.length}`,
        "MCP servers registered in ~/.config/conduit/config.toml",
        "server-environment",
        serverNodes
      )
    );

    return items;
  }
}

export function activate(context: vscode.ExtensionContext): void {
  const output = vscode.window.createOutputChannel("Conduit");
  const treeProvider = new ConduitTreeProvider();
  const statusBar = vscode.window.createStatusBarItem(
    vscode.StatusBarAlignment.Right,
    100
  );
  statusBar.command = "conduit.status";
  statusBar.text = "$(plug) Conduit";
  statusBar.tooltip = "Click to inspect Conduit MCP Hub status";
  statusBar.show();

  const treeView = vscode.window.createTreeView("conduit.mcpServers", {
    treeDataProvider: treeProvider,
    showCollapseAll: true,
  });

  const updateAll = async (): Promise<void> => {
    await treeProvider.refresh();
    const { status, daemon, error } = treeProvider.getLatestStatus();
    if (error || !status) {
      statusBar.text = "$(warning) Conduit";
      statusBar.tooltip = error
        ? `Conduit unavailable: ${error}`
        : "Conduit status unavailable";
      return;
    }

    const daemonBadge = daemon?.running ? "$(circle-filled)" : "$(circle-outline)";
    statusBar.text = `$(plug) Conduit: ${status.mcp_servers} MCP / ${status.skills_found} Skills ${daemonBadge}`;
    statusBar.tooltip = [
      `Config: ${status.config_path} (${status.config_present ? "present" : "defaults"})`,
      `Daemon: ${daemon?.running ? "running" : "stopped"}`,
      `Project: ${status.project_link?.project ?? "none"}`,
      `Cached Tools: ${status.cache_stats.mcp_tools_count}`,
    ].join("\n");
  };

  context.subscriptions.push(
    output,
    statusBar,
    treeView,
    vscode.commands.registerCommand("conduit.refresh", async () => {
      await updateAll();
    }),
    vscode.commands.registerCommand("conduit.status", async () => {
      await updateAll();
      const { status, daemon, error } = treeProvider.getLatestStatus();
      if (error || !status) {
        vscode.window.showErrorMessage(
          `Conduit status failed: ${error ?? "unknown error"}`
        );
        return;
      }

      output.clear();
      output.appendLine("=== Conduit MCP Hub Status ===");
      output.appendLine(
        `Config:      ${status.config_path} (${status.config_present ? "present" : "default"})`
      );
      output.appendLine(
        `Daemon:      ${daemon?.running ? "running" : "stopped"} (${daemon?.socket_path ?? "n/a"})`
      );
      output.appendLine(
        `Project:     ${status.project_link ? `${status.project_link.project ?? "unnamed"} (${status.project_link.path})` : "none"}`
      );
      output.appendLine(`Skills:      ${status.skills_found} discovered`);
      output.appendLine(`MCP Servers: ${status.mcp_servers} configured`);
      output.appendLine(
        `Cache DB:    ${status.cache_db} (${status.cache_stats.mcp_tools_count} tools, ${status.cache_stats.skills_count} skills)`
      );
      output.show(true);
    }),
    vscode.commands.registerCommand("conduit.search", async () => {
      const query = await vscode.window.showInputBox({
        prompt: "Search Conduit skills, MCP servers, and cached tools",
        placeHolder: "e.g. postgres, github, rust-testing...",
      });
      if (query === undefined) {
        return;
      }

      const limit = vscode.workspace
        .getConfiguration("conduit")
        .get<number>("searchLimit", 20);

      try {
        const results = await runConduitJson<SearchResult[]>([
          "search",
          query,
          "--limit",
          String(limit),
          "--json",
        ]);

        if (results.length === 0) {
          vscode.window.showInformationMessage(
            `Conduit: no results for "${query}".`
          );
          return;
        }

        const pick = await vscode.window.showQuickPick(
          results.map((r) => ({
            label: `${r.pinned ? "$(star-full) " : ""}${r.id}`,
            description: `[${r.kind}] score ${r.score.toFixed(1)}${r.server ? ` • ${r.server}` : ""}`,
            detail: r.summary,
            result: r,
          })),
          {
            placeHolder: `Conduit HybridSearch results (${results.length})`,
            matchOnDescription: true,
            matchOnDetail: true,
          }
        );

        if (pick) {
          await vscode.env.clipboard.writeText(pick.result.id);
          vscode.window.showInformationMessage(
            `Copied "${pick.result.id}" (${pick.result.kind}) to clipboard.`
          );
        }
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        vscode.window.showErrorMessage(`Conduit search failed: ${msg}`);
      }
    }),
    vscode.commands.registerCommand("conduit.startDaemon", async () => {
      try {
        const bin = getBinaryPath();
        const child = spawn(bin, ["daemon", "start"], {
          cwd: getWorkspaceCwd(),
          detached: true,
          stdio: "ignore",
        });
        child.unref();
        setTimeout(() => {
          void updateAll();
        }, 600);
        vscode.window.showInformationMessage("Conduit background daemon started.");
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        vscode.window.showErrorMessage(`Failed to start Conduit daemon: ${msg}`);
      }
    }),
    vscode.commands.registerCommand("conduit.stopDaemon", async () => {
      try {
        const msg = await runConduitText(["daemon", "stop"]);
        await updateAll();
        vscode.window.showInformationMessage(msg || "Conduit daemon stopped.");
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        vscode.window.showErrorMessage(`Failed to stop Conduit daemon: ${msg}`);
      }
    })
  );

  void updateAll();

  const intervalSecs = vscode.workspace
    .getConfiguration("conduit")
    .get<number>("refreshIntervalSeconds", 30);
  if (intervalSecs > 0) {
    const timer = setInterval(() => {
      void updateAll();
    }, intervalSecs * 1000);
    context.subscriptions.push({ dispose: () => clearInterval(timer) });
  }
}

export function deactivate(): void {
  // Resources are disposed via context.subscriptions
}
