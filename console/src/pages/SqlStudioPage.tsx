import {
  ArrowDown,
  ArrowUp,
  BarChart2,
  Bookmark,
  ChevronDown,
  ChevronRight,
  Copy,
  Download,
  Files,
  FolderOpen,
  PanelLeft,
  Play,
  Plus,
  SlidersHorizontal,
  Square,
  Table2,
  Trash2,
  Upload,
  X,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { api, ApiError } from "../api";
import { HighlightedPlan, PlansTabs, ProfileDag, RboTraceView } from "../components/ProfileDag";
import { SqlEditor, type SqlEditorHandle } from "../components/SqlEditor";
import {
  fmtBytes,
  fmtMs,
  fmtNum,
  formatCell,
  isTerminalJobState,
  quoteIdent,
  SQL_SNIPPETS,
  statePillTone,
} from "../lib/format";
import {
  computeColumnStats,
  extractNamedParams,
  extractTargetStatement,
  parseByteSizeInput,
  parseParamValue,
  rowsToMarkdown,
  rowsToTsv,
  type ParamEntry,
  type ParamKind,
} from "../lib/sql";
import type {
  CatalogView,
  FieldDto,
  JobRecord,
  QueryRecord,
  ResultChunkResponse,
  SandboxPosture,
  StageExecutionMode,
} from "../types";

export interface SqlWorksheetTab {
  id: string;
  title: string;
  sql: string;
}

interface SavedQueryItem {
  id: string;
  title: string;
  sql: string;
  updatedAtMs: number;
}

interface TabLimits {
  timeoutMs: string;
  memoryLimit: string;
  maxScanBytes: string;
}

interface SelectedCellInfo {
  rowIdx: number;
  colIdx: number;
  colName: string;
  colType: string;
  raw: unknown;
}

interface TabExecutionState {
  dockTab: "results" | "profile" | "rbo" | "plans";
  activeJob: JobRecord | null;
  chunkData: ResultChunkResponse | null;
  chunkIndex: number;
  runError: string | null;
  sortCol: { idx: number; dir: "asc" | "desc" } | null;
  rowFilter: string;
  showColStats: boolean;
  selectedCell: SelectedCellInfo | null;
  stageMode: StageExecutionMode;
  params: Record<string, ParamEntry>;
  limits: TabLimits;
}

const DEFAULT_LIMITS: TabLimits = { timeoutMs: "", memoryLimit: "", maxScanBytes: "" };

function defaultTabState(): TabExecutionState {
  return {
    dockTab: "results",
    activeJob: null,
    chunkData: null,
    chunkIndex: 0,
    runError: null,
    sortCol: null,
    rowFilter: "",
    showColStats: false,
    selectedCell: null,
    stageMode: "auto",
    params: {},
    limits: { ...DEFAULT_LIMITS },
  };
}

const SAVED_QUERIES_KEY = "goose_console_saved_queries";

function readSavedQueries(): SavedQueryItem[] {
  try {
    const raw = window.localStorage.getItem(SAVED_QUERIES_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw) as SavedQueryItem[];
    if (Array.isArray(parsed)) {
      return parsed.filter((q) => q && typeof q.id === "string" && typeof q.title === "string" && typeof q.sql === "string");
    }
  } catch {
    // Ignore.
  }
  return [];
}

const WORKSPACE_TEMPLATES: { label: string; dsl: string }[] = [
  { label: "+ Iceberg", dsl: 'mount lake = iceberg("s3://bucket/warehouse")' },
  { label: "+ Parquet", dsl: 'mount events = parquet("/data/events/*.parquet")' },
  { label: "+ Goose DB", dsl: 'mount app = goose("/data/app.goose")' },
  { label: "+ Stage Mode", dsl: 'set stage_execution_mode = "interactive"' },
];

interface SqlStudioPageProps {
  tabs: SqlWorksheetTab[];
  activeTabId: string;
  onSelectTab: (id: string) => void;
  onAddTab: () => void;
  onRenameTab: (id: string, nextTitle: string) => void;
  onDuplicateTab: (id: string) => void;
  onCloseTab: (id: string) => void;
  onSqlChange: (next: string) => void;
  onInspectQueryId: (queryId: number) => void;
  importedJob: JobRecord | null;
  importedDockTab: "results" | "profile" | "rbo" | "plans" | null;
  onClearImportedJob: () => void;
  workspace: string;
  onWorkspaceChange: (next: string) => void;
  workspaceOpen: boolean;
  onWorkspaceOpenChange: (open: boolean) => void;
  catalog: CatalogView | null;
  queries: QueryRecord[];
  jobs: JobRecord[];
  sandbox: SandboxPosture | null;
  authEpoch: number;
  onToast: (msg: string, tone?: "ok" | "warn" | "err") => void;
  onNavigateJobs: (jobId?: number) => void;
  onJobFinished: () => void;
}

interface CatalogGroup {
  ns: string;
  items: { name: string; fq: string; kind: string; rows?: number | null; fields: FieldDto[] }[];
}

export function SqlStudioPage({
  tabs,
  activeTabId,
  onSelectTab,
  onAddTab,
  onRenameTab,
  onDuplicateTab,
  onCloseTab,
  onSqlChange,
  onInspectQueryId,
  importedJob,
  importedDockTab,
  onClearImportedJob,
  workspace,
  onWorkspaceChange,
  workspaceOpen,
  onWorkspaceOpenChange,
  catalog,
  queries,
  jobs,
  sandbox,
  authEpoch,
  onToast,
  onNavigateJobs,
  onJobFinished,
}: SqlStudioPageProps) {
  const activeTab = tabs.find((t) => t.id === activeTabId) ?? tabs[0];
  const sql = activeTab?.sql ?? "";

  const editorRef = useRef<SqlEditorHandle | null>(null);
  const [selection, setSelection] = useState<{ from: number; to: number }>({ from: 0, to: 0 });
  const [editingTabId, setEditingTabId] = useState<string | null>(null);
  const [editingTitle, setEditingTitle] = useState("");

  const [explorerOpen, setExplorerOpen] = useState(true);
  const [explorerTab, setExplorerTab] = useState<"catalog" | "saved" | "history" | "snippets">("catalog");
  const [explorerFilter, setExplorerFilter] = useState("");
  const [historyFilter, setHistoryFilter] = useState<"ALL" | "OK" | "ERR">("ALL");
  const [collapsedNs, setCollapsedNs] = useState<Record<string, boolean>>({});
  const [expandedTables, setExpandedTables] = useState<Record<string, boolean>>({});
  const [templatesOpen, setTemplatesOpen] = useState(false);
  const [limitsOpen, setLimitsOpen] = useState(false);
  const [exportOpen, setExportOpen] = useState(false);

  const [savedQueries, setSavedQueries] = useState<SavedQueryItem[]>(readSavedQueries);
  const importInputRef = useRef<HTMLInputElement | null>(null);

  const [maxRows, setMaxRows] = useState(1000);
  const [wsStatus, setWsStatus] = useState<{ text: string; tone: "ok" | "err" | "" }>({
    text: "Ephemeral tab workspace",
    tone: "",
  });

  const [editorPct, setEditorPct] = useState(42);
  const [draggingSplit, setDraggingSplit] = useState(false);
  const splitContainerRef = useRef<HTMLDivElement | null>(null);

  // Per-tab execution states keyed by tab ID
  const [tabStates, setTabStates] = useState<Record<string, TabExecutionState>>({});
  const currentTabState = tabStates[activeTabId] ?? defaultTabState();

  const updateTabState = useCallback(
    (tabId: string, updater: (prev: TabExecutionState) => TabExecutionState) => {
      setTabStates((prev) => ({
        ...prev,
        [tabId]: updater(prev[tabId] ?? defaultTabState()),
      }));
    },
    [],
  );

  const [runningTabId, setRunningTabId] = useState<string | null>(null);
  const [runStartMs, setRunStartMs] = useState<number | null>(null);
  const [elapsedMs, setElapsedMs] = useState(0);
  const running = runningTabId !== null;

  const runAbortRef = useRef<AbortController | null>(null);
  const activeRunEpochRef = useRef(0);

  // Persist saved queries to localStorage
  useEffect(() => {
    try {
      window.localStorage.setItem(SAVED_QUERIES_KEY, JSON.stringify(savedQueries));
    } catch {
      // Ignore.
    }
  }, [savedQueries]);

  // 100ms elapsed ticker while running
  useEffect(() => {
    if (!running || runStartMs == null) return;
    setElapsedMs(Date.now() - runStartMs);
    const id = window.setInterval(() => {
      setElapsedMs(Date.now() - runStartMs);
    }, 100);
    return () => window.clearInterval(id);
  }, [running, runStartMs]);

  // Prune stale tab states when tabs are closed
  useEffect(() => {
    const ids = new Set(tabs.map((t) => t.id));
    setTabStates((prev) => {
      const next: Record<string, TabExecutionState> = {};
      let pruned = false;
      for (const [k, v] of Object.entries(prev)) {
        if (ids.has(k)) next[k] = v;
        else pruned = true;
      }
      return pruned ? next : prev;
    });
  }, [tabs]);

  // When a job is imported from Jobs/Overview, populate active tab state immediately!
  useEffect(() => {
    if (!importedJob) return;
    updateTabState(activeTabId, (prev) => ({
      ...prev,
      activeJob: importedJob,
      runError: importedJob.error ?? null,
      chunkData: null,
      chunkIndex: 0,
      sortCol: null,
      selectedCell: null,
      dockTab: importedDockTab ?? prev.dockTab,
    }));
    onClearImportedJob();
  }, [importedJob, importedDockTab, activeTabId, onClearImportedJob, updateTabState]);

  // Cancel any in-flight poll or result fetch when authEpoch changes (sign-out/unlock).
  useEffect(() => {
    activeRunEpochRef.current += 1;
    runAbortRef.current?.abort();
    runAbortRef.current = null;
    setRunningTabId(null);
    setRunStartMs(null);
  }, [authEpoch]);

  // Drag resizer for Editor / Output split.
  useEffect(() => {
    if (!draggingSplit) return;
    const onMove = (e: MouseEvent) => {
      const box = splitContainerRef.current?.getBoundingClientRect();
      if (!box || box.height <= 0) return;
      const pct = Math.min(72, Math.max(20, ((e.clientY - box.top) / box.height) * 100));
      setEditorPct(pct);
    };
    const onUp = () => setDraggingSplit(false);
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    return () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    };
  }, [draggingSplit]);

  // Close popovers on outside click.
  useEffect(() => {
    if (!templatesOpen && !limitsOpen && !exportOpen) return;
    const close = () => {
      setTemplatesOpen(false);
      setLimitsOpen(false);
      setExportOpen(false);
    };
    window.addEventListener("click", close);
    return () => window.removeEventListener("click", close);
  }, [templatesOpen, limitsOpen, exportOpen]);

  const targetStmt = useMemo(
    () => extractTargetStatement(sql, selection.from, selection.to, false),
    [sql, selection],
  );

  const detectedParams = useMemo(() => extractNamedParams(targetStmt.sql || sql), [targetStmt.sql, sql]);

  const activeLimitsCount = useMemo(() => {
    const l = currentTabState.limits;
    return [l.timeoutMs, l.memoryLimit, l.maxScanBytes].filter((v) => v.trim().length > 0).length;
  }, [currentTabState.limits]);

  const catalogGroups = useMemo<CatalogGroup[]>(() => {
    const map = new Map<string, CatalogGroup["items"]>();
    const add = (fq: string, kind: string, rows?: number | null, fields: FieldDto[] = []) => {
      const parts = fq.split(".");
      const ns = parts.length > 1 ? parts.slice(0, -1).join(".") : "default";
      const name = parts[parts.length - 1] ?? fq;
      const list = map.get(ns) ?? [];
      if (!list.some((x) => x.fq === fq)) {
        list.push({ name, fq, kind, rows, fields });
        map.set(ns, list);
      }
    };
    if (catalog) {
      for (const t of catalog.tables) {
        const fq = t.namespace && !t.name.includes(".") ? `${t.namespace}.${t.name}` : t.name;
        add(fq, t.kind, t.estimated_rows, t.schema_fields ?? []);
      }
      for (const [catName, members] of Object.entries(catalog.catalogs || {})) {
        for (const m of members) {
          const fq = m.includes(".") ? m : `${catName}.${m}`;
          add(fq, catName === "sample" ? "sample" : "mount", null, []);
        }
      }
    }
    const q = explorerFilter.trim().toLowerCase();
    return Array.from(map.entries())
      .map(([ns, items]) => ({
        ns,
        items: items.filter(
          (it) =>
            !q ||
            it.fq.toLowerCase().includes(q) ||
            it.fields.some((f) => f.name.toLowerCase().includes(q)),
        ),
      }))
      .filter((g) => g.items.length > 0);
  }, [catalog, explorerFilter]);

  const historyItems = useMemo(() => {
    const q = explorerFilter.trim().toLowerCase();
    const matchTone = (status: string) => {
      if (historyFilter === "ALL") return true;
      const s = status.toUpperCase();
      if (historyFilter === "OK") return s === "OK" || s === "SUCCEEDED";
      return s === "ERROR" || s === "FAILED" || s === "CANCELLED";
    };
    if (queries.length > 0) {
      return queries
        .slice(0, 100)
        .filter((r) => matchTone(r.status) && (!q || r.sql.toLowerCase().includes(q) || String(r.query_id).includes(q)))
        .map((r) => ({
          id: `q-${r.query_id}`,
          queryId: r.query_id,
          label: `#${r.query_id}`,
          sql: r.sql,
          status: r.status,
          wall: fmtMs(r.wall_ms),
          rows: r.rows_out,
        }));
    }
    return jobs
      .slice(0, 100)
      .filter((j) => matchTone(j.state) && (!q || j.sql.toLowerCase().includes(q) || String(j.job_id).includes(q)))
      .map((j) => ({
        id: `j-${j.job_id}`,
        queryId: j.job_id,
        label: `#${j.job_id}`,
        sql: j.sql,
        status: j.state,
        wall: fmtMs(j.wall_ms),
        rows: j.total_rows,
      }));
  }, [queries, jobs, explorerFilter, historyFilter]);

  const filteredSavedQueries = useMemo(() => {
    const q = explorerFilter.trim().toLowerCase();
    return savedQueries.filter(
      (s) => !q || s.title.toLowerCase().includes(q) || s.sql.toLowerCase().includes(q),
    );
  }, [savedQueries, explorerFilter]);

  const loadChunk = useCallback(
    async (
      tabId: string,
      job: JobRecord,
      targetChunk: number,
      limitRows: number,
      signal?: AbortSignal,
    ) => {
      if (job.explain_text || job.state.toUpperCase() !== "SUCCEEDED") {
        updateTabState(tabId, (p) => ({ ...p, chunkData: null }));
        return;
      }
      if ((job.result?.chunk_count ?? 0) === 0 && job.total_rows === 0) {
        updateTabState(tabId, (p) => ({
          ...p,
          chunkIndex: 0,
          chunkData: { chunk_index: 0, chunk_count: 0, row_count: 0, rows: [] },
        }));
        return;
      }
      const res = await api.jobResultChunk(job.job_id, targetChunk, limitRows, signal);
      if (!signal?.aborted) {
        updateTabState(tabId, (p) => ({
          ...p,
          chunkIndex: targetChunk,
          chunkData: res,
          sortCol: null,
          selectedCell: null,
        }));
      }
    },
    [updateTabState],
  );

  const executeQuery = useCallback(
    async (mode: "run" | "explain" | "async", sqlOverride?: string, forceAll = false) => {
      const targetTabId = activeTabId;
      const sel = editorRef.current?.getSelection() ?? selection;
      const extracted = sqlOverride
        ? { sql: sqlOverride.trim(), mode: "all" as const }
        : extractTargetStatement(sql, sel.from, sel.to, forceAll);
      let querySql = extracted.sql.trim();
      if (!querySql) {
        onToast("Enter a SQL statement first.", "warn");
        return;
      }
      if (mode === "explain" && !/^explain\b/i.test(querySql)) {
        querySql = `EXPLAIN VERBOSE ${querySql}`;
      }

      // Build typed $params map if parameters are present
      const paramNames = extractNamedParams(querySql);
      let paramsPayload: Record<string, unknown> | undefined;
      if (paramNames.length > 0) {
        const parsedMap: Record<string, unknown> = {};
        for (const name of paramNames) {
          const entry = currentTabState.params[name] ?? { raw: "", kind: "string" as ParamKind };
          const res = parseParamValue(entry);
          if (!res.ok) {
            onToast(`Parameter $${name}: ${res.error}`, "err");
            return;
          }
          parsedMap[name] = res.value;
        }
        paramsPayload = parsedMap;
      }

      // Parse optional per-query limits
      const { timeoutMs, memoryLimit, maxScanBytes } = currentTabState.limits;
      let parsedTimeout: number | undefined;
      if (timeoutMs.trim()) {
        const n = Number(timeoutMs.trim());
        if (!Number.isFinite(n) || n <= 0) {
          onToast("Timeout must be a positive number of milliseconds.", "err");
          return;
        }
        parsedTimeout = Math.round(n);
      }
      let parsedMem: number | undefined;
      if (memoryLimit.trim()) {
        const n = parseByteSizeInput(memoryLimit);
        if (n == null || n <= 0) {
          onToast('Invalid memory limit (e.g. "2 GiB", "512 MiB").', "err");
          return;
        }
        parsedMem = n;
      }
      let parsedScan: number | undefined;
      if (maxScanBytes.trim()) {
        const n = parseByteSizeInput(maxScanBytes);
        if (n == null || n <= 0) {
          onToast('Invalid max scan limit (e.g. "10 GiB").', "err");
          return;
        }
        parsedScan = n;
      }

      const runId = ++activeRunEpochRef.current;
      runAbortRef.current?.abort();
      const ctrl = new AbortController();
      runAbortRef.current = ctrl;

      setRunningTabId(targetTabId);
      setRunStartMs(Date.now());
      updateTabState(targetTabId, (p) => ({
        ...p,
        runError: null,
        chunkData: null,
        chunkIndex: 0,
        sortCol: null,
        selectedCell: null,
      }));

      try {
        const wsTrim = workspace.trim();
        let job = await api.submitJob(
          {
            sql: querySql,
            workspace: wsTrim ? wsTrim : undefined,
            wait_ms: 0,
            params: paramsPayload,
            stage_execution_mode:
              currentTabState.stageMode !== "auto" ? currentTabState.stageMode : undefined,
            timeout_ms: parsedTimeout,
            memory_limit: parsedMem,
            max_scan_bytes: parsedScan,
          },
          ctrl.signal,
        );
        if (ctrl.signal.aborted || runId !== activeRunEpochRef.current) return;
        updateTabState(targetTabId, (p) => ({ ...p, activeJob: job }));

        if (mode === "async") {
          setRunningTabId(null);
          setRunStartMs(null);
          onJobFinished();
          onToast(`Submitted async job #${job.job_id}`);
          onNavigateJobs(job.job_id);
          return;
        }

        while (!isTerminalJobState(job.state)) {
          job = await api.pollJob(job.job_id, 1000, ctrl.signal);
          if (ctrl.signal.aborted || runId !== activeRunEpochRef.current) return;
          updateTabState(targetTabId, (p) => ({ ...p, activeJob: job }));
        }

        if (job.state.toUpperCase() === "FAILED") {
          updateTabState(targetTabId, (p) => ({ ...p, runError: job.error || "Query failed." }));
          onToast(`Job #${job.job_id} failed`, "err");
        } else if (job.state.toUpperCase() === "CANCELLED") {
          onToast(`Job #${job.job_id} cancelled`, "warn");
        } else {
          await loadChunk(targetTabId, job, 0, maxRows, ctrl.signal);
          if (ctrl.signal.aborted || runId !== activeRunEpochRef.current) return;
          updateTabState(targetTabId, (p) => ({
            ...p,
            dockTab: mode === "explain" && !job.explain_text ? "plans" : "results",
          }));
          onToast(`Completed in ${fmtMs(job.wall_ms)} · ${fmtNum(job.total_rows)} rows`);
        }
        onJobFinished();
      } catch (err) {
        if (ctrl.signal.aborted || runId !== activeRunEpochRef.current) return;
        const msg = err instanceof ApiError ? err.message : err instanceof Error ? err.message : String(err);
        updateTabState(targetTabId, (p) => ({ ...p, runError: msg }));
        onToast(msg, "err");
      } finally {
        if (runId === activeRunEpochRef.current) {
          setRunningTabId(null);
          setRunStartMs(null);
        }
      }
    },
    [
      activeTabId,
      sql,
      selection,
      workspace,
      maxRows,
      currentTabState.params,
      currentTabState.limits,
      currentTabState.stageMode,
      loadChunk,
      onJobFinished,
      onNavigateJobs,
      onToast,
      updateTabState,
    ],
  );

  const activeJob = currentTabState.activeJob;
  const chunkData = currentTabState.chunkData;
  const chunkIndex = currentTabState.chunkIndex;
  const runError = currentTabState.runError;
  const dockTab = currentTabState.dockTab;
  const sortCol = currentTabState.sortCol;
  const rowFilter = currentTabState.rowFilter;
  const showColStats = currentTabState.showColStats;
  const selectedCell = currentTabState.selectedCell;

  async function handleCancel() {
    if (!activeJob) return;
    try {
      const updated = await api.cancelJob(activeJob.job_id);
      updateTabState(activeTabId, (p) => ({ ...p, activeJob: updated }));
      runAbortRef.current?.abort();
      setRunningTabId(null);
      setRunStartMs(null);
      onToast(`Cancelled job #${activeJob.job_id}`, "warn");
      onJobFinished();
    } catch (err) {
      onToast(err instanceof Error ? err.message : "Cancel failed", "err");
    }
  }

  async function handleValidateWorkspace() {
    const trimmed = workspace.trim();
    if (!trimmed) {
      setWsStatus({ text: "Workspace is empty", tone: "" });
      return;
    }
    try {
      const res = await api.validateWorkspace(trimmed);
      setWsStatus({ text: `${res.declarations} declarations valid`, tone: "ok" });
      onToast(`Workspace valid (${res.declarations} declarations)`);
    } catch (err) {
      const msg = err instanceof Error ? err.message : "Validation failed";
      setWsStatus({ text: msg, tone: "err" });
      onToast(msg, "err");
    }
  }

  async function handleExport(format: "csv" | "tsv" | "jsonl" | "json") {
    if (!activeJob) return;
    try {
      const blob = await api.exportJobResults(activeJob.job_id, format);
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = `goose-job-${activeJob.job_id}.${format}`;
      a.click();
      URL.revokeObjectURL(url);
      onToast(`Exported job #${activeJob.job_id} as ${format.toUpperCase()}`);
    } catch (err) {
      onToast(err instanceof Error ? err.message : "Export failed", "err");
    }
  }

  function handleSaveCurrentQuery() {
    const body = sql.trim();
    if (!body) {
      onToast("Nothing to save in active worksheet.", "warn");
      return;
    }
    const title = activeTab?.title || `Query ${savedQueries.length + 1}`;
    const existing = savedQueries.find((s) => s.title === title);
    const now = Date.now();
    if (existing) {
      setSavedQueries((prev) =>
        prev.map((s) => (s.id === existing.id ? { ...s, sql: body, updatedAtMs: now } : s)),
      );
      onToast(`Updated saved query "${title}"`);
    } else {
      setSavedQueries((prev) => [
        { id: `sq-${now}`, title, sql: body, updatedAtMs: now },
        ...prev,
      ]);
      onToast(`Saved "${title}" to Saved Queries`);
    }
  }

  function handleExportSavedQueries() {
    const blob = new Blob([JSON.stringify(savedQueries, null, 2)], { type: "application/json" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = "goose-saved-queries.json";
    a.click();
    URL.revokeObjectURL(url);
    onToast(`Exported ${savedQueries.length} saved queries`);
  }

  function handleImportSavedQueries(file: File) {
    file
      .text()
      .then((txt) => {
        const parsed = JSON.parse(txt) as SavedQueryItem[];
        if (!Array.isArray(parsed)) throw new Error("Expected a JSON array of saved queries");
        const valid = parsed.filter(
          (x) => x && typeof x.title === "string" && typeof x.sql === "string",
        );
        setSavedQueries((prev) => {
          const byTitle = new Map(prev.map((q) => [q.title, q]));
          for (const item of valid) {
            byTitle.set(item.title, {
              id: item.id || `sq-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`,
              title: item.title,
              sql: item.sql,
              updatedAtMs: item.updatedAtMs || Date.now(),
            });
          }
          return Array.from(byTitle.values());
        });
        onToast(`Imported ${valid.length} saved queries`);
      })
      .catch((err) => {
        onToast(err instanceof Error ? err.message : "Failed to import saved queries", "err");
      });
  }

  function applySnippet(snippet: (typeof SQL_SNIPPETS)[number]) {
    onSqlChange(snippet.sql);
    setTemplatesOpen(false);
    if (snippet.isTemplate && sandbox?.local_path_confinement) {
      onToast("Local path confinement is active — adjust URI or configure a workspace mount.", "warn");
    }
  }

  const filteredAndSortedRows = useMemo(() => {
    if (!chunkData) return [];
    const q = rowFilter.trim().toLowerCase();
    const indexed = chunkData.rows.map((row, origIdx) => ({ row, origIdx }));
    const filtered = q
      ? indexed.filter(({ row }) =>
          row.some((cell) => {
            if (cell === null || cell === undefined) return "null".includes(q);
            const txt = typeof cell === "object" ? JSON.stringify(cell) : String(cell);
            return txt.toLowerCase().includes(q);
          }),
        )
      : indexed;

    if (!sortCol) return filtered;
    const { idx, dir } = sortCol;
    const factor = dir === "asc" ? 1 : -1;
    return [...filtered].sort((a, b) => {
      const va = a.row[idx];
      const vb = b.row[idx];
      if (va == null && vb == null) return 0;
      if (va == null) return 1;
      if (vb == null) return -1;
      if (typeof va === "number" && typeof vb === "number") return (va - vb) * factor;
      return String(va).localeCompare(String(vb), undefined, { numeric: true }) * factor;
    });
  }, [chunkData, rowFilter, sortCol]);

  const colStats = useMemo(() => {
    if (!showColStats || !chunkData || !activeJob) return null;
    return computeColumnStats(
      filteredAndSortedRows.map((x) => x.row),
      activeJob.schema,
    );
  }, [showColStats, chunkData, activeJob, filteredAndSortedRows]);

  function toggleSort(colIdx: number) {
    updateTabState(activeTabId, (p) => {
      const prev = p.sortCol;
      const next =
        !prev || prev.idx !== colIdx
          ? ({ idx: colIdx, dir: "asc" } as const)
          : prev.dir === "asc"
            ? ({ idx: colIdx, dir: "desc" } as const)
            : null;
      return { ...p, sortCol: next };
    });
  }

  const chunkCount = chunkData?.chunk_count ?? activeJob?.result?.chunk_count ?? 0;
  const isTruncated =
    Boolean(activeJob && chunkData) &&
    (activeJob?.total_rows ?? 0) > (chunkData?.rows.length ?? 0);

  const runLabel =
    targetStmt.mode === "selection"
      ? "Run Selection"
      : targetStmt.mode === "statement"
        ? "Run Statement"
        : "Run Query";

  const prog = activeJob?.progress;
  const splitPct =
    prog && prog.splits_total > 0
      ? Math.min(100, Math.round((prog.splits_done / prog.splits_total) * 100))
      : null;

  return (
    <section
      id="page-sql"
      className="flex h-full w-full gap-2.5 overflow-hidden p-3"
      style={{ background: "var(--bg)" }}
    >
      {/* Left Schema / Saved / History / Snippets Explorer Container */}
      {explorerOpen && (
        <aside className="nb-card h-full w-[280px] shrink-0">
          <div
            className="grid grid-cols-4 gap-0.5 px-2 pt-2"
            style={{ borderBottom: "1px solid var(--border-soft)", background: "var(--surface-subtle)" }}
          >
            {(["catalog", "saved", "history", "snippets"] as const).map((t) => (
              <button
                key={t}
                className={`tab-btn justify-center !px-1 pb-2 !text-[11.5px] capitalize ${explorerTab === t ? "active" : ""}`}
                onClick={() => setExplorerTab(t)}
              >
                {t}
              </button>
            ))}
          </div>

          <div className="flex flex-col gap-1.5 p-2.5" style={{ borderBottom: "1px solid var(--border-faint)" }}>
            <input
              className="nb-input"
              placeholder={`Filter ${explorerTab}...`}
              value={explorerFilter}
              onChange={(e) => setExplorerFilter(e.target.value)}
            />
            {explorerTab === "history" && (
              <div className="nb-seg w-full">
                {(["ALL", "OK", "ERR"] as const).map((st) => (
                  <button
                    key={st}
                    className={`flex-1 justify-center ${historyFilter === st ? "active" : ""}`}
                    onClick={() => setHistoryFilter(st)}
                  >
                    {st}
                  </button>
                ))}
              </div>
            )}
            {explorerTab === "saved" && (
              <div className="flex items-center justify-between gap-1.5">
                <button
                  className="soft-btn soft-btn-outlined !h-6 flex-1 !text-[11px]"
                  onClick={handleSaveCurrentQuery}
                >
                  <Bookmark size={11} />
                  Save Active
                </button>
                <button
                  className="icon-btn !h-6 !w-6"
                  title="Export saved queries JSON"
                  onClick={handleExportSavedQueries}
                >
                  <Download size={12} />
                </button>
                <button
                  className="icon-btn !h-6 !w-6"
                  title="Import saved queries JSON"
                  onClick={() => importInputRef.current?.click()}
                >
                  <Upload size={12} />
                </button>
                <input
                  ref={importInputRef}
                  type="file"
                  accept=".json,application/json"
                  className="hidden"
                  onChange={(e) => {
                    const f = e.target.files?.[0];
                    if (f) handleImportSavedQueries(f);
                    e.target.value = "";
                  }}
                />
              </div>
            )}
          </div>

          <div className="flex-1 overflow-y-auto p-2">
            {explorerTab === "catalog" && (
              <div id="sql-catalog-list" className="flex flex-col gap-1.5">
                {catalogGroups.length === 0 ? (
                  <div className="p-4 text-center text-[12px]" style={{ color: "var(--ink-3)" }}>
                    No tables available.
                  </div>
                ) : (
                  catalogGroups.map((grp) => {
                    const collapsed = !!collapsedNs[grp.ns];
                    return (
                      <div key={grp.ns}>
                        <button
                          className="flex w-full items-center gap-1.5 rounded px-2 py-1 text-left text-[12px] font-bold"
                          style={{ color: "var(--ink)" }}
                          onClick={() =>
                            setCollapsedNs((prev) => ({ ...prev, [grp.ns]: !prev[grp.ns] }))
                          }
                        >
                          {collapsed ? <ChevronRight size={13} /> : <ChevronDown size={13} />}
                          <span className="truncate">{grp.ns}</span>
                          <span className="mono ml-auto text-[10.5px]" style={{ color: "var(--ink-muted)" }}>
                            {grp.items.length}
                          </span>
                        </button>
                        {!collapsed && (
                          <div className="mt-0.5 flex flex-col gap-0.5 pl-3">
                            {grp.items.map((item) => {
                              const hasCols = item.fields.length > 0;
                              const isExp = !!expandedTables[item.fq];
                              const previewSql = `SELECT *\nFROM ${quoteIdent(item.fq)}\nLIMIT 100;`;
                              const summarizeSql = `SUMMARIZE ${quoteIdent(item.fq)};`;
                              return (
                                <div key={item.fq}>
                                  <div className="group flex w-full min-w-0 items-center gap-1 rounded px-1.5 py-1 hover:bg-[var(--surface-subtle)]">
                                    <button
                                      className="flex min-w-0 flex-1 items-center gap-1.5 text-left"
                                      title={hasCols ? "Click to expand columns (click a column to insert at cursor)" : `Load query for ${item.fq}`}
                                      onClick={() => {
                                        if (hasCols) {
                                          setExpandedTables((prev) => ({ ...prev, [item.fq]: !prev[item.fq] }));
                                        } else {
                                          onSqlChange(previewSql);
                                          onToast(`Loaded ${item.fq}`);
                                        }
                                      }}
                                    >
                                      {hasCols ? (
                                        isExp ? (
                                          <ChevronDown size={12} className="shrink-0" style={{ color: "var(--ink-muted)" }} />
                                        ) : (
                                          <ChevronRight size={12} className="shrink-0" style={{ color: "var(--ink-muted)" }} />
                                        )
                                      ) : (
                                        <Table2 size={13} className="shrink-0" style={{ color: "var(--ink-muted)" }} />
                                      )}
                                      <span
                                        className="mono min-w-0 flex-1 truncate text-[12px]"
                                        style={{ color: "var(--ink-2)" }}
                                      >
                                        {item.name}
                                      </span>
                                    </button>
                                    <span
                                      className={`pill shrink-0 !px-1.5 !py-0 !text-[9px] group-hover:hidden ${
                                        item.kind === "iceberg"
                                          ? "info"
                                          : item.kind === "goose"
                                            ? "accent"
                                            : ""
                                      }`}
                                    >
                                      {item.kind.toUpperCase()}
                                    </span>
                                    <div className="hidden shrink-0 items-center gap-1 group-hover:inline-flex">
                                      <button
                                        className="rounded px-1.5 py-0.5 text-[10px] font-bold"
                                        style={{ background: "var(--surface)", border: "1px solid var(--border-soft)", color: "var(--ink-2)" }}
                                        title={`Run SUMMARIZE ${item.fq}`}
                                        onClick={() => {
                                          onSqlChange(summarizeSql);
                                          void executeQuery("run", summarizeSql);
                                        }}
                                      >
                                        Stats
                                      </button>
                                      <button
                                        className="inline-flex items-center gap-0.5 rounded px-1.5 py-0.5 text-[10px] font-bold"
                                        style={{ background: "var(--accent-run-bg)", color: "var(--accent-run-ink)" }}
                                        title={`Run SELECT * FROM ${item.fq} LIMIT 100`}
                                        onClick={() => {
                                          onSqlChange(previewSql);
                                          void executeQuery("run", previewSql);
                                        }}
                                      >
                                        <Play size={9} fill="currentColor" />
                                        Run
                                      </button>
                                    </div>
                                  </div>
                                  {hasCols && isExp && (
                                    <div className="mb-1 flex flex-col gap-0.5 pl-5">
                                      {item.fields.map((f) => (
                                        <button
                                          key={f.name}
                                          className="mono flex w-full items-center justify-between gap-2 rounded px-1.5 py-0.5 text-left text-[11px] hover:bg-[var(--surface-subtle)]"
                                          style={{ color: "var(--ink-3)" }}
                                          title={`Click to insert ${quoteIdent(f.name)} at cursor`}
                                          onClick={() => {
                                            editorRef.current?.insertAtCursor(quoteIdent(f.name));
                                            onToast(`Inserted ${f.name}`);
                                          }}
                                        >
                                          <span className="truncate">{f.name}</span>
                                          <span className="shrink-0 text-[10px]" style={{ color: "var(--syn-fn)" }}>
                                            {f.data_type}
                                          </span>
                                        </button>
                                      ))}
                                    </div>
                                  )}
                                </div>
                              );
                            })}
                          </div>
                        )}
                      </div>
                    );
                  })
                )}
              </div>
            )}

            {explorerTab === "saved" && (
              <div className="flex flex-col gap-1">
                {filteredSavedQueries.length === 0 ? (
                  <div className="p-4 text-center text-[12px]" style={{ color: "var(--ink-3)" }}>
                    No saved queries yet. Click <strong>Save Active</strong> to bookmark the current worksheet.
                  </div>
                ) : (
                  filteredSavedQueries.map((s) => (
                    <div
                      key={s.id}
                      className="group flex flex-col gap-1 rounded px-2.5 py-2 hover:bg-[var(--surface-subtle)]"
                    >
                      <div className="flex items-center justify-between gap-1.5">
                        <button
                          className="truncate text-left text-[12px] font-bold"
                          style={{ color: "var(--ink)" }}
                          onClick={() => {
                            onSqlChange(s.sql);
                            onToast(`Loaded "${s.title}"`);
                          }}
                        >
                          {s.title}
                        </button>
                        <div className="flex shrink-0 items-center gap-1 opacity-75 group-hover:opacity-100">
                          <button
                            className="icon-btn !h-5 !w-5"
                            title={`Run "${s.title}"`}
                            onClick={() => {
                              onSqlChange(s.sql);
                              void executeQuery("run", s.sql);
                            }}
                          >
                            <Play size={10} fill="currentColor" />
                          </button>
                          <button
                            className="icon-btn !h-5 !w-5"
                            title={`Delete "${s.title}"`}
                            onClick={() => {
                              setSavedQueries((prev) => prev.filter((x) => x.id !== s.id));
                              onToast(`Deleted "${s.title}"`, "warn");
                            }}
                          >
                            <Trash2 size={10} />
                          </button>
                        </div>
                      </div>
                      <div className="mono truncate text-[11px]" style={{ color: "var(--ink-3)" }}>
                        {s.sql}
                      </div>
                    </div>
                  ))
                )}
              </div>
            )}

            {explorerTab === "history" && (
              <div id="sql-history-list" className="flex flex-col gap-1">
                {historyItems.length === 0 ? (
                  <div className="p-4 text-center text-[12px]" style={{ color: "var(--ink-3)" }}>
                    No matching queries.
                  </div>
                ) : (
                  historyItems.map((h) => (
                    <div
                      key={h.id}
                      className="group flex w-full flex-col gap-1 rounded px-2.5 py-2 hover:bg-[var(--surface-subtle)]"
                    >
                      <button
                        className="mono truncate text-left text-[11.5px] font-medium"
                        style={{ color: "var(--ink)" }}
                        title="Click to inspect query & profile"
                        onClick={() => onInspectQueryId(h.queryId)}
                      >
                        {h.sql}
                      </button>
                      <div className="mono flex items-center justify-between gap-1.5 text-[10.5px]" style={{ color: "var(--ink-3)" }}>
                        <div className="flex items-center gap-1.5">
                          <span className={`pill !px-1 !py-0 !text-[9px] ${statePillTone(h.status)}`}>
                            {h.label}
                          </span>
                          <span>{h.wall}</span>
                          <span>·</span>
                          <span>{fmtNum(h.rows)} rows</span>
                        </div>
                        <button
                          className="hidden text-[10px] font-bold underline group-hover:inline"
                          onClick={() => onSqlChange(h.sql)}
                        >
                          Edit
                        </button>
                      </div>
                    </div>
                  ))
                )}
              </div>
            )}

            {explorerTab === "snippets" && (
              <div className="flex flex-col gap-2">
                {(["Quick Start", "Analytics", "External Files"] as const).map((cat) => {
                  const q = explorerFilter.trim().toLowerCase();
                  const rows = SQL_SNIPPETS.filter(
                    (s) =>
                      s.category === cat &&
                      (!q ||
                        s.label.toLowerCase().includes(q) ||
                        s.description.toLowerCase().includes(q)),
                  );
                  if (rows.length === 0) return null;
                  return (
                    <div key={cat}>
                      <div
                        className="mono px-2 pb-1 text-[10px] font-bold uppercase tracking-wider"
                        style={{ color: "var(--ink-muted)" }}
                      >
                        {cat}
                      </div>
                      {rows.map((s) => (
                        <button
                          key={s.id}
                          data-template={s.isTemplate ? "true" : undefined}
                          className="flex w-full flex-col gap-0.5 rounded px-2.5 py-1.5 text-left hover:bg-[var(--surface-subtle)]"
                          onClick={() => applySnippet(s)}
                        >
                          <div className="flex items-center justify-between gap-2 text-[12px] font-semibold" style={{ color: "var(--ink)" }}>
                            <span>{s.label}</span>
                            {s.isTemplate && <span className="pill">TEMPLATE</span>}
                          </div>
                          <div className="text-[11px]" style={{ color: "var(--ink-3)" }}>
                            {s.description}
                          </div>
                        </button>
                      ))}
                    </div>
                  );
                })}
              </div>
            )}
          </div>
        </aside>
      )}

      {/* Right Full-Height Split Workbench */}
      <div ref={splitContainerRef} className="flex min-w-0 flex-1 flex-col overflow-hidden">
        {/* Top Editor Card Container */}
        <div
          className="nb-card nb-card-overflow shrink-0"
          style={{ height: `calc(${editorPct}% - 5px)` }}
        >
          {/* Multi-Tab Worksheet Bar + Action Toolbar */}
          <div
            className="flex h-[42px] shrink-0 items-center justify-between gap-2 rounded-t-[5px] px-3"
            style={{ background: "var(--surface-subtle)", borderBottom: "1px solid var(--border-soft)" }}
          >
            <div className="flex min-w-0 items-center gap-1.5 overflow-x-auto">
              <button
                className="icon-btn shrink-0"
                title="Toggle schema explorer"
                onClick={() => setExplorerOpen((v) => !v)}
              >
                <PanelLeft size={15} />
              </button>

              {/* Worksheet Tabs (double-click to rename, duplicate button) */}
              <div className="flex items-center gap-1">
                {tabs.map((t) => {
                  const active = t.id === activeTabId;
                  const isEditing = editingTabId === t.id;
                  return (
                    <div
                      key={t.id}
                      className="flex h-[28px] items-center gap-1 rounded px-2 text-[12px]"
                      style={{
                        background: active ? "var(--surface)" : "transparent",
                        border: active ? "1px solid var(--border)" : "1px solid transparent",
                        boxShadow: active ? "var(--shadow-xs)" : "none",
                        color: active ? "var(--ink)" : "var(--ink-3)",
                        fontWeight: active ? 700 : 500,
                      }}
                    >
                      {isEditing ? (
                        <input
                          autoFocus
                          className="mono w-[96px] bg-transparent text-[12px] font-bold outline-none"
                          value={editingTitle}
                          onChange={(e) => setEditingTitle(e.target.value)}
                          onBlur={() => {
                            onRenameTab(t.id, editingTitle);
                            setEditingTabId(null);
                          }}
                          onKeyDown={(e) => {
                            if (e.key === "Enter") {
                              onRenameTab(t.id, editingTitle);
                              setEditingTabId(null);
                            } else if (e.key === "Escape") {
                              setEditingTabId(null);
                            }
                          }}
                        />
                      ) : (
                        <button
                          className="whitespace-nowrap"
                          title="Click to select; double-click to rename"
                          onClick={() => onSelectTab(t.id)}
                          onDoubleClick={() => {
                            setEditingTabId(t.id);
                            setEditingTitle(t.title);
                          }}
                        >
                          {t.title}
                        </button>
                      )}
                      {active && !isEditing && (
                        <button
                          className="rounded p-0.5 opacity-60 hover:opacity-100"
                          title={`Duplicate ${t.title}`}
                          onClick={() => onDuplicateTab(t.id)}
                        >
                          <Files size={10} />
                        </button>
                      )}
                      {tabs.length > 1 && (
                        <button
                          className="rounded p-0.5 opacity-60 hover:opacity-100"
                          title={`Close ${t.title}`}
                          onClick={() => onCloseTab(t.id)}
                        >
                          <X size={11} />
                        </button>
                      )}
                    </div>
                  );
                })}
                <button className="icon-btn !h-7 !w-7" title="New query tab" onClick={onAddTab}>
                  <Plus size={13} />
                </button>
              </div>

              <div className="mx-1 h-4 w-px shrink-0" style={{ background: "var(--border-soft)" }} />

              <div className="relative shrink-0">
                <button
                  className="soft-btn soft-btn-outlined"
                  onClick={(e) => {
                    e.stopPropagation();
                    setTemplatesOpen((v) => !v);
                    setLimitsOpen(false);
                  }}
                >
                  Templates
                  <ChevronDown size={13} />
                </button>
                {templatesOpen && (
                  <div
                    className="nb-modal absolute top-[calc(100%+6px)] left-0 z-30 max-h-[360px] w-[320px] overflow-y-auto p-1.5"
                    onClick={(e) => e.stopPropagation()}
                  >
                    {SQL_SNIPPETS.map((s) => (
                      <button
                        key={s.id}
                        data-template={s.isTemplate ? "true" : undefined}
                        className="flex w-full flex-col gap-0.5 rounded px-2.5 py-1.5 text-left hover:bg-[var(--surface-subtle)]"
                        onClick={() => applySnippet(s)}
                      >
                        <div className="flex items-center justify-between gap-2 text-[12px] font-semibold">
                          <span>{s.label}</span>
                          <span className="pill">{s.category}</span>
                        </div>
                        <div className="text-[11px]" style={{ color: "var(--ink-3)" }}>
                          {s.description}
                        </div>
                      </button>
                    ))}
                  </div>
                )}
              </div>

              <button
                className="soft-btn soft-btn-outlined shrink-0"
                onClick={() => onWorkspaceOpenChange(!workspaceOpen)}
              >
                <FolderOpen size={13} />
                Workspace
                {workspace.trim() && <span className="pill ok !py-0">Active</span>}
              </button>

              <button
                className="icon-btn shrink-0"
                title="Save active query to Saved Queries"
                onClick={handleSaveCurrentQuery}
              >
                <Bookmark size={14} />
              </button>
            </div>

            <div className="flex shrink-0 items-center gap-1.5">
              {/* Stage Execution Mode */}
              <select
                className="nb-select"
                value={currentTabState.stageMode}
                onChange={(e) =>
                  updateTabState(activeTabId, (p) => ({
                    ...p,
                    stageMode: e.target.value as StageExecutionMode,
                  }))
                }
                aria-label="Stage Execution Mode"
                title="Distributed stage execution policy (auto / interactive pipelined / batch materialized)"
              >
                <option value="auto">Mode: auto</option>
                <option value="interactive">Mode: interactive</option>
                <option value="batch">Mode: batch</option>
              </select>

              {/* Limits Popover */}
              <div className="relative">
                <button
                  className="soft-btn soft-btn-outlined !px-2"
                  title="Per-query timeout, memory & scan byte limits"
                  onClick={(e) => {
                    e.stopPropagation();
                    setLimitsOpen((v) => !v);
                    setTemplatesOpen(false);
                  }}
                >
                  <SlidersHorizontal size={12} />
                  Limits
                  {activeLimitsCount > 0 && <span className="pill info !py-0">{activeLimitsCount}</span>}
                </button>
                {limitsOpen && (
                  <div
                    className="nb-modal absolute top-[calc(100%+6px)] right-0 z-30 flex w-[270px] flex-col gap-2.5 p-3"
                    onClick={(e) => e.stopPropagation()}
                  >
                    <div className="flex items-center justify-between">
                      <span className="mono text-[11px] font-bold uppercase">Per-Query Overrides</span>
                      <button
                        className="text-[11px] underline"
                        style={{ color: "var(--ink-3)" }}
                        onClick={() =>
                          updateTabState(activeTabId, (p) => ({ ...p, limits: { ...DEFAULT_LIMITS } }))
                        }
                      >
                        Reset
                      </button>
                    </div>
                    <label className="flex flex-col gap-1 text-[11.5px]">
                      <span style={{ color: "var(--ink-3)" }}>
                        Timeout (ms){sandbox?.default_timeout_ms ? ` · default ${fmtMs(sandbox.default_timeout_ms)}` : ""}
                      </span>
                      <input
                        className="nb-input mono !h-7 text-[11.5px]"
                        placeholder="e.g. 30000"
                        value={currentTabState.limits.timeoutMs}
                        onChange={(e) =>
                          updateTabState(activeTabId, (p) => ({
                            ...p,
                            limits: { ...p.limits, timeoutMs: e.target.value },
                          }))
                        }
                      />
                    </label>
                    <label className="flex flex-col gap-1 text-[11.5px]">
                      <span style={{ color: "var(--ink-3)" }}>
                        Memory limit{sandbox?.memory_limit_bytes ? ` · default ${fmtBytes(sandbox.memory_limit_bytes)}` : ""}
                      </span>
                      <input
                        className="nb-input mono !h-7 text-[11.5px]"
                        placeholder="e.g. 2 GiB"
                        value={currentTabState.limits.memoryLimit}
                        onChange={(e) =>
                          updateTabState(activeTabId, (p) => ({
                            ...p,
                            limits: { ...p.limits, memoryLimit: e.target.value },
                          }))
                        }
                      />
                    </label>
                    <label className="flex flex-col gap-1 text-[11.5px]">
                      <span style={{ color: "var(--ink-3)" }}>
                        Max scan bytes{sandbox?.default_max_scan_bytes ? ` · default ${fmtBytes(sandbox.default_max_scan_bytes)}` : ""}
                      </span>
                      <input
                        className="nb-input mono !h-7 text-[11.5px]"
                        placeholder="e.g. 10 GiB"
                        value={currentTabState.limits.maxScanBytes}
                        onChange={(e) =>
                          updateTabState(activeTabId, (p) => ({
                            ...p,
                            limits: { ...p.limits, maxScanBytes: e.target.value },
                          }))
                        }
                      />
                    </label>
                  </div>
                )}
              </div>

              <select
                className="nb-select"
                value={maxRows}
                onChange={(e) => setMaxRows(Number(e.target.value))}
                aria-label="Max Rows"
              >
                <option value={100}>100 rows</option>
                <option value={500}>500 rows</option>
                <option value={1000}>1,000 rows</option>
                <option value={5000}>5,000 rows</option>
              </select>

              <button
                className="soft-btn soft-btn-outlined"
                disabled={running}
                onClick={() => void executeQuery("explain")}
              >
                Explain
              </button>
              <button
                className="soft-btn soft-btn-outlined"
                disabled={running}
                onClick={() => void executeQuery("async")}
              >
                Async
              </button>

              {running ? (
                <button id="btn-cancel-sql" className="nb-btn nb-btn-danger" onClick={() => void handleCancel()}>
                  <Square size={12} fill="currentColor" />
                  Cancel
                </button>
              ) : (
                <button className="nb-btn nb-btn-run" onClick={() => void executeQuery("run")}>
                  <Play size={12} fill="currentColor" />
                  {runLabel}
                  <span className="mono text-[10px] opacity-75">⌘↵</span>
                </button>
              )}
            </div>
          </div>

          {/* Collapsible Workspace Drawer */}
          <details
            id="workspace-drawer"
            open={workspaceOpen}
            onToggle={(e) => onWorkspaceOpenChange((e.currentTarget as HTMLDetailsElement).open)}
            className={workspaceOpen ? "shrink-0" : "hidden"}
            style={{ background: "var(--bg)", borderBottom: "1px solid var(--border-soft)" }}
          >
            <summary className="hidden">Workspace</summary>
            <div className="flex flex-col gap-2 px-3.5 py-2.5">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex flex-wrap items-center gap-1.5">
                  <span className="mono text-[11px] font-bold uppercase" style={{ color: "var(--ink-2)" }}>
                    Ephemeral Tab Workspace DSL
                  </span>
                  {WORKSPACE_TEMPLATES.map((tpl) => (
                    <button
                      key={tpl.label}
                      className="pill cursor-pointer hover:opacity-80"
                      onClick={() => {
                        const prefix = workspace.trim() ? `${workspace.trimEnd()}\n` : "";
                        onWorkspaceChange(`${prefix}${tpl.dsl}`);
                      }}
                    >
                      {tpl.label}
                    </button>
                  ))}
                </div>
                <div className="flex items-center gap-2">
                  <span className={`pill ${wsStatus.tone}`}>{wsStatus.text}</span>
                  <button className="soft-btn soft-btn-outlined !h-6 !text-[11px]" onClick={() => void handleValidateWorkspace()}>
                    Validate
                  </button>
                  <button
                    className="soft-btn !h-6 !text-[11px]"
                    onClick={() => {
                      onWorkspaceChange("");
                      setWsStatus({ text: "Cleared", tone: "" });
                    }}
                  >
                    Clear
                  </button>
                </div>
              </div>
              <textarea
                id="workspace-input"
                className="nb-input mono !h-[96px] py-1.5 text-[12px]"
                placeholder='mount lake = iceberg("s3://bucket/warehouse")'
                value={workspace}
                onChange={(e) => onWorkspaceChange(e.target.value)}
              />
            </div>
          </details>

          {/* Auto-Detected $param Parameter Bar */}
          {detectedParams.length > 0 && (
            <div
              className="flex shrink-0 flex-wrap items-center gap-2 px-3 py-1.5"
              style={{ background: "var(--surface-subtle)", borderBottom: "1px solid var(--border-faint)" }}
            >
              <span className="mono text-[10.5px] font-bold uppercase" style={{ color: "var(--ink-3)" }}>
                Params
              </span>
              {detectedParams.map((name) => {
                const entry = currentTabState.params[name] ?? { raw: "", kind: "string" as ParamKind };
                return (
                  <div
                    key={name}
                    className="flex items-center gap-1 rounded px-1.5 py-0.5"
                    style={{ background: "var(--surface)", border: "1px solid var(--border-soft)" }}
                  >
                    <span className="mono text-[11px] font-bold" style={{ color: "var(--syn-fn)" }}>
                      ${name}
                    </span>
                    <select
                      className="mono bg-transparent text-[10.5px] outline-none"
                      style={{ color: "var(--ink-3)" }}
                      value={entry.kind}
                      onChange={(e) =>
                        updateTabState(activeTabId, (p) => ({
                          ...p,
                          params: {
                            ...p.params,
                            [name]: { ...entry, kind: e.target.value as ParamKind },
                          },
                        }))
                      }
                    >
                      <option value="string">str</option>
                      <option value="number">num</option>
                      <option value="boolean">bool</option>
                      <option value="json">json</option>
                    </select>
                    <input
                      className="mono w-[108px] bg-transparent text-[11.5px] outline-none"
                      style={{ color: "var(--ink)" }}
                      placeholder={entry.kind === "boolean" ? "true" : entry.kind === "number" ? "0" : "value"}
                      value={entry.raw}
                      onChange={(e) =>
                        updateTabState(activeTabId, (p) => ({
                          ...p,
                          params: {
                            ...p.params,
                            [name]: { ...entry, raw: e.target.value },
                          },
                        }))
                      }
                    />
                  </div>
                );
              })}
            </div>
          )}

          {/* CodeMirror 6 SQL Editor */}
          <div className="min-h-0 flex-1 overflow-hidden rounded-b-[5px]">
            <SqlEditor
              ref={editorRef}
              value={sql}
              onChange={onSqlChange}
              onRun={(forceAll) => void executeQuery("run", undefined, forceAll)}
              onSelectionChange={setSelection}
              catalog={catalog}
            />
          </div>
        </div>

        {/* Drag Resizer */}
        <div
          className={`split-handle ${draggingSplit ? "dragging" : ""}`}
          onMouseDown={() => setDraggingSplit(true)}
          title="Drag to resize editor and output"
        />

        {/* Bottom Output & White-Box Profile Dock Container */}
        <div className="nb-card min-h-0 flex-1">
          <div
            className="flex h-[40px] shrink-0 items-center justify-between gap-3 px-3.5"
            style={{ background: "var(--surface-subtle)", borderBottom: "1px solid var(--border-soft)" }}
          >
            <div className="flex h-full items-center gap-1">
              <button
                className={`tab-btn ${dockTab === "results" ? "active" : ""}`}
                onClick={() => updateTabState(activeTabId, (p) => ({ ...p, dockTab: "results" }))}
              >
                Results
                {activeJob && <span className="pill">{fmtNum(activeJob.total_rows)}</span>}
              </button>
              <button
                className={`tab-btn ${dockTab === "profile" ? "active" : ""}`}
                onClick={() => updateTabState(activeTabId, (p) => ({ ...p, dockTab: "profile" }))}
              >
                White-Box Profile DAG
              </button>
              <button
                className={`tab-btn ${dockTab === "rbo" ? "active" : ""}`}
                onClick={() => updateTabState(activeTabId, (p) => ({ ...p, dockTab: "rbo" }))}
              >
                RBO Rule Trace
                {activeJob?.rbo_trace && activeJob.rbo_trace.length > 0 && (
                  <span className="pill">{activeJob.rbo_trace.length}</span>
                )}
              </button>
              <button
                className={`tab-btn ${dockTab === "plans" ? "active" : ""}`}
                onClick={() => updateTabState(activeTabId, (p) => ({ ...p, dockTab: "plans" }))}
              >
                Logical / Physical Plans
              </button>
            </div>

            <div className="flex items-center gap-1.5">
              {running ? (
                <span className="pill info">
                  {activeJob?.progress?.phase || activeJob?.state || "RUNNING"} · {(elapsedMs / 1000).toFixed(1)}s
                  {activeJob?.progress?.bytes_scanned
                    ? ` · ${fmtBytes(activeJob.progress.bytes_scanned)}`
                    : ""}
                </span>
              ) : activeJob ? (
                <>
                  <span className={`pill ${statePillTone(activeJob.state)}`}>
                    #{activeJob.job_id} · {activeJob.state} · {fmtMs(activeJob.wall_ms)}
                  </span>
                  {activeJob.bytes_scanned > 0 && (
                    <span className="mono hidden text-[11.5px] xl:inline" style={{ color: "var(--ink-3)" }}>
                      {fmtBytes(activeJob.bytes_scanned)}
                    </span>
                  )}
                  {activeJob.routing_mode && (
                    <span className="pill accent">{activeJob.routing_mode}</span>
                  )}
                  {activeJob.stage_execution_mode && (
                    <span className="pill info">{String(activeJob.stage_execution_mode)}</span>
                  )}
                  {activeJob.state.toUpperCase() === "SUCCEEDED" && !activeJob.explain_text && (
                    <>
                      <button
                        id="export-csv"
                        className="soft-btn soft-btn-outlined !h-6 !px-2 !text-[11px]"
                        onClick={() => void handleExport("csv")}
                      >
                        <Download size={11} />
                        CSV
                      </button>
                      <button
                        id="export-jsonl"
                        className="soft-btn soft-btn-outlined !h-6 !px-2 !text-[11px]"
                        onClick={() => void handleExport("jsonl")}
                      >
                        <Download size={11} />
                        JSONL
                      </button>
                      <div className="relative">
                        <button
                          className="soft-btn soft-btn-outlined !h-6 !px-1.5 !text-[11px]"
                          onClick={(e) => {
                            e.stopPropagation();
                            setExportOpen((v) => !v);
                          }}
                        >
                          More
                          <ChevronDown size={11} />
                        </button>
                        {exportOpen && (
                          <div
                            className="nb-modal absolute top-[calc(100%+4px)] right-0 z-30 flex w-[160px] flex-col gap-0.5 p-1"
                            onClick={(e) => e.stopPropagation()}
                          >
                            <button
                              className="soft-btn justify-start !h-7 !text-[11.5px]"
                              onClick={() => {
                                setExportOpen(false);
                                void handleExport("tsv");
                              }}
                            >
                              <Download size={11} />
                              Download TSV
                            </button>
                            <button
                              className="soft-btn justify-start !h-7 !text-[11.5px]"
                              onClick={() => {
                                setExportOpen(false);
                                void handleExport("json");
                              }}
                            >
                              <Download size={11} />
                              Download JSON
                            </button>
                            {chunkData && (
                              <>
                                <button
                                  className="soft-btn justify-start !h-7 !text-[11.5px]"
                                  onClick={() => {
                                    setExportOpen(false);
                                    const md = rowsToMarkdown(
                                      activeJob.schema,
                                      filteredAndSortedRows.map((x) => x.row),
                                    );
                                    navigator.clipboard?.writeText(md).catch(() => {});
                                    onToast("Copied table as Markdown");
                                  }}
                                >
                                  <Copy size={11} />
                                  Copy Markdown
                                </button>
                                <button
                                  className="soft-btn justify-start !h-7 !text-[11.5px]"
                                  onClick={() => {
                                    setExportOpen(false);
                                    const tsv = rowsToTsv(
                                      activeJob.schema,
                                      filteredAndSortedRows.map((x) => x.row),
                                    );
                                    navigator.clipboard?.writeText(tsv).catch(() => {});
                                    onToast("Copied table as TSV");
                                  }}
                                >
                                  <Copy size={11} />
                                  Copy TSV
                                </button>
                              </>
                            )}
                          </div>
                        )}
                      </div>
                    </>
                  )}
                </>
              ) : (
                <span className="pill">IDLE</span>
              )}
            </div>
          </div>

          <div className="min-h-0 flex-1 overflow-auto">
            {dockTab === "results" && (
              <div className="flex h-full flex-col">
                {/* Live Running Progress Banner */}
                {running && (
                  <div
                    className="mx-3 mt-3 flex flex-col gap-2 rounded px-3.5 py-2.5 text-[12px]"
                    style={{
                      background: "var(--info-soft)",
                      color: "var(--info-text)",
                      border: "1px solid var(--info)",
                    }}
                  >
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <div className="flex flex-wrap items-center gap-2 font-bold">
                        <span>{prog?.phase || activeJob?.state || "RUNNING"}</span>
                        <span className="mono">{(elapsedMs / 1000).toFixed(1)}s</span>
                        {prog && prog.total_stages > 0 && (
                          <span className="mono">
                            · Stage {prog.current_stage}/{prog.total_stages}
                          </span>
                        )}
                        {prog && prog.active_workers > 0 && (
                          <span className="mono">· {prog.active_workers} workers</span>
                        )}
                      </div>
                      <div className="mono flex flex-wrap items-center gap-2 text-[11px]">
                        {prog && prog.bytes_scanned > 0 && (
                          <span>
                            Scan {fmtBytes(prog.bytes_scanned)}
                            {prog.estimated_scan_bytes > 0 ? ` / ~${fmtBytes(prog.estimated_scan_bytes)}` : ""}
                          </span>
                        )}
                        {prog && prog.rows_scanned > 0 && <span>· {fmtNum(prog.rows_scanned)} rows</span>}
                        {prog && prog.spilled_bytes > 0 && (
                          <span className="pill warn">Spill {fmtBytes(prog.spilled_bytes)}</span>
                        )}
                      </div>
                    </div>
                    {splitPct != null && (
                      <div className="flex items-center gap-2">
                        <div className="bar-track flex-1" style={{ height: 6 }}>
                          <div className="bar-seg" style={{ width: `${splitPct}%`, background: "var(--info)" }} />
                        </div>
                        <span className="mono text-[10.5px] font-bold">
                          {prog?.splits_done}/{prog?.splits_total} splits ({splitPct}%)
                        </span>
                      </div>
                    )}
                  </div>
                )}

                {runError && (
                  <div
                    className="mono m-3 rounded px-3.5 py-2.5 text-[12px]"
                    style={{
                      background: "var(--err-soft)",
                      color: "var(--err-text)",
                      border: "1px solid var(--err)",
                    }}
                  >
                    {runError}
                  </div>
                )}

                {activeJob?.sink_summary && (
                  <div
                    className="mx-3 mt-3 flex flex-wrap items-center gap-3 rounded px-3.5 py-2 text-[12px]"
                    style={{ background: "var(--ok-soft)", color: "var(--ok-text)" }}
                  >
                    <strong>Sink Committed</strong>
                    {activeJob.sink_summary.location && (
                      <span className="mono">{activeJob.sink_summary.location}</span>
                    )}
                    {activeJob.sink_summary.rows_written != null && (
                      <span className="mono">{fmtNum(activeJob.sink_summary.rows_written)} rows</span>
                    )}
                    {activeJob.sink_summary.bytes_written != null && (
                      <span className="mono">{fmtBytes(activeJob.sink_summary.bytes_written)}</span>
                    )}
                  </div>
                )}

                {activeJob?.explain_text ? (
                  <div className="p-3.5">
                    <HighlightedPlan text={activeJob.explain_text} />
                  </div>
                ) : chunkData && activeJob ? (
                  <>
                    {/* Truncation Warning Banner */}
                    {isTruncated && (
                      <div
                        className="flex flex-wrap items-center justify-between gap-2 px-3.5 py-1.5 text-[11.5px]"
                        style={{
                          background: "var(--warn-soft)",
                          color: "var(--warn-text)",
                          borderBottom: "1px solid var(--border-faint)",
                        }}
                      >
                        <span className="mono">
                          Showing {fmtNum(chunkData.rows.length)} of {fmtNum(activeJob.total_rows)} total rows in this preview chunk.
                        </span>
                        <div className="flex items-center gap-1.5">
                          {maxRows < 5000 && (
                            <button
                              className="soft-btn soft-btn-outlined !h-6 !px-2 !text-[11px]"
                              onClick={() => {
                                setMaxRows(5000);
                                void loadChunk(activeTabId, activeJob, chunkIndex, 5000);
                              }}
                            >
                              Load 5,000
                            </button>
                          )}
                          <button
                            className="soft-btn soft-btn-outlined !h-6 !px-2 !text-[11px]"
                            onClick={() => void handleExport("csv")}
                          >
                            Export Full CSV
                          </button>
                        </div>
                      </div>
                    )}

                    {/* Result Grid Controls (Client Filter + Column Stats Toggle) */}
                    {chunkData.rows.length > 0 && (
                      <div
                        className="flex shrink-0 flex-wrap items-center justify-between gap-2 px-3 py-1.5"
                        style={{ background: "var(--bg)", borderBottom: "1px solid var(--border-faint)" }}
                      >
                        <div className="flex items-center gap-2">
                          <input
                            className="nb-input !h-6 w-[220px] !text-[11.5px]"
                            placeholder="Filter rows in chunk..."
                            value={rowFilter}
                            onChange={(e) =>
                              updateTabState(activeTabId, (p) => ({ ...p, rowFilter: e.target.value }))
                            }
                          />
                          {rowFilter.trim() && (
                            <span className="mono text-[11px]" style={{ color: "var(--ink-3)" }}>
                              {fmtNum(filteredAndSortedRows.length)} / {fmtNum(chunkData.rows.length)} matched
                            </span>
                          )}
                        </div>
                        <div className="flex items-center gap-1.5">
                          <button
                            className={`soft-btn soft-btn-outlined !h-6 !px-2 !text-[11px] ${showColStats ? "font-bold" : ""}`}
                            style={
                              showColStats
                                ? { background: "var(--ink)", color: "var(--surface)", borderColor: "var(--ink)" }
                                : undefined
                            }
                            onClick={() =>
                              updateTabState(activeTabId, (p) => ({ ...p, showColStats: !p.showColStats }))
                            }
                          >
                            <BarChart2 size={11} />
                            Column Stats
                          </button>
                        </div>
                      </div>
                    )}

                    <div className="flex min-h-0 flex-1 overflow-hidden">
                      <div className="min-w-0 flex-1 overflow-auto">
                        {filteredAndSortedRows.length === 0 ? (
                          <div className="p-6 text-center text-[12.5px]" style={{ color: "var(--ink-3)" }}>
                            {chunkData.rows.length === 0
                              ? "Query succeeded with 0 rows returned."
                              : "No rows match the current filter."}
                          </div>
                        ) : (
                          <table className="goose-table">
                            <thead>
                              <tr>
                                <th className="w-[44px] text-right">#</th>
                                {activeJob.schema.map((col, idx) => (
                                  <th
                                    key={idx}
                                    className="cursor-pointer select-none hover:text-[var(--ink)]"
                                    onClick={() => toggleSort(idx)}
                                    title="Click to sort column"
                                  >
                                    <span className="inline-flex items-center gap-1">
                                      {col.name}
                                      <span className="font-normal lowercase opacity-65">
                                        {col.data_type}
                                      </span>
                                      {sortCol?.idx === idx &&
                                        (sortCol.dir === "asc" ? <ArrowUp size={11} /> : <ArrowDown size={11} />)}
                                    </span>
                                  </th>
                                ))}
                              </tr>
                              {showColStats && colStats && (
                                <tr>
                                  <th className="!py-1 text-right !text-[9.5px] font-normal">stats</th>
                                  {colStats.map((st, idx) => (
                                    <th
                                      key={idx}
                                      className="mono !py-1 !text-[9.5px] font-normal normal-case tracking-normal"
                                      style={{ color: "var(--ink-3)" }}
                                    >
                                      <div>
                                        {fmtNum(st.distinct)} uniq · {st.nullPct.toFixed(0)}% null
                                      </div>
                                      {st.min !== undefined && (
                                        <div className="truncate opacity-80">
                                          {st.min} .. {st.max}
                                          {st.avg !== undefined ? ` (μ ${st.avg.toFixed(1)})` : ""}
                                        </div>
                                      )}
                                    </th>
                                  ))}
                                </tr>
                              )}
                            </thead>
                            <tbody>
                              {filteredAndSortedRows.map(({ row, origIdx }, rIdx) => (
                                <tr key={rIdx}>
                                  <td
                                    className="mono num w-[44px] text-[10.5px]"
                                    style={{ color: "var(--ink-muted)" }}
                                  >
                                    {origIdx + 1}
                                  </td>
                                  {row.map((cell, cIdx) => {
                                    const f = formatCell(cell);
                                    const col = activeJob.schema[cIdx];
                                    const isSelected =
                                      selectedCell?.rowIdx === origIdx && selectedCell?.colIdx === cIdx;
                                    return (
                                      <td
                                        key={cIdx}
                                        className={`mono cursor-pointer ${f.kind === "num" ? "num" : ""}`}
                                        style={{
                                          color: f.kind === "null" ? "var(--ink-muted)" : "var(--ink)",
                                          outline: isSelected ? "2px solid var(--border)" : undefined,
                                          background: isSelected ? "var(--accent-soft)" : undefined,
                                        }}
                                        title="Click to inspect cell; double-click to copy"
                                        onClick={() =>
                                          updateTabState(activeTabId, (p) => ({
                                            ...p,
                                            selectedCell: isSelected
                                              ? null
                                              : {
                                                  rowIdx: origIdx,
                                                  colIdx: cIdx,
                                                  colName: col?.name ?? `col_${cIdx}`,
                                                  colType: col?.data_type ?? "unknown",
                                                  raw: cell,
                                                },
                                          }))
                                        }
                                        onDoubleClick={() => {
                                          navigator.clipboard?.writeText(f.text).catch(() => {});
                                          onToast(`Copied "${f.text.slice(0, 32)}"`);
                                        }}
                                      >
                                        {f.kind === "null" ? (
                                          <span className="italic">NULL</span>
                                        ) : f.kind === "bool" ? (
                                          <span className="pill">{f.text}</span>
                                        ) : f.kind === "json" ? (
                                          <span className="pill info max-w-[320px] truncate">{f.text}</span>
                                        ) : (
                                          <span className="block max-w-[360px] truncate">{f.text}</span>
                                        )}
                                      </td>
                                    );
                                  })}
                                </tr>
                              ))}
                            </tbody>
                          </table>
                        )}
                      </div>

                      {/* Cell Detail Inspector Drawer */}
                      {selectedCell && (
                        <aside
                          className="flex w-[320px] shrink-0 flex-col overflow-hidden"
                          style={{
                            background: "var(--surface-subtle)",
                            borderLeft: "1px solid var(--border-soft)",
                          }}
                        >
                          <div
                            className="flex items-center justify-between gap-2 px-3 py-2"
                            style={{ borderBottom: "1px solid var(--border-faint)" }}
                          >
                            <div className="min-w-0">
                              <div className="mono truncate text-[12px] font-bold">
                                {selectedCell.colName}
                              </div>
                              <div className="mono text-[10.5px]" style={{ color: "var(--ink-3)" }}>
                                row #{selectedCell.rowIdx + 1} · {selectedCell.colType}
                              </div>
                            </div>
                            <button
                              className="icon-btn !h-6 !w-6"
                              onClick={() =>
                                updateTabState(activeTabId, (p) => ({ ...p, selectedCell: null }))
                              }
                            >
                              <X size={13} />
                            </button>
                          </div>
                          {(() => {
                            const raw = selectedCell.raw;
                            const rawText =
                              raw === null || raw === undefined
                                ? "NULL"
                                : typeof raw === "object"
                                  ? JSON.stringify(raw)
                                  : String(raw);
                            let pretty: string | null = null;
                            if (typeof raw === "object" && raw !== null) {
                              pretty = JSON.stringify(raw, null, 2);
                            } else if (
                              typeof raw === "string" &&
                              (raw.startsWith("{") || raw.startsWith("["))
                            ) {
                              try {
                                pretty = JSON.stringify(JSON.parse(raw), null, 2);
                              } catch {
                                pretty = null;
                              }
                            }
                            const display = pretty ?? rawText;
                            return (
                              <div className="flex min-h-0 flex-1 flex-col gap-2 p-3">
                                <pre
                                  className="plan-pre min-h-0 flex-1 overflow-auto !whitespace-pre-wrap !break-all !text-[11.5px]"
                                >
                                  {display}
                                </pre>
                                <div className="flex items-center justify-between gap-2">
                                  <span className="mono text-[10.5px]" style={{ color: "var(--ink-3)" }}>
                                    {fmtNum(rawText.length)} chars
                                  </span>
                                  <div className="flex items-center gap-1.5">
                                    <button
                                      className="soft-btn soft-btn-outlined !h-6 !px-2 !text-[11px]"
                                      onClick={() => {
                                        navigator.clipboard?.writeText(rawText).catch(() => {});
                                        onToast("Copied raw value");
                                      }}
                                    >
                                      <Copy size={10} />
                                      Raw
                                    </button>
                                    {pretty && (
                                      <button
                                        className="soft-btn soft-btn-outlined !h-6 !px-2 !text-[11px]"
                                        onClick={() => {
                                          navigator.clipboard?.writeText(pretty!).catch(() => {});
                                          onToast("Copied formatted JSON");
                                        }}
                                      >
                                        <Copy size={10} />
                                        JSON
                                      </button>
                                    )}
                                  </div>
                                </div>
                              </div>
                            );
                          })()}
                        </aside>
                      )}
                    </div>

                    <div
                      className="flex h-[36px] shrink-0 items-center justify-between px-3.5 text-[12px]"
                      style={{
                        background: "var(--surface-subtle)",
                        borderTop: "1px solid var(--border-soft)",
                        color: "var(--ink-3)",
                      }}
                    >
                      <span className="mono truncate">
                        Showing {fmtNum(filteredAndSortedRows.length)} rows (chunk {chunkIndex + 1} /{" "}
                        {Math.max(1, chunkCount)} · total {fmtNum(activeJob.total_rows)})
                        {activeJob.result?.expires_at_ms
                          ? ` · expires ${new Date(activeJob.result.expires_at_ms).toLocaleTimeString()}`
                          : ""}
                      </span>
                      {chunkCount >= 2 && (
                        <div className="flex shrink-0 items-center gap-1.5">
                          <button
                            className="soft-btn soft-btn-outlined !h-6 !text-[11px]"
                            disabled={chunkIndex <= 0}
                            onClick={() => void loadChunk(activeTabId, activeJob, chunkIndex - 1, maxRows)}
                          >
                            ‹ Previous chunk
                          </button>
                          <button
                            className="soft-btn soft-btn-outlined !h-6 !text-[11px]"
                            disabled={chunkIndex + 1 >= chunkCount}
                            onClick={() => void loadChunk(activeTabId, activeJob, chunkIndex + 1, maxRows)}
                          >
                            Next chunk ›
                          </button>
                        </div>
                      )}
                    </div>
                  </>
                ) : activeJob && !runError && !running ? (
                  <div className="flex flex-1 flex-col items-center justify-center gap-2.5 p-8 text-center">
                    <div className="text-[13px] font-semibold" style={{ color: "var(--ink-2)" }}>
                      Loaded Job #{activeJob.job_id} ({activeJob.state})
                    </div>
                    <div className="text-[12px]" style={{ color: "var(--ink-3)" }}>
                      Inspect its <strong>White-Box Profile DAG</strong> / <strong>Plans</strong> directly, or fetch its result rows below.
                    </div>
                    {activeJob.state.toUpperCase() === "SUCCEEDED" && (
                      <button
                        className="nb-btn nb-btn-sm"
                        onClick={() => void loadChunk(activeTabId, activeJob, 0, maxRows)}
                      >
                        Load Result Rows
                      </button>
                    )}
                  </div>
                ) : !runError && !running ? (
                  <div className="flex flex-1 flex-col items-center justify-center gap-2 p-8 text-center">
                    <div className="text-[13px] font-semibold" style={{ color: "var(--ink-2)" }}>
                      Ready to execute
                    </div>
                    <div className="text-[12px]" style={{ color: "var(--ink-3)" }}>
                      Press <span className="pill">⌘/Ctrl + Enter</span> to run the active statement or selection, or{" "}
                      <span className="pill">⇧⌘/Ctrl + Enter</span> to run the entire worksheet.
                    </div>
                  </div>
                ) : null}
              </div>
            )}

            {dockTab === "profile" && (
              <ProfileDag profile={activeJob?.profile} job={activeJob} running={running} />
            )}
            {dockTab === "rbo" && <RboTraceView trace={activeJob?.rbo_trace} />}
            {dockTab === "plans" && (
              <PlansTabs
                logical={activeJob?.logical_plan}
                optimized={activeJob?.optimized_plan}
                physical={activeJob?.physical_plan}
              />
            )}
          </div>
        </div>
      </div>
    </section>
  );
}
