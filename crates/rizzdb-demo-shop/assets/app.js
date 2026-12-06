(() => {
  "use strict";

  // ================= BESPOKE SHADED HARDWARE ILLUSTRATIONS =================
  function hardwareArt(icon, hex) {
    const body = hex === "#f8fafc" ? "#e5e7eb" : (hex || "#27272a");
    const light = hex === "#f8fafc" ? "#ffffff" : "#f3f4f6";
    const stroke = hex === "#f8fafc" ? "#cbd5e1" : body;
    switch (icon) {
      case "laptop":
        return `<svg viewBox="0 0 140 110" fill="none">
          <rect x="20" y="16" width="100" height="64" rx="7" fill="${body}" stroke="${stroke}" stroke-width="1.5"/>
          <rect x="25" y="21" width="90" height="54" rx="4" fill="#1e293b"/>
          <path d="M25 21h90v54L60 21z" fill="rgba(255,255,255,0.06)"/>
          <circle cx="70" cy="18.5" r="1.2" fill="#94a3b8"/>
          <path d="M10 82h120l-4 7a4 4 0 0 1-3.5 2H17.5a4 4 0 0 1-3.5-2l-4-7z" fill="${body}" opacity="0.9"/>
          <rect x="56" y="82" width="28" height="3" rx="1.5" fill="${light}" opacity="0.5"/>
        </svg>`;
      case "audio":
        return `<svg viewBox="0 0 140 110" fill="none">
          <path d="M36 58v-6a34 34 0 0 1 68 0v6" stroke="${body}" stroke-width="7" stroke-linecap="round"/>
          <path d="M40 58v-6a30 30 0 0 1 60 0v6" stroke="${light}" stroke-width="2" opacity="0.4"/>
          <rect x="26" y="54" width="20" height="34" rx="9" fill="${body}"/>
          <rect x="42" y="57" width="7" height="28" rx="3.5" fill="#1f2937"/>
          <rect x="94" y="54" width="20" height="34" rx="9" fill="${body}"/>
          <rect x="91" y="57" width="7" height="28" rx="3.5" fill="#1f2937"/>
        </svg>`;
      case "monitor":
        return `<svg viewBox="0 0 140 110" fill="none">
          <rect x="14" y="16" width="112" height="64" rx="6" fill="${body}"/>
          <rect x="18" y="20" width="104" height="54" rx="3" fill="#0f172a"/>
          <path d="M18 20h104L72 74H18V20z" fill="rgba(59,130,246,0.14)"/>
          <rect x="64" y="80" width="12" height="14" fill="${body}" opacity="0.85"/>
          <rect x="44" y="92" width="52" height="5" rx="2.5" fill="${body}"/>
        </svg>`;
      case "keyboard":
        return `<svg viewBox="0 0 140 110" fill="none">
          <rect x="14" y="30" width="112" height="52" rx="8" fill="${body}"/>
          <rect x="20" y="36" width="100" height="40" rx="4" fill="rgba(255,255,255,0.08)"/>
          <g fill="${light}" opacity="0.88">
            <rect x="24" y="40" width="9" height="7" rx="1.5"/><rect x="36" y="40" width="9" height="7" rx="1.5"/>
            <rect x="48" y="40" width="9" height="7" rx="1.5"/><rect x="60" y="40" width="9" height="7" rx="1.5"/>
            <rect x="72" y="40" width="9" height="7" rx="1.5"/><rect x="84" y="40" width="9" height="7" rx="1.5"/>
            <rect x="96" y="40" width="9" height="7" rx="1.5"/><rect x="108" y="40" width="8" height="7" rx="1.5"/>
            <rect x="24" y="51" width="12" height="7" rx="1.5"/><rect x="39" y="51" width="9" height="7" rx="1.5"/>
            <rect x="51" y="51" width="9" height="7" rx="1.5"/><rect x="63" y="51" width="9" height="7" rx="1.5"/>
            <rect x="75" y="51" width="9" height="7" rx="1.5"/><rect x="87" y="51" width="9" height="7" rx="1.5"/>
            <rect x="99" y="51" width="17" height="7" rx="1.5"/>
            <rect x="24" y="62" width="14" height="7" rx="1.5"/><rect x="42" y="62" width="48" height="7" rx="1.5"/>
            <rect x="94" y="62" width="10" height="7" rx="1.5"/><rect x="107" y="62" width="9" height="7" rx="1.5"/>
          </g>
        </svg>`;
      case "storage":
        return `<svg viewBox="0 0 140 110" fill="none">
          <rect x="22" y="34" width="96" height="42" rx="7" fill="${body}"/>
          <rect x="30" y="42" width="22" height="26" rx="3" fill="rgba(255,255,255,0.18)"/>
          <rect x="58" y="42" width="22" height="26" rx="3" fill="rgba(255,255,255,0.18)"/>
          <rect x="86" y="45" width="22" height="8" rx="2" fill="#60a5fa" opacity="0.8"/>
          <rect x="86" y="57" width="14" height="4" rx="1.5" fill="${light}" opacity="0.5"/>
          <rect x="118" y="44" width="6" height="22" rx="1.5" fill="#d97706"/>
        </svg>`;
      case "network":
        return `<svg viewBox="0 0 140 110" fill="none">
          <path d="M36 52l-6-26M104 52l6-26M70 52V22" stroke="${body}" stroke-width="4" stroke-linecap="round"/>
          <rect x="20" y="52" width="100" height="32" rx="8" fill="${body}"/>
          <circle cx="36" cy="68" r="3" fill="#10b981"/>
          <circle cx="48" cy="68" r="3" fill="#3b82f6"/>
          <circle cx="60" cy="68" r="3" fill="#3b82f6" opacity="0.5"/>
          <rect x="86" y="64" width="22" height="8" rx="2" fill="rgba(255,255,255,0.18)"/>
        </svg>`;
      case "camera":
        return `<svg viewBox="0 0 140 110" fill="none">
          <path d="M46 30l6-10h26l6 10" fill="${body}"/>
          <rect x="22" y="30" width="96" height="58" rx="10" fill="${body}"/>
          <circle cx="72" cy="59" r="22" fill="#111827" stroke="${light}" stroke-width="2.5" opacity="0.9"/>
          <circle cx="72" cy="59" r="14" fill="#1e293b"/>
          <circle cx="72" cy="59" r="7" fill="#0f172a"/>
          <circle cx="67" cy="54" r="3" fill="rgba(255,255,255,0.35)"/>
          <circle cx="104" cy="41" r="3.5" fill="#ef4444" opacity="0.85"/>
        </svg>`;
      default:
        return `<svg viewBox="0 0 140 110" fill="none">
          <circle cx="70" cy="55" r="36" fill="${body}"/>
          <circle cx="70" cy="55" r="29" fill="#0f172a"/>
          <circle cx="70" cy="55" r="22" stroke="#3b82f6" stroke-width="3" stroke-dasharray="95 45" stroke-linecap="round"/>
          <text x="70" y="61" text-anchor="middle" fill="#fff" font-size="16" font-weight="700" font-family="Inter,sans-serif">21°</text>
        </svg>`;
    }
  }

  const CHEV_SVG = `<svg class="facet-chev" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"><path d="M6 9l6 6 6-6"/></svg>`;

  // ================= STATE =================
  const state = {
    view: "store",
    categories: [],
    brands: [],
    colors: [],
    warranties: [],
    totalCatalog: 0,
    facetCounts: null,
    facetPath: "Bitmap",
    products: [],
    total: 0,
    cart: [],
    logs: [],
    customerId: 42,
    collapsedGroups: new Set(["warranty", "rating"]),
    facetSearchText: {},
    suggestItems: [],
    suggestActiveIdx: -1,
    filter: makeEmptyFilter(),
    analyticsLoaded: false,
    ordersLoadedFor: null,
    adminTab: "overview",
    adminOrderStatus: "",
    adminLowStock: false,
    adminWhId: "",
    adminShipStatus: "",
    adminUserRole: "",
    adminUserSearch: "",
    adminReviewStatus: "",
  };

  function makeEmptyFilter() {
    return {
      category: null,
      brands: new Set(),
      colors: new Set(),
      warranties: new Set(),
      in_stock: null,
      min_rating: null,
      min_price: null,
      max_price: null,
      s: { s1: new Set(), s2: new Set(), s3: new Set(), s4: new Set(), s5: new Set(), s6: new Set() },
      n: { n1: { min: null, max: null }, n2: { min: null, max: null } },
      b: { b1: null, b2: null, b3: null },
      q: "",
      sort: "featured",
      page: 1,
      limit: 24,
    };
  }

  // ================= HELPERS =================
  const $ = (id) => document.getElementById(id);
  const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
  const fmtMoney = (cents) => "$" + ((cents || 0) / 100).toLocaleString("en-US", { minimumFractionDigits: 0, maximumFractionDigits: 2 });
  const fmtInt = (n) => (n || 0).toLocaleString("en-US");

  let progTimer = null;
  function startProgress() {
    clearTimeout(progTimer);
    progTimer = setTimeout(() => $("top-progress").classList.add("active"), 80);
  }
  function stopProgress() {
    clearTimeout(progTimer);
    $("top-progress").classList.remove("active");
  }

  function highlightMatch(text, query) {
    const safe = esc(text);
    const toks = (query || "").trim().split(/\s+/).filter(Boolean);
    if (!toks.length) return safe;
    const pat = toks.map((t) => t.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")).join("|");
    return safe.replace(new RegExp(`(${pat})`, "ig"), "<mark>$1</mark>");
  }

  function currentCatSchema() {
    if (!state.filter.category) return null;
    return state.categories.find((c) => c.id === state.filter.category) || null;
  }

  // ================= API & ENGINE LOG =================
  async function api(url, opts) {
    let res;
    try {
      res = await fetch(url, opts);
    } catch (_) {
      throw new Error("Network error: the demo server could not be reached. Check your connection and try again.");
    }
    // Errors from Cloud Run itself (an instance restarting, overloaded) are plain text, not JSON.
    const text = await res.text();
    let data = null;
    try { data = JSON.parse(text); } catch (_) { data = null; }
    if (data && Array.isArray(data.queries)) {
      logTraces(data.queries);
    }
    if (!res.ok) {
      if (data && data.error) throw new Error(data.error);
      if (res.status === 503 || res.status === 502 || res.status === 504) {
        throw new Error("The demo server is busy or restarting. Try again in a few seconds.");
      }
      throw new Error(`Request failed (HTTP ${res.status}).`);
    }
    if (data === null) throw new Error("The server sent an unreadable response. Try again.");
    return data;
  }

  // An error in place of a view's content, with a retry button.
  function showLoadError(containerId, err, retry) {
    const el = $(containerId);
    if (!el) return;
    el.innerHTML = `<div class="empty-state load-error"><h3>Could not load this view</h3>
      <p class="muted">${esc(err && err.message ? err.message : String(err))}</p>
      <button type="button" class="btn-primary" data-retry>Try again</button></div>`;
    const btn = el.querySelector("[data-retry]");
    if (btn && retry) btn.addEventListener("click", () => retry());
  }

  // Last resort for failures no view handles: a dismissable toast.
  function showToast(message) {
    let t = $("toast");
    if (!t) {
      t = document.createElement("div");
      t.id = "toast";
      t.className = "toast";
      t.setAttribute("role", "alert");
      document.body.appendChild(t);
    }
    t.innerHTML = `<span>${esc(message)}</span><button type="button" aria-label="Dismiss">×</button>`;
    t.querySelector("button").addEventListener("click", () => t.classList.remove("show"));
    t.classList.add("show");
    clearTimeout(showToast.timer);
    showToast.timer = setTimeout(() => t.classList.remove("show"), 8000);
  }
  window.addEventListener("unhandledrejection", (e) => {
    const r = e.reason;
    showToast(r && r.message ? r.message : "Something went wrong. Try again.");
  });

  function classifyTrace(sql) {
    if (sql.startsWith("FACETS ") && sql.includes("[Bitmap]")) return { cls: "bitmap", label: "BITMAP" };
    if (sql.startsWith("FACETS ") || sql.startsWith("DISJUNCTIVE")) return { cls: "fetch", label: "FACETS" };
    if (sql.startsWith("EventStore::")) return { cls: "event", label: "EVENT" };
    return { cls: "sql", label: "SQL" };
  }

  // A query's profile (Phase 67): its phases as bars of exclusive time, then its counters.
  function profileHtml(p) {
    if (!p || !Array.isArray(p.phases)) return "";
    const total = p.phases.reduce((a, ph) => a + ph[1], 0) || 1;
    const phases = p.phases
      .filter((ph) => ph[0] !== "other" || ph[1] >= 0.001)
      .map(([name, ms, calls]) => {
        const pct = Math.max(1, Math.round((ms / total) * 100));
        const callsStr = name === "other" ? "" : `×${fmtInt(calls)}`;
        return `<div class="prof-phase">
          <span class="prof-name">${esc(name)}</span>
          <span class="prof-bar"><i style="width:${pct}%"></i></span>
          <span class="prof-ms">${ms.toFixed(3)} ms</span>
          <span class="prof-calls">${callsStr}</span>
        </div>`;
      })
      .join("");
    const counters = Object.entries(p.counters || {})
      .map(([k, v]) => `<span class="prof-counter">${esc(k)} <b>${fmtInt(v)}</b></span>`)
      .join("");
    return `<div class="prof"><div class="prof-phases">${phases}</div><div class="prof-counters">${counters}</div></div>`;
  }

  function logTraces(traces) {
    for (const t of traces) state.logs.unshift(t);
    if (state.logs.length > 150) state.logs.length = 150;
    renderInspector();
  }

  function renderInspector() {
    const el = $("inspector-log");
    const lastMs = state.logs.length ? state.logs[0].ms.toFixed(2) : "0.00";
    $("inspector-summary").textContent = `${state.logs.length} ops · latest ${lastMs} ms`;
    el.innerHTML = state.logs
      .map((t, i) => {
        const tag = classifyTrace(t.sql);
        const msCls = t.ms > 20 ? "insp-ms slow" : "insp-ms";
        const metaParts = [];
        if (t.plan) metaParts.push(t.plan);
        if (typeof t.rows_fetched === "number" && t.rows_fetched > 0) {
          metaParts.push(`fetched=${fmtInt(t.rows_fetched)}`);
        }
        if (typeof t.ordered_entries_asked === "number" && t.ordered_entries_asked > 0) {
          metaParts.push(`entries=${fmtInt(t.ordered_entries_asked)}`);
        }
        const metaStr = metaParts.length ? ` [${metaParts.join(" · ")}]` : "";
        const fullText = `${t.sql}${metaStr}`;
        const rowCls = t.profile ? `insp-row has-profile${t.open ? " open" : ""}` : "insp-row";
        const toggle = t.profile
          ? ` data-log="${i}" role="button" tabindex="0" aria-expanded="${t.open ? "true" : "false"}"`
          : "";
        return `<div class="${rowCls}"${toggle}>
          <span class="insp-tag ${tag.cls}">${tag.label}</span>
          <span class="${msCls}">${t.ms.toFixed(2)} ms</span>
          <span class="insp-rows">${fmtInt(t.rows)} rows</span>
          <span class="insp-sql" title="${esc(fullText)}">${esc(fullText)}</span>
        </div>${t.open ? profileHtml(t.profile) : ""}`;
      })
      .join("");
  }

  // A click (or Enter) on an operation with a profile shows where its time went.
  function initInspectorProfiles() {
    const el = $("inspector-log");
    const toggle = (target) => {
      const row = target.closest("[data-log]");
      if (!row) return;
      const t = state.logs[parseInt(row.dataset.log, 10)];
      if (!t) return;
      t.open = !t.open;
      renderInspector();
    };
    el.addEventListener("click", (e) => toggle(e.target));
    el.addEventListener("keydown", (e) => {
      if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        toggle(e.target);
      }
    });
  }

  // ================= REAL HISTORY API SPA ROUTER =================
  function buildApiParams() {
    const f = state.filter;
    const p = new URLSearchParams();
    if (f.category) p.set("category", String(f.category));
    if (f.brands.size) p.set("brand", [...f.brands].join(","));
    if (f.colors.size) p.set("color", [...f.colors].join(","));
    if (f.warranties.size) p.set("warranty", [...f.warranties].join(","));
    if (f.in_stock !== null) p.set("in_stock", String(f.in_stock));
    if (f.min_rating !== null) p.set("min_rating", String(f.min_rating));
    if (f.min_price !== null) p.set("min_price", String(Math.round(f.min_price * 100)));
    if (f.max_price !== null) p.set("max_price", String(Math.round(f.max_price * 100)));
    if (f.category) {
      for (const k of ["s1", "s2", "s3", "s4", "s5", "s6"]) {
        if (f.s[k].size) p.set(k, [...f.s[k]].join(","));
      }
      for (const k of ["n1", "n2"]) {
        if (f.n[k].min !== null) p.set(`min_${k}`, String(f.n[k].min));
        if (f.n[k].max !== null) p.set(`max_${k}`, String(f.n[k].max));
      }
      for (const k of ["b1", "b2", "b3"]) {
        if (f.b[k] !== null) p.set(k, String(f.b[k]));
      }
    }
    if (f.q.trim()) p.set("q", f.q.trim());
    if (f.sort && f.sort !== "featured") p.set("sort", f.sort);
    if (f.page > 1) p.set("page", String(f.page));
    p.set("limit", String(f.limit));
    return p;
  }

  function buildStoreUrl() {
    const sc = currentCatSchema();
    const base = sc ? `/c/${sc.slug}` : "/";
    const p = buildApiParams();
    p.delete("limit");
    p.delete("category");
    const qs = p.toString();
    return qs ? `${base}?${qs}` : base;
  }

  function parseRouteFromLocation() {
    const path = window.location.pathname;
    if (path === "/analytics") return { view: "analytics" };
    if (path === "/sql") return { view: "sql" };
    if (path === "/orders") return { view: "orders" };
    if (path === "/admin" || path.startsWith("/admin/")) {
      const sub = path.startsWith("/admin/") ? path.slice(7).replace(/\/$/, "") : "overview";
      const valid = ["overview", "orders", "inventory", "logistics", "users", "reviews"];
      return { view: "admin", adminTab: valid.includes(sub) ? sub : "overview" };
    }

    if (path.startsWith("/p/")) {
      const pid = parseInt(path.slice(3).replace(/\/$/, ""), 10);
      if (pid > 0) return { view: "product", productId: pid };
    }
    const p = new URLSearchParams(window.location.search);
    const f = makeEmptyFilter();
    if (path.startsWith("/c/")) {
      const slug = path.slice(3).replace(/\/$/, "");
      const found = state.categories.find((c) => c.slug === slug);
      if (found) f.category = found.id;
    } else if (p.has("category")) {
      f.category = parseInt(p.get("category"), 10) || null;
    }
    if (p.has("brand")) p.get("brand").split(",").filter(Boolean).forEach((v) => f.brands.add(v));
    if (p.has("color")) p.get("color").split(",").filter(Boolean).forEach((v) => f.colors.add(v));
    if (p.has("warranty")) p.get("warranty").split(",").map(Number).filter(Boolean).forEach((v) => f.warranties.add(v));
    if (p.get("in_stock") === "true") f.in_stock = true;
    if (p.has("min_rating")) f.min_rating = parseInt(p.get("min_rating"), 10) || null;
    if (p.has("min_price")) f.min_price = Math.round(parseInt(p.get("min_price"), 10) / 100);
    if (p.has("max_price")) f.max_price = Math.round(parseInt(p.get("max_price"), 10) / 100);
    for (const k of ["s1", "s2", "s3", "s4", "s5", "s6"]) {
      if (p.has(k)) p.get(k).split(",").filter(Boolean).forEach((v) => f.s[k].add(v));
    }
    for (const k of ["n1", "n2"]) {
      if (p.has(`min_${k}`)) f.n[k].min = parseInt(p.get(`min_${k}`), 10);
      if (p.has(`max_${k}`)) f.n[k].max = parseInt(p.get(`max_${k}`), 10);
    }
    for (const k of ["b1", "b2", "b3"]) {
      if (p.get(k) === "true") f.b[k] = true;
    }
    if (p.has("q")) f.q = p.get("q");
    if (p.has("sort")) f.sort = p.get("sort");
    if (p.has("page")) f.page = Math.max(1, parseInt(p.get("page"), 10) || 1);
    return { view: "store", filter: f };
  }

  function setVisibleView(name) {
    state.view = name;
    const navMatch = name === "product" ? "store" : name;
    document.querySelectorAll(".nav-tab").forEach((t) => t.classList.toggle("active", t.dataset.route === navMatch));
    ["store", "product", "analytics", "sql", "orders", "admin"].forEach((v) => {
      $(`view-${v}`).classList.toggle("hidden", v !== name);
    });
    $("cat-strip-wrap").classList.toggle("hidden", name !== "store" && name !== "product");
  }

  // Zero-flicker navigation: fetches data BEFORE swapping visible view!
  async function navigate(view, { push = true, productId = null, cachedProduct = null, adminTab = null } = {}) {
    startProgress();
    try {
      if (view === "product" && productId) {
        try {
          await openProductPage(productId, cachedProduct, { push });
        } catch (err) {
          setVisibleView("product");
          showLoadError("pdp-content", err, () => navigate("product", { push: false, productId }));
        }
      } else if (view === "analytics") {
        await loadAnalytics();
        if (push && window.location.pathname !== "/analytics") {
          window.history.pushState(null, "", "/analytics");
        }
        setVisibleView("analytics");
        window.scrollTo({ top: 0 });
      } else if (view === "orders") {
        await loadOrders();
        if (push && window.location.pathname !== "/orders") {
          window.history.pushState(null, "", "/orders");
        }
        setVisibleView("orders");
        window.scrollTo({ top: 0 });
      } else if (view === "admin") {
        if (adminTab) state.adminTab = adminTab;
        const target = state.adminTab === "overview" ? "/admin" : `/admin/${state.adminTab}`;
        await loadAdmin(state.adminTab);
        if (push && window.location.pathname !== target) {
          window.history.pushState(null, "", target);
        }
        setVisibleView("admin");
        window.scrollTo({ top: 0 });
      } else if (view === "sql") {
        if (push && window.location.pathname !== "/sql") {
          window.history.pushState(null, "", "/sql");
        }
        setVisibleView("sql");
        window.scrollTo({ top: 0 });
      } else {
        if (push) {
          const url = buildStoreUrl();
          if (window.location.pathname + window.location.search !== url) {
            window.history.pushState(null, "", url);
          }
        }
        await loadProducts({ syncUrl: false });
        setVisibleView("store");
      }
    } finally {
      stopProgress();
    }
  }

  // ================= CATALOG FETCH & RENDER =================
  let fetchSeq = 0;
  async function loadProducts({ syncUrl = true, append = false, skipSidebar = false } = {}) {
    const seq = ++fetchSeq;
    if (syncUrl && state.view === "store") {
      window.history.replaceState(null, "", buildStoreUrl());
    }
    if (!skipSidebar) startProgress();
    const p = buildApiParams();
    try {
      const data = await api(`/api/products?${p.toString()}`);
      if (seq !== fetchSeq) return;
      const incoming = data.items || [];
      state.products = append ? state.products.concat(incoming) : incoming;
      state.total = data.total || 0;
      state.facetCounts = data.facets || null;
      state.facetPath = data.facet_path || "Bitmap";
      renderCategoryStrip();
      if (!skipSidebar) renderSidebar();
      renderActiveChips();
      renderCatalogHeader();
      renderProducts();
      renderLoadMore();
      const applyBtn = $("btn-drawer-apply");
      if (applyBtn) applyBtn.textContent = `Show ${fmtInt(state.total)} results`;
    } catch (err) {
      $("product-grid").innerHTML = `<div class="empty-state"><h3>Query Error</h3><p class="muted">${esc(err.message)}</p></div>`;
    } finally {
      stopProgress();
    }
  }

  function applyCategoryCollapsedDefaults() {
    state.collapsedGroups = new Set(["warranty", "rating"]);
    const sc = currentCatSchema();
    if (sc) {
      sc.text_facets.forEach((tf) => { if (!tf.default_open) state.collapsedGroups.add(`text_${tf.key}`); });
      sc.num_facets.forEach((nf) => { if (!nf.default_open) state.collapsedGroups.add(`num_${nf.key}`); });
    }
  }

  function selectCategory(catId) {
    if (state.filter.category !== catId) {
      state.filter.category = catId;
      state.filter.s = { s1: new Set(), s2: new Set(), s3: new Set(), s4: new Set(), s5: new Set(), s6: new Set() };
      state.filter.n = { n1: { min: null, max: null }, n2: { min: null, max: null } };
      state.filter.b = { b1: null, b2: null, b3: null };
      state.filter.min_price = null;
      state.filter.max_price = null;
      state.filter.page = 1;
      applyCategoryCollapsedDefaults();
    }
    setVisibleView("store");
    window.history.pushState(null, "", buildStoreUrl());
    loadProducts({ syncUrl: false });
  }

  function resetAllFilters(keepCategory = true) {
    const cat = keepCategory ? state.filter.category : null;
    state.filter = makeEmptyFilter();
    state.filter.category = cat;
    $("search-input").value = "";
    $("search-clear").classList.add("hidden");
    $("sort-select").value = "featured";
    loadProducts();
  }

  function renderCategoryStrip() {
    const f = state.filter;
    const hasCatSpecific = f.category !== null && (
      Object.values(f.s).some((set) => set.size > 0) ||
      Object.values(f.n).some((r) => r.min !== null || r.max !== null) ||
      Object.values(f.b).some((v) => v !== null)
    );
    const countsById = new Map();
    if (!hasCatSpecific && state.facetCounts && state.facetCounts.categories) {
      for (const c of state.facetCounts.categories) countsById.set(c.id, c.count);
    }
    const allTotal = (!hasCatSpecific && state.facetCounts && state.facetCounts.categories)
      ? state.facetCounts.categories.reduce((acc, c) => acc + c.count, 0)
      : state.totalCatalog;

    let html = `<a class="cat-pill ${state.filter.category === null ? "active" : ""}" href="/" data-cat="">
      <span>All</span><span class="cat-pill-cnt">${fmtInt(allTotal)}</span>
    </a>`;
    for (const c of state.categories) {
      const cnt = countsById.has(c.id) ? countsById.get(c.id) : c.product_count;
      const active = state.filter.category === c.id ? "active" : "";
      const shortName = c.name.split(" & ")[0];
      html += `<a class="cat-pill ${active}" href="/c/${c.slug}" data-cat="${c.id}">
        <span>${esc(shortName)}</span>
        <span class="cat-pill-cnt">${fmtInt(cnt)}</span>
      </a>`;
    }
    const strip = $("cat-strip");
    strip.innerHTML = html;
    strip.querySelectorAll(".cat-pill").forEach((link) => {
      link.addEventListener("click", (e) => {
        if (e.metaKey || e.ctrlKey) return;
        e.preventDefault();
        const val = link.dataset.cat;
        selectCategory(val ? parseInt(val, 10) : null);
      });
    });
  }

  function renderCatalogHeader() {
    const sc = currentCatSchema();
    $("catalog-heading").textContent = sc ? sc.name : (state.filter.q ? `Results for "${state.filter.q}"` : "All Products");
    $("catalog-sub").textContent = sc
      ? sc.tagline
      : `${fmtInt(state.totalCatalog)} products across 8 categories · select a category for 17 parametric facets`;
    $("result-count").textContent = `${fmtInt(state.total)} items`;

    const pill = $("facet-engine-pill");
    pill.textContent = state.facetPath;
    // "FTS+Bitmap": a full-text search answered as a facet query (the engine restricts the path).
    pill.className = "engine-pill" + (state.facetPath.endsWith("Fetch") ? " fetch" : state.facetPath.endsWith("Bitmap") ? "" : " scan");
  }

  // ================= PARAMETRIC DISJUNCTIVE FACET SIDEBAR =================
  function facetGroupHtml(id, title, activeCount, bodyHtml) {
    const collapsed = state.collapsedGroups.has(id) ? "collapsed" : "";
    const badge = activeCount > 0 ? `<span class="facet-active-dot">${activeCount}</span>` : "";
    return `<div class="facet-group ${collapsed}" data-group="${id}">
      <button class="facet-head" type="button" data-toggle-group="${id}">
        <span class="facet-head-left">${esc(title)} ${badge}</span>
        ${CHEV_SVG}
      </button>
      <div class="facet-content">${bodyHtml}</div>
    </div>`;
  }

  function rangeWidgetHtml(key, domainMin, domainMax, step, curMin, curMax) {
    const lo = curMin !== null ? curMin : domainMin;
    const hi = curMax !== null ? curMax : domainMax;
    const span = Math.max(1, domainMax - domainMin);
    const leftPct = Math.max(0, Math.min(100, ((lo - domainMin) / span) * 100));
    const rightPct = Math.max(0, Math.min(100, ((hi - domainMin) / span) * 100));
    return `
      <div class="dual-slider">
        <div class="dual-track"></div>
        <div class="dual-fill" style="left:${leftPct}%;right:${100 - rightPct}%"></div>
        <input type="range" data-range-slider="${key}:min" min="${domainMin}" max="${domainMax}" step="${step}" value="${lo}" />
        <input type="range" data-range-slider="${key}:max" min="${domainMin}" max="${domainMax}" step="${step}" value="${hi}" />
      </div>
      <div class="range-inputs">
        <input type="number" data-range-input="${key}:min" value="${lo}" min="${domainMin}" max="${domainMax}" step="${step}" aria-label="Min" />
        <span class="muted">–</span>
        <input type="number" data-range-input="${key}:max" value="${hi}" min="${domainMin}" max="${domainMax}" step="${step}" aria-label="Max" />
      </div>`;
  }

  function renderSidebar() {
    const fc = state.facetCounts;
    if (!fc) return;
    const f = state.filter;
    const sc = currentCatSchema();
    const container = $("facet-list");
    const savedScroll = container.scrollTop;
    const sections = [];

    // 1. Availability & Category Feature Toggles
    const inStockCnt = fc.in_stock ? fc.in_stock.true : 0;
    let togglesHtml = `
      <label class="toggle-row ${inStockCnt === 0 && !f.in_stock ? "zero" : ""}">
        <span>In Stock Only <span class="facet-cnt">${fmtInt(inStockCnt)}</span></span>
        <span class="switch">
          <input type="checkbox" data-bool="in_stock" ${f.in_stock === true ? "checked" : ""} />
          <span class="switch-slider"></span>
        </span>
      </label>`;
    let activeBools = f.in_stock === true ? 1 : 0;
    if (sc && fc.bools) {
      for (const bf of sc.bool_facets) {
        const cnt = fc.bools[bf.key] ? fc.bools[bf.key].true : 0;
        const checked = f.b[bf.key] === true;
        if (checked) activeBools++;
        togglesHtml += `
          <label class="toggle-row ${cnt === 0 && !checked ? "zero" : ""}">
            <span>${esc(bf.label)} <span class="facet-cnt">${fmtInt(cnt)}</span></span>
            <span class="switch">
              <input type="checkbox" data-bool="${bf.key}" ${checked ? "checked" : ""} />
              <span class="switch-slider"></span>
            </span>
          </label>`;
      }
    }
    sections.push(facetGroupHtml("toggles", sc ? "Availability & Features" : "Availability", activeBools, togglesHtml));

    // 2. Price Range Slider
    const pMin = sc ? Math.floor(sc.price_min_cents / 100) : 29;
    const pMax = sc ? Math.ceil(sc.price_max_cents / 100) : 4500;
    const priceActive = (f.min_price !== null || f.max_price !== null) ? 1 : 0;
    sections.push(facetGroupHtml(
      "price",
      "Price ($)",
      priceActive,
      rangeWidgetHtml("price", pMin, pMax, 10, f.min_price, f.max_price)
    ));

    // 3. Brand (multi-select checkboxes + search)
    const brandSearch = (state.facetSearchText.brand || "").toLowerCase();
    let brandHtml = `<input class="facet-filter-input" type="text" placeholder="Filter brands…" data-facet-search="brand" value="${esc(state.facetSearchText.brand || "")}" />`;
    for (const b of (fc.brands || [])) {
      if (brandSearch && !b.value.toLowerCase().includes(brandSearch)) continue;
      const checked = f.brands.has(b.value);
      const zero = b.count === 0 && !checked ? "zero" : "";
      brandHtml += `<label class="facet-opt ${zero}">
        <span class="facet-opt-left">
          <input type="checkbox" data-multi="brand" value="${esc(b.value)}" ${checked ? "checked" : ""} />
          <span class="facet-opt-label">${esc(b.value)}</span>
        </span>
        <span class="facet-cnt">${fmtInt(b.count)}</span>
      </label>`;
    }
    sections.push(facetGroupHtml("brand", "Brand", f.brands.size, brandHtml));

    // 4. Category-Specific Facets (6 text + 2 numeric range)
    if (sc) {
      sc.text_facets.slice(0, 3).forEach((tf) => {
        sections.push(renderCategoryTextFacet(tf, fc.text ? fc.text[tf.key] : [], f.s[tf.key]));
      });
      sc.num_facets.forEach((nf) => {
        const cur = f.n[nf.key];
        const active = (cur.min !== null || cur.max !== null) ? 1 : 0;
        sections.push(facetGroupHtml(
          `num_${nf.key}`,
          `${nf.label} (${nf.unit})`,
          active,
          rangeWidgetHtml(nf.key, nf.min, nf.max, nf.step, cur.min, cur.max)
        ));
      });
      sc.text_facets.slice(3).forEach((tf) => {
        sections.push(renderCategoryTextFacet(tf, fc.text ? fc.text[tf.key] : [], f.s[tf.key]));
      });
    }

    // 5. Color / Finish Swatches
    let swatchHtml = `<div class="swatch-grid">`;
    for (const c of (fc.colors || [])) {
      const sel = f.colors.has(c.value);
      const zero = c.count === 0 && !sel ? "zero" : "";
      swatchHtml += `<button type="button" class="swatch-btn ${sel ? "selected" : ""} ${zero}" data-swatch="${esc(c.value)}" title="${esc(c.value)}">
        <span class="swatch-dot" style="background:${c.hex}"></span>
        <span class="swatch-name">${esc(c.value.split(" ")[0])}</span>
        <span class="facet-cnt">${c.count}</span>
      </button>`;
    }
    swatchHtml += `</div>`;
    sections.push(facetGroupHtml("color", "Finish", f.colors.size, swatchHtml));

    // 6. Star Rating
    let ratingHtml = `<div class="rating-list">`;
    for (const r of (fc.ratings || [])) {
      const sel = f.min_rating === r.min;
      const fullStars = Math.floor(r.min / 10);
      const stars = "★".repeat(fullStars) + "☆".repeat(5 - fullStars);
      ratingHtml += `<button type="button" class="rating-btn ${sel ? "selected" : ""}" data-rating="${r.min}">
        <span><span class="stars">${stars}</span> ${r.label}+</span>
        <span class="facet-cnt">${fmtInt(r.count)}</span>
      </button>`;
    }
    ratingHtml += `</div>`;
    sections.push(facetGroupHtml("rating", "Rating", f.min_rating ? 1 : 0, ratingHtml));

    // 7. Warranty Chips
    let wHtml = `<div class="chip-grid">`;
    for (const w of (fc.warranties || [])) {
      const sel = f.warranties.has(w.value);
      const zero = w.count === 0 && !sel ? "zero" : "";
      wHtml += `<button type="button" class="facet-chip ${sel ? "selected" : ""} ${zero}" data-warranty="${w.value}">
        <span>${esc(w.label)}</span><span class="facet-cnt">${fmtInt(w.count)}</span>
      </button>`;
    }
    wHtml += `</div>`;
    sections.push(facetGroupHtml("warranty", "Warranty", f.warranties.size, wHtml));

    container.innerHTML = sections.join("");
    container.scrollTop = savedScroll;
    bindSidebarEvents(container);
  }

  function renderCategoryTextFacet(tf, entries, selectedSet) {
    if (tf.widget === "chips") {
      let html = `<div class="chip-grid">`;
      for (const e of (entries || [])) {
        const sel = selectedSet.has(e.value);
        const zero = e.count === 0 && !sel ? "zero" : "";
        html += `<button type="button" class="facet-chip ${sel ? "selected" : ""} ${zero}" data-chip="${tf.key}" data-val="${esc(e.value)}">
          <span>${esc(e.value)}</span><span class="facet-cnt">${fmtInt(e.count)}</span>
        </button>`;
      }
      html += `</div>`;
      return facetGroupHtml(`text_${tf.key}`, tf.label, selectedSet.size, html);
    }

    let html = "";
    for (const e of (entries || [])) {
      const checked = selectedSet.has(e.value);
      const zero = e.count === 0 && !checked ? "zero" : "";
      html += `<label class="facet-opt ${zero}">
        <span class="facet-opt-left">
          <input type="checkbox" data-multi="${tf.key}" value="${esc(e.value)}" ${checked ? "checked" : ""} />
          <span class="facet-opt-label">${esc(e.value)}</span>
        </span>
        <span class="facet-cnt">${fmtInt(e.count)}</span>
      </label>`;
    }
    return facetGroupHtml(`text_${tf.key}`, tf.label, selectedSet.size, html);
  }

  let rangeTimer = null;
  function bindSidebarEvents(root) {
    root.querySelectorAll("[data-toggle-group]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const g = btn.dataset.toggleGroup;
        if (state.collapsedGroups.has(g)) state.collapsedGroups.delete(g);
        else state.collapsedGroups.add(g);
        btn.closest(".facet-group").classList.toggle("collapsed");
      });
    });

    root.querySelectorAll("[data-facet-search]").forEach((inp) => {
      inp.addEventListener("input", () => {
        state.facetSearchText[inp.dataset.facetSearch] = inp.value;
        const pos = inp.selectionStart;
        renderSidebar();
        const next = root.querySelector(`[data-facet-search="${inp.dataset.facetSearch}"]`);
        if (next) { next.focus(); next.setSelectionRange(pos, pos); }
      });
    });

    root.querySelectorAll("input[data-multi]").forEach((cb) => {
      cb.addEventListener("change", () => {
        const key = cb.dataset.multi;
        const set = key === "brand" ? state.filter.brands : state.filter.s[key];
        if (cb.checked) set.add(cb.value); else set.delete(cb.value);
        state.filter.page = 1;
        loadProducts();
      });
    });

    root.querySelectorAll("button[data-chip]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const set = state.filter.s[btn.dataset.chip];
        const val = btn.dataset.val;
        if (set.has(val)) set.delete(val); else set.add(val);
        state.filter.page = 1;
        loadProducts();
      });
    });

    root.querySelectorAll("button[data-swatch]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const val = btn.dataset.swatch;
        if (state.filter.colors.has(val)) state.filter.colors.delete(val);
        else state.filter.colors.add(val);
        state.filter.page = 1;
        loadProducts();
      });
    });

    root.querySelectorAll("button[data-warranty]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const val = parseInt(btn.dataset.warranty, 10);
        if (state.filter.warranties.has(val)) state.filter.warranties.delete(val);
        else state.filter.warranties.add(val);
        state.filter.page = 1;
        loadProducts();
      });
    });

    root.querySelectorAll("button[data-rating]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const val = parseInt(btn.dataset.rating, 10);
        state.filter.min_rating = state.filter.min_rating === val ? null : val;
        state.filter.page = 1;
        loadProducts();
      });
    });

    root.querySelectorAll("input[data-bool]").forEach((cb) => {
      cb.addEventListener("change", () => {
        const key = cb.dataset.bool;
        if (key === "in_stock") state.filter.in_stock = cb.checked ? true : null;
        else state.filter.b[key] = cb.checked ? true : null;
        state.filter.page = 1;
        loadProducts();
      });
    });

    const applyRange = (key, bound, rawVal, { skipSidebar = false, immediate = false } = {}) => {
      const val = parseInt(rawVal, 10);
      if (Number.isNaN(val)) return;
      if (key === "price") {
        if (bound === "min") state.filter.min_price = val;
        else state.filter.max_price = val;
      } else {
        state.filter.n[key][bound] = val;
      }
      state.filter.page = 1;
      clearTimeout(rangeTimer);
      rangeTimer = setTimeout(() => loadProducts({ skipSidebar }), immediate ? 0 : 120);
    };

    root.querySelectorAll("[data-range-slider]").forEach((sl) => {
      const [key, bound] = sl.dataset.rangeSlider.split(":");
      const updateVisuals = () => {
        const minSl = root.querySelector(`[data-range-slider="${key}:min"]`);
        const maxSl = root.querySelector(`[data-range-slider="${key}:max"]`);
        const minVal = parseInt(minSl.value, 10);
        const maxVal = parseInt(maxSl.value, 10);
        if (bound === "min" && minVal > maxVal) sl.value = String(maxVal);
        if (bound === "max" && maxVal < minVal) sl.value = String(minVal);
        const lo = parseInt(minSl.value, 10);
        const hi = parseInt(maxSl.value, 10);
        const dMin = parseInt(minSl.min, 10);
        const dMax = parseInt(minSl.max, 10);
        const span = Math.max(1, dMax - dMin);
        const fill = sl.closest(".dual-slider")?.querySelector(".dual-fill");
        if (fill) {
          fill.style.left = `${((lo - dMin) / span) * 100}%`;
          fill.style.right = `${100 - ((hi - dMin) / span) * 100}%`;
        }
        const inp = root.querySelector(`[data-range-input="${key}:${bound}"]`);
        if (inp) inp.value = sl.value;
      };
      // During drag: update grid live WITHOUT replacing the sidebar DOM (never kills drag!).
      sl.addEventListener("input", () => {
        updateVisuals();
        applyRange(key, bound, sl.value, { skipSidebar: true, immediate: false });
      });
      // On release: refresh sidebar facet counts cleanly.
      sl.addEventListener("change", () => {
        updateVisuals();
        applyRange(key, bound, sl.value, { skipSidebar: false, immediate: true });
      });
    });

    root.querySelectorAll("[data-range-input]").forEach((inp) => {
      inp.addEventListener("change", () => {
        const [key, bound] = inp.dataset.rangeInput.split(":");
        applyRange(key, bound, inp.value, { skipSidebar: false, immediate: true });
      });
    });
  }

  // ================= ACTIVE FILTER CHIPS =================
  function renderActiveChips() {
    const f = state.filter;
    const sc = currentCatSchema();
    const chips = [];

    if (f.q.trim()) {
      chips.push({ label: `"${f.q.trim()}"`, remove: () => { f.q = ""; $("search-input").value = ""; $("search-clear").classList.add("hidden"); } });
    }
    if (f.in_stock === true) chips.push({ label: "In Stock", remove: () => { f.in_stock = null; } });
    if (f.min_price !== null || f.max_price !== null) {
      chips.push({ label: `$${f.min_price ?? "0"} – $${f.max_price ?? "∞"}`, remove: () => { f.min_price = null; f.max_price = null; } });
    }
    for (const b of f.brands) chips.push({ label: b, remove: () => f.brands.delete(b) });
    for (const c of f.colors) chips.push({ label: c, remove: () => f.colors.delete(c) });
    for (const w of f.warranties) chips.push({ label: `${w / 12} yr warranty`, remove: () => f.warranties.delete(w) });
    if (f.min_rating !== null) chips.push({ label: `${(f.min_rating / 10).toFixed(1)}★+`, remove: () => { f.min_rating = null; } });
    if (sc) {
      sc.text_facets.forEach((tf) => {
        for (const v of f.s[tf.key]) chips.push({ label: `${tf.label}: ${v}`, remove: () => f.s[tf.key].delete(v) });
      });
      sc.num_facets.forEach((nf) => {
        const cur = f.n[nf.key];
        if (cur.min !== null || cur.max !== null) {
          chips.push({ label: `${nf.label}: ${cur.min ?? nf.min}–${cur.max ?? nf.max}${nf.unit}`, remove: () => { cur.min = null; cur.max = null; } });
        }
      });
      sc.bool_facets.forEach((bf) => {
        if (f.b[bf.key] === true) chips.push({ label: bf.label, remove: () => { f.b[bf.key] = null; } });
      });
    }

    const bar = $("active-chips");
    $("btn-sidebar-clear").classList.toggle("hidden", chips.length === 0);
    $("mobile-filter-count").textContent = chips.length ? `(${chips.length})` : "";

    if (!chips.length) {
      bar.classList.add("hidden");
      bar.innerHTML = "";
      return;
    }
    bar.classList.remove("hidden");
    bar.innerHTML = chips
      .map((ch, idx) => `<span class="active-chip">${esc(ch.label)} <button type="button" data-rm-chip="${idx}" aria-label="Remove">&times;</button></span>`)
      .join("") + `<button type="button" class="chip-clear-all" id="btn-chips-clear">Clear all</button>`;

    bar.querySelectorAll("[data-rm-chip]").forEach((btn) => {
      btn.addEventListener("click", () => {
        chips[parseInt(btn.dataset.rmChip, 10)].remove();
        state.filter.page = 1;
        loadProducts();
      });
    });
    $("btn-chips-clear").addEventListener("click", () => resetAllFilters(true));
  }

  // ================= MINIMALIST PRODUCT GRID =================
  function renderProducts() {
    const grid = $("product-grid");
    if (!state.products.length) {
      grid.innerHTML = `<div class="empty-state">
        <h3>No matching products</h3>
        <p class="muted">Try removing a filter or widening your price range.</p>
        <button class="btn-primary" id="btn-empty-reset">Reset Filters</button>
      </div>`;
      $("btn-empty-reset").addEventListener("click", () => resetAllFilters(true));
      return;
    }

    grid.innerHTML = state.products
      .map((p) => {
        const rating = (p.rating_tenths / 10).toFixed(1);
        const specLine = (p.highlights || []).slice(0, 3).join(" · ");
        return `<article class="product-card" data-pid="${p.id}">
          <div class="prod-art">
            ${hardwareArt(p.category_icon, p.color_hex)}
            <span class="prod-finish-dot" style="background:${p.color_hex}" title="${esc(p.color)}"></span>
          </div>
          <div class="prod-body">
            <h3 class="prod-title">${esc(p.name)}</h3>
            <div class="prod-specs-line">${esc(specLine)}</div>
            <div class="prod-rating-row">
              <span class="star">★</span> <strong>${rating}</strong>
              <span class="muted">· ${esc(p.category_name.split(" & ")[0])}</span>
              <span class="prod-stock-dot ${p.in_stock ? "" : "out"}" title="${p.in_stock ? `In stock (${p.stock})` : "Out of stock"}"></span>
            </div>
          </div>
          <div class="prod-foot">
            <span class="prod-price">${fmtMoney(p.price_cents)}</span>
            <button class="btn-outline" type="button" data-add="${p.id}" ${p.in_stock ? "" : "disabled"}>
              ${p.in_stock ? "+ Add" : "Sold out"}
            </button>
          </div>
        </article>`;
      })
      .join("");

    grid.querySelectorAll(".product-card").forEach((card) => {
      card.addEventListener("click", (e) => {
        if (e.target.closest("[data-add]")) return;
        const pid = parseInt(card.dataset.pid, 10);
        const cached = state.products.find((x) => x.id === pid);
        navigate("product", { push: true, productId: pid, cachedProduct: cached });
      });
    });
    grid.querySelectorAll("[data-add]").forEach((btn) => {
      btn.addEventListener("click", (e) => {
        e.stopPropagation();
        const pid = parseInt(btn.dataset.add, 10);
        const prod = state.products.find((x) => x.id === pid);
        if (prod) addToCart(prod);
      });
    });
  }

  function renderLoadMore() {
    const el = $("load-more-wrap");
    if (!state.total) { el.innerHTML = ""; return; }
    const shown = state.products.length;
    const pct = Math.min(100, Math.round((shown / state.total) * 100));
    const remaining = Math.max(0, state.total - shown);
    const nextBatch = Math.min(state.filter.limit, remaining);
    el.innerHTML = `
      <div class="load-more-meta">Showing ${fmtInt(shown)} of ${fmtInt(state.total)} products</div>
      <div class="load-more-bar"><div class="load-more-fill" style="width:${pct}%"></div></div>
      ${remaining > 0 ? `<button type="button" class="btn-load-more" id="btn-load-more">Load ${nextBatch} more</button>` : ""}
    `;
    const btn = $("btn-load-more");
    if (btn) {
      btn.addEventListener("click", () => {
        btn.disabled = true;
        btn.textContent = "Loading…";
        state.filter.page += 1;
        loadProducts({ syncUrl: false, append: true, skipSidebar: true });
      });
    }
  }

  // ================= GROUPED LIVE TYPEAHEAD =================
  let suggestTimer = null;
  // Bumped when a search is submitted: a debounced or in-flight typeahead request answering
  // after Enter must not reopen the dropdown over the results.
  let suggestSeq = 0;
  function cancelSuggest() {
    clearTimeout(suggestTimer);
    suggestSeq++;
    closeSuggest();
  }
  async function fetchSuggestions(q) {
    const trimmed = q.trim();
    if (!trimmed) { closeSuggest(); return; }
    const seq = ++suggestSeq;
    const qs = new URLSearchParams({ q: trimmed });
    if (state.filter.category) qs.set("category", String(state.filter.category));
    try {
      const data = await api(`/api/suggest?${qs.toString()}`);
      if (seq !== suggestSeq) return;
      renderSuggest(data, trimmed);
    } catch (_) {
      closeSuggest();
    }
  }

  function renderSuggest(data, q) {
    const dd = $("suggest-dropdown");
    const items = [];
    let html = "";

    if (data.categories && data.categories.length) {
      html += `<div class="sug-section-title">Categories</div>`;
      for (const c of data.categories) {
        const idx = items.length;
        items.push({ type: "category", data: c });
        html += `<button class="sug-item" data-sug-idx="${idx}" role="option">
          <span class="sug-left"><span><div class="sug-name">${highlightMatch(c.name, q)}</div><div class="sug-meta">${esc(c.tagline)}</div></span></span>
          <span class="sug-pill">Category</span>
        </button>`;
      }
    }

    if (data.brands && data.brands.length) {
      html += `<div class="sug-section-title">Brands</div>`;
      for (const b of data.brands) {
        const idx = items.length;
        items.push({ type: "brand", data: b });
        html += `<button class="sug-item" data-sug-idx="${idx}" role="option">
          <span class="sug-left"><span class="sug-name">${highlightMatch(b.brand, q)}</span></span>
          <span class="sug-pill">Brand</span>
        </button>`;
      }
    }

    if (data.specs && data.specs.length) {
      html += `<div class="sug-section-title">Filter by Spec</div>`;
      for (const s of data.specs) {
        const idx = items.length;
        items.push({ type: "spec", data: s });
        html += `<button class="sug-item" data-sug-idx="${idx}" role="option">
          <span class="sug-left"><span class="sug-name">${highlightMatch(`${s.facet_label}: ${s.value}`, q)}</span></span>
          <span class="sug-pill">${esc(s.category_name.split(" & ")[0])}</span>
        </button>`;
      }
    }

    if (data.products && data.products.length) {
      html += `<div class="sug-section-title">Products</div>`;
      for (const p of data.products) {
        const idx = items.length;
        items.push({ type: "product", data: p });
        html += `<button class="sug-item" data-sug-idx="${idx}" role="option">
          <span class="sug-left">
            <span class="sug-swatch" style="background:${p.color_hex}"></span>
            <span>
              <div class="sug-name">${highlightMatch(p.name, q)}</div>
              <div class="sug-meta">${esc(p.category_name.split(" & ")[0])} · ★ ${(p.rating_tenths / 10).toFixed(1)}</div>
            </span>
          </span>
          <span class="sug-price">${fmtMoney(p.price_cents)}</span>
        </button>`;
      }
    }

    if (!items.length) {
      html = `<div class="sug-empty">No instant matches for "${esc(q)}". Press Enter to search all products.</div>`;
    }

    state.suggestItems = items;
    state.suggestActiveIdx = -1;
    dd.innerHTML = html;
    dd.classList.remove("hidden");

    dd.querySelectorAll("[data-sug-idx]").forEach((btn) => {
      btn.addEventListener("mousedown", (e) => {
        e.preventDefault();
        applySuggestion(items[parseInt(btn.dataset.sugIdx, 10)]);
      });
    });
  }

  function applySuggestion(item) {
    cancelSuggest();
    if (!item) return;
    if (item.type === "category") {
      state.filter.q = "";
      $("search-input").value = "";
      $("search-clear").classList.add("hidden");
      selectCategory(item.data.id);
    } else if (item.type === "brand") {
      state.filter.q = "";
      $("search-input").value = "";
      $("search-clear").classList.add("hidden");
      state.filter.brands.add(item.data.brand);
      state.filter.page = 1;
      setVisibleView("store");
      loadProducts();
    } else if (item.type === "spec") {
      state.filter.q = "";
      $("search-input").value = "";
      $("search-clear").classList.add("hidden");
      state.filter.category = item.data.category_id;
      state.filter.s = { s1: new Set(), s2: new Set(), s3: new Set(), s4: new Set(), s5: new Set(), s6: new Set() };
      state.filter.s[item.data.facet_key].add(item.data.value);
      state.filter.page = 1;
      applyCategoryCollapsedDefaults();
      setVisibleView("store");
      loadProducts();
    } else if (item.type === "product") {
      navigate("product", { push: true, productId: item.data.id });
    }
  }

  function closeSuggest() {
    $("suggest-dropdown").classList.add("hidden");
    state.suggestItems = [];
    state.suggestActiveIdx = -1;
  }

  function highlightSuggestRow() {
    $("suggest-dropdown").querySelectorAll("[data-sug-idx]").forEach((el) => {
      el.classList.toggle("active", parseInt(el.dataset.sugIdx, 10) === state.suggestActiveIdx);
    });
  }

  // ================= DEDICATED PRODUCT DETAIL PAGE (/p/:id) =================
  function renderProductPage(p) {
    let qty = 1;
    const catSchema = state.categories.find((c) => c.id === p.category_id);
    const catHref = catSchema ? `/c/${catSchema.slug}` : "/";
    const specRows = (p.specs || [])
      .map((s) => `<tr><td>${esc(s.label)}</td><td><strong>${esc(s.value)}</strong></td></tr>`)
      .join("");
    const hlPills = (p.highlights || [])
      .map((h) => `<span class="pdp-hl">${esc(h)}</span>`)
      .join("");

    $("pdp-content").innerHTML = `
      <div class="pdp-nav">
        <button type="button" class="pdp-back" id="btn-pdp-back">&larr; Back to results</button>
        <div class="pdp-crumb">
          <a href="/" id="pdp-crumb-home">Store</a> /
          <a href="${catHref}" id="pdp-crumb-cat">${esc(p.category_name)}</a> /
          <span>${esc(p.sku)}</span>
        </div>
      </div>
      <div class="pdp-hero">
        <div class="pdp-stage">${hardwareArt(p.category_icon, p.color_hex)}</div>
        <div class="pdp-info">
          <div class="pdp-brand">${esc(p.brand)}</div>
          <h1 class="pdp-title">${esc(p.name)}</h1>
          <div class="pdp-meta-strip">
            <span><span class="stars">★</span> <strong>${(p.rating_tenths / 10).toFixed(1)}</strong> / 5.0</span>
            <span style="display:inline-flex;align-items:center;gap:6px">
              <span class="swatch-dot" style="background:${p.color_hex};width:12px;height:12px"></span>${esc(p.color)}
            </span>
            <span>${p.warranty_months / 12}-year warranty</span>
          </div>
          <div class="pdp-highlights">${hlPills}</div>
          <div class="pdp-buy-box">
            <div>
              <div class="pdp-price">${fmtMoney(p.price_cents)}</div>
              <div style="font-size:12.5px;color:${p.in_stock ? "var(--green)" : "var(--red)"};font-weight:500">
                ${p.in_stock ? `In stock (${p.stock} available)` : "Out of stock"}
              </div>
            </div>
            <div class="pdp-actions">
              <div class="pdp-qty">
                <button type="button" id="pdp-qty-dec" aria-label="Decrease">−</button>
                <span id="pdp-qty-val">1</span>
                <button type="button" id="pdp-qty-inc" aria-label="Increase">+</button>
              </div>
              <button type="button" class="btn-primary pdp-add-btn" id="btn-pdp-add" ${p.in_stock ? "" : "disabled"}>
                Add to Cart
              </button>
            </div>
          </div>
        </div>
      </div>
      <div class="card">
        <div class="card-head"><h3>Technical Specifications</h3><span class="pill-blue">${esc(p.sku)}</span></div>
        <table class="spec-table"><tbody>${specRows}</tbody></table>
      </div>
      <div class="card reviews-card" id="pdp-reviews-card">
        <div class="card-head"><h3>Customer Reviews</h3><span class="muted" id="pdp-reviews-meta">Loading…</span></div>
        <div id="pdp-reviews-body"></div>
      </div>
    `;

    $("btn-pdp-back").addEventListener("click", () => {
      if (window.history.length > 1) window.history.back();
      else navigate("store", { push: true });
    });
    $("pdp-crumb-home").addEventListener("click", (e) => {
      e.preventDefault();
      selectCategory(null);
    });
    $("pdp-crumb-cat").addEventListener("click", (e) => {
      e.preventDefault();
      selectCategory(p.category_id);
    });
    $("pdp-qty-dec").addEventListener("click", () => {
      qty = Math.max(1, qty - 1);
      $("pdp-qty-val").textContent = String(qty);
    });
    $("pdp-qty-inc").addEventListener("click", () => {
      qty = Math.min(Math.max(1, p.stock), qty + 1);
      $("pdp-qty-val").textContent = String(qty);
    });
    $("btn-pdp-add").addEventListener("click", () => {
      for (let i = 0; i < qty; i++) addToCart(p);
      $("cart-drawer").classList.remove("hidden");
    });

    loadProductReviews(p.id);
  }

  async function loadProductReviews(productId) {
    const body = $("pdp-reviews-body");
    const meta = $("pdp-reviews-meta");
    if (!body || !meta) return;
    try {
      const data = await api(`/api/products/${productId}/reviews?limit=20`);
      const count = data.count || 0;
      const avg = count > 0 ? data.avg_rating.toFixed(1) : "—";
      meta.textContent = `${fmtInt(count)} published review${count === 1 ? "" : "s"}`;
      const hist = data.histogram || {};
      const histRows = [5, 4, 3, 2, 1].map((star) => {
        const c = hist[String(star)] || 0;
        const pct = count > 0 ? Math.round((c / count) * 100) : 0;
        return `<div class="review-hist-row">
          <span>${star} ★</span>
          <div class="bar-track"><div class="bar-fill" style="width:${pct}%"></div></div>
          <span>${c}</span>
        </div>`;
      }).join("");
      const listHtml = (data.reviews || []).length
        ? data.reviews.map((r) => `<div class="review-item">
            <div class="review-head">
              <div>
                <span class="stars">${"★".repeat(r.rating)}${"☆".repeat(5 - r.rating)}</span>
                <strong style="margin-left:6px">${esc(r.title)}</strong>
              </div>
              <div style="display:flex;align-items:center;gap:6px">
                ${r.verified_purchase ? `<span class="verified-pill">Verified Purchase</span>` : ""}
                <span class="muted" style="font-size:12px">${esc(r.user_name)} · ${esc(r.user_city || "")}</span>
              </div>
            </div>
            <p style="margin:4px 0 0;font-size:13px;color:var(--text-2)">${esc(r.body)}</p>
          </div>`).join("")
        : `<p class="muted">No customer reviews yet. Be the first to review this product.</p>`;

      body.innerHTML = `<div class="reviews-grid">
        <div>
          <div class="review-summary-score">${avg} <span class="stars" style="font-size:22px">★</span></div>
          <div class="muted" style="font-size:12.5px;margin-top:4px">Based on ${fmtInt(count)} verified &amp; community ratings</div>
          <div style="margin-top:12px">${histRows}</div>
          <form class="review-form" id="pdp-review-form">
            <strong style="font-size:13px">Write a Review (Customer #${state.customerId})</strong>
            <label class="admin-field">
              <span>Rating</span>
              <select id="rev-rating">
                <option value="5">5 ★ — Excellent</option>
                <option value="4">4 ★ — Very Good</option>
                <option value="3">3 ★ — Average</option>
                <option value="2">2 ★ — Fair</option>
                <option value="1">1 ★ — Poor</option>
              </select>
            </label>
            <label class="admin-field">
              <span>Headline</span>
              <input id="rev-title" type="text" placeholder="Summarize your experience" required />
            </label>
            <label class="admin-field">
              <span>Review</span>
              <textarea id="rev-body" rows="3" placeholder="Share build quality, performance, shipping..." required></textarea>
            </label>
            <button type="submit" class="btn-primary">Submit Review</button>
          </form>
        </div>
        <div>${listHtml}</div>
      </div>`;

      const form = $("pdp-review-form");
      if (form) {
        form.addEventListener("submit", async (e) => {
          e.preventDefault();
          const rating = parseInt($("rev-rating").value, 10);
          const title = $("rev-title").value.trim();
          const reviewBody = $("rev-body").value.trim();
          if (!title || !reviewBody) return;
          try {
            await api(`/api/products/${productId}/reviews`, {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({
                user_id: state.customerId,
                rating,
                title,
                body: reviewBody,
              }),
            });
            showToast("Review published and product rating updated.");
            await loadProductReviews(productId);
          } catch (err) {
            showToast(err.message);
          }
        });
      }
    } catch (err) {
      body.innerHTML = `<p class="muted">${esc(err.message)}</p>`;
    }
  }

  async function openProductPage(productId, cachedProduct, { push = true } = {}) {
    const targetUrl = `/p/${productId}`;
    if (cachedProduct && Array.isArray(cachedProduct.specs)) {
      renderProductPage(cachedProduct);
      if (push && window.location.pathname !== targetUrl) {
        window.history.pushState(null, "", targetUrl);
      }
      setVisibleView("product");
      window.scrollTo({ top: 0 });
      // Silently record EventStore::mark('view') & refresh stock
      api(`/api/products/${productId}?user_id=${state.customerId}`)
        .then((data) => {
          if (state.view === "product" && window.location.pathname === targetUrl && data.product) {
            renderProductPage(data.product);
          }
        })
        .catch(() => {});
    } else {
      const data = await api(`/api/products/${productId}?user_id=${state.customerId}`);
      renderProductPage(data.product);
      if (push && window.location.pathname !== targetUrl) {
        window.history.pushState(null, "", targetUrl);
      }
      setVisibleView("product");
      window.scrollTo({ top: 0 });
    }
  }

  // ================= CART & CHECKOUT =================
  function addToCart(product) {
    const existing = state.cart.find((x) => x.id === product.id);
    if (existing) existing.qty += 1;
    else state.cart.push({ id: product.id, name: product.name, price_cents: product.price_cents, qty: 1 });
    renderCart();
    api("/api/cart/event", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ user_id: state.customerId }),
    }).catch(() => {});
  }

  function renderCart() {
    const count = state.cart.reduce((s, x) => s + x.qty, 0);
    const badge = $("cart-count");
    badge.textContent = String(count);
    badge.classList.toggle("has-items", count > 0);
    const total = state.cart.reduce((s, x) => s + x.price_cents * x.qty, 0);
    $("cart-total").textContent = fmtMoney(total);
    const list = $("cart-items");
    if (!state.cart.length) {
      list.innerHTML = `<p class="muted" style="text-align:center;margin-top:48px">Your cart is empty.</p>`;
      return;
    }
    list.innerHTML = state.cart
      .map((item, idx) => `<div class="cart-item">
        <div>
          <div style="font-weight:600;font-size:13px">${esc(item.name)}</div>
          <div class="muted" style="font-size:12px">${fmtMoney(item.price_cents)}</div>
        </div>
        <div class="cart-qty">
          <button class="qty-btn" data-qdec="${idx}">-</button>
          <strong>${item.qty}</strong>
          <button class="qty-btn" data-qinc="${idx}">+</button>
        </div>
      </div>`)
      .join("");
    list.querySelectorAll("[data-qdec]").forEach((b) => b.addEventListener("click", () => {
      const i = parseInt(b.dataset.qdec, 10);
      state.cart[i].qty -= 1;
      if (state.cart[i].qty <= 0) state.cart.splice(i, 1);
      renderCart();
    }));
    list.querySelectorAll("[data-qinc]").forEach((b) => b.addEventListener("click", () => {
      state.cart[parseInt(b.dataset.qinc, 10)].qty += 1;
      renderCart();
    }));
  }

  async function doCheckout() {
    const msg = $("checkout-msg");
    if (!state.cart.length) return;
    msg.classList.add("hidden");
    try {
      const res = await api("/api/checkout", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          user_id: state.customerId,
          items: state.cart.map((x) => ({ product_id: x.id, qty: x.qty })),
        }),
      });
      state.cart = [];
      renderCart();
      msg.className = "checkout-msg ok";
      msg.textContent = `Order #${res.order_id} committed (${fmtMoney(res.total_cents)}).`;
      msg.classList.remove("hidden");
      if (state.view === "store") loadProducts({ syncUrl: false });
    } catch (err) {
      msg.className = "checkout-msg err";
      msg.textContent = `Rollback: ${err.message}`;
      msg.classList.remove("hidden");
    }
  }

  // ================= ANALYTICS, SQL, ORDERS =================
  async function loadAnalytics() {
    try {
      await loadAnalyticsData();
    } catch (err) {
      state.analyticsLoaded = false;
      ["analytics-funnel", "analytics-categories", "analytics-top", "analytics-cohort"].forEach((id) => { if ($(id)) $(id).innerHTML = ""; });
      showLoadError("analytics-kpis", err, async () => { startProgress(); await loadAnalytics(); stopProgress(); });
    }
  }

  async function loadAnalyticsData() {
    const data = await api("/api/analytics");
    state.analyticsLoaded = true;
    $("analytics-kpis").innerHTML = `
      <div class="kpi-card"><div class="kpi-label">Total Orders</div><div class="kpi-val">${fmtInt(data.kpis.total_orders)}</div></div>
      <div class="kpi-card"><div class="kpi-label">Gross Revenue</div><div class="kpi-val">${fmtMoney(data.kpis.gross_revenue_cents)}</div></div>
      <div class="kpi-card"><div class="kpi-label">Catalog Products</div><div class="kpi-val">${fmtInt(state.totalCatalog)}</div></div>
      <div class="kpi-card"><div class="kpi-label">Converted Buyers</div><div class="kpi-val">${fmtInt(data.funnel[3]?.users || 0)}</div></div>
    `;
    const maxF = Math.max(1, data.funnel[0]?.users || 1);
    $("analytics-funnel").innerHTML = data.funnel.map((s) => {
      const pct = ((s.users / maxF) * 100).toFixed(1);
      return `<div class="bar-row"><div class="bar-head"><strong>${esc(s.stage)}</strong><span class="muted">${fmtInt(s.users)} (${pct}%)</span></div>
        <div class="bar-track"><div class="bar-fill violet" style="width:${pct}%"></div></div></div>`;
    }).join("");

    const maxRev = Math.max(1, ...data.by_category.map((c) => c.revenue_cents));
    $("analytics-categories").innerHTML = data.by_category.map((c) => {
      const pct = ((c.revenue_cents / maxRev) * 100).toFixed(1);
      return `<div class="bar-row"><div class="bar-head"><strong>${esc(c.category)}</strong><span class="muted">${fmtMoney(c.revenue_cents)}</span></div>
        <div class="bar-track"><div class="bar-fill" style="width:${pct}%"></div></div></div>`;
    }).join("");

    const cRows = data.cohort.rows || [];
    let cHtml = `<table class="data-table"><thead><tr><th>Cohort</th><th>Signups</th>${[0, 1, 2, 3, 4, 5, 6, 7].map((w) => `<th>W+${w}</th>`).join("")}</tr></thead><tbody>`;
    for (const r of cRows) {
      cHtml += `<tr><td><strong>Week ${r.bucket}</strong></td><td>${fmtInt(r.base_count)}</td>` +
        r.pct.map((p) => {
          const alpha = Math.max(0.06, Math.min(0.82, p / 100));
          const fg = p > 55 ? "#fff" : "#111827";
          return `<td class="cohort-cell" style="background:rgba(37,99,235,${alpha});color:${fg}">${p.toFixed(0)}%</td>`;
        }).join("") + `</tr>`;
    }
    cHtml += `</tbody></table>`;
    $("analytics-cohort").innerHTML = cHtml;

    $("analytics-top").innerHTML = `<table class="data-table"><thead><tr><th>Product</th><th>Brand</th><th>Units</th><th>Revenue</th></tr></thead><tbody>` +
      data.top_products.map((p) => `<tr><td><strong>${esc(p.name)}</strong></td><td>${esc(p.brand)}</td><td>${fmtInt(p.units)}</td><td><strong>${fmtMoney(p.revenue_cents)}</strong></td></tr>`).join("") +
      `</tbody></table>`;
  }

  const SQL_PRESETS = [
    {
      name: "Category Price Stats",
      sql: "SELECT c.name AS category, COUNT(*) AS products, MIN(p.price_cents)/100 AS min_usd, MAX(p.price_cents)/100 AS max_usd\nFROM products p\nJOIN categories c ON c.id = p.category_id\nGROUP BY c.name\nORDER BY products DESC",
    },
    {
      name: "Laptops by CPU & RAM",
      sql: "SELECT attr_s1 AS processor, attr_s2 AS ram, COUNT(*) AS models, AVG(price_cents) / 100.0 AS avg_usd\nFROM products\nWHERE category_id = 1 AND in_stock = true\nGROUP BY attr_s1, attr_s2\nORDER BY models DESC\nLIMIT 20",
    },
    {
      name: "EXPLAIN Bitmap Filter",
      sql: "EXPLAIN SELECT id, name, price_cents FROM products WHERE category_id = 1 AND brand = 'NordTech' AND attr_s2 = '64 GB'",
    },
    {
      name: "EXPLAIN ANALYZE Join",
      sql: "EXPLAIN ANALYZE SELECT c.name AS category, SUM(oi.qty) AS units, SUM(oi.line_total_cents)/100 AS revenue_usd\nFROM order_items oi\nJOIN categories c ON c.id = oi.category_id\nGROUP BY c.name\nORDER BY revenue_usd DESC",
    },
    {
      name: "Top Cities by Revenue",
      sql: "SELECT u.city, COUNT(*) AS orders, SUM(o.total_cents)/100 AS revenue_usd\nFROM orders o\nJOIN users u ON u.id = o.user_id\nWHERE o.status != 'cancelled'\nGROUP BY u.city\nORDER BY revenue_usd DESC",
    },
  ];

  function initSqlPresets() {
    $("sql-presets").innerHTML = SQL_PRESETS.map((p, i) => `<button class="preset-btn" data-preset="${i}">${esc(p.name)}</button>`).join("");
    $("sql-presets").querySelectorAll("[data-preset]").forEach((b) => {
      b.addEventListener("click", () => {
        $("sql-input").value = SQL_PRESETS[parseInt(b.dataset.preset, 10)].sql;
        runSql();
      });
    });
  }

  // One playground query at a time: a preset click runs its query, so a Run click right after
  // it would start the same heavy query twice (running queries share the server's memory limit).
  let sqlRunning = false;
  function setSqlRunning(on) {
    sqlRunning = on;
    $("btn-run-sql").disabled = on;
    $("sql-presets").querySelectorAll("[data-preset]").forEach((b) => { b.disabled = on; });
  }

  async function runSql() {
    if (sqlRunning) return;
    const sql = $("sql-input").value;
    const card = $("sql-result-card");
    setSqlRunning(true);
    startProgress();
    try {
      const data = await api("/api/sql", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ sql }),
      });
      const ms = data.queries?.[0]?.ms?.toFixed(2) || "0";
      $("sql-meta").textContent = `${fmtInt(data.total_rows)} rows · ${ms} ms${data.truncated ? " (first 200)" : ""}`;
      let html;
      if (data.columns.length === 1 && data.columns[0] === "QUERY PLAN") {
        // An EXPLAIN [ANALYZE]: the plan (and profile) text as written.
        html = `<pre class="plan-text">${esc(data.rows.map((r) => r[0]).join("\n"))}</pre>`;
      } else {
        html = `<div class="table-scroll"><table class="data-table"><thead><tr>${data.columns.map((c) => `<th>${esc(c)}</th>`).join("")}</tr></thead><tbody>`;
        for (const row of data.rows) {
          html += `<tr>${row.map((v) => `<td>${esc(v === null ? "NULL" : v)}</td>`).join("")}</tr>`;
        }
        html += `</tbody></table></div>`;
        const profile = profileHtml(data.queries?.[0]?.profile);
        if (profile) {
          html += `<details class="sql-profile"><summary>Query profile</summary>${profile}</details>`;
        }
      }
      card.innerHTML = html;
      card.classList.remove("hidden");
    } catch (err) {
      $("sql-meta").textContent = "Error";
      card.innerHTML = `<div class="checkout-msg err">${esc(err.message)}</div>`;
      card.classList.remove("hidden");
    } finally {
      stopProgress();
      setSqlRunning(false);
    }
  }

  async function loadOrders() {
    try {
      await loadOrdersData();
    } catch (err) {
      state.ordersLoadedFor = null;
      showLoadError("orders-list", err, async () => { startProgress(); await loadOrders(); stopProgress(); });
    }
  }

  function statusBadge(st) {
    const label = String(st || "").replace(/_/g, " ");
    return `<span class="status-badge st-${esc(st)}">${esc(label)}</span>`;
  }

  function fmtDateMs(ms) {
    if (!ms) return "—";
    try { return new Date(ms).toLocaleString(); } catch (_) { return String(ms); }
  }

  async function openOrderDetail(orderId) {
    const modal = $("order-detail-modal");
    const body = $("order-detail-body");
    $("order-detail-title").textContent = `Order #${orderId}`;
    body.innerHTML = `<p class="muted">Loading order #${orderId}…</p>`;
    modal.classList.remove("hidden");
    try {
      const data = await api(`/api/orders/${orderId}`);
      const o = data.order;
      const itemsHtml = (data.items || []).map((it) => `<tr>
        <td><code>${esc(it.sku)}</code></td>
        <td><strong>${esc(it.product_name)}</strong></td>
        <td>${fmtInt(it.qty)}</td>
        <td>${fmtMoney(it.unit_price_cents)}</td>
        <td><strong>${fmtMoney(it.line_total_cents)}</strong></td>
      </tr>`).join("");
      const shipHtml = data.shipment
        ? `<div class="admin-mini-card">
            <div style="display:flex;justify-content:space-between;align-items:center;gap:8px;flex-wrap:wrap">
              <div><strong>${esc(data.shipment.carrier)}</strong> · <code>${esc(data.shipment.tracking_no)}</code></div>
              ${statusBadge(data.shipment.status)}
            </div>
            <div class="muted" style="font-size:12px;margin-top:6px">
              Hub: <strong>${esc(data.shipment.warehouse_code)}</strong> (${esc(data.shipment.warehouse_name)}) ·
              Updated: ${fmtDateMs(data.shipment.updated_at_ms)}
            </div>
          </div>`
        : `<p class="muted" style="margin:0">No shipment created yet.</p>`;
      const evHtml = (data.events || []).map((ev) => `<div class="timeline-item">
        <div style="font-size:13px"><strong>${esc(ev.from_status)} &rarr; ${esc(ev.to_status)}</strong> <span class="muted">by ${esc(ev.actor)}</span></div>
        <div class="muted" style="font-size:12px">${esc(ev.note)} · ${fmtDateMs(ev.created_at_ms)}</div>
      </div>`).join("");
      body.innerHTML = `
        <div style="display:flex;justify-content:space-between;align-items:center;flex-wrap:wrap;gap:10px">
          <div>
            <div style="font-size:14px"><strong>${esc(o.user_name)}</strong> (${esc(o.user_email)}) · ${esc(o.user_city)}</div>
            <div class="muted" style="font-size:12.5px">Week W${o.week} · Total <strong>${fmtMoney(o.total_cents)}</strong></div>
          </div>
          ${statusBadge(o.status)}
        </div>
        <div>
          <h4 style="margin:0 0 8px;font-size:13px">Line Items</h4>
          <div class="table-scroll"><table class="data-table"><thead><tr><th>SKU</th><th>Product</th><th>Qty</th><th>Unit</th><th>Subtotal</th></tr></thead><tbody>${itemsHtml}</tbody></table></div>
        </div>
        <div>
          <h4 style="margin:0 0 8px;font-size:13px">Logistics &amp; Tracking</h4>
          ${shipHtml}
        </div>
        <div>
          <h4 style="margin:0 0 8px;font-size:13px">Order Audit Timeline</h4>
          <div class="timeline">${evHtml || '<p class="muted">No events recorded.</p>'}</div>
        </div>
      `;
    } catch (err) {
      body.innerHTML = `<div class="checkout-msg err">${esc(err.message)}</div>`;
    }
  }

  async function loadOrdersData() {
    const uid = state.customerId;
    $("orders-user-label").textContent = String(uid);
    $("orders-user-input").value = String(uid);
    $("cart-user-input").value = String(uid);
    const data = await api(`/api/orders?user_id=${uid}&limit=30`);
    state.ordersLoadedFor = uid;
    const list = $("orders-list");
    if (!data.orders.length) {
      list.innerHTML = `<p class="muted">No orders yet for Customer #${uid}.</p>`;
      return;
    }
    list.innerHTML = `<div class="table-scroll"><table class="data-table"><thead><tr><th>Order</th><th>Status</th><th>Week</th><th>Total</th><th>Actions</th></tr></thead><tbody>` +
      data.orders.map((o) => {
        const canCancel = o.status === "paid" || o.status === "pending";
        return `<tr>
          <td><strong>#${o.id}</strong></td>
          <td>${statusBadge(o.status)}</td>
          <td>W${o.week}</td>
          <td><strong>${fmtMoney(o.total_cents)}</strong></td>
          <td><div class="action-group">
            <button class="btn-xs" data-ord-detail="${o.id}">Details</button>
            ${canCancel ? `<button class="btn-xs danger" data-ord-cancel="${o.id}">Cancel</button>` : ""}
          </div></td>
        </tr>`;
      }).join("") + `</tbody></table></div>`;
    list.querySelectorAll("[data-ord-detail]").forEach((b) => {
      b.addEventListener("click", () => openOrderDetail(parseInt(b.dataset.ordDetail, 10)));
    });
    list.querySelectorAll("[data-ord-cancel]").forEach((b) => {
      b.addEventListener("click", async () => {
        const oid = parseInt(b.dataset.ordCancel, 10);
        try {
          const res = await api(`/api/orders/${oid}/cancel`, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ user_id: state.customerId }),
          });
          showToast(`Order #${oid} cancelled; ${res.stock_restored_units} unit(s) returned to stock.`);
          await loadOrdersData();
        } catch (err) {
          showToast(err.message);
        }
      });
    });
  }

  // ================= ADMIN CONSOLE =================
  async function loadAdmin(tab = state.adminTab) {
    state.adminTab = tab || "overview";
    document.querySelectorAll("#admin-tabs .admin-tab").forEach((b) => {
      b.classList.toggle("active", b.dataset.adminTab === state.adminTab);
    });
    try {
      if (state.adminTab === "orders") await renderAdminOrders();
      else if (state.adminTab === "inventory") await renderAdminInventory();
      else if (state.adminTab === "logistics") await renderAdminLogistics();
      else if (state.adminTab === "users") await renderAdminUsers();
      else if (state.adminTab === "reviews") await renderAdminReviews();
      else await renderAdminOverview();
    } catch (err) {
      showLoadError("admin-content", err, () => loadAdmin(state.adminTab));
    }
  }

  async function renderAdminOverview() {
    const data = await api("/api/admin/overview");
    const k = data.kpis;
    const maxOrd = Math.max(1, ...(data.orders_by_status || []).map((x) => x.orders));
    const funnelHtml = (data.orders_by_status || []).map((s) => {
      const pct = ((s.orders / maxOrd) * 100).toFixed(1);
      return `<div class="bar-row">
        <div class="bar-head"><span>${statusBadge(s.status)}</span><span class="muted">${fmtInt(s.orders)} orders · ${fmtMoney(s.revenue_cents)}</span></div>
        <div class="bar-track"><div class="bar-fill" style="width:${pct}%"></div></div>
      </div>`;
    }).join("");
    const whHtml = (data.warehouses || []).map((w) => `<div class="admin-mini-card">
      <div style="display:flex;justify-content:space-between;align-items:center">
        <span class="admin-mini-code">${esc(w.code)}</span>
        <span class="muted" style="font-size:12px">${esc(w.city)}, ${esc(w.country)}</span>
      </div>
      <div style="font-weight:600;margin-top:6px">${esc(w.name)}</div>
      <div class="muted" style="font-size:12.5px;margin-top:4px"><strong>${fmtInt(w.shipments)}</strong> dispatched shipments</div>
    </div>`).join("");
    const carHtml = (data.carriers || []).map((c) => `<tr>
      <td><strong>${esc(c.carrier)}</strong></td>
      <td>${fmtInt(c.total)}</td>
      <td>${fmtInt(c.delivered)}</td>
      <td>${fmtInt(c.in_transit)}</td>
    </tr>`).join("");
    const lowHtml = (data.low_stock_items || []).map((p) => `<tr>
      <td><code>${esc(p.sku)}</code></td>
      <td><strong>${esc(p.name)}</strong></td>
      <td>${esc(p.brand)}</td>
      <td><strong style="color:${p.stock === 0 ? "var(--red)" : "#b45309"}">${fmtInt(p.stock)}</strong></td>
      <td><button class="btn-xs ok" data-quick-restock="${p.id}">+25 Restock</button></td>
    </tr>`).join("");

    $("admin-content").innerHTML = `
      <div class="kpi-grid">
        <div class="kpi-card"><div class="kpi-label">Active Revenue</div><div class="kpi-val">${fmtMoney(k.active_revenue_cents)}</div></div>
        <div class="kpi-card"><div class="kpi-label">Orders / To Fulfill</div><div class="kpi-val">${fmtInt(k.total_orders)} <span class="muted" style="font-size:14px">(${fmtInt(k.pending_fulfillment)})</span></div></div>
        <div class="kpi-card"><div class="kpi-label">Low-Stock SKUs (&le;10)</div><div class="kpi-val">${fmtInt(k.low_stock_skus)}</div></div>
        <div class="kpi-card"><div class="kpi-label">Shipments In Transit</div><div class="kpi-val">${fmtInt(k.in_transit_shipments)} <span class="muted" style="font-size:14px">/ ${fmtInt(k.total_shipments)}</span></div></div>
        <div class="kpi-card"><div class="kpi-label">Reviews Queue / Avg</div><div class="kpi-val">${fmtInt(k.pending_reviews)} <span class="muted" style="font-size:14px">· ★ ${k.avg_review_rating}</span></div></div>
        <div class="kpi-card"><div class="kpi-label">Registered Accounts</div><div class="kpi-val">${fmtInt(k.total_users)}</div></div>
      </div>
      <div class="admin-grid-3">${whHtml}</div>
      <div class="analytics-two-col">
        <div class="card">
          <div class="card-head"><h3>Order Lifecycle Distribution</h3><span class="pill-blue">Live SQL</span></div>
          ${funnelHtml}
        </div>
        <div class="card">
          <div class="card-head"><h3>Carrier Throughput</h3><span class="pill-violet">Shipments</span></div>
          <div class="table-scroll"><table class="data-table"><thead><tr><th>Carrier</th><th>Total</th><th>Delivered</th><th>In Transit</th></tr></thead><tbody>${carHtml}</tbody></table></div>
        </div>
      </div>
      <div class="card" style="margin-top:16px">
        <div class="card-head"><h3>Low-Stock Alerts (&le;10 units)</h3><span class="pill-blue">Ordered Index stock, id</span></div>
        <div class="table-scroll"><table class="data-table"><thead><tr><th>SKU</th><th>Product</th><th>Brand</th><th>Stock</th><th>Quick Action</th></tr></thead><tbody>${lowHtml}</tbody></table></div>
      </div>
    `;
    $("admin-content").querySelectorAll("[data-quick-restock]").forEach((b) => {
      b.addEventListener("click", async () => {
        const pid = parseInt(b.dataset.quickRestock, 10);
        try {
          const res = await api("/api/admin/inventory/adjust", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ product_id: pid, warehouse_id: 1, delta_qty: 25, reason: "admin_quick_restock" }),
          });
          showToast(`Product #${pid} restocked to ${res.new_stock} units.`);
          await renderAdminOverview();
        } catch (err) { showToast(err.message); }
      });
    });
  }

  async function renderAdminOrders() {
    const qs = new URLSearchParams({ limit: "40" });
    if (state.adminOrderStatus) qs.set("status", state.adminOrderStatus);
    const data = await api(`/api/admin/orders?${qs.toString()}`);
    const statuses = ["", "paid", "packed", "shipped", "delivered", "cancelled", "returned"];
    const pills = statuses.map((st) => `<button class="admin-pill${state.adminOrderStatus === st ? " active" : ""}" data-ord-st="${st}">${st || "All"}</button>`).join("");
    const rows = (data.orders || []).map((o) => {
      const nextBtns = (o.allowed_transitions || []).map((nxt) => {
        const cls = (nxt === "cancelled" || nxt === "returned") ? "btn-xs danger" : "btn-xs ok";
        const label = nxt.charAt(0).toUpperCase() + nxt.slice(1);
        return `<button class="${cls}" data-tr-ord="${o.id}" data-tr-to="${nxt}">${label}</button>`;
      }).join("");
      const shipTxt = o.shipment ? `<code>${esc(o.shipment.tracking_no)}</code> (${esc(o.shipment.carrier)})` : `<span class="muted">—</span>`;
      return `<tr>
        <td><strong>#${o.id}</strong></td>
        <td>${esc(o.user_name)} <span class="muted">(#${o.user_id}, ${esc(o.user_city)})</span></td>
        <td>${statusBadge(o.status)}</td>
        <td><strong>${fmtMoney(o.total_cents)}</strong></td>
        <td>${shipTxt}</td>
        <td><div class="action-group"><button class="btn-xs" data-ord-detail="${o.id}">Details</button>${nextBtns}</div></td>
      </tr>`;
    }).join("");
    $("admin-content").innerHTML = `
      <div class="admin-toolbar"><div class="admin-pills">${pills}</div><span class="muted" style="font-size:12.5px">Showing latest ${(data.orders || []).length} orders</span></div>
      <div class="card"><div class="table-scroll"><table class="data-table"><thead><tr><th>Order</th><th>Customer</th><th>Status</th><th>Total</th><th>Shipment</th><th>Lifecycle Actions</th></tr></thead><tbody>${rows}</tbody></table></div></div>
    `;
    $("admin-content").querySelectorAll("[data-ord-st]").forEach((b) => {
      b.addEventListener("click", () => { state.adminOrderStatus = b.dataset.ordSt; renderAdminOrders(); });
    });
    $("admin-content").querySelectorAll("[data-ord-detail]").forEach((b) => {
      b.addEventListener("click", () => openOrderDetail(parseInt(b.dataset.ordDetail, 10)));
    });
    $("admin-content").querySelectorAll("[data-tr-ord]").forEach((b) => {
      b.addEventListener("click", async () => {
        const oid = parseInt(b.dataset.trOrd, 10);
        const toStatus = b.dataset.trTo;
        try {
          const res = await api(`/api/admin/orders/${oid}/transition`, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ to_status: toStatus, actor: "admin:1", warehouse_id: 1, carrier: "DHL Express" }),
          });
          const extra = res.stock_restored_units > 0 ? ` (${res.stock_restored_units} units restored)` : "";
          showToast(`Order #${oid} transitioned to ${toStatus}${extra}.`);
          await renderAdminOrders();
        } catch (err) { showToast(err.message); }
      });
    });
  }

  async function renderAdminInventory() {
    const qs = new URLSearchParams({ limit: "35" });
    if (state.adminLowStock) qs.set("low_stock", "true");
    if (state.adminWhId) qs.set("warehouse_id", state.adminWhId);
    const data = await api(`/api/admin/inventory?${qs.toString()}`);
    const whCards = (data.warehouses || []).map((w) => `<div class="admin-mini-card">
      <div style="display:flex;justify-content:space-between;align-items:center"><span class="admin-mini-code">${esc(w.code)}</span><span class="muted" style="font-size:12px">${esc(w.city)}</span></div>
      <div style="font-weight:600;margin-top:6px">${esc(w.name)}</div>
      <div class="muted" style="font-size:12px;margin-top:4px">${fmtInt(w.movements)} ledger entries · net <strong>${fmtInt(w.net_units)}</strong> units</div>
    </div>`).join("");
    const whOpts = (data.warehouses || []).map((w) => `<option value="${w.id}">${esc(w.code)} — ${esc(w.name)}</option>`).join("");
    const prodRows = (data.products || []).map((p) => `<tr>
      <td>#${p.id}</td>
      <td><code>${esc(p.sku)}</code></td>
      <td><strong>${esc(p.name)}</strong></td>
      <td>${fmtMoney(p.price_cents)}</td>
      <td><strong style="color:${p.stock <= 10 ? "var(--red)" : "var(--green)"}">${fmtInt(p.stock)}</strong></td>
      <td><div class="action-group">
        <button class="btn-xs ok" data-inv-adj="${p.id}" data-inv-d="20">+20</button>
        <button class="btn-xs" data-inv-adj="${p.id}" data-inv-d="-5">-5</button>
      </div></td>
    </tr>`).join("");
    const movRows = (data.movements || []).map((m) => `<tr>
      <td>#${m.id}</td>
      <td><span class="admin-mini-code">${esc(m.warehouse_code)}</span></td>
      <td><code>${esc(m.sku)}</code> ${esc(m.product_name)}</td>
      <td><strong style="color:${m.delta_qty >= 0 ? "var(--green)" : "var(--red)"}">${m.delta_qty >= 0 ? "+" : ""}${m.delta_qty}</strong></td>
      <td>${esc(m.reason)}</td>
      <td>${m.ref_order_id ? `#${m.ref_order_id}` : "—"}</td>
    </tr>`).join("");

    $("admin-content").innerHTML = `
      <div class="admin-grid-3">${whCards}</div>
      <div class="card" style="margin-bottom:16px">
        <div class="card-head"><h3>Manual Stock Adjustment (ACID Ledger)</h3><span class="pill-blue">products + inventory_movements</span></div>
        <form class="admin-form-grid" id="inv-adjust-form">
          <label class="admin-field"><span>Product ID</span><input id="inv-pid" type="number" min="1" value="1" required /></label>
          <label class="admin-field"><span>Warehouse</span><select id="inv-wh">${whOpts}</select></label>
          <label class="admin-field"><span>Delta Qty (+/-)</span><input id="inv-delta" type="number" value="10" required /></label>
          <label class="admin-field"><span>Reason</span><input id="inv-reason" type="text" value="supplier_delivery" required /></label>
          <button type="submit" class="btn-primary">Apply Adjustment</button>
        </form>
      </div>
      <div class="admin-toolbar">
        <div class="admin-pills">
          <button class="admin-pill${!state.adminLowStock ? " active" : ""}" data-low="0">All Stock (Lowest First)</button>
          <button class="admin-pill${state.adminLowStock ? " active" : ""}" data-low="1">Low Stock (&le;10)</button>
        </div>
      </div>
      <div class="card" style="margin-bottom:16px">
        <div class="card-head"><h3>SKU Stock Levels</h3></div>
        <div class="table-scroll"><table class="data-table"><thead><tr><th>ID</th><th>SKU</th><th>Product</th><th>Price</th><th>Stock</th><th>Adjust</th></tr></thead><tbody>${prodRows}</tbody></table></div>
      </div>
      <div class="card">
        <div class="card-head"><h3>Recent Inventory Movement Ledger</h3></div>
        <div class="table-scroll"><table class="data-table"><thead><tr><th>ID</th><th>Hub</th><th>Product</th><th>Delta</th><th>Reason</th><th>Order</th></tr></thead><tbody>${movRows}</tbody></table></div>
      </div>
    `;
    $("inv-adjust-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      try {
        const res = await api("/api/admin/inventory/adjust", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            product_id: parseInt($("inv-pid").value, 10),
            warehouse_id: parseInt($("inv-wh").value, 10),
            delta_qty: parseInt($("inv-delta").value, 10),
            reason: $("inv-reason").value.trim(),
          }),
        });
        showToast(`Product #${res.product_id} stock updated: ${res.previous_stock} -> ${res.new_stock}.`);
        await renderAdminInventory();
      } catch (err) { showToast(err.message); }
    });
    $("admin-content").querySelectorAll("[data-low]").forEach((b) => {
      b.addEventListener("click", () => { state.adminLowStock = b.dataset.low === "1"; renderAdminInventory(); });
    });
    $("admin-content").querySelectorAll("[data-inv-adj]").forEach((b) => {
      b.addEventListener("click", async () => {
        try {
          const res = await api("/api/admin/inventory/adjust", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              product_id: parseInt(b.dataset.invAdj, 10),
              warehouse_id: 1,
              delta_qty: parseInt(b.dataset.invD, 10),
              reason: "quick_adjustment",
            }),
          });
          showToast(`Product #${res.product_id} stock: ${res.new_stock}.`);
          await renderAdminInventory();
        } catch (err) { showToast(err.message); }
      });
    });
  }

  async function renderAdminLogistics() {
    const qs = new URLSearchParams({ limit: "40" });
    if (state.adminShipStatus) qs.set("status", state.adminShipStatus);
    const data = await api(`/api/admin/shipments?${qs.toString()}`);
    const statuses = ["", "label_created", "in_transit", "out_for_delivery", "delivered", "exception"];
    const pills = statuses.map((st) => `<button class="admin-pill${state.adminShipStatus === st ? " active" : ""}" data-sh-st="${st}">${st ? st.replace(/_/g, " ") : "All"}</button>`).join("");
    const rows = (data.shipments || []).map((s) => {
      const actions = [];
      if (s.status === "label_created") actions.push(`<button class="btn-xs ok" data-sh-upd="${s.id}" data-sh-to="in_transit">Dispatch</button>`);
      if (s.status === "in_transit") actions.push(`<button class="btn-xs" data-sh-upd="${s.id}" data-sh-to="out_for_delivery">Out for Delivery</button>`);
      if (s.status !== "delivered") actions.push(`<button class="btn-xs ok" data-sh-upd="${s.id}" data-sh-to="delivered">Mark Delivered</button>`);
      return `<tr>
        <td><strong>#${s.id}</strong></td>
        <td><button class="btn-xs" data-ord-detail="${s.order_id}">Order #${s.order_id}</button></td>
        <td><span class="admin-mini-code">${esc(s.warehouse_code)}</span></td>
        <td>${esc(s.carrier)}</td>
        <td><code>${esc(s.tracking_no)}</code></td>
        <td>${statusBadge(s.status)}</td>
        <td>${statusBadge(s.order_status)}</td>
        <td><div class="action-group">${actions.join("") || '<span class="muted">Complete</span>'}</div></td>
      </tr>`;
    }).join("");
    $("admin-content").innerHTML = `
      <div class="admin-toolbar"><div class="admin-pills">${pills}</div></div>
      <div class="card"><div class="table-scroll"><table class="data-table"><thead><tr><th>Shipment</th><th>Order</th><th>Hub</th><th>Carrier</th><th>Tracking</th><th>Shipment Status</th><th>Order Status</th><th>Actions</th></tr></thead><tbody>${rows}</tbody></table></div></div>
    `;
    $("admin-content").querySelectorAll("[data-sh-st]").forEach((b) => {
      b.addEventListener("click", () => { state.adminShipStatus = b.dataset.shSt; renderAdminLogistics(); });
    });
    $("admin-content").querySelectorAll("[data-ord-detail]").forEach((b) => {
      b.addEventListener("click", () => openOrderDetail(parseInt(b.dataset.ordDetail, 10)));
    });
    $("admin-content").querySelectorAll("[data-sh-upd]").forEach((b) => {
      b.addEventListener("click", async () => {
        const sid = parseInt(b.dataset.shUpd, 10);
        const st = b.dataset.shTo;
        try {
          const res = await api(`/api/admin/shipments/${sid}/status`, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ status: st, actor: "logistics-hub" }),
          });
          showToast(`Shipment #${sid} -> ${st} (Order #${res.order_id}: ${res.order_status}).`);
          await renderAdminLogistics();
        } catch (err) { showToast(err.message); }
      });
    });
  }

  async function renderAdminUsers() {
    const qs = new URLSearchParams({ limit: "40" });
    if (state.adminUserRole) qs.set("role", state.adminUserRole);
    if (state.adminUserSearch) qs.set("q", state.adminUserSearch);
    const data = await api(`/api/admin/users?${qs.toString()}`);
    const roles = ["", "admin", "staff", "customer"];
    const pills = roles.map((r) => `<button class="admin-pill${state.adminUserRole === r ? " active" : ""}" data-usr-role="${r}">${r || "All roles"}</button>`).join("");
    const rows = (data.users || []).map((u) => `<tr>
      <td><strong>#${u.id}</strong></td>
      <td><div><strong>${esc(u.name)}</strong></div><div class="muted" style="font-size:12px">${esc(u.email)}</div></td>
      <td>${esc(u.city)}, ${esc(u.country)}</td>
      <td>${statusBadge(u.loyalty_tier)}</td>
      <td>${fmtInt(u.order_count)} · <strong>${fmtMoney(u.lifetime_spend_cents)}</strong></td>
      <td>
        <select class="admin-inline-select" data-u-role="${u.id}">
          ${["customer", "staff", "admin"].map((r) => `<option value="${r}"${u.role === r ? " selected" : ""}>${r}</option>`).join("")}
        </select>
      </td>
      <td>
        <select class="admin-inline-select" data-u-status="${u.id}">
          ${["active", "suspended"].map((s) => `<option value="${s}"${u.status === s ? " selected" : ""}>${s}</option>`).join("")}
        </select>
      </td>
      <td><button class="btn-xs ok" data-u-save="${u.id}">Save</button></td>
    </tr>`).join("");
    $("admin-content").innerHTML = `
      <div class="admin-toolbar">
        <div class="admin-pills">${pills}</div>
        <form id="admin-user-search-form" style="display:flex;gap:6px">
          <input id="admin-user-q" class="admin-inline-select" style="width:200px;padding:6px 10px" placeholder="Search ID, name, city..." value="${esc(state.adminUserSearch)}" />
          <button type="submit" class="btn-xs">Filter</button>
        </form>
      </div>
      <div class="card"><div class="table-scroll"><table class="data-table"><thead><tr><th>ID</th><th>Account</th><th>Location</th><th>Tier</th><th>Lifetime Orders</th><th>Role</th><th>Status</th><th></th></tr></thead><tbody>${rows}</tbody></table></div></div>
    `;
    $("admin-content").querySelectorAll("[data-usr-role]").forEach((b) => {
      b.addEventListener("click", () => { state.adminUserRole = b.dataset.usrRole; renderAdminUsers(); });
    });
    $("admin-user-search-form").addEventListener("submit", (e) => {
      e.preventDefault();
      state.adminUserSearch = $("admin-user-q").value.trim();
      renderAdminUsers();
    });
    $("admin-content").querySelectorAll("[data-u-save]").forEach((b) => {
      b.addEventListener("click", async () => {
        const uid = parseInt(b.dataset.uSave, 10);
        const role = $("admin-content").querySelector(`[data-u-role="${uid}"]`).value;
        const status = $("admin-content").querySelector(`[data-u-status="${uid}"]`).value;
        try {
          await api(`/api/admin/users/${uid}/update`, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ role, status }),
          });
          showToast(`Account #${uid} updated (${role}, ${status}).`);
          await renderAdminUsers();
        } catch (err) { showToast(err.message); }
      });
    });
  }

  async function renderAdminReviews() {
    const qs = new URLSearchParams({ limit: "40" });
    if (state.adminReviewStatus) qs.set("status", state.adminReviewStatus);
    const data = await api(`/api/admin/reviews?${qs.toString()}`);
    const statuses = ["", "pending", "published", "hidden"];
    const pills = statuses.map((st) => `<button class="admin-pill${state.adminReviewStatus === st ? " active" : ""}" data-rev-st="${st}">${st || "All"}</button>`).join("");
    const rows = (data.reviews || []).map((r) => `<tr>
      <td>#${r.id}</td>
      <td><code>${esc(r.sku)}</code><div style="font-size:12px" class="muted">${esc(r.product_name)}</div></td>
      <td><span class="stars">${"★".repeat(r.rating)}</span></td>
      <td><strong>${esc(r.title)}</strong><div class="muted" style="font-size:12px">${esc(r.body)}</div></td>
      <td>${esc(r.user_name)}${r.verified_purchase ? ' <span class="verified-pill">Verified</span>' : ""}</td>
      <td>${statusBadge(r.status)}</td>
      <td><div class="action-group">
        ${r.status !== "published" ? `<button class="btn-xs ok" data-rev-mod="${r.id}" data-rev-to="published">Approve</button>` : ""}
        ${r.status !== "hidden" ? `<button class="btn-xs danger" data-rev-mod="${r.id}" data-rev-to="hidden">Hide</button>` : ""}
      </div></td>
    </tr>`).join("");
    $("admin-content").innerHTML = `
      <div class="admin-toolbar"><div class="admin-pills">${pills}</div></div>
      <div class="card"><div class="table-scroll"><table class="data-table"><thead><tr><th>ID</th><th>Product</th><th>Rating</th><th>Review</th><th>Author</th><th>Status</th><th>Moderation</th></tr></thead><tbody>${rows}</tbody></table></div></div>
    `;
    $("admin-content").querySelectorAll("[data-rev-st]").forEach((b) => {
      b.addEventListener("click", () => { state.adminReviewStatus = b.dataset.revSt; renderAdminReviews(); });
    });
    $("admin-content").querySelectorAll("[data-rev-mod]").forEach((b) => {
      b.addEventListener("click", async () => {
        const rid = parseInt(b.dataset.revMod, 10);
        const status = b.dataset.revTo;
        try {
          const res = await api(`/api/admin/reviews/${rid}/moderate`, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ status }),
          });
          showToast(`Review #${rid} set to ${status} (product rating ${(res.new_rating_tenths / 10).toFixed(1)}★).`);
          await renderAdminReviews();
        } catch (err) { showToast(err.message); }
      });
    });
  }

  // ================= GLOBAL EVENTS =================
  function bindGlobalEvents() {
    $("btn-home").addEventListener("click", (e) => {
      if (e.metaKey || e.ctrlKey) return;
      e.preventDefault();
      state.filter = makeEmptyFilter();
      $("search-input").value = "";
      $("search-clear").classList.add("hidden");
      $("sort-select").value = "featured";
      navigate("store", { push: true });
    });

    document.querySelectorAll(".nav-tab").forEach((link) => {
      link.addEventListener("click", (e) => {
        if (e.metaKey || e.ctrlKey || !link.dataset.route) return;
        e.preventDefault();
        navigate(link.dataset.route, { push: true });
      });
    });

    document.querySelectorAll("#admin-tabs .admin-tab").forEach((btn) => {
      btn.addEventListener("click", () => {
        navigate("admin", { push: true, adminTab: btn.dataset.adminTab });
      });
    });
    $("btn-refresh-admin").addEventListener("click", async () => {
      startProgress();
      await loadAdmin(state.adminTab);
      stopProgress();
    });
    $("btn-close-order-detail").addEventListener("click", () => $("order-detail-modal").classList.add("hidden"));
    $("order-detail-modal").addEventListener("click", (e) => {
      if (e.target.id === "order-detail-modal") $("order-detail-modal").classList.add("hidden");
    });

    window.addEventListener("popstate", () => {
      const route = parseRouteFromLocation();
      if (route.view === "store" && route.filter) {
        state.filter = route.filter;
        $("search-input").value = route.filter.q;
        $("search-clear").classList.toggle("hidden", !route.filter.q);
        $("sort-select").value = route.filter.sort;
        applyCategoryCollapsedDefaults();
      }
      navigate(route.view, { push: false, productId: route.productId || null, adminTab: route.adminTab || null });
    });

    const syncUser = (val) => {
      const n = Math.max(1, parseInt(val, 10) || 42);
      state.customerId = n;
      $("orders-user-input").value = String(n);
      $("cart-user-input").value = String(n);
    };
    $("cart-user-input").addEventListener("change", (e) => syncUser(e.target.value));
    $("orders-user-input").addEventListener("change", (e) => { syncUser(e.target.value); loadOrders(); });

    // Search + debounced grouped typeahead
    const sInp = $("search-input");
    const sClr = $("search-clear");
    sInp.addEventListener("input", () => {
      sClr.classList.toggle("hidden", !sInp.value);
      clearTimeout(suggestTimer);
      suggestTimer = setTimeout(() => fetchSuggestions(sInp.value), 80);
    });
    sInp.addEventListener("keydown", (e) => {
      if (e.key === "ArrowDown" && state.suggestItems.length) {
        e.preventDefault();
        state.suggestActiveIdx = (state.suggestActiveIdx + 1) % state.suggestItems.length;
        highlightSuggestRow();
      } else if (e.key === "ArrowUp" && state.suggestItems.length) {
        e.preventDefault();
        state.suggestActiveIdx = (state.suggestActiveIdx - 1 + state.suggestItems.length) % state.suggestItems.length;
        highlightSuggestRow();
      } else if (e.key === "Enter") {
        e.preventDefault();
        if (state.suggestActiveIdx >= 0 && state.suggestItems[state.suggestActiveIdx]) {
          applySuggestion(state.suggestItems[state.suggestActiveIdx]);
        } else {
          cancelSuggest();
          state.filter.q = sInp.value.trim();
          state.filter.page = 1;
          setVisibleView("store");
          loadProducts();
        }
      } else if (e.key === "Escape") {
        closeSuggest();
        sInp.blur();
      }
    });
    sInp.addEventListener("blur", () => setTimeout(closeSuggest, 140));
    sClr.addEventListener("click", () => {
      sInp.value = "";
      sClr.classList.add("hidden");
      closeSuggest();
      if (state.filter.q) {
        state.filter.q = "";
        state.filter.page = 1;
        loadProducts();
      }
      sInp.focus();
    });

    document.addEventListener("keydown", (e) => {
      if (e.key === "/" && !["INPUT", "TEXTAREA", "SELECT"].includes(document.activeElement?.tagName)) {
        e.preventDefault();
        sInp.focus();
      } else if (e.key === "Escape") {
        $("cart-drawer").classList.add("hidden");
        $("order-detail-modal").classList.add("hidden");
      }
    });

    $("sort-select").addEventListener("change", () => {
      state.filter.sort = $("sort-select").value;
      state.filter.page = 1;
      loadProducts();
    });

    $("btn-sidebar-clear").addEventListener("click", () => resetAllFilters(true));

    const toggleDrawer = (open) => {
      $("facet-sidebar").classList.toggle("open", open);
      $("drawer-backdrop").classList.toggle("hidden", !open);
    };
    $("btn-open-drawer").addEventListener("click", () => toggleDrawer(true));
    $("btn-close-drawer").addEventListener("click", () => toggleDrawer(false));
    $("btn-drawer-apply").addEventListener("click", () => toggleDrawer(false));
    $("drawer-backdrop").addEventListener("click", () => toggleDrawer(false));

    $("btn-cart").addEventListener("click", () => { $("checkout-msg").classList.add("hidden"); $("cart-drawer").classList.remove("hidden"); });
    $("btn-close-cart").addEventListener("click", () => $("cart-drawer").classList.add("hidden"));
    $("cart-drawer").addEventListener("click", (e) => { if (e.target.id === "cart-drawer") $("cart-drawer").classList.add("hidden"); });
    $("btn-checkout").addEventListener("click", doCheckout);

    $("btn-refresh-analytics").addEventListener("click", async () => { startProgress(); await loadAnalytics(); stopProgress(); });
    $("btn-refresh-orders").addEventListener("click", async () => { startProgress(); await loadOrders(); stopProgress(); });
    $("btn-run-sql").addEventListener("click", runSql);
    $("sql-input").addEventListener("keydown", (e) => { if ((e.ctrlKey || e.metaKey) && e.key === "Enter") runSql(); });

    $("btn-insp-clear").addEventListener("click", () => { state.logs = []; renderInspector(); });
    $("btn-insp-toggle").addEventListener("click", () => {
      const collapsed = document.body.classList.toggle("insp-collapsed");
      $("btn-insp-toggle").textContent = collapsed ? "Show" : "Hide";
      rememberInspector(collapsed ? "collapsed" : "open");
    });
    $("btn-insp-size").addEventListener("click", () => {
      document.body.classList.remove("insp-collapsed");
      rememberInspector("open");
      document.documentElement.style.removeProperty("--insp-height");
      $("btn-insp-toggle").textContent = "Hide";
      const expanded = document.body.classList.toggle("insp-expanded");
      $("btn-insp-size").textContent = expanded ? "Compact" : "Expand";
    });

    // Drag-to-resize top edge of Engine Log
    const resizer = $("inspector-resize");
    resizer.addEventListener("mousedown", (e) => {
      e.preventDefault();
      document.body.classList.remove("insp-collapsed", "insp-expanded");
      $("btn-insp-toggle").textContent = "Hide";
      const onMove = (ev) => {
        const h = Math.max(96, Math.min(window.innerHeight - 180, window.innerHeight - ev.clientY));
        document.documentElement.style.setProperty("--insp-height", `${h}px`);
      };
      const onUp = () => {
        window.removeEventListener("mousemove", onMove);
        window.removeEventListener("mouseup", onUp);
      };
      window.addEventListener("mousemove", onMove);
      window.addEventListener("mouseup", onUp);
    });
  }

  // The Engine Log starts collapsed to its summary bar (it took ~23 % of a desktop screen over
  // the content); "Show" opens it, and the choice is remembered on this device.
  const INSPECTOR_KEY = "rizzshop.inspector";
  function rememberInspector(value) {
    try { window.localStorage.setItem(INSPECTOR_KEY, value); } catch (_) { /* storage unavailable */ }
  }
  function inspectorStartsOpen() {
    try { return window.localStorage.getItem(INSPECTOR_KEY) === "open"; } catch (_) { return false; }
  }

  // ================= ZERO-FLICKER BOOT =================
  async function boot() {
    if (!inspectorStartsOpen()) {
      document.body.classList.add("insp-collapsed");
      $("btn-insp-toggle").textContent = "Show";
    }
    bindGlobalEvents();
    initSqlPresets();
    initInspectorProfiles();
    renderCart();

    let cats;
    try {
      cats = await api("/api/categories");
    } catch (err) {
      setVisibleView("store");
      showLoadError("product-grid", err, () => window.location.reload());
      return;
    }
    state.categories = cats.categories || [];
    state.brands = cats.brands || [];
    state.colors = cats.colors || [];
    state.warranties = cats.warranties || [];
    state.totalCatalog = cats.total_products || 0;

    const route = parseRouteFromLocation();
    if (route.view === "store" && route.filter) {
      state.filter = route.filter;
      $("search-input").value = route.filter.q;
      $("search-clear").classList.toggle("hidden", !route.filter.q);
      $("sort-select").value = route.filter.sort;
      applyCategoryCollapsedDefaults();
    }

    await navigate(route.view, { push: false, productId: route.productId || null, adminTab: route.adminTab || null });
    document.body.classList.remove("booting");
  }

  boot();
})();
