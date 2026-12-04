import { ChevronDown, ChevronRight, Clock, FolderOpen } from "lucide-react";
import { type ReactNode, useEffect, useMemo, useState } from "react";
import { api } from "../api";
import { fmtBytes, fmtNum, quoteIdent } from "../lib/format";
import type { CatalogView, TableMaintenanceReport, TableRecord } from "../types";

interface SourcesPageProps {
  catalog: CatalogView | null;
  authEpoch: number;
  refreshControl: ReactNode;
  onOpenWorkspace: () => void;
  onQuerySql: (sql: string) => void;
}

interface SourceEntry {
  name: string;
  namespace: string;
  shortName: string;
  kind: string;
  record?: TableRecord;
}

const FORMAT_FILTERS = ["ALL", "ICEBERG", "BRISK", "PARQUET", "SAMPLE"] as const;

export function SourcesPage({ catalog, authEpoch, refreshControl, onOpenWorkspace, onQuerySql }: SourcesPageProps) {
  const [search, setSearch] = useState("");
  const [formatFilter, setFormatFilter] = useState<(typeof FORMAT_FILTERS)[number]>("ALL");
  const [selectedName, setSelectedName] = useState<string | null>(null);
  const [maint, setMaint] = useState<TableMaintenanceReport | null>(null);
  const [maintLoading, setMaintLoading] = useState(false);
  const [maintError, setMaintError] = useState<string | null>(null);
  const [expandedSnap, setExpandedSnap] = useState<number | null>(null);
  const [filesOpen, setFilesOpen] = useState(false);

  const entries = useMemo<SourceEntry[]>(() => {
    const out: SourceEntry[] = [];
    const seen = new Set<string>();
    const pushEntry = (fq: string, kind: string, record?: TableRecord) => {
      if (seen.has(fq)) return;
      seen.add(fq);
      const parts = fq.split(".");
      const namespace = parts.length > 1 ? parts.slice(0, -1).join(".") : "default";
      const shortName = parts[parts.length - 1] ?? fq;
      out.push({ name: fq, namespace, shortName, kind, record });
    };

    if (catalog) {
      for (const t of catalog.tables) {
        const fq = t.namespace && !t.name.includes(".") ? `${t.namespace}.${t.name}` : t.name;
        pushEntry(fq, t.kind, t);
      }
      for (const [catName, members] of Object.entries(catalog.catalogs || {})) {
        for (const m of members) {
          const fq = m.includes(".") ? m : `${catName}.${m}`;
          pushEntry(fq, catName === "sample" ? "sample" : "mount");
        }
      }
    }

    const q = search.trim().toLowerCase();
    return out.filter((e) => {
      if (formatFilter !== "ALL" && e.kind.toUpperCase() !== formatFilter) return false;
      if (!q) return true;
      return (
        e.name.toLowerCase().includes(q) ||
        e.kind.toLowerCase().includes(q) ||
        (e.record?.location?.toLowerCase().includes(q) ?? false)
      );
    });
  }, [catalog, search, formatFilter]);

  const groupedEntries = useMemo(() => {
    const map = new Map<string, SourceEntry[]>();
    for (const e of entries) {
      const list = map.get(e.namespace) ?? [];
      list.push(e);
      map.set(e.namespace, list);
    }
    return Array.from(map.entries());
  }, [entries]);

  const active = useMemo(() => {
    if (selectedName) {
      const found = entries.find((e) => e.name === selectedName);
      if (found) return found;
    }
    return entries[0] ?? null;
  }, [entries, selectedName]);

  useEffect(() => {
    setMaint(null);
    setMaintError(null);
    setExpandedSnap(null);
    setFilesOpen(false);
    if (!active || active.kind === "sample" || !active.record) return;
    const ctrl = new AbortController();
    setMaintLoading(true);
    api
      .tableMaintenance(active.record.name, ctrl.signal)
      .then((res) => {
        if (!ctrl.signal.aborted) setMaint(res);
      })
      .catch((err) => {
        if (!ctrl.signal.aborted) setMaintError(err instanceof Error ? err.message : "Unavailable");
      })
      .finally(() => {
        if (!ctrl.signal.aborted) setMaintLoading(false);
      });
    return () => ctrl.abort();
  }, [active?.name, authEpoch]);

  const canOptimize = active && (active.kind === "iceberg" || active.kind === "brisk");

  return (
    <section id="page-sources" className="nb-page-scroll">
      <div className="nb-page-inner">
        <div className="nb-toolbar-strip">
          <div className="flex min-w-0 flex-1 flex-wrap items-center gap-2.5">
            <input
              className="nb-input max-w-[300px]"
              placeholder="Search tables, namespaces, paths..."
              value={search}
              onChange={(e) => setSearch(e.target.value)}
            />
            <div className="nb-seg flex-wrap">
              {FORMAT_FILTERS.map((fmt) => (
                <button
                  key={fmt}
                  className={formatFilter === fmt ? "active" : ""}
                  onClick={() => setFormatFilter(fmt)}
                >
                  {fmt}
                </button>
              ))}
            </div>
            <span className="pill">{fmtNum(entries.length)} tables</span>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <button className="nb-btn nb-btn-sm shrink-0" onClick={onOpenWorkspace}>
              <FolderOpen size={13} />
              Open workspace
            </button>
            {refreshControl}
          </div>
        </div>

        <div className="nb-split-master">
          <div className="nb-card">
            <div className="nb-card-head">
              <div className="text-[13px] font-bold">Registered Tables &amp; Mounts</div>
              <span className="pill shrink-0">
                {fmtNum(groupedEntries.length)} namespaces · {fmtNum(entries.length)} tables
              </span>
            </div>
            <div className="nb-scroll-body flex-1">
              <table className="brisk-table">
                <thead>
                  <tr>
                    <th>Table</th>
                    <th>Format</th>
                    <th className="num">Est. Rows</th>
                    <th className="num">Size</th>
                    <th className="text-right">Action</th>
                  </tr>
                </thead>
                <tbody>
                  {entries.length === 0 ? (
                    <tr>
                      <td colSpan={5} className="py-8 text-center" style={{ color: "var(--ink-3)" }}>
                        No tables match this filter. Open workspace to declare mounts.
                      </td>
                    </tr>
                  ) : (
                    groupedEntries.flatMap(([ns, list]) => [
                      <tr key={`ns-${ns}`} style={{ background: "var(--surface-subtle)" }}>
                        <td
                          colSpan={5}
                          className="mono !py-1.5 text-[10.5px] font-bold uppercase tracking-wider"
                          style={{ color: "var(--ink-3)" }}
                        >
                          {ns} ({list.length})
                        </td>
                      </tr>,
                      ...list.map((e) => (
                        <tr
                          key={e.name}
                          className={`cursor-pointer ${active?.name === e.name ? "selected" : ""}`}
                          onClick={() => setSelectedName(e.name)}
                        >
                          <td className="mono font-semibold" style={{ color: "var(--ink)" }}>
                            <div>{e.shortName}</div>
                            {e.record?.partition_by && e.record.partition_by.length > 0 && (
                              <div className="text-[10px] font-normal" style={{ color: "var(--ink-3)" }}>
                                partitioned by {e.record.partition_by.join(", ")}
                              </div>
                            )}
                          </td>
                          <td>
                            <span
                              className={`pill ${
                                e.kind === "iceberg" ? "info" : e.kind === "brisk" ? "accent" : ""
                              }`}
                            >
                              {e.kind.toUpperCase()}
                            </span>
                          </td>
                          <td className="mono num">{fmtNum(e.record?.estimated_rows)}</td>
                          <td className="mono num">{fmtBytes(e.record?.estimated_bytes)}</td>
                          <td className="text-right">
                            <button
                              className="soft-btn soft-btn-outlined !h-6 !px-2 !text-[11px]"
                              onClick={(ev) => {
                                ev.stopPropagation();
                                onQuerySql(`SELECT *\nFROM ${quoteIdent(e.name)}\nLIMIT 100;`);
                              }}
                            >
                              Preview
                            </button>
                          </td>
                        </tr>
                      )),
                    ])
                  )}
                </tbody>
              </table>
            </div>
          </div>

          <div className="nb-card">
            {active ? (
              <>
                <div className="nb-card-head flex-wrap">
                  <div className="min-w-0">
                    <div className="mono truncate text-[13px] font-extrabold">{active.name}</div>
                    <div className="mono flex flex-wrap items-center gap-1.5 text-[11px]" style={{ color: "var(--ink-3)" }}>
                      <span>{active.kind.toUpperCase()}</span>
                      <span>·</span>
                      <span>{fmtNum(active.record?.estimated_rows)} rows</span>
                      <span>·</span>
                      <span>{fmtBytes(active.record?.estimated_bytes)}</span>
                      {active.record?.format_version != null && (
                        <>
                          <span>·</span>
                          <span>v{active.record.format_version}</span>
                        </>
                      )}
                    </div>
                  </div>
                  <div className="flex flex-wrap shrink-0 items-center gap-1.5">
                    <button
                      className="nb-btn nb-btn-sm nb-btn-run"
                      onClick={() => onQuerySql(`SELECT *\nFROM ${quoteIdent(active.name)}\nLIMIT 100;`)}
                    >
                      Preview 100
                    </button>
                    <button
                      className="nb-btn nb-btn-sm"
                      onClick={() => onQuerySql(`SUMMARIZE ${quoteIdent(active.name)};`)}
                    >
                      Summarize
                    </button>
                    <button
                      className="nb-btn nb-btn-sm"
                      onClick={() => onQuerySql(`DESCRIBE ${quoteIdent(active.name)};`)}
                    >
                      Describe
                    </button>
                    <button
                      className="nb-btn nb-btn-sm"
                      onClick={() => onQuerySql(`SELECT COUNT(*) AS row_count\nFROM ${quoteIdent(active.name)};`)}
                    >
                      Count
                    </button>
                    {canOptimize && (
                      <button
                        className="nb-btn nb-btn-sm"
                        onClick={() =>
                          onQuerySql(
                            active.kind === "iceberg"
                              ? `OPTIMIZE TABLE ${quoteIdent(active.name)} (DATA, MANIFESTS);`
                              : `OPTIMIZE TABLE ${quoteIdent(active.name)};`,
                          )
                        }
                      >
                        Optimize
                      </button>
                    )}
                  </div>
                </div>

                <div className="nb-scroll-body flex flex-1 flex-col gap-4 p-4">
                  {(active.record?.location || (active.record?.partition_by?.length ?? 0) > 0) && (
                    <div className="flex flex-col gap-1.5 rounded p-2.5 text-[11.5px]" style={{ background: "var(--surface-subtle)" }}>
                      {active.record?.location && (
                        <div className="mono break-all" style={{ color: "var(--ink-2)" }}>
                          <span style={{ color: "var(--ink-3)" }}>Location: </span>
                          {active.record.location}
                        </div>
                      )}
                      {active.record?.partition_by && active.record.partition_by.length > 0 && (
                        <div className="flex flex-wrap items-center gap-1.5">
                          <span className="mono text-[11px]" style={{ color: "var(--ink-3)" }}>
                            Partition keys:
                          </span>
                          {active.record.partition_by.map((pk) => (
                            <span key={pk} className="pill">
                              {pk}
                            </span>
                          ))}
                        </div>
                      )}
                    </div>
                  )}

                  {active.record && active.record.schema_fields.length > 0 ? (
                    <div>
                      <div className="mb-2 text-[12px] font-bold">
                        Schema ({active.record.schema_fields.length} columns)
                      </div>
                      <div className="overflow-hidden rounded" style={{ border: "1px solid var(--border-soft)" }}>
                        <table className="brisk-table">
                          <thead>
                            <tr>
                              <th>Column</th>
                              <th>Type</th>
                              <th>Nullability</th>
                            </tr>
                          </thead>
                          <tbody>
                            {active.record.schema_fields.map((f, idx) => (
                              <tr key={idx}>
                                <td className="mono font-semibold" style={{ color: "var(--ink)" }}>{f.name}</td>
                                <td className="mono" style={{ color: "var(--syn-fn)" }}>{f.data_type}</td>
                                <td>
                                  <span className={`pill ${f.nullable ? "" : "ok"}`}>
                                    {f.nullable ? "nullable" : "not null"}
                                  </span>
                                </td>
                              </tr>
                            ))}
                          </tbody>
                        </table>
                      </div>
                    </div>
                  ) : (
                    <div className="text-[12px]" style={{ color: "var(--ink-3)" }}>
                      Run a query or <code>DESCRIBE {quoteIdent(active.name)}</code> to inspect schema columns.
                    </div>
                  )}

                  {maintLoading && (
                    <div className="text-[12px]" style={{ color: "var(--ink-3)" }}>
                      Inspecting file &amp; snapshot maintenance diagnostics...
                    </div>
                  )}
                  {maintError && (
                    <div className="text-[12px]" style={{ color: "var(--ink-3)" }}>
                      Maintenance diagnostics unavailable ({maintError}).
                    </div>
                  )}
                  {maint && (
                    <div className="flex flex-col gap-3 pt-3" style={{ borderTop: "1px solid var(--border-soft)" }}>
                      <div className="flex items-center justify-between gap-2">
                        <span className="text-[12.5px] font-bold">Storage Maintenance</span>
                        <span className={`pill ${maint.compaction_recommended ? "warn" : "ok"}`}>
                          {maint.compaction_recommended ? "COMPACTION RECOMMENDED" : "HEALTHY"}
                        </span>
                      </div>
                      <div className="text-[12px]" style={{ color: "var(--ink-2)" }}>
                        {maint.compaction_reason}
                      </div>
                      <div className="grid grid-cols-3 gap-2 text-[12px]">
                        <div className="rounded p-2.5" style={{ background: "var(--surface-subtle)" }}>
                          <div className="text-[10.5px]" style={{ color: "var(--ink-3)" }}>Files</div>
                          <div className="mono font-bold">
                            {fmtNum(maint.file_count)} ({fmtNum(maint.small_file_count)} small)
                          </div>
                        </div>
                        <div className="rounded p-2.5" style={{ background: "var(--surface-subtle)" }}>
                          <div className="text-[10.5px]" style={{ color: "var(--ink-3)" }}>Avg File</div>
                          <div className="mono font-bold">{fmtBytes(maint.avg_file_size_bytes)}</div>
                        </div>
                        <div className="rounded p-2.5" style={{ background: "var(--surface-subtle)" }}>
                          <div className="text-[10.5px]" style={{ color: "var(--ink-3)" }}>Row Groups</div>
                          <div className="mono font-bold">{fmtNum(maint.total_row_groups)}</div>
                        </div>
                      </div>

                      {maint.snapshots.length > 0 && (
                        <div>
                          <div className="mb-1.5 flex items-center justify-between text-[11.5px] font-bold" style={{ color: "var(--ink-3)" }}>
                            <span>Snapshots ({maint.snapshots.length})</span>
                            <span className="mono text-[10.5px] font-normal">Click Time Travel to query snapshot</span>
                          </div>
                          <div
                            className="flex max-h-[260px] flex-col divide-y overflow-y-auto rounded text-[11.5px]"
                            style={{ border: "1px solid var(--border-soft)", borderColor: "var(--border-faint)" }}
                          >
                            {maint.snapshots.map((snap) => {
                              const isCurrent = maint.current_snapshot_id === snap.snapshot_id;
                              const isOpen = expandedSnap === snap.snapshot_id;
                              const summaryEntries = Object.entries(snap.summary ?? {});
                              return (
                                <div key={snap.snapshot_id} className="px-2.5 py-2">
                                  <div className="flex flex-wrap items-center justify-between gap-2">
                                    <button
                                      className="flex items-center gap-1.5 text-left"
                                      onClick={() =>
                                        setExpandedSnap(isOpen ? null : snap.snapshot_id)
                                      }
                                    >
                                      {summaryEntries.length > 0 ? (
                                        isOpen ? <ChevronDown size={12} /> : <ChevronRight size={12} />
                                      ) : null}
                                      <span className="mono font-semibold" style={{ color: "var(--ink)" }}>
                                        {snap.snapshot_id}
                                      </span>
                                      {isCurrent && <span className="pill ok !py-0">CURRENT</span>}
                                      {snap.operation && <span className="pill !py-0">{snap.operation}</span>}
                                    </button>
                                    <div className="flex items-center gap-2">
                                      <span className="mono text-[10.5px]" style={{ color: "var(--ink-3)" }}>
                                        {new Date(snap.timestamp_ms).toLocaleString()}
                                      </span>
                                      <button
                                        className="soft-btn soft-btn-outlined !h-6 !px-2 !text-[10.5px]"
                                        title={`Time travel query at snapshot ${snap.snapshot_id}`}
                                        onClick={() =>
                                          onQuerySql(
                                            `SELECT *\nFROM ${quoteIdent(active.name)} VERSION AS OF ${snap.snapshot_id}\nLIMIT 100;`,
                                          )
                                        }
                                      >
                                        <Clock size={10} />
                                        Time Travel
                                      </button>
                                    </div>
                                  </div>
                                  {isOpen && summaryEntries.length > 0 && (
                                    <div
                                      className="mono mt-2 grid grid-cols-2 gap-x-3 gap-y-1 rounded p-2 text-[10.5px]"
                                      style={{ background: "var(--surface-subtle)", color: "var(--ink-2)" }}
                                    >
                                      {summaryEntries.map(([k, v]) => (
                                        <div key={k} className="flex justify-between gap-2">
                                          <span className="truncate" style={{ color: "var(--ink-3)" }}>{k}</span>
                                          <span className="shrink-0 font-semibold">{v}</span>
                                        </div>
                                      ))}
                                    </div>
                                  )}
                                </div>
                              );
                            })}
                          </div>
                        </div>
                      )}

                      {maint.files.length > 0 && (
                        <div>
                          <button
                            className="flex items-center gap-1.5 text-[11.5px] font-bold"
                            style={{ color: "var(--ink-2)" }}
                            onClick={() => setFilesOpen((v) => !v)}
                          >
                            {filesOpen ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
                            Data Files ({maint.files.length})
                          </button>
                          {filesOpen && (
                            <div
                              className="mt-2 max-h-[220px] overflow-auto rounded"
                              style={{ border: "1px solid var(--border-soft)" }}
                            >
                              <table className="brisk-table">
                                <thead>
                                  <tr>
                                    <th>Path</th>
                                    <th className="num">Size</th>
                                    <th className="num">Rows</th>
                                    <th className="num">RGs</th>
                                  </tr>
                                </thead>
                                <tbody>
                                  {maint.files.map((f, idx) => (
                                    <tr key={idx}>
                                      <td className="mono max-w-[260px] truncate text-[11px]" title={f.path}>
                                        {f.path}
                                      </td>
                                      <td className="mono num">{fmtBytes(f.size_bytes)}</td>
                                      <td className="mono num">{fmtNum(f.row_count)}</td>
                                      <td className="mono num">{fmtNum(f.row_group_count)}</td>
                                    </tr>
                                  ))}
                                </tbody>
                              </table>
                            </div>
                          )}
                        </div>
                      )}
                    </div>
                  )}
                </div>
              </>
            ) : (
              <div className="p-8 text-center text-[12.5px]" style={{ color: "var(--ink-3)" }}>
                Select a table to inspect schema and maintenance health.
              </div>
            )}
          </div>
        </div>
      </div>
    </section>
  );
}
