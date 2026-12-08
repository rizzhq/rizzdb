import { Fragment } from "preact";
import { useEffect, useRef, useState } from "preact/hooks";
import { AppHeader } from "../components/AppHeader";
import { SqlWorkbench } from "../components/SqlWorkbench";
import { apiJson } from "../lib/api";
import { fmtBytes, fmtHourMin, fmtMs, fmtTimeFull } from "../lib/format";
import type {
  OtelLogEntry,
  OtelOverview,
  OtelSpanDetail,
  OtelTraceSummary,
} from "../lib/types";

type MonTab = "overview" | "traces" | "logs";

interface TraceDetailResp {
  trace_id: string;
  total_ms?: number;
  spans: OtelSpanDetail[];
  logs: OtelLogEntry[];
}

interface TreeSpanNode {
  span: OtelSpanDetail;
  depth: number;
  hasNext: boolean;
  ancestorHasNext: boolean[];
}

function isRunnableSql(stmt: string | undefined): boolean {
  if (!stmt) return false;
  const first = stmt.trim().split(/\s+/)[0]?.toUpperCase() || "";
  return first === "SELECT" || first === "WITH" || first === "EXPLAIN";
}

function extractLogSql(log: OtelLogEntry): string | null {
  const attrs = log.attributes || {};
  for (const k of ["db.statement", "sql", "query", "rizzdb.sql"]) {
    const val = attrs[k];
    if (typeof val === "string" && isRunnableSql(val)) return val.trim();
  }
  if (typeof log.body === "string" && isRunnableSql(log.body)) {
    return log.body.trim();
  }
  return null;
}

function summarizeSpanName(sp: OtelSpanDetail): string {
  const stmt = (sp.db_statement || "").trim().replace(/\s+/g, " ");
  if (stmt && sp.name.startsWith("rizzdb.") && !sp.name.startsWith("rizzdb.phase.")) {
    if (stmt.length <= 44) return stmt;
    const fromMatch = stmt.match(/FROM\s+([a-zA-Z0-9_]+)/i);
    const verb = stmt.split(/\s+/)[0]?.toUpperCase() || "SQL";
    if (fromMatch) {
      return `${verb} ${fromMatch[1]} · ${stmt.slice(0, 26)}…`;
    }
    return `${stmt.slice(0, 42)}…`;
  }
  if (sp.name.startsWith("rizzdb.phase.")) {
    return sp.name.slice("rizzdb.phase.".length);
  }
  return sp.name;
}

function buildSpanTree(spans: OtelSpanDetail[]): TreeSpanNode[] {
  const byId = new Map<string, OtelSpanDetail>();
  for (const sp of spans) {
    byId.set(sp.span_id, sp);
  }
  const childrenMap = new Map<string, OtelSpanDetail[]>();
  const roots: OtelSpanDetail[] = [];

  for (const sp of spans) {
    const pid = sp.parent_span_id || "";
    if (pid && pid !== sp.span_id && byId.has(pid)) {
      const list = childrenMap.get(pid) || [];
      list.push(sp);
      childrenMap.set(pid, list);
    } else {
      roots.push(sp);
    }
  }

  const byTime = (a: OtelSpanDetail, b: OtelSpanDetail) =>
    (a.offset_ms || 0) - (b.offset_ms || 0) || (a.start_ms || 0) - (b.start_ms || 0);
  roots.sort(byTime);
  for (const kids of childrenMap.values()) {
    kids.sort(byTime);
  }

  const out: TreeSpanNode[] = [];
  const visited = new Set<string>();
  const walk = (node: OtelSpanDetail, depth: number, hasNext: boolean, ancestorHasNext: boolean[]) => {
    if (visited.has(node.span_id)) return;
    visited.add(node.span_id);
    out.push({ span: node, depth, hasNext, ancestorHasNext });
    const kids = childrenMap.get(node.span_id) || [];
    const nextAnc = depth > 0 ? [...ancestorHasNext, hasNext] : ancestorHasNext;
    kids.forEach((child, idx) => {
      walk(child, depth + 1, idx < kids.length - 1, nextAnc);
    });
  };

  roots.forEach((r, idx) => walk(r, 0, idx < roots.length - 1, []));
  // Include any cyclic/orphaned spans safely if present.
  for (const sp of spans) {
    if (!visited.has(sp.span_id)) {
      out.push({ span: sp, depth: 0, hasNext: false, ancestorHasNext: [] });
    }
  }
  return out;
}

const NOISE_LOG_PATHS = ["/api/health", "/api/categories", "/api/session/customer", "/api/memory"];
function isNoiseLog(body: string): boolean {
  return NOISE_LOG_PATHS.some((p) => body.includes(p));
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
        const hm = fmtHourMin(b.ts_ms);
        return (
          <g key={i}>
            <circle cx={x} cy={yOf(b.p99_ms)} r={single ? 5 : 3.5} fill="#7c3aed">
              <title>{`${hm} · p99 ${b.p99_ms.toFixed(1)} ms (${b.requests} req)`}</title>
            </circle>
            <circle cx={x} cy={yOf(b.p95_ms)} r={single ? 5.5 : 4} fill="#d97706">
              <title>{`${hm} · p95 ${b.p95_ms.toFixed(1)} ms (${b.requests} req)`}</title>
            </circle>
            <circle cx={x} cy={yOf(b.p50_ms)} r={single ? 6 : 4} fill="#1a73e8">
              <title>{`${hm} · p50 ${b.p50_ms.toFixed(1)} ms (${b.requests} req)`}</title>
            </circle>
          </g>
        );
      })}

      <text x={padL} y={h - 6} fill="#64748b" font-size="10">
        {fmtHourMin(visible[0].ts_ms)}
      </text>
      {visible.length >= 3 && (
        <text x={(padL + w - padR) / 2} y={h - 6} text-anchor="middle" fill="#64748b" font-size="10">
          {fmtHourMin(visible[Math.floor(visible.length / 2)].ts_ms)}
        </text>
      )}
      <text x={w - padR} y={h - 6} text-anchor="end" fill="#64748b" font-size="10">
        {fmtHourMin(visible[visible.length - 1].ts_ms)}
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
        const hm = fmtHourMin(b.ts_ms);
        return (
          <g key={i}>
            <rect x={x} y={y} width={bw} height={bh} rx="3" fill="#1a73e8" opacity="0.88">
              <title>{`${hm} · ${b.requests} req, ${b.errors} err`}</title>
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
        {fmtHourMin(visible[0].ts_ms)}
      </text>
      {visible.length >= 3 && (
        <text x={(padL + w - padR) / 2} y={h - 6} text-anchor="middle" fill="#64748b" font-size="10">
          {fmtHourMin(visible[Math.floor(visible.length / 2)].ts_ms)}
        </text>
      )}
      <text x={w - padR} y={h - 6} text-anchor="end" fill="#64748b" font-size="10">
        {fmtHourMin(visible[visible.length - 1].ts_ms)}
      </text>
    </svg>
  );
}

interface ParsedMonRoute {
  basePath: string;
  tab: MonTab;
  traceId: string | null;
  spanId: string | null;
  logId: string | null;
  q: string;
  status: string;
  minMs: string;
  sev: string;
  windowSecs: number;
  sql: boolean;
  wasLegacyQuery: boolean;
}

const VALID_WINDOWS = new Set([300, 900, 3600, 21600, 86400]);

function parseMonitoringLocation(pathname: string, search: string): ParsedMonRoute {
  const qs = new URLSearchParams(search);
  const embedded = pathname === "/monitoring" || pathname.startsWith("/monitoring/");
  const basePath = embedded ? "/monitoring" : "";
  const rest = (embedded ? pathname.slice("/monitoring".length) : pathname)
    .replace(/^\/+/, "")
    .replace(/\/+$/, "");
  const segs = rest ? rest.split("/") : [];

  let tab: MonTab = "overview";
  let traceId: string | null = null;
  let logId: string | null = null;
  let wasLegacyQuery = false;

  if (segs[0] === "traces") {
    tab = "traces";
    if (segs[1]) traceId = decodeURIComponent(segs[1]);
  } else if (segs[0] === "logs") {
    tab = "logs";
    if (segs[1]) logId = decodeURIComponent(segs[1]);
  } else if (segs[0] === "overview" || segs.length === 0) {
    const legacyTab = qs.get("tab");
    if (legacyTab === "traces" || legacyTab === "logs") {
      tab = legacyTab;
      wasLegacyQuery = true;
    } else if (legacyTab === "overview") {
      wasLegacyQuery = true;
    }
  }

  if (!traceId && qs.get("trace")) {
    traceId = qs.get("trace");
    tab = "traces";
    wasLegacyQuery = true;
  }
  if (!logId && qs.get("log")) {
    logId = qs.get("log");
    tab = "logs";
    wasLegacyQuery = true;
  }

  const rawWin = parseInt(qs.get("window_secs") || "", 10);
  const windowSecs = VALID_WINDOWS.has(rawWin) ? rawWin : 3600;

  return {
    basePath,
    tab,
    traceId,
    spanId: qs.get("span"),
    logId,
    q: qs.get("q") || "",
    status: qs.get("status") || "",
    minMs: qs.get("min_ms") || "",
    sev: qs.get("sev") || "",
    windowSecs,
    sql: embedded && qs.get("sql") === "1",
    wasLegacyQuery,
  };
}

function buildMonitoringUrl(
  basePath: string,
  opts: {
    tab: MonTab;
    traceId?: string | null;
    spanId?: string | null;
    logId?: string | null;
    q?: string;
    status?: string;
    minMs?: string;
    sev?: string;
    windowSecs?: number;
    sql?: boolean;
  },
): string {
  let path = basePath || "/";
  if (opts.tab === "traces") {
    path = opts.traceId
      ? `${basePath}/traces/${encodeURIComponent(opts.traceId)}`
      : `${basePath}/traces`;
  } else if (opts.tab === "logs") {
    path = opts.logId
      ? `${basePath}/logs/${encodeURIComponent(opts.logId)}`
      : `${basePath}/logs`;
  }
  const qs = new URLSearchParams();
  if (opts.tab === "traces") {
    if (opts.spanId && opts.traceId) qs.set("span", opts.spanId);
    if (opts.q?.trim()) qs.set("q", opts.q.trim());
    if (opts.status) qs.set("status", opts.status);
    if (opts.minMs?.trim()) qs.set("min_ms", opts.minMs.trim());
  } else if (opts.tab === "logs") {
    if (opts.q?.trim()) qs.set("q", opts.q.trim());
    if (opts.sev) qs.set("sev", opts.sev);
  }
  if (opts.windowSecs && opts.windowSecs !== 3600) {
    qs.set("window_secs", String(opts.windowSecs));
  }
  if (opts.sql) qs.set("sql", "1");
  const s = qs.toString();
  return s ? `${path}?${s}` : path;
}

const SPAN_PHASE_COLORS: Record<string, string> = {
  plan: "#6366f1",
  scan: "#2563eb",
  file_read: "#d97706",
  ordered_read: "#0891b2",
  point_read: "#0d9488",
  facet_candidates: "#7c3aed",
  facet_count: "#16a34a",
  aggregate: "#16a34a",
  join_build: "#9333ea",
  join_probe: "#7c3aed",
  sort: "#db2777",
  materialize: "#64748b",
  other: "#94a3b8",
};

function extractSpanPhases(span: OtelSpanDetail | null): [string, number][] {
  if (!span?.attributes) return [];
  const phases: [string, number][] = [];
  for (const [k, v] of Object.entries(span.attributes)) {
    if (k.startsWith("db.rizzdb.phase_ms.")) {
      const ms = Number(v);
      if (Number.isFinite(ms) && ms > 0) {
        phases.push([k.slice("db.rizzdb.phase_ms.".length), ms]);
      }
    }
  }
  phases.sort((a, b) => b[1] - a[1]);
  return phases;
}

export function MonitoringApp() {
  const embeddedInShop =
    window.location.pathname === "/monitoring" ||
    window.location.pathname.startsWith("/monitoring/");
  const initRoute = parseMonitoringLocation(window.location.pathname, window.location.search);
  const basePath = initRoute.basePath;

  const [tab, setTab] = useState<MonTab>(initRoute.tab);
  const [windowSecs, setWindowSecs] = useState(initRoute.windowSecs);
  const [service, setService] = useState("");
  const [services, setServices] = useState<string[]>([]);
  const [live, setLive] = useState(true);
  const tracesSeqRef = useRef(0);

  const [overview, setOverview] = useState<OtelOverview | null>(null);
  const [routeSort, setRouteSort] = useState<"requests" | "p95">("requests");

  const [traces, setTraces] = useState<OtelTraceSummary[]>([]);
  const [traceFilterQ, setTraceFilterQ] = useState(initRoute.tab === "traces" ? initRoute.q : "");
  const [traceFilterStatus, setTraceFilterStatus] = useState(initRoute.status);
  const [traceFilterMinMs, setTraceFilterMinMs] = useState(initRoute.minMs);
  const [selectedTraceId, setSelectedTraceId] = useState<string | null>(initRoute.traceId);
  const [targetSpanId, setTargetSpanId] = useState<string | null>(initRoute.spanId);
  const [traceDetail, setTraceDetail] = useState<TraceDetailResp | null>(null);
  const [selectedSpan, setSelectedSpan] = useState<OtelSpanDetail | null>(null);

  const [logs, setLogs] = useState<OtelLogEntry[]>([]);
  const [logSev, setLogSev] = useState(initRoute.sev);
  const [logQ, setLogQ] = useState(initRoute.tab === "logs" ? initRoute.q : "");
  const [hideNoise, setHideNoise] = useState(!initRoute.logId);
  const [expandedLogKey, setExpandedLogKey] = useState<string | null>(initRoute.logId);
  const [targetLogId, setTargetLogId] = useState<string | null>(initRoute.logId);
  const [expandedTraceLogKey, setExpandedTraceLogKey] = useState<string | null>(null);
  const [copiedLogKey, setCopiedLogKey] = useState<string | null>(null);

  const [sqlOpen, setSqlOpen] = useState(initRoute.sql);
  const [sqlInitial, setSqlInitial] = useState<string>("");
  const [sqlAutoMode, setSqlAutoMode] = useState<"run" | "explain" | null>(null);

  // Normalize legacy ?tab=... query links to clean path URLs on first load.
  useEffect(() => {
    if (initRoute.wasLegacyQuery) {
      const canonical = buildMonitoringUrl(basePath, {
        tab: initRoute.tab,
        traceId: initRoute.traceId,
        spanId: initRoute.spanId,
        logId: initRoute.logId,
        q: initRoute.q,
        status: initRoute.status,
        minMs: initRoute.minMs,
        sev: initRoute.sev,
        sql: initRoute.sql,
      });
      window.history.replaceState(null, "", canonical);
    }
  }, []);

  // Handle browser Back / Forward across clean Monitoring paths.
  useEffect(() => {
    const onPop = () => {
      const r = parseMonitoringLocation(window.location.pathname, window.location.search);
      setTab(r.tab);
      setWindowSecs(r.windowSecs);
      setSelectedTraceId(r.traceId);
      setTargetSpanId(r.spanId);
      if (r.tab === "traces") {
        setTraceFilterQ(r.q);
        setTraceFilterStatus(r.status);
        setTraceFilterMinMs(r.minMs);
        if (!r.traceId) {
          setTraceDetail(null);
          setSelectedSpan(null);
        }
        void loadTraces({ q: r.q, status: r.status, minMs: r.minMs, windowSecs: r.windowSecs });
      } else if (r.tab === "logs") {
        setLogQ(r.q);
        setLogSev(r.sev);
        setTargetLogId(r.logId);
        setExpandedLogKey(r.logId);
        if (r.logId) setHideNoise(false);
        void loadLogs({ sev: r.sev, q: r.q });
      }
      setSqlOpen(r.sql);
    };
    window.addEventListener("popstate", onPop);
    return () => window.removeEventListener("popstate", onPop);
  }, []);

  const openSqlWorkbench = (sql = "", mode: "run" | "explain" | null = null) => {
    setSqlInitial(sql);
    setSqlAutoMode(mode);
    setSqlOpen(true);
  };

  const closeSqlWorkbench = () => {
    setSqlOpen(false);
    setSqlAutoMode(null);
    const url = new URL(window.location.href);
    if (url.searchParams.has("sql")) {
      url.searchParams.delete("sql");
      window.history.replaceState(null, "", url.pathname + url.search);
    }
  };

  const loadOverview = async () => {
    const qs = new URLSearchParams({ window_secs: String(windowSecs) });
    if (service) qs.set("service", service);
    const data = await apiJson<OtelOverview>(`/api/otel/overview?${qs.toString()}`);
    setOverview(data);
    if (data.services) setServices(data.services);
  };

  const loadTraces = async (overrides?: {
    q?: string;
    status?: string;
    minMs?: string;
    windowSecs?: number;
  }) => {
    const seq = ++tracesSeqRef.current;
    const q = overrides?.q !== undefined ? overrides.q : traceFilterQ;
    const status = overrides?.status !== undefined ? overrides.status : traceFilterStatus;
    const minMs = overrides?.minMs !== undefined ? overrides.minMs : traceFilterMinMs;
    const win = overrides?.windowSecs !== undefined ? overrides.windowSecs : windowSecs;
    const qs = new URLSearchParams({ window_secs: String(win), limit: "60" });
    if (service) qs.set("service", service);
    if (q.trim()) qs.set("q", q.trim());
    if (status) qs.set("status", status);
    if (minMs.trim()) qs.set("min_ms", minMs.trim());
    const data = await apiJson<{ traces: OtelTraceSummary[] }>(`/api/otel/traces?${qs.toString()}`);
    if (seq !== tracesSeqRef.current) return;
    setTraces(data.traces || []);
  };

  const loadTraceDetail = async (tid: string, focusSpanId: string | null = null) => {
    setSelectedTraceId(tid);
    setExpandedTraceLogKey(null);
    const data = await apiJson<TraceDetailResp>(`/api/otel/traces/${encodeURIComponent(tid)}`);
    setTraceDetail(data);
    const wanted = focusSpanId || targetSpanId;
    const matched = wanted ? data.spans?.find((s) => s.span_id === wanted) || null : null;
    setSelectedSpan(matched || data.spans?.[0] || null);
  };

  const loadLogs = async (overrides?: { sev?: string; q?: string }) => {
    const sev = overrides?.sev !== undefined ? overrides.sev : logSev;
    const q = overrides?.q !== undefined ? overrides.q : logQ;
    const qs = new URLSearchParams({ window_secs: String(windowSecs), limit: "200" });
    if (service) qs.set("service", service);
    if (sev) qs.set("severity", sev);
    if (q.trim()) qs.set("q", q.trim());
    const data = await apiJson<{ logs: OtelLogEntry[] }>(`/api/otel/logs?${qs.toString()}`);
    setLogs(data.logs || []);
  };

  const refreshActive = async () => {
    try {
      if (tab === "overview") await loadOverview();
      else if (tab === "traces") await loadTraces();
      else if (tab === "logs") await loadLogs();
    } catch {
      /* keep last good data */
    }
  };

  useEffect(() => {
    void refreshActive();
  }, [tab, windowSecs, service]);

  useEffect(() => {
    if (selectedTraceId && tab === "traces") {
      void loadTraceDetail(selectedTraceId, targetSpanId);
    }
  }, [selectedTraceId, targetSpanId, tab]);

  useEffect(() => {
    if (tab !== "logs" || !targetLogId) return;
    const row = document.querySelector<HTMLElement>(`tr[data-log-key="${CSS.escape(targetLogId)}"]`);
    if (row) {
      row.scrollIntoView({ behavior: "smooth", block: "center" });
    }
  }, [tab, targetLogId, logs.length]);

  useEffect(() => {
    if (!live) return;
    const iv = window.setInterval(() => {
      if (!document.hidden) void refreshActive();
    }, 3000);
    return () => window.clearInterval(iv);
  }, [live, tab, windowSecs, service, traceFilterQ, traceFilterStatus, traceFilterMinMs, logSev, logQ]);

  const switchTab = (next: MonTab) => {
    setTab(next);
    const nextUrl = buildMonitoringUrl(basePath, {
      tab: next,
      traceId: next === "traces" ? selectedTraceId : null,
      spanId: next === "traces" ? targetSpanId : null,
      logId: next === "logs" ? targetLogId : null,
      q: next === "traces" ? traceFilterQ : next === "logs" ? logQ : "",
      status: next === "traces" ? traceFilterStatus : "",
      minMs: next === "traces" ? traceFilterMinMs : "",
      sev: next === "logs" ? logSev : "",
    });
    window.history.pushState(null, "", nextUrl);
  };

  const openTraceFromAnywhere = (tid: string, focusSpanId: string | null = null) => {
    setTab("traces");
    setSelectedTraceId(tid);
    setTargetSpanId(focusSpanId);
    const nextUrl = buildMonitoringUrl(basePath, {
      tab: "traces",
      traceId: tid,
      spanId: focusSpanId,
      q: traceFilterQ,
      status: traceFilterStatus,
      minMs: traceFilterMinMs,
    });
    window.history.pushState(null, "", nextUrl);
    void loadTraceDetail(tid, focusSpanId);
  };

  const selectSpanInWaterfall = (sp: OtelSpanDetail) => {
    setSelectedSpan(sp);
    setTargetSpanId(sp.span_id);
    if (selectedTraceId) {
      const nextUrl = buildMonitoringUrl(basePath, {
        tab: "traces",
        traceId: selectedTraceId,
        spanId: sp.span_id,
        q: traceFilterQ,
        status: traceFilterStatus,
        minMs: traceFilterMinMs,
      });
      window.history.replaceState(null, "", nextUrl);
    }
  };

  const openLogFromAnywhere = (logKey: string, fallbackQuery = "") => {
    setTab("logs");
    setHideNoise(false);
    setLogSev("");
    setLogQ(fallbackQuery);
    setTargetLogId(logKey);
    setExpandedLogKey(logKey);
    const nextUrl = buildMonitoringUrl(basePath, {
      tab: "logs",
      logId: logKey,
      q: fallbackQuery,
    });
    window.history.pushState(null, "", nextUrl);
    void loadLogs({ sev: "", q: fallbackQuery });
  };

  const toggleExpandLogRow = (rowKey: string, nextOpen: boolean) => {
    setExpandedLogKey(nextOpen ? rowKey : null);
    setTargetLogId(nextOpen ? rowKey : null);
    const nextUrl = buildMonitoringUrl(basePath, {
      tab: "logs",
      logId: nextOpen ? rowKey : null,
      q: logQ,
      sev: logSev,
    });
    window.history.replaceState(null, "", nextUrl);
  };

  const copyLogPermalink = (rowKey: string) => {
    const cleanPath = buildMonitoringUrl(basePath, { tab: "logs", logId: rowKey });
    const fullUrl = `${window.location.origin}${cleanPath}`;
    try {
      void navigator.clipboard.writeText(fullUrl);
    } catch {
      /* ignore */
    }
    setCopiedLogKey(rowKey);
    window.setTimeout(() => setCopiedLogKey((cur) => (cur === rowKey ? null : cur)), 1800);
  };

  const jumpToRouteTraces = (route: string) => {
    setTraceFilterQ(route);
    setTraceFilterStatus("");
    setTraceFilterMinMs("");
    setSelectedTraceId(null);
    setTargetSpanId(null);
    setTraceDetail(null);
    setSelectedSpan(null);
    const wasTraces = tab === "traces";
    setTab("traces");
    const nextUrl = buildMonitoringUrl(basePath, { tab: "traces", q: route, windowSecs });
    window.history.pushState(null, "", nextUrl);
    if (wasTraces) {
      void loadTraces({ q: route, status: "", minMs: "", windowSecs });
    }
  };

  const applyTraceQuickChip = (preset: "all" | "slow" | "errors" | "products" | "orders") => {
    let q = "";
    let status = "";
    let minMs = "";
    if (preset === "slow") minMs = "50";
    else if (preset === "errors") status = "error";
    else if (preset === "products") q = "/api/products";
    else if (preset === "orders") q = "/api/orders";
    setTraceFilterQ(q);
    setTraceFilterStatus(status);
    setTraceFilterMinMs(minMs);
    const nextUrl = buildMonitoringUrl(basePath, {
      tab: "traces",
      traceId: selectedTraceId,
      spanId: targetSpanId,
      q,
      status,
      minMs,
      windowSecs,
    });
    window.history.replaceState(null, "", nextUrl);
    void loadTraces({ q, status, minMs });
  };

  const activeTracePreset =
    !traceFilterQ && !traceFilterStatus && !traceFilterMinMs
      ? "all"
      : traceFilterMinMs === "50" && !traceFilterQ && !traceFilterStatus
        ? "slow"
        : traceFilterStatus === "error" && !traceFilterQ && !traceFilterMinMs
          ? "errors"
          : traceFilterQ === "/api/products" && !traceFilterStatus && !traceFilterMinMs
            ? "products"
            : traceFilterQ === "/api/orders" && !traceFilterStatus && !traceFilterMinMs
              ? "orders"
              : null;

  const subbar = (
    <div class="subbar-wrap">
      <div class="subbar-inner">
        <div class="tabs" role="tablist">
          {(
            [
              ["overview", "Overview"],
              ["traces", "Traces"],
              ["logs", "Logs"],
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
            aria-label="Filter by service"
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
            aria-label="Time window"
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
        </div>
      </div>
    </div>
  );

  const k = overview?.kpis;
  const eng = overview?.engine;

  const sortedRoutes = [...(overview?.routes || [])].sort((a, b) =>
    routeSort === "p95" ? b.p95_ms - a.p95_ms : b.requests - a.requests,
  );

  const visibleLogs = hideNoise
    ? logs.filter((l) => !isNoiseLog(l.body || "") || String(l.id ?? "") === targetLogId)
    : logs;
  const hiddenNoiseCount = logs.length - visibleLogs.length;

  // Hierarchical span tree + waterfall timing math.
  const wfSpans = traceDetail?.spans || [];
  const wfTree = buildSpanTree(wfSpans);
  const wfTotalMs = Math.max(
    0.1,
    traceDetail?.total_ms ||
      Math.max(...wfSpans.map((s) => (s.offset_ms || 0) + Math.max(0.01, s.duration_ms)), 0.1),
  );

  const spanAttrEntries = selectedSpan?.attributes
    ? Object.entries(selectedSpan.attributes).filter(
        ([kName, v]) =>
          v !== null &&
          v !== undefined &&
          v !== "" &&
          kName !== "db.statement" &&
          kName !== "rizzdb.plan",
      )
    : [];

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
                <div class="kpi-sub">{k ? `${Number(k.throughput_rps || 0).toFixed(2)} req/s` : "—"}</div>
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
                  {k ? `${Number(k.error_rate_pct || 0).toFixed(2)}%` : "—"}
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
                  <h3>Endpoints</h3>
                  <div class="quick-chips">
                    <button
                      type="button"
                      class={`qchip${routeSort === "requests" ? " active" : ""}`}
                      onClick={() => setRouteSort("requests")}
                    >
                      Most Frequent
                    </button>
                    <button
                      type="button"
                      class={`qchip${routeSort === "p95" ? " active" : ""}`}
                      onClick={() => setRouteSort("p95")}
                    >
                      Slowest p95
                    </button>
                  </div>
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
                      {sortedRoutes.length === 0 ? (
                        <tr>
                          <td colSpan={5} class="muted">No traced routes in this window yet.</td>
                        </tr>
                      ) : (
                        sortedRoutes.map((r) => (
                          <tr
                            key={r.route}
                            class="row-click"
                            title="Click to inspect traces for this route"
                            onClick={() => jumpToRouteTraces(r.route)}
                          >
                            <td class="mono">{r.route}</td>
                            <td><strong>{r.requests}</strong></td>
                            <td>
                              <span class={r.error_rate_pct > 0 ? "val-err" : "muted"}>
                                {Number(r.error_rate_pct || 0).toFixed(1)}%
                              </span>
                            </td>
                            <td>{fmtMs(r.p50_ms)}</td>
                            <td><strong>{fmtMs(r.p95_ms)}</strong></td>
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
                </div>
                <div class="engine-grid">
                  <div class="eng-stat">
                    <span class="muted">Block Cache Hit</span>
                    <strong>{eng ? `${Number(eng.cache_hit_pct || 0).toFixed(1)}%` : "—"}</strong>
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
              <div class="quick-chips">
                {(
                  [
                    ["all", "All"],
                    ["slow", "Slow >50ms"],
                    ["errors", "Errors only"],
                    ["products", "Products API"],
                    ["orders", "Orders API"],
                  ] as const
                ).map(([id, label]) => (
                  <button
                    key={id}
                    type="button"
                    class={`qchip${activeTracePreset === id ? " active" : ""}`}
                    onClick={() => applyTraceQuickChip(id)}
                  >
                    {label}
                  </button>
                ))}
              </div>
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
                aria-label="Filter by trace status"
                value={traceFilterStatus}
                onChange={(e) => {
                  const val = (e.currentTarget as HTMLSelectElement).value;
                  setTraceFilterStatus(val);
                  void loadTraces({ status: val });
                }}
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
                onKeyDown={(e) => {
                  if (e.key === "Enter") void loadTraces();
                }}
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
                            class={selectedTraceId === t.trace_id ? "row-selected row-click" : "row-click"}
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
                  {traceDetail && <span class="mono muted">{traceDetail.trace_id.slice(0, 16)}…</span>}
                </div>
                {!traceDetail ? (
                  <p class="muted" style={{ padding: "16px 4px" }}>
                    Select any trace on the left to inspect its HTTP + RizzDB query span waterfall,
                    run or EXPLAIN ANALYZE captured SQL, and view correlated logs.
                  </p>
                ) : (
                  <div class="waterfall-body">
                    {wfTree.map(({ span: sp, depth, hasNext, ancestorHasNext }) => {
                      const offset = sp.offset_ms || 0;
                      const leftPct = Math.max(0, Math.min(98, (offset / wfTotalMs) * 100));
                      const widthPct = Math.max(2, (sp.duration_ms / wfTotalMs) * 100);
                      const isPhase = sp.name.startsWith("rizzdb.phase.");
                      const isDb = sp.name.startsWith("rizzdb.") && !isPhase;
                      const isErr = sp.status === "error" || sp.status_code === 2 || sp.http_status >= 500;
                      const kindCls = isErr ? "err" : isPhase ? "phase" : isDb ? "db" : "http";
                      const label = summarizeSpanName(sp);
                      return (
                        <div
                          key={sp.span_id}
                          class={`wf-row${selectedSpan?.span_id === sp.span_id ? " active" : ""}`}
                          onClick={() => selectSpanInWaterfall(sp)}
                        >
                          <div class="wf-name" title={sp.db_statement || sp.name}>
                            {depth > 0 && (
                              <span class="wf-tree-guides" aria-hidden="true">
                                {ancestorHasNext.map((line, gIdx) => (
                                  <span
                                    key={gIdx}
                                    class={`wf-guide-pipe${line ? " is-line" : ""}`}
                                  />
                                ))}
                                <span class={`wf-tree-elbow${hasNext ? " has-next" : ""}`} />
                              </span>
                            )}
                            <span class={`wf-dot ${kindCls}`} />
                            <span class="wf-label-text">{label}</span>
                          </div>
                          <div class="wf-track">
                            <div
                              class={`wf-bar ${kindCls}`}
                              style={{ left: `${leftPct}%`, width: `${Math.min(100 - leftPct, widthPct)}%` }}
                            />
                          </div>
                          <div class="wf-dur">{fmtMs(sp.duration_ms)}</div>
                        </div>
                      );
                    })}

                    {selectedSpan && (() => {
                      const spanPhases = extractSpanPhases(selectedSpan);
                      const spanPhaseTotal = spanPhases.reduce((acc, [, ms]) => acc + ms, 0);
                      const runnable = isRunnableSql(selectedSpan.db_statement);
                      return (
                        <div class="span-inspector">
                          <h4>Span Inspector · {selectedSpan.name}</h4>
                          <div class="kv-grid">
                            <span class="muted">Service</span><span>{selectedSpan.service}</span>
                            <span class="muted">Duration</span><span><strong>{fmtMs(selectedSpan.duration_ms)}</strong></span>
                            {(selectedSpan.http_method || selectedSpan.http_route) && (
                              <>
                                <span class="muted">HTTP</span>
                                <span class="mono">
                                  {selectedSpan.http_method} {selectedSpan.http_route}
                                  {selectedSpan.http_status ? ` (${selectedSpan.http_status})` : ""}
                                </span>
                              </>
                            )}
                            {selectedSpan.db_plan && (
                              <>
                                <span class="muted">RizzDB Plan</span>
                                <span class="mono">{selectedSpan.db_plan}</span>
                              </>
                            )}
                          </div>

                          {selectedSpan.db_statement && (
                            <>
                              <div class="span-sql-box">{selectedSpan.db_statement}</div>
                              {embeddedInShop && runnable ? (
                                <div class="span-sql-actions">
                                  <button
                                    type="button"
                                    class="btn-primary"
                                    onClick={() => openSqlWorkbench(selectedSpan.db_statement, "run")}
                                  >
                                    ▶ Run in SQL Workbench
                                  </button>
                                  <button
                                    type="button"
                                    class="btn-explain"
                                    onClick={() => openSqlWorkbench(selectedSpan.db_statement, "explain")}
                                  >
                                    EXPLAIN ANALYZE →
                                  </button>
                                </div>
                              ) : (
                                <div class="span-native-note">
                                  Native RizzDB Rust API{selectedSpan.db_plan ? ` (${selectedSpan.db_plan})` : ""} — not a SQL query; execution phase breakdown &amp; engine counters are shown below.
                                </div>
                              )}
                            </>
                          )}

                          {spanPhases.length > 0 && spanPhaseTotal > 0 && (
                            <div class="span-phase-box">
                              <div class="span-phase-head">
                                <span>Execution Phase Breakdown</span>
                                <span class="mono">{fmtMs(spanPhaseTotal)}</span>
                              </div>
                              <div class="sql-phase-bar">
                                {spanPhases.map(([name, ms]) => (
                                  <div
                                    key={name}
                                    style={{
                                      width: `${Math.max(1.5, (ms / spanPhaseTotal) * 100)}%`,
                                      background: SPAN_PHASE_COLORS[name] || "#64748b",
                                    }}
                                    title={`${name}: ${ms.toFixed(2)} ms`}
                                  />
                                ))}
                              </div>
                              <div class="sql-phase-legend">
                                {spanPhases.slice(0, 7).map(([name, ms]) => (
                                  <span key={name}>
                                    <i style={{ background: SPAN_PHASE_COLORS[name] || "#64748b" }} />
                                    {name} <strong>{ms.toFixed(2)} ms</strong>
                                  </span>
                                ))}
                              </div>
                            </div>
                          )}

                          {spanAttrEntries.length > 0 && (
                            <div class="attr-grid">
                              {spanAttrEntries.map(([attrKey, attrVal]) => (
                                <div key={attrKey} class="attr-kv">
                                  <div class="attr-k">{attrKey}</div>
                                  <div class="attr-v">
                                    {typeof attrVal === "object" ? JSON.stringify(attrVal) : String(attrVal)}
                                  </div>
                                </div>
                              ))}
                            </div>
                          )}
                        </div>
                      );
                    })()}

                    {traceDetail.logs && traceDetail.logs.length > 0 && (
                      <div class="span-inspector" style={{ marginTop: "12px" }}>
                        <h4>Correlated Logs ({traceDetail.logs.length})</h4>
                        {traceDetail.logs.map((l, idx) => {
                          const sev = String(l.severity || l.severity_text || "INFO").toUpperCase();
                          const logKey = String(l.id ?? `${l.timestamp_ms}-${idx}`);
                          const hasAttrs = l.attributes && Object.keys(l.attributes).length > 0;
                          const isOpen = expandedTraceLogKey === logKey;
                          const logSql = extractLogSql(l);
                          return (
                            <div key={logKey} class="corr-log-item">
                              <div
                                class="corr-log-head"
                                onClick={() => setExpandedTraceLogKey(isOpen ? null : logKey)}
                              >
                                <div class="corr-log-main">
                                  <span class="muted">{isOpen ? "▾" : "▸"}</span>
                                  <span class="muted mono">{fmtTimeFull(l.timestamp_ms)}</span>
                                  <span class={`pill ${sev === "ERROR" ? "pill-err" : sev === "WARN" ? "pill-warn" : "pill-info"}`}>
                                    {sev}
                                  </span>
                                  <span class="mono">{l.body}</span>
                                </div>
                                <button
                                  type="button"
                                  class="link-btn"
                                  style={{ whiteSpace: "nowrap", flexShrink: 0 }}
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    openLogFromAnywhere(logKey);
                                  }}
                                >
                                  Open in Logs →
                                </button>
                              </div>
                              {isOpen && (
                                <div class="corr-log-attrs">
                                  {l.span_id && (
                                    <div class="muted mono" style={{ fontSize: "11.5px", marginBottom: "6px" }}>
                                      Span:{" "}
                                      <button
                                        type="button"
                                        class="link-btn mono"
                                        onClick={() => {
                                          const sp = wfSpans.find((s) => s.span_id === l.span_id);
                                          if (sp) selectSpanInWaterfall(sp);
                                        }}
                                      >
                                        {l.span_id}
                                      </button>
                                    </div>
                                  )}
                                  {hasAttrs ? (
                                    <pre class="log-attrs-pre">
                                      {JSON.stringify(l.attributes, null, 2)}
                                    </pre>
                                  ) : (
                                    <div class="muted" style={{ fontSize: "12px" }}>
                                      Service: {l.service}
                                    </div>
                                  )}
                                  {embeddedInShop && logSql && (
                                    <div class="span-sql-actions">
                                      <button
                                        type="button"
                                        class="btn-primary"
                                        onClick={() => openSqlWorkbench(logSql, "run")}
                                      >
                                        ▶ Run in SQL Workbench
                                      </button>
                                      <button
                                        type="button"
                                        class="btn-explain"
                                        onClick={() => openSqlWorkbench(logSql, "explain")}
                                      >
                                        EXPLAIN ANALYZE →
                                      </button>
                                    </div>
                                  )}
                                </div>
                              )}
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
              <div class="quick-chips">
                {(
                  [
                    ["", "All"],
                    ["INFO", "INFO"],
                    ["WARN", "WARN"],
                    ["ERROR", "ERROR"],
                  ] as const
                ).map(([sevVal, label]) => (
                  <button
                    key={sevVal || "all"}
                    type="button"
                    class={`qchip${logSev === sevVal ? " active" : ""}`}
                    onClick={() => {
                      setLogSev(sevVal);
                      const nextUrl = buildMonitoringUrl(basePath, {
                        tab: "logs",
                        logId: targetLogId,
                        q: logQ,
                        sev: sevVal,
                      });
                      window.history.replaceState(null, "", nextUrl);
                      void loadLogs({ sev: sevVal });
                    }}
                  >
                    {label}
                  </button>
                ))}
              </div>
              <input
                class="ctrl-input"
                placeholder="Filter log message or trace ID..."
                value={logQ}
                onInput={(e) => setLogQ((e.currentTarget as HTMLInputElement).value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") void loadLogs();
                }}
              />
              <label class="live-toggle">
                <input
                  type="checkbox"
                  checked={hideNoise}
                  onChange={(e) => setHideNoise((e.currentTarget as HTMLInputElement).checked)}
                />
                <span>Hide polling noise</span>
              </label>
              <button type="button" class="btn-primary" onClick={() => void loadLogs()}>
                Filter
              </button>
            </div>

            <div class="card">
              <div class="card-head">
                <h3>Structured Log Stream</h3>
                <span class="muted">
                  {visibleLogs.length} entries
                  {hiddenNoiseCount > 0 ? ` (${hiddenNoiseCount} polling hidden)` : ""}
                </span>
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
                    {visibleLogs.length === 0 ? (
                      <tr>
                        <td colSpan={5} class="muted">
                          {logs.length > 0
                            ? "All logs in this window were polling noise. Uncheck \"Hide polling noise\" to view them."
                            : "No logs in this window."}
                        </td>
                      </tr>
                    ) : (
                      visibleLogs.map((l, idx) => {
                        const rowKey = String(l.id ?? `${l.timestamp_ms}-${idx}`);
                        const sev = String(l.severity || l.severity_text || "INFO").toUpperCase();
                        const hasAttrs = l.attributes && Object.keys(l.attributes).length > 0;
                        const expanded = expandedLogKey === rowKey;
                        const isTarget = targetLogId === rowKey;
                        const logSql = extractLogSql(l);
                        return (
                          <Fragment key={rowKey}>
                            <tr
                              data-log-key={rowKey}
                              class={`row-click${isTarget ? " log-row-target" : ""}`}
                              onClick={() => toggleExpandLogRow(rowKey, !expanded)}
                            >
                              <td class="mono muted" style={{ whiteSpace: "nowrap" }}>{fmtTimeFull(l.timestamp_ms)}</td>
                              <td>
                                <span
                                  class={`pill ${
                                    sev === "ERROR"
                                      ? "pill-err"
                                      : sev === "WARN"
                                        ? "pill-warn"
                                        : "pill-info"
                                  }`}
                                >
                                  {sev}
                                </span>
                              </td>
                              <td style={{ whiteSpace: "nowrap" }}>{l.service}</td>
                              <td class="mono">
                                <span class="muted" style={{ marginRight: "6px" }}>
                                  {expanded ? "▾" : "▸"}
                                </span>
                                {l.body}
                              </td>
                              <td style={{ whiteSpace: "nowrap" }}>
                                {l.trace_id ? (
                                  (() => {
                                    const tid = l.trace_id;
                                    return (
                                      <button
                                        type="button"
                                        class="link-btn mono"
                                        onClick={(e) => {
                                          e.stopPropagation();
                                          openTraceFromAnywhere(tid, l.span_id || null);
                                        }}
                                      >
                                        {tid.slice(0, 12)}… →
                                      </button>
                                    );
                                  })()
                                ) : (
                                  <span class="muted">—</span>
                                )}
                              </td>
                            </tr>
                            {expanded && (
                              <tr class="log-attrs-row">
                                <td colSpan={5}>
                                  <div class="log-attrs-toolbar">
                                    <span class="muted mono" style={{ fontSize: "11.5px" }}>
                                      Log #{rowKey} · Service: {l.service}
                                      {l.span_id && (
                                        <>
                                          {" · Span: "}
                                          {l.trace_id ? (
                                            <button
                                              type="button"
                                              class="link-btn mono"
                                              onClick={() =>
                                                openTraceFromAnywhere(l.trace_id || "", l.span_id)
                                              }
                                            >
                                              {l.span_id} →
                                            </button>
                                          ) : (
                                            <code>{l.span_id}</code>
                                          )}
                                        </>
                                      )}
                                    </span>
                                    <div style={{ display: "flex", gap: "8px", alignItems: "center", flexWrap: "wrap" }}>
                                      <button
                                        type="button"
                                        class="btn-outline"
                                        onClick={() => copyLogPermalink(rowKey)}
                                      >
                                        {copiedLogKey === rowKey ? "Link Copied ✓" : "Copy Log Link"}
                                      </button>
                                      {embeddedInShop && logSql && (
                                        <>
                                          <button
                                            type="button"
                                            class="btn-primary"
                                            onClick={() => openSqlWorkbench(logSql, "run")}
                                          >
                                            ▶ Run Query
                                          </button>
                                          <button
                                            type="button"
                                            class="btn-explain"
                                            onClick={() => openSqlWorkbench(logSql, "explain")}
                                          >
                                            EXPLAIN ANALYZE →
                                          </button>
                                        </>
                                      )}
                                    </div>
                                  </div>
                                  {hasAttrs ? (
                                    <pre class="log-attrs-pre">
                                      {JSON.stringify(l.attributes, null, 2)}
                                    </pre>
                                  ) : (
                                    <div class="muted" style={{ fontSize: "12px" }}>
                                      No extra structured attributes attached to this log entry.
                                    </div>
                                  )}
                                </td>
                              </tr>
                            )}
                          </Fragment>
                        );
                      })
                    )}
                  </tbody>
                </table>
              </div>
            </div>
          </section>
        )}
      </main>

      {embeddedInShop && (
        <SqlWorkbench
          open={sqlOpen}
          initialSql={sqlInitial}
          autoRunMode={sqlAutoMode}
          onClose={closeSqlWorkbench}
        />
      )}
    </>
  );
}
