import { Search } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { quoteIdent } from "../lib/format";
import type { CatalogView, PageId, Palette } from "../types";

interface CommandItem {
  id: string;
  label: string;
  category: string;
  run: () => void;
}

interface CommandPaletteProps {
  open: boolean;
  onClose: () => void;
  catalog: CatalogView | null;
  onNavigate: (page: PageId) => void;
  onSetPalette: (palette: Palette) => void;
  onRefresh: () => void;
  onOpenWorkspace: () => void;
  onQueryTable: (sql: string) => void;
}

export function CommandPalette({
  open,
  onClose,
  catalog,
  onNavigate,
  onSetPalette,
  onRefresh,
  onOpenWorkspace,
  onQueryTable,
}: CommandPaletteProps) {
  const [query, setQuery] = useState("");
  const [selectedIdx, setSelectedIdx] = useState(0);
  const inputRef = useRef<HTMLInputElement | null>(null);

  useEffect(() => {
    if (open) {
      setQuery("");
      setSelectedIdx(0);
      setTimeout(() => inputRef.current?.focus(), 0);
    }
  }, [open]);

  const items = useMemo<CommandItem[]>(() => {
    const base: CommandItem[] = [
      { id: "p-overview", label: "Overview", category: "Page", run: () => onNavigate("overview") },
      { id: "p-sql", label: "SQL Studio", category: "Page", run: () => onNavigate("sql") },
      { id: "p-jobs", label: "Jobs & Batch", category: "Page", run: () => onNavigate("jobs") },
      { id: "p-sources", label: "Data Sources", category: "Page", run: () => onNavigate("sources") },
      { id: "p-cluster", label: "Cluster", category: "Page", run: () => onNavigate("cluster") },
      { id: "p-cache", label: "Cache", category: "Page", run: () => onNavigate("cache") },
      { id: "a-ws", label: "Open Workspace Mounts", category: "Action", run: onOpenWorkspace },
      { id: "a-ref", label: "Refresh All", category: "Action", run: onRefresh },
      { id: "t-paper", label: "Palette: Paper", category: "Theme", run: () => onSetPalette("paper") },
      { id: "t-slate", label: "Palette: Slate", category: "Theme", run: () => onSetPalette("slate") },
      { id: "t-dark", label: "Palette: Dark", category: "Theme", run: () => onSetPalette("dark") },
    ];
    const tableNames = new Set<string>();
    if (catalog) {
      for (const t of catalog.tables) tableNames.add(t.name);
      for (const [ns, members] of Object.entries(catalog.catalogs || {})) {
        for (const m of members) tableNames.add(m.includes(".") ? m : `${ns}.${m}`);
      }
    }
    for (const name of tableNames) {
      base.push({
        id: `tbl-${name}`,
        label: `Query table: ${name}`,
        category: "Table",
        run: () => onQueryTable(`SELECT *\nFROM ${quoteIdent(name)}\nLIMIT 25;`),
      });
    }
    return base;
  }, [catalog, onNavigate, onOpenWorkspace, onQueryTable, onRefresh, onSetPalette]);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return items;
    return items.filter(
      (it) => it.label.toLowerCase().includes(q) || it.category.toLowerCase().includes(q),
    );
  }, [items, query]);

  useEffect(() => {
    setSelectedIdx(0);
  }, [query]);

  if (!open) return null;

  function runSelected(idx: number) {
    const target = filtered[idx];
    if (!target) return;
    target.run();
    onClose();
  }

  return (
    <div
      id="cmdk-modal"
      className="fixed inset-0 z-50 flex items-start justify-center pt-[12vh]"
      style={{ background: "rgba(15, 23, 42, 0.45)", backdropFilter: "blur(2px)" }}
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className="nb-modal w-[520px] max-w-[92vw]">
        <div
          className="flex items-center gap-2.5 px-3.5 py-3"
          style={{ borderBottom: "1px solid var(--border-soft)" }}
        >
          <Search size={15} style={{ color: "var(--ink-muted)" }} />
          <input
            ref={inputRef}
            id="cmdk-input"
            className="flex-1 bg-transparent text-[13.5px] outline-none"
            placeholder="Jump to page, table, or theme..."
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") {
                e.preventDefault();
                onClose();
              } else if (e.key === "ArrowDown") {
                e.preventDefault();
                setSelectedIdx((i) => Math.min(filtered.length - 1, i + 1));
              } else if (e.key === "ArrowUp") {
                e.preventDefault();
                setSelectedIdx((i) => Math.max(0, i - 1));
              } else if (e.key === "Enter") {
                e.preventDefault();
                runSelected(selectedIdx);
              }
            }}
          />
          <span className="pill">ESC</span>
        </div>
        <div id="cmdk-list" className="max-h-[320px] overflow-y-auto p-1.5">
          {filtered.length === 0 ? (
            <div className="p-4 text-center text-[12px]" style={{ color: "var(--ink-3)" }}>
              No matching commands.
            </div>
          ) : (
            filtered.map((item, idx) => (
              <button
                key={item.id}
                className="flex w-full items-center justify-between rounded px-2.5 py-2 text-left text-[12.5px]"
                style={{
                  background: idx === selectedIdx ? "var(--surface-hover)" : "transparent",
                  color: idx === selectedIdx ? "var(--ink)" : "var(--ink-2)",
                  fontWeight: idx === selectedIdx ? 650 : 500,
                }}
                onMouseEnter={() => setSelectedIdx(idx)}
                onClick={() => runSelected(idx)}
              >
                <span className="truncate">{item.label}</span>
                <span className="pill">{item.category}</span>
              </button>
            ))
          )}
        </div>
      </div>
    </div>
  );
}
