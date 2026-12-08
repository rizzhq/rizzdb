import { useEffect, useRef, useState } from "preact/hooks";
import { setApiActivityListener } from "../lib/api";
import { fmtShortTime } from "../lib/format";
import type { OtelLogEntry, OtelOverview, OtelTraceSummary } from "../lib/types";

const INSPECTOR_KEY = "rizzshop.inspector";

function readInitialCollapsed(): boolean {
  try {
    return window.localStorage.getItem(INSPECTOR_KEY) !== "open";
  } catch {
    return true;
  }
}

export function TelemetryDock() {
  const [collapsed, setCollapsed] = useState<boolean>(readInitialCollapsed);
  const [expanded, setExpanded] = useState(false);
  const [tab, setTab] = useState<"traces" | "logs">("traces");
  const [overview, setOverview] = useState<OtelOverview | null>(null);
  const [traces, setTraces] = useState<OtelTraceSummary[]>([]);
  const [logs, setLogs] = useState<OtelLogEntry[]>([]);
  const inflightRef = useRef(false);
  const timerRef = useRef<number | null>(null);

  useEffect(() => {
    document.body.classList.toggle("insp-collapsed", collapsed);
    document.body.classList.toggle("insp-expanded", !collapsed && expanded);
    try {
      window.localStorage.setItem(INSPECTOR_KEY, collapsed ? "collapsed" : "open");
    } catch {
      /* ignore */
    }
  }, [collapsed, expanded]);

  const refresh = async () => {
    if (inflightRef.current) return;
    inflightRef.current = true;
    try {
      const [ov, tr, lg] = await Promise.all([
        fetch("/api/otel/overview?window_secs=900").then((r) => (r.ok ? r.json() : null)),
        fetch("/api/otel/traces?window_secs=900&limit=18").then((r) => (r.ok ? r.json() : null)),
        fetch("/api/otel/logs?window_secs=900&limit=25").then((r) => (r.ok ? r.json() : null)),
      ]);
      if (ov) setOverview(ov as OtelOverview);
      if (tr && Array.isArray(tr.traces)) setTraces(tr.traces as OtelTraceSummary[]);
      if (lg && Array.isArray(lg.logs)) setLogs(lg.logs as OtelLogEntry[]);
    } catch {
      /* keep last telemetry snapshot */
    } finally {
      inflightRef.current = false;
    }
  };

  useEffect(() => {
    void refresh();
    setApiActivityListener(() => {
      if (timerRef.current !== null) window.clearTimeout(timerRef.current);
      timerRef.current = window.setTimeout(() => void refresh(), 260);
    });
    const iv = window.setInterval(() => {
      if (!document.hidden) void refresh();
    }, 3000);
    return () => {
      setApiActivityListener(null);
      window.clearInterval(iv);
      if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    };
  }, []);

  const k = overview?.kpis;
  const eng = overview?.engine;
  const monitoringHref = tab === "logs" ? "/monitoring/logs" : "/monitoring/traces";
  const monitoringTitle = tab === "logs" ? "Open Log Explorer" : "Open Trace Explorer";

  const onResizeStart = (e: MouseEvent) => {
    e.preventDefault();
    setCollapsed(false);
    setExpanded(false);
    const onMove = (ev: MouseEvent) => {
      const h = Math.max(104, Math.min(window.innerHeight - 180, window.innerHeight - ev.clientY));
      document.documentElement.style.setProperty("--insp-height", `${h}px`);
    };
    const onUp = () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
  };

  return (
    <section class="inspector" id="inspector">
      <div
        class="inspector-resize"
        id="inspector-resize"
        title="Drag to resize"
        onMouseDown={onResizeStart}
      />
      <div
        class="inspector-bar"
        id="inspector-bar"
        role={collapsed ? "button" : undefined}
        tabIndex={collapsed ? 0 : undefined}
        aria-expanded={collapsed ? false : undefined}
        aria-label={collapsed ? "Expand Telemetry" : undefined}
        onClick={
          collapsed
            ? (e) => {
                if ((e.target as HTMLElement).closest("a, button")) return;
                setCollapsed(false);
              }
            : undefined
        }
        onKeyDown={
          collapsed
            ? (e) => {
                if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  setCollapsed(false);
                }
              }
            : undefined
        }
      >
        <div class="inspector-left">
          <span class="live-dot" />
          <span class="insp-title">Telemetry</span>
          <span class="insp-metrics-strip" id="insp-metrics-strip">
            <span class="insp-metric">
              p50 <strong>{k ? `${Number(k.p50_ms ?? 0).toFixed(1)} ms` : "—"}</strong>
            </span>
            <span class="insp-metric">
              p95 <strong>{k ? `${Number(k.p95_ms ?? 0).toFixed(1)} ms` : "—"}</strong>
            </span>
            <span class="insp-metric">
              cache <strong>{eng ? `${Number(eng.cache_hit_pct ?? 0).toFixed(0)}%` : "—"}</strong>
            </span>
            <span class="insp-metric">
              {k ? `${k.total_requests ?? 0} req · ${k.total_logs ?? 0} logs` : "—"}
            </span>
          </span>
        </div>

        <span class="insp-collapsed-chev" aria-hidden="true">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
            <polyline points="18 15 12 9 6 15" />
          </svg>
        </span>

        <div class="inspector-actions insp-expanded-only">
          <div class="insp-tabs" id="insp-tabs" role="tablist">
            <button
              type="button"
              class={`insp-tab${tab === "traces" ? " active" : ""}`}
              role="tab"
              onClick={(e) => {
                e.stopPropagation();
                setTab("traces");
              }}
            >
              Traces
            </button>
            <button
              type="button"
              class={`insp-tab${tab === "logs" ? " active" : ""}`}
              role="tab"
              onClick={(e) => {
                e.stopPropagation();
                setTab("logs");
              }}
            >
              Logs
            </button>
          </div>
          <a
            href={monitoringHref}
            class="insp-icon-btn"
            id="btn-insp-monitoring"
            title={monitoringTitle}
            aria-label={monitoringTitle}
            onClick={(e) => e.stopPropagation()}
          >
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6" />
              <polyline points="15 3 21 3 21 9" />
              <line x1="10" y1="14" x2="21" y2="3" />
            </svg>
          </a>
          <button
            type="button"
            class="insp-icon-btn"
            id="btn-insp-size"
            title={expanded ? "Compact height" : "Expand height"}
            aria-label={expanded ? "Compact panel height" : "Expand panel height"}
            onClick={(e) => {
              e.stopPropagation();
              setExpanded((x) => !x);
            }}
          >
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <polyline points="15 3 21 3 21 9" />
              <polyline points="9 21 3 21 3 15" />
              <line x1="21" y1="3" x2="14" y2="10" />
              <line x1="3" y1="21" x2="10" y2="14" />
            </svg>
          </button>
          <button
            type="button"
            class="insp-icon-btn"
            id="btn-insp-collapse"
            title="Minimize panel"
            aria-label="Minimize panel"
            onClick={(e) => {
              e.stopPropagation();
              setCollapsed(true);
            }}
          >
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <polyline points="6 9 12 15 18 9" />
            </svg>
          </button>
        </div>
      </div>

      <div class="inspector-body" id="inspector-log">
        {tab === "traces" ? (
          traces.length === 0 ? (
            <div class="insp-empty">
              Waiting for live traces from RizzDB Monitoring — browse or filter the store to stream
              spans.
            </div>
          ) : (
            traces.map((t) => {
              const ms = Number(t.duration_ms || 0);
              const speed = ms < 10 ? "fast" : ms < 40 ? "med" : "slow";
              const isErr = t.status === "error" || (t.http_status && t.http_status >= 500);
              return (
                <a
                  key={t.trace_id}
                  class="insp-row insp-row-link"
                  href={`/monitoring/traces/${encodeURIComponent(t.trace_id)}`}
                >
                  <span class={`insp-ms ${speed}`}>{ms.toFixed(1)} ms</span>
                  <span class={`insp-plan${isErr ? " insp-err" : ""}`}>
                    {t.http_status || (isErr ? "ERR" : "OK")}
                  </span>
                  <span class="insp-sql" title={t.route || t.name}>
                    {t.route || t.name || t.trace_id}
                  </span>
                  <span class="insp-rows">
                    {t.span_count || 1} spans ({t.db_span_count || 0} DB)
                  </span>
                  <span class="insp-link">Trace →</span>
                </a>
              );
            })
          )
        ) : logs.length === 0 ? (
          <div class="insp-empty">
            Waiting for live correlated logs from RizzDB Monitoring...
          </div>
        ) : (
          logs.map((l) => {
            const sev = String(l.severity || l.severity_text || "INFO").toUpperCase();
            const sevCls =
              sev === "ERROR" ? "sev-err" : sev === "WARN" ? "sev-warn" : "sev-info";
            const href =
              l.id != null
                ? `/monitoring/logs/${encodeURIComponent(String(l.id))}`
                : "/monitoring/logs";
            return (
              <a key={l.id} class="insp-row insp-log-row insp-row-link" href={href}>
                <span class="insp-time">{fmtShortTime(l.timestamp_ms)}</span>
                <span class={`insp-sev ${sevCls}`}>{sev}</span>
                <span class="insp-sql" title={l.body}>
                  {l.body}
                </span>
                <span class="insp-link">Log →</span>
              </a>
            );
          })
        )}
      </div>
    </section>
  );
}
