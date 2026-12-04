import { Clock } from "lucide-react";
import type { ReactNode } from "react";
import { TIME_RANGE_CONFIG, type TimeRangeKey } from "./Charts";

export function AdminRequiredCard({
  pageId,
  detail,
  action,
}: {
  pageId: string;
  detail: ReactNode;
  action?: ReactNode;
}) {
  return (
    <section id={pageId} className="h-full overflow-y-auto p-6">
      <div className="nb-card mx-auto max-w-xl p-6 text-center">
        <div className="text-[14px] font-bold">Cluster Admin Scope Required</div>
        <div className="mt-1.5 text-[12.5px]" style={{ color: "var(--ink-3)" }}>
          {detail}
        </div>
        {action && <div className="mt-4 flex justify-center">{action}</div>}
      </div>
    </section>
  );
}

export function TimeWindowBar({
  label,
  ariaLabel,
  timeRange,
  onTimeRangeChange,
  meta,
  refreshControl,
  withDataAttr = false,
}: {
  label: string;
  ariaLabel: string;
  timeRange: TimeRangeKey;
  onTimeRangeChange: (next: TimeRangeKey) => void;
  meta: ReactNode;
  refreshControl: ReactNode;
  withDataAttr?: boolean;
}) {
  const cfg = TIME_RANGE_CONFIG[timeRange];
  return (
    <div className="nb-toolbar-strip">
      <div className="flex flex-wrap items-center gap-2.5">
        <Clock size={14} style={{ color: "var(--ink-2)" }} />
        <span className="mono text-[11.5px] font-bold uppercase" style={{ color: "var(--ink-2)" }}>
          {label}
        </span>
        <div className="nb-seg" role="group" aria-label={ariaLabel}>
          {(["1m", "5m", "15m", "1h"] as const).map((k) => (
            <button
              key={k}
              data-time-range={withDataAttr ? k : undefined}
              className={timeRange === k ? "active" : ""}
              onClick={() => onTimeRangeChange(k)}
            >
              {k}
            </button>
          ))}
        </div>
        <span className="pill">Last {cfg.label}</span>
      </div>
      <div className="flex flex-wrap items-center gap-2.5">
        <span className="mono hidden text-[11px] xl:inline" style={{ color: "var(--ink-3)" }}>
          {meta}
        </span>
        {refreshControl}
      </div>
    </div>
  );
}
