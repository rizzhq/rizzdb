(() => {
  "use strict";

  const state = {
    tab: "overview",
    service: "",
    windowSecs: 3600,
    liveTimer: null,
    selectedTraceId: null,
    selectedSpanId: null,
    selectedMetric: null,
    logSeverity: "",
  };

  const $ = (id) => document.getElementById(id);

  function esc(s) {
    return String(s ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  function fmtBytes(b) {
    const n = Number(b || 0);
    if (n >= 1024 * 1024 * 1024) return (n / (1024 * 1024 * 1024)).toFixed(2) + " GiB";
    if (n >= 1024 * 1024) return (n / (1024 * 1024)).toFixed(2) + " MiB";
    if (n >= 1024) return (n / 1024).toFixed(1) + " KiB";
    return n + " B";
  }

  function fmtTime(ms) {
    if (!ms) return "-";
    const d = new Date(ms);
    return d.toLocaleTimeString([], { hour12: false, hour: "2-digit", minute: "2-digit", second: "2-digit" });
  }

  async function apiGet(path) {
    const resp = await fetch(path, { cache: "no-store" });
    if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
    return resp.json();
  }

  function setTab(tab) {
    state.tab = tab;
    document.querySelectorAll(".tab").forEach((el) => {
      el.classList.toggle("active", el.dataset.tab === tab);
    });
    ["overview", "traces", "logs", "metrics"].forEach((name) => {
      $("panel-" + name).classList.toggle("hidden", name !== tab);
    });
    refreshActive();
  }

  async function refreshActive() {
    if (state.tab === "overview") return loadOverview();
    if (state.tab === "traces") return loadTraces();
    if (state.tab === "logs") return loadLogs();
    if (state.tab === "metrics") return loadMetrics();
  }

  function syncServices(services) {
    const sel = $("service-select");
    const cur = state.service;
    const opts = ['<option value="">All services</option>'].concat(
      (services || []).map((s) => `<option value="${esc(s)}"${s === cur ? " selected" : ""}>${esc(s)}</option>`)
    );
    sel.innerHTML = opts.join("");
  }

  async function loadOverview() {
    const qs = new URLSearchParams({ window_secs: String(state.windowSecs) });
    if (state.service) qs.set("service", state.service);
    const data = await apiGet(`/api/otel/overview?${qs}`);
    syncServices(data.services);
    const k = data.kpis;
    const errClass = k.error_rate_pct > 5 ? "err" : k.error_rate_pct > 0 ? "warn" : "ok";

    $("kpi-row").innerHTML = `
      <div class="kpi-card">
        <div class="kpi-label">Requests</div>
        <div class="kpi-val">${k.total_requests.toLocaleString()}</div>
        <div class="kpi-sub">${k.throughput_rps} req/s &middot; ${k.total_spans.toLocaleString()} total spans</div>
      </div>
      <div class="kpi-card">
        <div class="kpi-label">Error Rate</div>
        <div class="kpi-val ${errClass}">${k.error_rate_pct}%</div>
        <div class="kpi-sub">${k.error_requests} failed requests &middot; ${k.error_logs} error logs</div>
      </div>
      <div class="kpi-card">
        <div class="kpi-label">Latency p50 / p95</div>
        <div class="kpi-val">${k.p50_ms} <span class="muted">ms</span></div>
        <div class="kpi-sub">p95 ${k.p95_ms} ms &middot; p99 ${k.p99_ms} ms</div>
      </div>
      <div class="kpi-card">
        <div class="kpi-label">RizzDB DB Spans</div>
        <div class="kpi-val">${k.db_spans.toLocaleString()}</div>
        <div class="kpi-sub">avg DB op ${k.avg_db_ms} ms</div>
      </div>
      <div class="kpi-card">
        <div class="kpi-label">Ingested Signals</div>
        <div class="kpi-val">${(k.total_spans + k.total_logs + k.total_metrics).toLocaleString()}</div>
        <div class="kpi-sub">${k.total_logs} logs &middot; ${k.total_metrics} metric pts</div>
      </div>
    `;

    renderLatencyChart($("chart-latency"), data.buckets || []);
    renderThroughputChart($("chart-throughput"), data.buckets || []);
    renderRoutesTable($("routes-table"), data.routes || []);
    renderEngineHealth($("engine-health"), data.engine || {});
  }

  function renderLatencyChart(el, buckets) {
    const active = buckets
      .map((b, idx) => ({ ...b, idx }))
      .filter((b) => b.requests > 0);
    if (!active.length) {
      el.innerHTML = '<div class="empty-state">No trace samples in this window yet.</div>';
      return;
    }
    const W = 620, H = 210, padL = 46, padR = 16, padT = 16, padB = 26;
    const plotW = W - padL - padR, plotH = H - padT - padB;
    const maxY = Math.max(1, ...active.map((b) => Math.max(b.p99_ms, b.p95_ms, b.p50_ms))) * 1.1;

    // When only a few buckets have traffic (e.g. fresh session), zoom into the active buckets
    // so points and latency spread are clearly readable instead of crushed at one edge.
    const series = active.length <= 6 ? active : buckets;
    const xAt = (i) => {
      if (series.length <= 1) return padL + plotW / 2;
      return padL + (i / (series.length - 1)) * plotW;
    };
    const yAt = (v) => padT + plotH - (v / maxY) * plotH;

    const poly = (key, color) => {
      const pts = series
        .map((b, i) => (b.requests > 0 ? `${xAt(i).toFixed(1)},${yAt(b[key]).toFixed(1)}` : null))
        .filter(Boolean);
      if (pts.length < 2) return "";
      return `<polyline fill="none" stroke="${color}" stroke-width="2.2" stroke-linejoin="round" points="${pts.join(" ")}" />`;
    };

    const dots = (key, color, r) => series.map((b, i) => {
      if (b.requests <= 0) return "";
      const cx = xAt(i).toFixed(1);
      const cy = yAt(b[key]).toFixed(1);
      return `<circle cx="${cx}" cy="${cy}" r="${r}" fill="${color}" stroke="#ffffff" stroke-width="1.5">
        <title>${fmtTime(b.ts_ms)} · ${key.replace("_ms", "")}: ${b[key]} ms (${b.requests} reqs)</title>
      </circle>`;
    }).join("");

    const singleGuide = series.length === 1
      ? `<line x1="${padL}" y1="${yAt(series[0].p50_ms).toFixed(1)}" x2="${W - padR}" y2="${yAt(series[0].p50_ms).toFixed(1)}" stroke="#93c5fd" stroke-dasharray="4,4" />
         <text x="${(padL + plotW / 2 + 10).toFixed(1)}" y="${(yAt(series[0].p99_ms) - 4).toFixed(1)}" font-size="10.5" font-weight="600" fill="#0f172a">p50 ${series[0].p50_ms}ms · p95 ${series[0].p95_ms}ms</text>`
      : "";

    const grid = [0, 0.25, 0.5, 0.75, 1].map((f) => {
      const y = (padT + plotH - f * plotH).toFixed(1);
      const val = (maxY * f).toFixed(maxY < 10 ? 1 : 0);
      return `<line x1="${padL}" y1="${y}" x2="${W - padR}" y2="${y}" stroke="#e2e8f0" stroke-dasharray="3,3"/>
              <text x="${padL - 6}" y="${Number(y) + 4}" text-anchor="end" font-size="10" fill="#64748b">${val}</text>`;
    }).join("");

    const labelIdx = series.length === 1
      ? [0]
      : series.length <= 6
        ? series.map((_, i) => i)
        : [0, Math.floor(series.length / 2), series.length - 1];
    const labels = labelIdx.map((i) => {
      return `<text x="${xAt(i).toFixed(1)}" y="${H - 6}" text-anchor="middle" font-size="10" fill="#64748b">${fmtTime(series[i].ts_ms)}</text>`;
    }).join("");

    el.innerHTML = `<svg viewBox="0 0 ${W} ${H}">
      ${grid}
      ${singleGuide}
      ${poly("p99_ms", "#dc2626")}
      ${poly("p95_ms", "#d97706")}
      ${poly("p50_ms", "#1a73e8")}
      ${dots("p99_ms", "#dc2626", series.length <= 6 ? 4.5 : 3)}
      ${dots("p95_ms", "#d97706", series.length <= 6 ? 4.5 : 3)}
      ${dots("p50_ms", "#1a73e8", series.length <= 6 ? 4.5 : 3)}
      ${labels}
    </svg>`;
  }

  function renderThroughputChart(el, buckets) {
    const active = buckets.filter((b) => b.requests > 0);
    if (!active.length) {
      el.innerHTML = '<div class="empty-state">No request volume in this window yet.</div>';
      return;
    }
    const W = 620, H = 210, padL = 42, padR = 14, padT = 18, padB = 26;
    const plotW = W - padL - padR, plotH = H - padT - padB;
    const series = active.length <= 6 ? active : buckets;
    const maxY = Math.max(1, ...series.map((b) => b.requests));
    const slotW = plotW / series.length;
    const barW = Math.min(48, Math.max(6, slotW - 8));

    const grid = [0, 0.5, 1].map((f) => {
      const y = (padT + plotH - f * plotH).toFixed(1);
      return `<line x1="${padL}" y1="${y}" x2="${W - padR}" y2="${y}" stroke="#e2e8f0" stroke-dasharray="3,3"/>
              <text x="${padL - 6}" y="${Number(y) + 4}" text-anchor="end" font-size="10" fill="#64748b">${Math.round(maxY * f)}</text>`;
    }).join("");

    const bars = series.map((b, i) => {
      const cx = padL + (i + 0.5) * slotW;
      const x = cx - barW / 2;
      const totH = b.requests > 0 ? Math.max(3, (b.requests / maxY) * plotH) : 0;
      const errH = b.errors > 0 ? Math.max(2, (b.errors / maxY) * plotH) : 0;
      const okH = Math.max(0, totH - errH);
      const yOk = padT + plotH - okH;
      const yErr = yOk - errH;
      const valLabel = series.length <= 8 && b.requests > 0
        ? `<text x="${cx.toFixed(1)}" y="${Math.max(11, yErr - 4).toFixed(1)}" text-anchor="middle" font-size="10.5" font-weight="600" fill="#334155">${b.requests}</text>`
        : "";
      return `
        <rect x="${x.toFixed(1)}" y="${yOk.toFixed(1)}" width="${barW.toFixed(1)}" height="${okH.toFixed(1)}" fill="#1a73e8" rx="3">
          <title>${fmtTime(b.ts_ms)}: ${b.requests} req, ${b.errors} err</title>
        </rect>
        ${errH > 0 ? `<rect x="${x.toFixed(1)}" y="${yErr.toFixed(1)}" width="${barW.toFixed(1)}" height="${errH.toFixed(1)}" fill="#dc2626" rx="3"/>` : ""}
        ${valLabel}
      `;
    }).join("");

    const labelIdx = series.length === 1
      ? [0]
      : series.length <= 6
        ? series.map((_, i) => i)
        : [0, Math.floor(series.length / 2), series.length - 1];
    const labels = labelIdx.map((i) => {
      const cx = padL + (i + 0.5) * slotW;
      return `<text x="${cx.toFixed(1)}" y="${H - 6}" text-anchor="middle" font-size="10" fill="#64748b">${fmtTime(series[i].ts_ms)}</text>`;
    }).join("");

    el.innerHTML = `<svg viewBox="0 0 ${W} ${H}">${grid}${bars}${labels}</svg>`;
  }

  function renderRoutesTable(el, routes) {
    if (!routes.length) {
      el.innerHTML = '<div class="empty-state">No endpoints recorded yet.</div>';
      return;
    }
    const rows = routes.map((r) => `
      <tr class="clickable" data-route="${esc(r.route)}">
        <td class="mono">${esc(r.route)}</td>
        <td>${r.requests}</td>
        <td><span class="${r.errors > 0 ? "badge-err" : "badge-ok"}">${r.error_rate_pct}%</span></td>
        <td class="mono">${r.p50_ms} ms</td>
        <td class="mono">${r.p95_ms} ms</td>
        <td class="mono">${r.p99_ms} ms</td>
      </tr>
    `).join("");
    el.innerHTML = `<table>
      <thead><tr><th>Route</th><th>Reqs</th><th>Errors</th><th>p50</th><th>p95</th><th>p99</th></tr></thead>
      <tbody>${rows}</tbody>
    </table>`;
    el.querySelectorAll("tr.clickable").forEach((tr) => {
      tr.addEventListener("click", () => {
        $("trace-q").value = tr.dataset.route.split(" ").pop() || tr.dataset.route;
        setTab("traces");
      });
    });
  }

  function renderEngineHealth(el, eng) {
    const items = [
      ["WAL Appended", fmtBytes(eng.wal_appended_bytes)],
      ["WAL Retained", fmtBytes(eng.wal_retained_bytes)],
      ["Block Cache Hit", (eng.cache_hit_pct ?? 100) + "%"],
      ["Block Cache Size", fmtBytes(eng.cache_bytes)],
      ["GC Passes", String(eng.gc_passes ?? 0)],
      ["Active Snapshot Pins", String(eng.active_pins ?? 0)],
      ["LSM Flushes", String(eng.lsm_flushes ?? 0)],
      ["LSM Compactions", String(eng.lsm_compactions ?? 0)],
    ];
    el.innerHTML = items.map(([k, v]) => `
      <div class="eng-item"><div class="eng-k">${esc(k)}</div><div class="eng-v">${esc(v)}</div></div>
    `).join("");
  }

  async function loadTraces() {
    const qs = new URLSearchParams({ window_secs: String(state.windowSecs), limit: "60" });
    if (state.service) qs.set("service", state.service);
    const q = $("trace-q").value.trim();
    const st = $("trace-status").value;
    const minMs = $("trace-min-ms").value.trim();
    if (q) qs.set("q", q);
    if (st) qs.set("status", st);
    if (minMs) qs.set("min_ms", minMs);

    const data = await apiGet(`/api/otel/traces?${qs}`);
    const traces = data.traces || [];
    $("trace-count").textContent = `${traces.length} traces`;
    if (!traces.length) {
      $("trace-list").innerHTML = '<div class="empty-state">No traces match the current filter.</div>';
      return;
    }

    $("trace-list").innerHTML = traces.map((t) => `
      <div class="trace-item${t.trace_id === state.selectedTraceId ? " active" : ""}" data-tid="${esc(t.trace_id)}">
        <div class="trace-row-top">
          <span class="trace-route">${esc(t.route || t.name)}</span>
          <span class="${t.status === "error" ? "badge-err" : "badge-ok"}">${t.duration_ms} ms</span>
        </div>
        <div class="trace-row-meta">
          <span>${esc(t.service)} &middot; ${t.span_count} spans (${t.db_span_count} DB)</span>
          <span>${fmtTime(t.start_ms)}</span>
        </div>
      </div>
    `).join("");

    $("trace-list").querySelectorAll(".trace-item").forEach((el) => {
      el.addEventListener("click", () => selectTrace(el.dataset.tid));
    });

    if (!state.selectedTraceId && traces.length > 0) {
      selectTrace(traces[0].trace_id);
    } else if (state.selectedTraceId) {
      selectTrace(state.selectedTraceId);
    }
  }

  function spanClass(sp) {
    if (sp.status_code === 2 || sp.http_status >= 500) return "error";
    if (sp.name.startsWith("rizzdb.facets")) return "facets";
    if (sp.name.startsWith("rizzdb.fts")) return "fts";
    if (sp.name.startsWith("rizzdb.events")) return "events";
    if (sp.name.startsWith("rizzdb.")) return "sql";
    return "http";
  }

  async function selectTrace(traceId) {
    state.selectedTraceId = traceId;
    document.querySelectorAll(".trace-item").forEach((el) => {
      el.classList.toggle("active", el.dataset.tid === traceId);
    });
    const data = await apiGet(`/api/otel/traces/${encodeURIComponent(traceId)}`);
    const spans = data.spans || [];
    const totalMs = Math.max(0.05, Number(data.total_ms || 0));

    $("wf-title").textContent = spans[0] ? `${spans[0].name}` : `Trace ${traceId}`;
    $("wf-sub").textContent = `trace_id: ${traceId} · ${spans.length} spans · ${fmtTime(data.start_ms)}`;
    const badge = $("wf-badge");
    badge.classList.remove("hidden");
    badge.textContent = `${data.total_ms} ms`;

    // Build depth map by parent_span_id
    const byId = new Map(spans.map((s) => [s.span_id, s]));
    const depthOf = (sp) => {
      let d = 0, cur = sp;
      while (cur && cur.parent_span_id && byId.has(cur.parent_span_id) && d < 6) {
        d += 1;
        cur = byId.get(cur.parent_span_id);
      }
      return d;
    };

    const ruler = `<div class="wf-ruler">
      <div>Span / Operation</div>
      <div class="wf-ticks">
        <span>0 ms</span>
        <span>${(totalMs * 0.25).toFixed(1)} ms</span>
        <span>${(totalMs * 0.5).toFixed(1)} ms</span>
        <span>${(totalMs * 0.75).toFixed(1)} ms</span>
        <span>${totalMs.toFixed(1)} ms</span>
      </div>
    </div>`;

    const rows = spans.map((sp) => {
      const depth = depthOf(sp);
      const leftPct = Math.min(98, Math.max(0, (sp.offset_ms / totalMs) * 100));
      const widthPct = Math.min(100 - leftPct, Math.max(0.8, (sp.duration_ms / totalMs) * 100));
      const cls = spanClass(sp);
      const labelPos = leftPct + widthPct > 78 ? `right:${(100 - leftPct + 1).toFixed(1)}%` : `left:${(leftPct + widthPct + 1).toFixed(1)}%`;
      return `
        <div class="wf-row${sp.span_id === state.selectedSpanId ? " selected" : ""}" data-sid="${esc(sp.span_id)}">
          <div class="wf-label" style="padding-left:${depth * 14}px">
            <span class="dot" style="background:var(--${cls === "http" ? "blue" : cls === "sql" ? "green" : cls === "error" ? "red" : cls === "facets" ? "purple" : cls === "fts" ? "amber" : "cyan"})"></span>
            <span class="wf-name" title="${esc(sp.name)}">${esc(sp.name)}</span>
          </div>
          <div class="wf-track">
            <div class="wf-bar ${cls}" style="left:${leftPct.toFixed(2)}%;width:${widthPct.toFixed(2)}%"></div>
            <span class="wf-dur" style="${labelPos}">${sp.duration_ms} ms</span>
          </div>
        </div>
      `;
    }).join("");

    $("wf-container").innerHTML = ruler + rows;
    $("wf-container").querySelectorAll(".wf-row").forEach((el) => {
      el.addEventListener("click", () => {
        state.selectedSpanId = el.dataset.sid;
        $("wf-container").querySelectorAll(".wf-row").forEach((r) => r.classList.toggle("selected", r === el));
        renderSpanDetail(byId.get(el.dataset.sid));
      });
    });

    if (spans.length > 0) {
      const initial = spans.find((s) => s.db_statement) || spans[0];
      state.selectedSpanId = initial.span_id;
      renderSpanDetail(initial);
    } else {
      $("span-detail").classList.add("hidden");
    }

    const logs = data.logs || [];
    const logsEl = $("trace-logs");
    if (logs.length > 0) {
      logsEl.classList.remove("hidden");
      logsEl.innerHTML = `<h4 style="margin:0 0 8px">Correlated Logs (${logs.length})</h4>` + logs.map((l) => `
        <div class="log-row">
          <div class="log-head">
            <span class="mono muted">${fmtTime(l.timestamp_ms)}</span>
            <span class="${sevBadge(l.severity)}">${esc(l.severity)}</span>
            <span class="badge-muted">${esc(l.service)}</span>
          </div>
          <div class="log-body">${esc(l.body)}</div>
        </div>
      `).join("");
    } else {
      logsEl.classList.add("hidden");
    }
  }

  function renderSpanDetail(sp) {
    if (!sp) return;
    const el = $("span-detail");
    el.classList.remove("hidden");
    const attrs = Object.entries(sp.attributes || {}).map(([k, v]) => `
      <div class="attr-kv"><div class="attr-k">${esc(k)}</div><div class="attr-v">${esc(typeof v === "object" ? JSON.stringify(v) : v)}</div></div>
    `).join("");

    el.innerHTML = `
      <div class="card-head" style="margin-bottom:6px">
        <h4>Span: ${esc(sp.name)}</h4>
        <span class="mono muted">span_id=${esc(sp.span_id)} &middot; offset=${sp.offset_ms}ms &middot; dur=${sp.duration_ms}ms</span>
      </div>
      ${sp.db_statement ? `<div class="muted">DB Statement / Operation</div><pre class="sql-box">${esc(sp.db_statement)}</pre>` : ""}
      ${sp.db_plan ? `<div class="muted">Physical Plan: <span class="mono">${esc(sp.db_plan)}</span></div>` : ""}
      <div class="attr-grid">${attrs || '<div class="muted">No attributes</div>'}</div>
    `;
  }

  function sevBadge(sev) {
    if (sev === "ERROR" || sev === "FATAL") return "badge-err";
    if (sev === "WARN") return "badge-warn";
    return "badge-blue";
  }

  async function loadLogs() {
    const qs = new URLSearchParams({ window_secs: String(state.windowSecs), limit: "150" });
    if (state.service) qs.set("service", state.service);
    if (state.logSeverity) qs.set("severity", state.logSeverity);
    const q = $("log-q").value.trim();
    const tid = $("log-trace").value.trim();
    if (q) qs.set("q", q);
    if (tid) qs.set("trace_id", tid);

    const data = await apiGet(`/api/otel/logs?${qs}`);
    const logs = data.logs || [];
    $("log-count").textContent = `${logs.length} entries`;
    if (!logs.length) {
      $("log-stream").innerHTML = '<div class="empty-state">No log records match the filter.</div>';
      return;
    }

    $("log-stream").innerHTML = logs.map((l) => `
      <div class="log-row">
        <div class="log-head">
          <span class="mono muted">${fmtTime(l.timestamp_ms)}</span>
          <span class="${sevBadge(l.severity)}">${esc(l.severity)}</span>
          <span class="badge-muted">${esc(l.service)}</span>
          ${l.trace_id ? `<button class="trace-link" data-tid="${esc(l.trace_id)}">trace:${esc(l.trace_id.slice(0, 12))}…</button>` : ""}
        </div>
        <div class="log-body">${esc(l.body)}</div>
        ${Object.keys(l.attributes || {}).length ? `<details class="log-attrs"><summary>Attributes (${Object.keys(l.attributes).length})</summary><pre>${esc(JSON.stringify(l.attributes, null, 2))}</pre></details>` : ""}
      </div>
    `).join("");

    $("log-stream").querySelectorAll(".trace-link").forEach((btn) => {
      btn.addEventListener("click", () => {
        state.selectedTraceId = btn.dataset.tid;
        $("trace-q").value = btn.dataset.tid;
        setTab("traces");
      });
    });
  }

  async function loadMetrics() {
    const qs = new URLSearchParams({ window_secs: String(state.windowSecs) });
    if (state.service) qs.set("service", state.service);
    if (state.selectedMetric) qs.set("name", state.selectedMetric);

    const data = await apiGet(`/api/otel/metrics?${qs}`);
    const metrics = data.metrics || [];
    $("metric-count").textContent = String(metrics.length);

    if (!metrics.length) {
      $("metric-catalog").innerHTML = '<div class="empty-state">No metrics ingested yet.</div>';
      $("chart-metric").innerHTML = '<div class="empty-state">Send OTLP metrics to POST /v1/metrics.</div>';
      $("metric-table").innerHTML = "";
      return;
    }

    state.selectedMetric = data.selected;
    $("metric-catalog").innerHTML = metrics.map((m) => `
      <div class="metric-item${m.name === state.selectedMetric ? " active" : ""}" data-mname="${esc(m.name)}">
        <div class="metric-name">${esc(m.name)}</div>
        <div class="trace-row-meta">
          <span class="badge-muted">${esc(m.type)}${m.unit ? " · " + esc(m.unit) : ""}</span>
          <span>${m.points} pts</span>
        </div>
      </div>
    `).join("");

    $("metric-catalog").querySelectorAll(".metric-item").forEach((el) => {
      el.addEventListener("click", () => {
        state.selectedMetric = el.dataset.mname;
        loadMetrics();
      });
    });

    $("metric-title").textContent = data.selected || "Metric";
    $("metric-sub").textContent = `${data.type || "gauge"}${data.unit ? " (" + data.unit + ")" : ""} · time-bucketed min / avg / max`;
    $("metric-latest").textContent = data.latest != null ? `${data.latest}${data.unit ? " " + data.unit : ""}` : "-";

    renderMetricSeries($("chart-metric"), data.series || [], data.unit || "");
    const activeBuckets = (data.series || []).filter((b) => b.count > 0).slice(-12).reverse();
    $("metric-table").innerHTML = activeBuckets.length
      ? `<table><thead><tr><th>Bucket</th><th>Samples</th><th>Min</th><th>Avg</th><th>Max</th><th>Sum</th></tr></thead><tbody>${activeBuckets.map((b) => `
          <tr>
            <td class="mono">${fmtTime(b.ts_ms)}</td>
            <td>${b.count}</td>
            <td class="mono">${b.min}</td>
            <td class="mono">${b.avg}</td>
            <td class="mono">${b.max}</td>
            <td class="mono">${b.sum}</td>
          </tr>
        `).join("")}</tbody></table>`
      : "";
  }

  function renderMetricSeries(el, series, unit) {
    const populated = series.filter((s) => s.count > 0);
    if (!populated.length) {
      el.innerHTML = '<div class="empty-state">No data points in the selected time range.</div>';
      return;
    }
    const W = 760, H = 260, padL = 56, padR = 16, padT = 16, padB = 28;
    const plotW = W - padL - padR, plotH = H - padT - padB;
    const minY = Math.min(0, ...populated.map((s) => s.min));
    const maxY = Math.max(minY + 1, ...populated.map((s) => s.max));
    const xAt = (i) => padL + (series.length <= 1 ? 0 : (i / (series.length - 1)) * plotW);
    const yAt = (v) => padT + plotH - ((v - minY) / (maxY - minY)) * plotH;

    const grid = [0, 0.25, 0.5, 0.75, 1].map((f) => {
      const val = minY + (maxY - minY) * f;
      const y = yAt(val).toFixed(1);
      return `<line x1="${padL}" y1="${y}" x2="${W - padR}" y2="${y}" stroke="#e2e8f0" stroke-dasharray="3,3"/>
              <text x="${padL - 8}" y="${Number(y) + 4}" text-anchor="end" font-size="10" fill="#64748b">${val.toFixed(maxY < 10 ? 2 : 0)}</text>`;
    }).join("");

    const pts = [];
    const circles = [];
    series.forEach((s, i) => {
      if (s.count > 0) {
        const x = xAt(i).toFixed(1), y = yAt(s.avg).toFixed(1);
        pts.push(`${x},${y}`);
        circles.push(`<circle cx="${x}" cy="${y}" r="3.5" fill="#1a73e8"><title>${fmtTime(s.ts_ms)}: avg=${s.avg} ${esc(unit)} (min=${s.min}, max=${s.max}, n=${s.count})</title></circle>`);
      }
    });

    const labels = [0, Math.floor(series.length / 2), series.length - 1].map((i) => {
      return `<text x="${xAt(i).toFixed(1)}" y="${H - 6}" text-anchor="middle" font-size="10" fill="#64748b">${fmtTime(series[i].ts_ms)}</text>`;
    }).join("");

    el.innerHTML = `<svg viewBox="0 0 ${W} ${H}">
      ${grid}
      <polyline fill="none" stroke="#1a73e8" stroke-width="2.4" points="${pts.join(" ")}" />
      ${circles.join("")}
      ${labels}
    </svg>`;
  }

  function wireEvents() {
    if (window.location.pathname.startsWith("/monitoring")) {
      $("nav-store").classList.remove("hidden");
      $("nav-admin").classList.remove("hidden");
    } else {
      $("brand-home-link").href = "/";
      $("nav-monitoring").href = "/";
    }
    document.querySelectorAll(".tab").forEach((btn) => {
      btn.addEventListener("click", () => setTab(btn.dataset.tab));
    });
    $("service-select").addEventListener("change", (e) => {
      state.service = e.target.value;
      refreshActive();
    });
    $("window-select").addEventListener("change", (e) => {
      state.windowSecs = Number(e.target.value) || 3600;
      refreshActive();
    });
    $("btn-refresh").addEventListener("click", () => refreshActive());
    $("live-checkbox").addEventListener("change", (e) => {
      if (state.liveTimer) {
        clearInterval(state.liveTimer);
        state.liveTimer = null;
      }
      if (e.target.checked) {
        state.liveTimer = setInterval(refreshActive, 5000);
      }
    });
    $("btn-trace-search").addEventListener("click", () => {
      state.selectedTraceId = null;
      loadTraces();
    });
    $("trace-q").addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        state.selectedTraceId = null;
        loadTraces();
      }
    });
    $("btn-log-search").addEventListener("click", () => loadLogs());
    $("log-q").addEventListener("keydown", (e) => {
      if (e.key === "Enter") loadLogs();
    });
    $("sev-chips").querySelectorAll(".chip").forEach((c) => {
      c.addEventListener("click", () => {
        state.logSeverity = c.dataset.sev;
        $("sev-chips").querySelectorAll(".chip").forEach((x) => x.classList.toggle("active", x === c));
        loadLogs();
      });
    });

    const params = new URLSearchParams(window.location.search);
    const qTab = params.get("tab");
    const qTrace = params.get("trace");
    if (qTrace) {
      state.selectedTraceId = qTrace;
      $("trace-q").value = qTrace;
      $("log-trace").value = qTrace;
    }

    const p = window.location.pathname;
    if (qTab && ["overview", "traces", "logs", "metrics"].includes(qTab)) setTab(qTab);
    else if (p.endsWith("/traces")) setTab("traces");
    else if (p.endsWith("/logs")) setTab("logs");
    else if (p.endsWith("/metrics") || p.endsWith("/metrics-explorer")) setTab("metrics");
    else setTab("overview");
  }

  wireEvents();
})();
