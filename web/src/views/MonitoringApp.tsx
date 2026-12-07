import { useEffect, useState } from "preact/hooks";
import { AppHeader } from "../components/AppHeader";
import { apiJson } from "../lib/api";
import { fmtBytes, fmtMs, fmtTimeFull } from "../lib/format";
import type {
  OtelLogEntry,
  OtelOverview,
  OtelSpanDetail,
  OtelTraceSummary,
} from "../lib/types";

type MonTab = "overview" | "traces" | "logs" | "metrics";

interface TraceDetailResp {
  trace_id: string;
  total_ms?: number;
  spans: OtelSpanDetail[];
  logs: OtelLogEntry[];
}

interface MetricCatalogItem {
  name: string;
  unit: string;
  metric_type: string;
  points: number;
  latest: number;
}

interface MetricsResp {
  metrics: MetricCatalogItem[];
  selected: string | null;
  latest: number;
  series: { ts_ms: number; value: number }[];
}

function LatencyChart({ buckets }: { buckets: OtelOverview["buckets"] }) {
  const activeIdxs: number[] = [];
  buckets.forEach((b, i) => {
    if (b.requests > 0) activeIdxs.push(i);
  });
  if (activeIdxs.length === 0) {
    return (
      <svg class="chart-svg" viewBox="0 0 600 180">
        <text x="300" y="92" text-anchor="middle" fill="#64748b" font-size="13">
          No request telemetry in this window yet — browse the Store or send OTLP traces.
        </text>
      </svg>
    );
  }
  const visible =
    activeIdxs.length <= 6
      ? buckets.slice(
          Math.max(0, activeIdxs[0] - 1),
          Math.min(buckets.length, activeIdxs[activeIdxs.length - 1] + 2),
        )
      : buckets;

  const w = 600;
  const h = 180;
  const padL = 48;
  const padR = 16;
  const padT = 16;
  const padB = 26;
  const maxV = Math.max(1, ...visible.map((b) => Math.max(b.p99_ms, b.p95_ms, b.p50_ms))) * 1.15;
  const xOf = (i: number) =>
    visible.length <= 1
      ? padL + (w - padL - padR) / 2
      : padL + (i / (visible.length - 1)) * (w - padL - padR);
  const yOf = (v: number) => h - padB - (v / maxV) * (h - padT - padB);
  const poly = (key: "p50_ms" | "p95_ms" | "p99_ms") =>
    visible
      .map((b, i) => (b.requests > 0 ? `${xOf(i).toFixed(1)},${yOf(b[key]).toFixed(1)}` : null))
      .filter(Boolean)
      .join(" ");

  const activeVis = visible
    .map((b, i) => ({ b, i }))
    .filter(({ b }) => b.requests > 0);
  const single = activeVis.length === 1 ? activeVis[0] : null;

  return (
    <svg class="chart-svg" viewBox={`0 0 ${w} ${h}`}>
      {[0, 0.5, 1].map((t) => {
        const y = padT + t * (h - padT - padB);
        const val = maxV * (1 - t);
        return (
          <g key={t}>
            <line x1={padL} y1={y} x2={w - padR} y2={y} stroke="#e2e8f0" stroke-width="1" />
            <text x={padL - 6} y={y + 4} text-anchor="end" fill="#64748b" font-size="10">
              {val.toFixed(0)}ms
            </text>
          </g>
        );
      })}

      {single && (() => {
        const sx = xOf(single.i);
        const anchor = sx > w - 160 ? "end" : sx < 160 ? "start" : "middle";
        const lx = anchor === "end" ? w - padR : anchor === "start" ? padL : sx;
        return (
          <>
            <line
              x1={sx}
              y1={padT}
              x2={sx}
              y2={h - padB}
              stroke="#cbd5e1"
              stroke-dasharray="3,3"
            />
            <text
              x={lx}
              y={Math.max(padT + 10, yOf(single.b.p99_ms) - 8)}
              text-anchor={anchor}
              fill="#0f172a"
              font-size="11"
              font-weight="600"
            >
              p50 {single.b.p50_ms.toFixed(1)}ms · p95 {single.b.p95_ms.toFixed(1)}ms
            </text>
          </>
        );
      })()}

      {activeVis.length >= 2 && (
        <>
          <polyline fill="none" stroke="#7c3aed" stroke-width="1.6" stroke-dasharray="4,3" points={poly("p99_ms")} />
          <polyline fill="none" stroke="#d97706" stroke-width="2" points={poly("p95_ms")} />
          <polyline fill="none" stroke="#1a73e8" stroke-width="2.2" points={poly("p50_ms")} />
        </>
      )}

      {activeVis.map(({ b, i }) => {
        const x = xOf(i);
        return (
          <g key={i}>
            <circle cx={x} cy={yOf(b.p99_ms)} r={single ? 5 : 3.5} fill="#7c3aed">
              <title>{`p99 ${b.p99_ms.toFixed(1)} ms (${b.requests} req)`}</title>
            </circle>
            <circle cx={x} cy={yOf(b.p95_ms)} r={single ? 5.5 : 4} fill="#d97706">
              <title>{`p95 ${b.p95_ms.toFixed(1)} ms (${b.requests} req)`}</title>
            </circle>
            <circle cx={x} cy={yOf(b.p50_ms)} r={single ? 6 : 4} fill="#1a73e8">
              <title>{`p50 ${b.p50_ms.toFixed(1)} ms (${b.requests} req)`}</title>
            </circle>
          </g>
        );
      })}

      <text x={padL} y={h - 6} fill="#64748b" font-size="10">
        {fmtTimeFull(visible[0].ts_ms).slice(0, 8)}
      </text>
      <text x={w - padR} y={h - 6} text-anchor="end" fill="#64748b" font-size="10">
        now
      </text>
    </svg>
  );
}

function ThroughputChart({ buckets }: { buckets: OtelOverview["buckets"] }) {
  const activeIdxs: number[] = [];
  buckets.forEach((b, i) => {
    if (b.requests > 0) activeIdxs.push(i);
  });
  if (activeIdxs.length === 0) {
    return (
      <svg class="chart-svg" viewBox="0 0 600 180">
        <text x="300" y="92" text-anchor="middle" fill="#64748b" font-size="13">
          No requests recorded in this window yet.
        </text>
      </svg>
    );
  }
  const visible =
    activeIdxs.length <= 6
      ? buckets.slice(
          Math.max(0, activeIdxs[0] - 1),
          Math.min(buckets.length, activeIdxs[activeIdxs.length - 1] + 2),
        )
      : buckets;

  const w = 600;
  const h = 180;
  const padL = 42;
  const padR = 16;
  const padT = 18;
  const padB = 26;
  const maxR = Math.max(1, ...visible.map((b) => b.requests)) * 1.15;
  const slot = (w - padL - padR) / Math.max(1, visible.length);
  const bw = Math.min(44, Math.max(6, slot - 6));

  return (
    <svg class="chart-svg" viewBox={`0 0 ${w} ${h}`}>
      {[0, 0.5, 1].map((t) => {
        const y = padT + t * (h - padT - padB);
        return (
          <g key={t}>
            <line x1={padL} y1={y} x2={w - padR} y2={y} stroke="#e2e8f0" stroke-width="1" />
            <text x={padL - 6} y={y + 4} text-anchor="end" fill="#64748b" font-size="10">
              {Math.round(maxR * (1 - t))}
            </text>
          </g>
        );
      })}
      {visible.map((b, i) => {
        if (b.requests === 0) return null;
        const x = padL + i * slot + (slot - bw) / 2;
        const bh = Math.max(6, (b.requests / maxR) * (h - padT - padB));
        const y = h - padB - bh;
        const eh = b.errors > 0 ? Math.max(4, (b.errors / maxR) * (h - padT - padB)) : 0;
        return (
          <g key={i}>
            <rect x={x} y={y} width={bw} height={bh} rx="3" fill="#1a73e8" opacity="0.88">
              <title>{`${b.requests} req, ${b.errors} err`}</title>
            </rect>
            {eh > 0 && (
              <rect x={x} y={h - padB - eh} width={bw} height={eh} rx="3" fill="#dc2626" />
            )}
            {visible.length <= 12 && (
              <text
                x={x + bw / 2}
                y={Math.max(padT + 8, y - 4)}
                text-anchor="middle"
                fill="#0f172a"
                font-size="10.5"
                font-weight="600"
              >
                {b.requests}
              </text>
            )}
          </g>
        );
      })}
      <text x={padL} y={h - 6} fill="#64748b" font-size="10">
        {fmtTimeFull(visible[0].ts_ms).slice(0, 8)}
      </text>
      <text x={w - padR} y={h - 6} text-anchor="end" fill="#64748b" font-size="10">
        now
      </text>
    </svg>
  );
}

function MetricSeriesChart({ series }: { series: { ts_ms: number; value: number }[] }) {
  if (!series.length) {
    return (
      <svg class="chart-svg" viewBox="0 0 600 180">
        <text x="300" y="92" text-anchor="middle" fill="#64748b" font-size="13">
          No points for this metric in the selected window.
        </text>
      </svg>
    );
  }
  const w = 600;
  const h = 180;
  const padL = 54;
  const padR = 16;
  const padT = 16;
  const padB = 26;
  const vals = series.map((p) => p.value);
  const minV = Math.min(...vals);
  const maxV = Math.max(minV + 1e-6, ...vals);
  const xOf = (i: number) =>
    series.length <= 1
      ? padL + (w - padL - padR) / 2
      : padL + (i / (series.length - 1)) * (w - padL - padR);
  const yOf = (v: number) => h - padB - ((v - minV) / (maxV - minV)) * (h - padT - padB);
  const pts = series.map((p, i) => `${xOf(i).toFixed(1)},${yOf(p.value).toFixed(1)}`).join(" ");

  return (
    <svg class="chart-svg" viewBox={`0 0 ${w} ${h}`}>
      {[0, 0.5, 1].map((t) => {
        const y = padT + t * (h - padT - padB);
        const v = maxV - t * (maxV - minV);
        return (
          <g key={t}>
            <line x1={padL} y1={y} x2={w - padR} y2={y} stroke="#e2e8f0" stroke-width="1" />
            <text x={padL - 6} y={y + 4} text-anchor="end" fill="#64748b" font-size="10">
              {v >= 100 ? v.toFixed(0) : v.toFixed(2)}
            </text>
          </g>
        );
      })}
      {series.length >= 2 && (
        <polyline fill="none" stroke="#0891b2" stroke-width="2.2" points={pts} />
      )}
      {series.slice(-40).map((p, idx) => {
        const i = series.length - Math.min(40, series.length) + idx;
        return (
          <circle key={i} cx={xOf(i)} cy={yOf(p.value)} r={series.length <= 8 ? 4.5 : 2.8} fill="#0891b2">
            <title>{`${p.value.toFixed(2)} @ ${fmtTimeFull(p.ts_ms)}`}</title>
          </circle>
        );
      })}
    </svg>
  );
}

export function MonitoringApp() {
  const initQs = new URLSearchParams(window.location.search);
  const initTab = (["overview", "traces", "logs", "metrics"].includes(initQs.get("tab") || "")
    ? initQs.get("tab")
    : "overview") as MonTab;

  const [tab, setTab] = useState<MonTab>(initTab);
  const [windowSecs, setWindowSecs] = useState(3600);
  const [service, setService] = useState("");
  const [services, setServices] = useState<string[]>([]);
  const [live, setLive] = useState(true);

  const [overview, setOverview] = useState<OtelOverview | null>(null);
  const [traces, setTraces] = useState<OtelTraceSummary[]>([]);
  const [traceFilterQ, setTraceFilterQ] = useState("");
  const [traceFilterStatus, setTraceFilterStatus] = useState("");
  const [traceFilterMinMs, setTraceFilterMinMs] = useState("");
  const [selectedTraceId, setSelectedTraceId] = useState<string | null>(initQs.get("trace"));
  const [traceDetail, setTraceDetail] = useState<TraceDetailResp | null>(null);
  const [selectedSpan, setSelectedSpan] = useState<OtelSpanDetail | null>(null);

  const [logs, setLogs] = useState<OtelLogEntry[]>([]);
  const [logSev, setLogSev] = useState("");
  const [logQ, setLogQ] = useState("");

  const [metricsData, setMetricsData] = useState<MetricsResp | null>(null);
  const [selectedMetric, setSelectedMetric] = useState<string>("");

  const loadOverview = async () => {
    const qs = new URLSearchParams({ window_secs: String(windowSecs) });
    if (service) qs.set("service", service);
    const data = await apiJson<OtelOverview>(`/api/otel/overview?${qs.toString()}`);
    setOverview(data);
    if (data.services) setServices(data.services);
  };

  const loadTraces = async () => {
    const qs = new URLSearchParams({ window_secs: String(windowSecs), limit: "60" });
    if (service) qs.set("service", service);
    if (traceFilterQ.trim()) qs.set("q", traceFilterQ.trim());
    if (traceFilterStatus) qs.set("status", traceFilterStatus);
    if (traceFilterMinMs.trim()) qs.set("min_ms", traceFilterMinMs.trim());
    const data = await apiJson<{ traces: OtelTraceSummary[] }>(`/api/otel/traces?${qs.toString()}`);
    setTraces(data.traces || []);
  };

  const loadTraceDetail = async (tid: string) => {
    setSelectedTraceId(tid);
    const data = await apiJson<TraceDetailResp>(`/api/otel/traces/${encodeURIComponent(tid)}`);
    setTraceDetail(data);
    setSelectedSpan(data.spans?.[0] || null);
  };

  const loadLogs = async () => {
    const qs = new URLSearchParams({ window_secs: String(windowSecs), limit: "120" });
    if (service) qs.set("service", service);
    if (logSev) qs.set("severity", logSev);
    if (logQ.trim()) qs.set("q", logQ.trim());
    const data = await apiJson<{ logs: OtelLogEntry[] }>(`/api/otel/logs?${qs.toString()}`);
    setLogs(data.logs || []);
  };

  const loadMetrics = async (metricName = selectedMetric) => {
    const qs = new URLSearchParams({ window_secs: String(windowSecs) });
    if (service) qs.set("service", service);
    if (metricName) qs.set("name", metricName);
    const data = await apiJson<MetricsResp>(`/api/otel/metrics?${qs.toString()}`);
    setMetricsData(data);
    if (!metricName && data.selected) setSelectedMetric(data.selected);
  };

  const refreshActive = async () => {
    try {
      if (tab === "overview") await loadOverview();
      else if (tab === "traces") await loadTraces();
      else if (tab === "logs") await loadLogs();
      else if (tab === "metrics") await loadMetrics();
    } catch {
      /* keep last good data */
    }
  };

  useEffect(() => {
    void refreshActive();
  }, [tab, windowSecs, service]);

  useEffect(() => {
    if (selectedTraceId && tab === "traces") {
      void loadTraceDetail(selectedTraceId);
    }
  }, [selectedTraceId, tab]);

  useEffect(() => {
    if (!live) return;
    const iv = window.setInterval(() => {
      if (!document.hidden) void refreshActive();
    }, 3000);
    return () => window.clearInterval(iv);
  }, [live, tab, windowSecs, service, traceFilterQ, traceFilterStatus, traceFilterMinMs, logSev, logQ, selectedMetric]);

  const switchTab = (next: MonTab) => {
    setTab(next);
    const url = new URL(window.location.href);
    url.searchParams.set("tab", next);
    if (next !== "traces") url.searchParams.delete("trace");
    window.history.replaceState(null, "", url.pathname + url.search);
  };

  const openTraceFromAnywhere = (tid: string) => {
    setTab("traces");
    setSelectedTraceId(tid);
    const url = new URL(window.location.href);
    url.searchParams.set("tab", "traces");
    url.searchParams.set("trace", tid);
    window.history.replaceState(null, "", url.pathname + url.search);
    void loadTraceDetail(tid);
  };

  const subbar = (
    <div class="subbar-wrap">
      <div class="subbar-inner">
        <div class="tabs" role="tablist">
          {(
            [
              ["overview", "Overview"],
              ["traces", "Trace Explorer"],
              ["logs", "Log Explorer"],
              ["metrics", "Metrics Explorer"],
            ] as const
          ).map(([id, label]) => (
            <button
              key={id}
              type="button"
              class={`tab${tab === id ? " active" : ""}`}
              onClick={() => switchTab(id)}
            >
              {label}
            </button>
          ))}
        </div>

        <div class="subbar-controls">
          <select
            class="ctrl-select"
            value={service}
            onChange={(e) => setService((e.currentTarget as HTMLSelectElement).value)}
          >
            <option value="">All services</option>
            {services.map((s) => (
              <option key={s} value={s}>{s}</option>
            ))}
          </select>
          <select
            class="ctrl-select"
            value={windowSecs}
            onChange={(e) => setWindowSecs(parseInt((e.currentTarget as HTMLSelectElement).value, 10))}
          >
            <option value="300">Last 5m</option>
            <option value="900">Last 15m</option>
            <option value="3600">Last 1h</option>
            <option value="21600">Last 6h</option>
            <option value="86400">Last 24h</option>
          </select>
          <label class="live-toggle">
            <input
              type="checkbox"
              checked={live}
              onChange={(e) => setLive((e.currentTarget as HTMLInputElement).checked)}
            />
            <span class="live-dot" />
            <span>Live</span>
          </label>
          <button type="button" class="btn-primary" onClick={() => void refreshActive()}>
            Refresh
          </button>
        </div>
      </div>
    </div>
  );

  const k = overview?.kpis;
  const eng = overview?.engine;

  // Waterfall math when traceDetail is loaded (server provides total_ms and per-span offset_ms).
  const wfSpans = traceDetail?.spans || [];
  const wfTotalMs = Math.max(
    0.1,
    traceDetail?.total_ms ||
      Math.max(...wfSpans.map((s) => (s.offset_ms || 0) + Math.max(0.01, s.duration_ms)), 0.1),
  );

  return (
    <>
      <AppHeader
        section="monitoring"
        contextBadge="Observability"
        subbar={subbar}
      />

      <main class="main-wrap">
        {/* OVERVIEW TAB */}
        {tab === "overview" && (
          <section class="panel">
            <div class="kpi-grid">
              <div class="kpi-card">
                <div class="kpi-label">Requests</div>
                <div class="kpi-val">{k ? k.total_requests.toLocaleString() : "—"}</div>
                <div class="kpi-sub">{k ? `${k.throughput_rps.toFixed(2)} req/s` : "—"}</div>
              </div>
              <div class="kpi-card">
                <div class="kpi-label">Latency (p50 / p95 / p99)</div>
                <div class="kpi-val">{k ? fmtMs(k.p50_ms) : "—"}</div>
                <div class="kpi-sub">
                  {k ? `p95 ${fmtMs(k.p95_ms)} · p99 ${fmtMs(k.p99_ms)}` : "—"}
                </div>
              </div>
              <div class="kpi-card">
                <div class="kpi-label">Error Rate</div>
                <div class={`kpi-val${k && k.error_rate_pct > 0 ? " val-err" : ""}`}>
                  {k ? `${k.error_rate_pct.toFixed(2)}%` : "—"}
                </div>
                <div class="kpi-sub">
                  {k ? `${k.error_requests} error req · ${k.error_logs} error logs` : "—"}
                </div>
              </div>
              <div class="kpi-card">
                <div class="kpi-label">RizzDB Child Spans</div>
                <div class="kpi-val">{k ? k.db_spans.toLocaleString() : "—"}</div>
                <div class="kpi-sub">{k ? `avg ${fmtMs(k.avg_db_ms)} per DB op` : "—"}</div>
              </div>
            </div>

            <div class="grid-2">
              <div class="card">
                <div class="card-head">
                  <h3>Latency Percentiles (p50 / p95 / p99)</h3>
                  <div class="legend">
                    <span><i style={{ background: "#1a73e8" }} />p50</span>
                    <span><i style={{ background: "#d97706" }} />p95</span>
                    <span><i style={{ background: "#7c3aed" }} />p99</span>
                  </div>
                </div>
                <LatencyChart buckets={overview?.buckets || []} />
              </div>

              <div class="card">
                <div class="card-head">
                  <h3>Request Throughput &amp; Errors</h3>
                  <div class="legend">
                    <span><i style={{ background: "#1a73e8" }} />OK</span>
                    <span><i style={{ background: "#dc2626" }} />Error</span>
                  </div>
                </div>
                <ThroughputChart buckets={overview?.buckets || []} />
              </div>
            </div>

            <div class="grid-2" style={{ marginTop: "14px" }}>
              <div class="card">
                <div class="card-head">
                  <h3>Top Routes</h3>
                  <span class="muted">sorted by request count</span>
                </div>
                <div class="table-wrap">
                  <table>
                    <thead>
                      <tr>
                        <th>Route</th>
                        <th>Reqs</th>
                        <th>Err %</th>
                        <th>p50</th>
                        <th>p95</th>
                      </tr>
                    </thead>
                    <tbody>
                      {!overview || overview.routes.length === 0 ? (
                        <tr>
                          <td colSpan={5} class="muted">No traced routes in this window yet.</td>
                        </tr>
                      ) : (
                        overview.routes.map((r) => (
                          <tr key={r.route}>
                            <td class="mono">{r.route}</td>
                            <td><strong>{r.requests}</strong></td>
                            <td>{r.error_rate_pct.toFixed(1)}%</td>
                            <td>{fmtMs(r.p50_ms)}</td>
                            <td>{fmtMs(r.p95_ms)}</td>
                          </tr>
                        ))
                      )}
                    </tbody>
                  </table>
                </div>
              </div>

              <div class="card">
                <div class="card-head">
                  <h3>RizzDB Storage Engine Health</h3>
                  <a href="/metrics" target="_blank" class="link-small">Prometheus /metrics ↗</a>
                </div>
                <div class="engine-grid">
                  <div class="eng-stat">
                    <span class="muted">Block Cache Hit</span>
                    <strong>{eng ? `${eng.cache_hit_pct.toFixed(1)}%` : "—"}</strong>
                  </div>
                  <div class="eng-stat">
                    <span class="muted">Cache Footprint</span>
                    <strong>{eng ? fmtBytes(eng.cache_bytes) : "—"}</strong>
                  </div>
                  <div class="eng-stat">
                    <span class="muted">WAL Appended</span>
                    <strong>{eng ? fmtBytes(eng.wal_appended_bytes) : "—"}</strong>
                  </div>
                  <div class="eng-stat">
                    <span class="muted">WAL Retained</span>
                    <strong>{eng ? fmtBytes(eng.wal_retained_bytes) : "—"}</strong>
                  </div>
                  <div class="eng-stat">
                    <span class="muted">LSM Flushes / Compactions</span>
                    <strong>{eng ? `${eng.lsm_flushes} / ${eng.lsm_compactions}` : "—"}</strong>
                  </div>
                  <div class="eng-stat">
                    <span class="muted">Active MVCC Pins / GC</span>
                    <strong>{eng ? `${eng.active_pins} / ${eng.gc_passes}` : "—"}</strong>
                  </div>
                </div>
              </div>
            </div>
          </section>
        )}

        {/* TRACES TAB */}
        {tab === "traces" && (
          <section class="panel">
            <div class="filter-bar">
              <input
                class="ctrl-input"
                placeholder="Search route, SQL, trace ID..."
                value={traceFilterQ}
                onInput={(e) => setTraceFilterQ((e.currentTarget as HTMLInputElement).value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") void loadTraces();
                }}
              />
              <select
                class="ctrl-select"
                value={traceFilterStatus}
                onChange={(e) => setTraceFilterStatus((e.currentTarget as HTMLSelectElement).value)}
              >
                <option value="">All statuses</option>
                <option value="ok">OK</option>
                <option value="error">Error</option>
              </select>
              <input
                class="ctrl-input ctrl-sm"
                type="number"
                placeholder="Min ms"
                value={traceFilterMinMs}
                onInput={(e) => setTraceFilterMinMs((e.currentTarget as HTMLInputElement).value)}
              />
              <button type="button" class="btn-primary" onClick={() => void loadTraces()}>
                Search
              </button>
            </div>

            <div class="traces-split">
              <div class="card">
                <div class="card-head">
                  <h3>Recent Traces</h3>
                  <span class="muted">{traces.length} traces</span>
                </div>
                <div class="table-wrap">
                  <table>
                    <thead>
                      <tr>
                        <th>Operation</th>
                        <th>Status</th>
                        <th>Duration</th>
                        <th>Spans</th>
                        <th>Time</th>
                      </tr>
                    </thead>
                    <tbody>
                      {traces.length === 0 ? (
                        <tr>
                          <td colSpan={5} class="muted">No traces match this filter.</td>
                        </tr>
                      ) : (
                        traces.map((t) => (
                          <tr
                            key={t.trace_id}
                            class={selectedTraceId === t.trace_id ? "row-selected" : ""}
                            style={{ cursor: "pointer" }}
                            onClick={() => openTraceFromAnywhere(t.trace_id)}
                          >
                            <td class="mono">{t.route || t.name}</td>
                            <td>
                              <span class={`pill ${t.status === "error" ? "pill-err" : "pill-ok"}`}>
                                {t.http_status || t.status.toUpperCase()}
                              </span>
                            </td>
                            <td><strong>{fmtMs(t.duration_ms)}</strong></td>
                            <td class="muted">{t.span_count} ({t.db_span_count} DB)</td>
                            <td class="muted">{fmtTimeFull(t.start_ms)}</td>
                          </tr>
                        ))
                      )}
                    </tbody>
                  </table>
                </div>
              </div>

              <div class="card">
                <div class="card-head">
                  <h3>Span Waterfall</h3>
                  {traceDetail && <span class="mono muted">{traceDetail.trace_id}</span>}
                </div>
                {!traceDetail ? (
                  <p class="muted" style={{ padding: "16px" }}>
                    Select any trace on the left to inspect its HTTP + RizzDB query span waterfall
                    and correlated logs.
                  </p>
                ) : (
                  <div class="waterfall-body">
                    {wfSpans.map((sp) => {
                      const offset = sp.offset_ms || 0;
                      const leftPct = Math.max(0, Math.min(98, (offset / wfTotalMs) * 100));
                      const widthPct = Math.max(2, (sp.duration_ms / wfTotalMs) * 100);
                      const isDb = sp.name.startsWith("rizzdb.");
                      const isErr = sp.status === "error" || sp.status_code === 2 || sp.http_status >= 500;
                      return (
                        <div
                          key={sp.span_id}
                          class={`wf-row${selectedSpan?.span_id === sp.span_id ? " active" : ""}`}
                          onClick={() => setSelectedSpan(sp)}
                        >
                          <div class="wf-name" title={sp.name}>
                            <span class={`wf-dot ${isErr ? "err" : isDb ? "db" : "http"}`} />
                            <span>{sp.name}</span>
                          </div>
                          <div class="wf-track">
                            <div
                              class={`wf-bar ${isErr ? "err" : isDb ? "db" : "http"}`}
                              style={{ left: `${leftPct}%`, width: `${Math.min(100 - leftPct, widthPct)}%` }}
                            />
                          </div>
                          <div class="wf-dur">{fmtMs(sp.duration_ms)}</div>
                        </div>
                      );
                    })}

                    {selectedSpan && (
                      <div class="span-inspector">
                        <h4>Span Detail: {selectedSpan.name}</h4>
                        <div class="kv-grid">
                          <span class="muted">Service</span><span>{selectedSpan.service}</span>
                          <span class="muted">Duration</span><span>{fmtMs(selectedSpan.duration_ms)}</span>
                          {selectedSpan.db_plan && (
                            <>
                              <span class="muted">RizzDB Plan</span>
                              <span class="mono">{selectedSpan.db_plan}</span>
                            </>
                          )}
                          {selectedSpan.db_statement && (
                            <>
                              <span class="muted">Statement</span>
                              <code class="mono">{selectedSpan.db_statement}</code>
                            </>
                          )}
                        </div>
                      </div>
                    )}

                    {traceDetail.logs && traceDetail.logs.length > 0 && (
                      <div class="span-inspector" style={{ marginTop: "12px" }}>
                        <h4>Correlated Logs ({traceDetail.logs.length})</h4>
                        {traceDetail.logs.map((l, idx) => {
                          const sev = String(l.severity || l.severity_text || "INFO").toUpperCase();
                          return (
                            <div key={l.id ?? idx} class="corr-log-row">
                              <span class="muted mono">{fmtTimeFull(l.timestamp_ms)}</span>
                              <span class={`pill ${sev === "ERROR" ? "pill-err" : sev === "WARN" ? "pill-warn" : "pill-info"}`}>
                                {sev}
                              </span>
                              <span class="mono">{l.body}</span>
                            </div>
                          );
                        })}
                      </div>
                    )}
                  </div>
                )}
              </div>
            </div>
          </section>
        )}

        {/* LOGS TAB */}
        {tab === "logs" && (
          <section class="panel">
            <div class="filter-bar">
              <select
                class="ctrl-select"
                value={logSev}
                onChange={(e) => setLogSev((e.currentTarget as HTMLSelectElement).value)}
              >
                <option value="">All severities</option>
                <option value="INFO">INFO</option>
                <option value="WARN">WARN</option>
                <option value="ERROR">ERROR</option>
              </select>
              <input
                class="ctrl-input"
                placeholder="Filter log message or trace ID..."
                value={logQ}
                onInput={(e) => setLogQ((e.currentTarget as HTMLInputElement).value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") void loadLogs();
                }}
              />
              <button type="button" class="btn-primary" onClick={() => void loadLogs()}>
                Filter
              </button>
            </div>

            <div class="card">
              <div class="card-head">
                <h3>Structured Log Stream</h3>
                <span class="muted">{logs.length} entries</span>
              </div>
              <div class="table-wrap">
                <table>
                  <thead>
                    <tr>
                      <th>Timestamp</th>
                      <th>Severity</th>
                      <th>Service</th>
                      <th>Message</th>
                      <th>Trace</th>
                    </tr>
                  </thead>
                  <tbody>
                    {logs.length === 0 ? (
                      <tr>
                        <td colSpan={5} class="muted">No logs in this window.</td>
                      </tr>
                    ) : (
                      logs.map((l) => (
                        <tr key={l.id}>
                          <td class="mono muted">{fmtTimeFull(l.timestamp_ms)}</td>
                          <td>
                            <span
                              class={`pill ${
                                l.severity_text === "ERROR"
                                  ? "pill-err"
                                  : l.severity_text === "WARN"
                                    ? "pill-warn"
                                    : "pill-info"
                              }`}
                            >
                              {l.severity_text}
                            </span>
                          </td>
                          <td>{l.service}</td>
                          <td class="mono">{l.body}</td>
                          <td>
                            {l.trace_id ? (
                              (() => {
                                const tid = l.trace_id;
                                return (
                                  <button
                                    type="button"
                                    class="link-btn mono"
                                    onClick={() => openTraceFromAnywhere(tid)}
                                  >
                                    {tid.slice(0, 12)}…
                                  </button>
                                );
                              })()
                            ) : (
                              <span class="muted">—</span>
                            )}
                          </td>
                        </tr>
                      ))
                    )}
                  </tbody>
                </table>
              </div>
            </div>
          </section>
        )}

        {/* METRICS TAB */}
        {tab === "metrics" && (
          <section class="panel">
            <div class="grid-2">
              <div class="card">
                <div class="card-head">
                  <h3>Metric Catalog</h3>
                  <span class="muted">{metricsData?.metrics.length || 0} series</span>
                </div>
                <div class="table-wrap">
                  <table>
                    <thead>
                      <tr>
                        <th>Metric Name</th>
                        <th>Unit</th>
                        <th>Latest</th>
                        <th>Points</th>
                      </tr>
                    </thead>
                    <tbody>
                      {!metricsData || metricsData.metrics.length === 0 ? (
                        <tr>
                          <td colSpan={4} class="muted">No metrics ingested in this window.</td>
                        </tr>
                      ) : (
                        metricsData.metrics.map((m) => (
                          <tr
                            key={m.name}
                            class={selectedMetric === m.name ? "row-selected" : ""}
                            style={{ cursor: "pointer" }}
                            onClick={() => {
                              setSelectedMetric(m.name);
                              void loadMetrics(m.name);
                            }}
                          >
                            <td class="mono">{m.name}</td>
                            <td class="muted">{m.unit || "—"}</td>
                            <td><strong>{Number(m.latest || 0).toFixed(2)}</strong></td>
                            <td class="muted">{m.points}</td>
                          </tr>
                        ))
                      )}
                    </tbody>
                  </table>
                </div>
              </div>

              <div class="card">
                <div class="card-head">
                  <h3>{metricsData?.selected || "Select a Metric"}</h3>
                  {metricsData?.selected && (
                    <span class="muted">
                      Latest: <strong>{Number(metricsData.latest || 0).toFixed(2)}</strong>
                    </span>
                  )}
                </div>
                <MetricSeriesChart series={metricsData?.series || []} />
              </div>
            </div>
          </section>
        )}
      </main>
    </>
  );
}
