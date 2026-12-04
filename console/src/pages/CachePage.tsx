import type { ReactNode } from "react";
import { computeCacheHitPct } from "../components/Charts";
import { AdminRequiredCard } from "../components/PageChrome";
import { fmtBytes, fmtNum, fmtPct, statePillTone } from "../lib/format";
import type { CacheStats, CacheStatsResponse } from "../types";

interface CachePageProps {
  cache: CacheStatsResponse | null;
  adminForbidden: boolean;
  refreshControl: ReactNode;
}

function CacheTierCard({ title, stats }: { title: string; stats: CacheStats }) {
  const memPct =
    stats.managed_memory_limit_bytes > 0
      ? Math.min(100, (stats.managed_memory_bytes / stats.managed_memory_limit_bytes) * 100)
      : 0;
  const hitPct = computeCacheHitPct(stats);

  return (
    <div className="nb-card">
      <div className="nb-card-head">
        <div className="mono text-[13px] font-bold">{title}</div>
        <div className="flex items-center gap-1.5">
          {hitPct != null && <span className="pill ok">{fmtPct(hitPct)} hit</span>}
          <span className={`pill ${statePillTone(stats.startup_mode)}`}>{stats.startup_mode}</span>
        </div>
      </div>
      <div className="flex flex-col gap-3 p-4 text-[12px]">
        <div>
          <div className="mb-1 flex items-center justify-between">
            <span style={{ color: "var(--ink-3)" }}>L1 Managed RAM</span>
            <span className="mono font-semibold">
              {fmtBytes(stats.managed_memory_bytes)} / {fmtBytes(stats.managed_memory_limit_bytes)}
            </span>
          </div>
          <div className="bar-track">
            <div className="bar-seg" style={{ width: `${memPct}%`, background: "var(--chart-4)" }} />
          </div>
        </div>

        <div className="grid grid-cols-2 gap-2">
          <div className="rounded p-2.5" style={{ background: "var(--surface-subtle)" }}>
            <div className="text-[10.5px]" style={{ color: "var(--ink-3)" }}>L1 / L2 Hits</div>
            <div className="mono font-bold">
              {fmtNum(stats.l1_hits)} / {fmtNum(stats.l2_hits)}
            </div>
          </div>
          <div className="rounded p-2.5" style={{ background: "var(--surface-subtle)" }}>
            <div className="text-[10.5px]" style={{ color: "var(--ink-3)" }}>L2 Miss / Busy</div>
            <div className="mono font-bold">
              {fmtNum(stats.l2_misses)} / {fmtNum(stats.l2_read_busy_misses)}
            </div>
          </div>
          <div className="rounded p-2.5" style={{ background: "var(--surface-subtle)" }}>
            <div className="text-[10.5px]" style={{ color: "var(--ink-3)" }}>Peak Disk</div>
            <div className="mono font-bold">{fmtBytes(stats.peak_disk_bytes)}</div>
          </div>
          <div className="rounded p-2.5" style={{ background: "var(--surface-subtle)" }}>
            <div className="text-[10.5px]" style={{ color: "var(--ink-3)" }}>Upstream Read</div>
            <div className="mono font-bold">
              {fmtBytes(stats.inner_bytes_transferred)} ({fmtNum(stats.inner_get_requests)} gets)
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}

export function CachePage({ cache, adminForbidden, refreshControl }: CachePageProps) {
  if (adminForbidden) {
    return (
      <AdminRequiredCard
        pageId="page-cache"
        detail={
          <>
            Two-tier object cache2 diagnostics require <code>cluster:admin</code>.
          </>
        }
      />
    );
  }

  const coord = cache?.coordinator ?? null;
  const workerEntries = Object.entries(cache?.workers ?? {});
  const allTiers: CacheStats[] = [
    ...(coord ? [coord] : []),
    ...workerEntries.map(([, s]) => s),
  ];

  const totalL1Hits = allTiers.reduce((a, s) => a + s.l1_hits, 0);
  const totalL2Hits = allTiers.reduce((a, s) => a + s.l2_hits, 0);
  const totalL2Misses = allTiers.reduce((a, s) => a + s.l2_misses, 0);
  const totalLookups = totalL1Hits + totalL2Hits + totalL2Misses;
  const aggHitPct = totalLookups > 0 ? ((totalL1Hits + totalL2Hits) / totalLookups) * 100 : null;

  const totalMem = allTiers.reduce((a, s) => a + s.managed_memory_bytes, 0);
  const totalMemLimit = allTiers.reduce((a, s) => a + s.managed_memory_limit_bytes, 0);
  const memPct = totalMemLimit > 0 ? Math.min(100, (totalMem / totalMemLimit) * 100) : 0;

  const totalDisk = allTiers.reduce((a, s) => a + s.peak_disk_bytes, 0);
  const totalUpstream = allTiers.reduce((a, s) => a + s.inner_bytes_transferred, 0);
  const totalOverloads = allTiers.reduce(
    (a, s) => a + s.l2_read_overloads + s.write_rejections + s.bypasses,
    0,
  );

  return (
    <section id="page-cache" className="nb-page-scroll">
      <div className="nb-page-inner">
        {/* Top Control Strip */}
        <div className="nb-toolbar-strip">
          <div className="flex flex-wrap items-center gap-2.5">
            <span className="mono text-[11.5px] font-bold uppercase" style={{ color: "var(--ink-2)" }}>
              Object Cache2 Diagnostics
            </span>
            <span className="pill info">{fmtNum(allTiers.length)} active nodes</span>
            <span className={`pill ${statePillTone(coord?.startup_mode ?? "")}`}>
              Coordinator: {coord?.startup_mode ?? "Disabled"}
            </span>
          </div>
          {refreshControl}
        </div>

        {/* 4 KPI Cards (@container-driven) */}
        <div className="nb-kpi-grid">
          <div className="nb-kpi">
            <div className="flex items-center justify-between text-[11.5px] font-semibold" style={{ color: "var(--ink-3)" }}>
              <span className="mono uppercase">Coordinator Cache2</span>
              <span className={`pill ${statePillTone(coord?.startup_mode ?? "")}`}>
                {coord?.startup_mode ?? "Disabled"}
              </span>
            </div>
            <div className="mono text-[22px] font-extrabold leading-none">
              {coord ? fmtBytes(coord.managed_memory_bytes) : "—"}
            </div>
            <div className="text-[11.5px]" style={{ color: "var(--ink-3)" }}>
              {coord
                ? `L1 ${fmtNum(coord.l1_hits)} · L2 ${fmtNum(coord.l2_hits)} · Miss ${fmtNum(coord.l2_misses)}`
                : "Pass --scratch-dir or --cache-dir to enable"}
            </div>
          </div>

          <div className="nb-kpi">
            <div className="flex items-center justify-between text-[11.5px] font-semibold" style={{ color: "var(--ink-3)" }}>
              <span className="mono uppercase">Aggregate Hit Ratio</span>
              <span className="pill ok">{fmtNum(totalL1Hits + totalL2Hits)} hits</span>
            </div>
            <div className="mono text-[22px] font-extrabold leading-none">
              {aggHitPct != null ? fmtPct(aggHitPct) : "—"}
            </div>
            <div className="bar-track">
              <div
                className="bar-seg"
                style={{ width: `${aggHitPct ?? 0}%`, background: "var(--chart-4)" }}
              />
            </div>
            <div className="text-[11.5px]" style={{ color: "var(--ink-3)" }}>
              L1 {fmtNum(totalL1Hits)} · L2 {fmtNum(totalL2Hits)} · Miss {fmtNum(totalL2Misses)}
            </div>
          </div>

          <div className="nb-kpi">
            <div className="flex items-center justify-between text-[11.5px] font-semibold" style={{ color: "var(--ink-3)" }}>
              <span className="mono uppercase">Managed L1 RAM</span>
              <span className="pill accent">{totalMemLimit > 0 ? `${memPct.toFixed(0)}%` : "0%"}</span>
            </div>
            <div className="mono flex items-baseline gap-2 text-[22px] font-extrabold leading-none">
              {fmtBytes(totalMem)}
              <span className="text-[12px] font-medium" style={{ color: "var(--ink-3)" }}>
                / {fmtBytes(totalMemLimit)}
              </span>
            </div>
            <div className="bar-track">
              <div className="bar-seg" style={{ width: `${memPct}%`, background: "var(--chart-1)" }} />
            </div>
            <div className="text-[11.5px]" style={{ color: "var(--ink-3)" }}>
              Across coordinator + {fmtNum(workerEntries.length)} workers
            </div>
          </div>

          <div className="nb-kpi">
            <div className="flex items-center justify-between text-[11.5px] font-semibold" style={{ color: "var(--ink-3)" }}>
              <span className="mono uppercase">Disk &amp; Upstream I/O</span>
              <span className={`pill ${totalOverloads > 0 ? "warn" : ""}`}>
                {fmtNum(totalOverloads)} bypass/ovl
              </span>
            </div>
            <div className="mono text-[22px] font-extrabold leading-none">
              {fmtBytes(totalUpstream)}
            </div>
            <div className="text-[11.5px]" style={{ color: "var(--ink-3)" }}>
              Peak L2 disk: {fmtBytes(totalDisk)}
            </div>
          </div>
        </div>

        {/* Two-Tier Cache2 Diagnostic Cards (@container-driven) */}
        {allTiers.length === 0 ? (
          <div className="nb-card p-6 text-center text-[12.5px]" style={{ color: "var(--ink-3)" }}>
            Object cache2 is currently disabled on the coordinator and all connected workers. Start nodes with{" "}
            <code>--scratch-dir</code> or <code>--cache-dir</code> to enable L1/L2 remote-object caching.
          </div>
        ) : (
          <div className="nb-grid-3">
            {coord && <CacheTierCard title="Coordinator" stats={coord} />}
            {workerEntries.map(([wid, wstats]) => (
              <CacheTierCard key={wid} title={wid} stats={wstats} />
            ))}
          </div>
        )}

        {/* Raw Diagnostics Collapsible */}
        {cache && (
          <details className="nb-card">
            <summary
              className="mono cursor-pointer px-4 py-3 text-[12px] font-bold"
              style={{ background: "var(--surface-subtle)" }}
            >
              Raw Cache &amp; Tier Diagnostics JSON
            </summary>
            <div className="p-4">
              <pre className="plan-pre !text-[11.5px]">{JSON.stringify(cache, null, 2)}</pre>
            </div>
          </details>
        )}
      </div>
    </section>
  );
}
