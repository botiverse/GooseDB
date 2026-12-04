import { RefreshCw, X } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { api } from "../api";
import { fmtBytes, fmtMs, fmtNum } from "../lib/format";
import type { WorkerEntry, WorkerSlotEvent, WorkerSlotsResponse } from "../types";
import { WorkerSlotEventsChart } from "./Charts";

interface WorkerSlotsDrawerProps {
  worker: WorkerEntry | null;
  authEpoch: number;
  onClose: () => void;
}

export function WorkerSlotsDrawer({ worker, authEpoch, onClose }: WorkerSlotsDrawerProps) {
  const [data, setData] = useState<WorkerSlotsResponse | null>(null);
  const [events, setEvents] = useState<WorkerSlotEvent[]>([]);
  const [livePoll, setLivePoll] = useState(true);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [updatedAt, setUpdatedAt] = useState<number | null>(null);
  const [, setTick] = useState(0);
  const lastSeqRef = useRef<number | undefined>(undefined);

  const load = useCallback(async (w: WorkerEntry, incremental: boolean, signal?: AbortSignal) => {
    setLoading(true);
    setError(null);
    try {
      const after = incremental ? lastSeqRef.current : undefined;
      const res = await api.workerSlots(w.worker_id, after, signal);
      if (signal?.aborted) return;
      setData(res);
      setUpdatedAt(Date.now());
      if (res.events.length > 0) {
        lastSeqRef.current = res.events[res.events.length - 1].sequence;
      }
      setEvents((prev) => {
        if (!incremental) return res.events.slice(-60);
        if (res.events.length === 0) return prev;
        const merged = [...prev, ...res.events];
        return merged.slice(-60);
      });
    } catch (err) {
      if (!signal?.aborted) {
        setError(err instanceof Error ? err.message : "Failed to inspect worker slots.");
      }
    } finally {
      if (!signal?.aborted) setLoading(false);
    }
  }, []);

  useEffect(() => {
    if (!worker) {
      setData(null);
      setEvents([]);
      setError(null);
      setUpdatedAt(null);
      lastSeqRef.current = undefined;
      return;
    }
    lastSeqRef.current = undefined;
    const ctrl = new AbortController();
    void load(worker, false, ctrl.signal);
    return () => ctrl.abort();
  }, [worker, authEpoch, load]);

  useEffect(() => {
    if (!worker || !livePoll) return;
    const id = window.setInterval(() => {
      if (document.hidden) return;
      void load(worker, true);
    }, 2000);
    return () => window.clearInterval(id);
  }, [worker, livePoll, load]);

  useEffect(() => {
    if (!worker) return;
    const id = window.setInterval(() => setTick((t) => t + 1), 1000);
    return () => window.clearInterval(id);
  }, [worker]);

  if (!worker) return null;

  const agoSec = updatedAt ? Math.max(0, Math.floor((Date.now() - updatedAt) / 1000)) : null;

  return (
    <div
      className="fixed inset-0 z-40 flex justify-end"
      style={{ background: "rgba(15, 23, 42, 0.35)", backdropFilter: "blur(2px)" }}
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <aside className="nb-drawer flex h-full w-[550px] max-w-[94vw] flex-col">
        <div
          className="flex items-center justify-between gap-2 px-4 py-3.5"
          style={{ background: "var(--surface-subtle)", borderBottom: "1px solid var(--border-soft)" }}
        >
          <div className="min-w-0">
            <div className="mono truncate text-[13.5px] font-bold">
              {worker.worker_id} · Live Slot Arbitration
            </div>
            <div className="mono text-[11px]" style={{ color: "var(--ink-3)" }}>
              gen={worker.generation_text ?? worker.generation} · inst={worker.instance_id}
              {agoSec != null ? ` · updated ${agoSec === 0 ? "just now" : `${agoSec}s ago`}` : ""}
            </div>
          </div>
          <div className="flex items-center gap-1.5">
            <button
              className="soft-btn soft-btn-outlined !h-7 !px-2 !text-[11px]"
              onClick={() => setLivePoll((v) => !v)}
              title="Toggle 2s incremental event polling"
            >
              <span
                className="inline-block h-2 w-2 rounded-full"
                style={{ background: livePoll ? "var(--ok)" : "var(--ink-muted)" }}
              />
              <span className="mono font-bold">{livePoll ? "Live 2s" : "Paused"}</span>
            </button>
            <button
              className="icon-btn"
              title="Fetch latest slot snapshot now"
              onClick={() => void load(worker, false)}
              disabled={loading}
            >
              <RefreshCw size={14} className={loading ? "animate-spin" : ""} />
            </button>
            <button className="icon-btn" title="Close" onClick={onClose}>
              <X size={15} />
            </button>
          </div>
        </div>

        <div className="flex flex-1 flex-col gap-4 overflow-y-auto p-4">
          {error && (
            <div className="rounded px-3 py-2 text-[12px]" style={{ background: "var(--err-soft)", color: "var(--err-text)" }}>
              {error}
            </div>
          )}

          {loading && !data ? (
            <div className="py-10 text-center text-[12.5px]" style={{ color: "var(--ink-3)" }}>
              Querying live worker slot RPC...
            </div>
          ) : data ? (
            <>
              <div className="grid grid-cols-3 gap-2.5">
                <div className="nb-kpi !p-3">
                  <div className="text-[11px]" style={{ color: "var(--ink-3)" }}>Occupied</div>
                  <div className="mono text-[18px] font-bold">
                    {data.occupied} <span className="text-[12px] font-normal" style={{ color: "var(--ink-3)" }}>/ {data.capacity}</span>
                  </div>
                </div>
                <div className="nb-kpi !p-3">
                  <div className="text-[11px]" style={{ color: "var(--ink-3)" }}>Peak / Pending</div>
                  <div className="mono text-[18px] font-bold">
                    {data.peak} <span className="text-[12px] font-normal" style={{ color: "var(--ink-3)" }}>/ {data.pending}</span>
                  </div>
                </div>
                <div className="nb-kpi !p-3">
                  <div className="text-[11px]" style={{ color: "var(--ink-3)" }}>Weight Conflicts</div>
                  <div className="mono text-[18px] font-bold">{data.weight_conflicts}</div>
                </div>
              </div>

              <div
                className="flex flex-wrap items-center justify-between gap-2 rounded px-3 py-2 text-[12px]"
                style={{ background: "var(--surface-subtle)", border: "1px solid var(--border-soft)" }}
              >
                <span style={{ color: "var(--ink-2)" }}>
                  Remote Shuffle: <strong className="mono">{fmtBytes(data.remote_payload_bytes)}</strong> ({fmtMs(data.remote_read_ns / 1e6)})
                </span>
                {data.thread_cpu_clock && <span className="pill">{data.thread_cpu_clock}</span>}
              </div>

              <WorkerSlotEventsChart events={events} capacity={data.capacity} />

              <div>
                <div className="mb-2 text-[12px] font-bold">Per-Tenant CPU Drivers</div>
                <div className="overflow-hidden rounded" style={{ border: "1px solid var(--border-soft)" }}>
                  <table className="goose-table">
                    <thead>
                      <tr>
                        <th>Tenant</th>
                        <th className="num">Weight</th>
                        <th className="num">Service</th>
                        <th>State</th>
                      </tr>
                    </thead>
                    <tbody>
                      {data.drivers.length === 0 ? (
                        <tr>
                          <td colSpan={4} className="text-center" style={{ color: "var(--ink-3)" }}>
                            No active tenant CPU drivers
                          </td>
                        </tr>
                      ) : (
                        data.drivers.map((d, idx) => (
                          <tr key={idx}>
                            <td className="mono font-semibold" style={{ color: "var(--ink)" }}>{d.tenant}</td>
                            <td className="mono num">{d.weight}</td>
                            <td className="mono num">{fmtMs(d.service_ns / 1e6)}</td>
                            <td>
                              <span className={`pill ${d.runnable ? "ok" : ""}`}>
                                {d.runnable ? "Runnable" : "Idle"}
                              </span>
                            </td>
                          </tr>
                        ))
                      )}
                    </tbody>
                  </table>
                </div>
              </div>

              <div>
                <div className="mb-2 text-[12px] font-bold">
                  Recent Slot Events ({fmtNum(events.length)})
                </div>
                <div className="overflow-hidden rounded" style={{ border: "1px solid var(--border-soft)" }}>
                  <table className="goose-table">
                    <thead>
                      <tr>
                        <th>Seq</th>
                        <th>Action</th>
                        <th>Exec / Stage</th>
                        <th>Tenant</th>
                        <th className="num">Occ</th>
                      </tr>
                    </thead>
                    <tbody>
                      {events.length === 0 ? (
                        <tr>
                          <td colSpan={5} className="text-center" style={{ color: "var(--ink-3)" }}>
                            No recent arbitration events
                          </td>
                        </tr>
                      ) : (
                        events.slice(-25).reverse().map((ev) => (
                          <tr key={ev.sequence}>
                            <td className="mono">#{ev.sequence}</td>
                            <td><span className="pill info">{ev.action}</span></td>
                            <td className="mono">{ev.job} · S{ev.stage}</td>
                            <td className="mono">{ev.tenant}</td>
                            <td className="mono num">{ev.occupied}</td>
                          </tr>
                        ))
                      )}
                    </tbody>
                  </table>
                </div>
              </div>
            </>
          ) : null}
        </div>
      </aside>
    </div>
  );
}
