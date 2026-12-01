(() => {
  "use strict";

  // ================= INLINE SVG ICONS =================
  const ICONS = {
    all: `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><rect x="3" y="3" width="7" height="7" rx="1.5"/><rect x="14" y="3" width="7" height="7" rx="1.5"/><rect x="3" y="14" width="7" height="7" rx="1.5"/><rect x="14" y="14" width="7" height="7" rx="1.5"/></svg>`,
    laptop: `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8"><rect x="3" y="4" width="18" height="12" rx="2"/><path d="M2 20h20"/></svg>`,
    audio: `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8"><path d="M3 18v-6a9 9 0 0 1 18 0v6"/><path d="M21 19a2 2 0 0 1-2 2h-1a2 2 0 0 1-2-2v-3a2 2 0 0 1 2-2h3zM3 19a2 2 0 0 0 2 2h1a2 2 0 0 0 2-2v-3a2 2 0 0 0-2-2H3z"/></svg>`,
    monitor: `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8"><rect x="2" y="3" width="20" height="14" rx="2"/><path d="M8 21h8M12 17v4"/></svg>`,
    keyboard: `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8"><rect x="2" y="6" width="20" height="12" rx="2"/><path d="M6 10h.01M10 10h.01M14 10h.01M18 10h.01M7 14h10"/></svg>`,
    storage: `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8"><rect x="3" y="4" width="18" height="7" rx="2"/><rect x="3" y="13" width="18" height="7" rx="2"/><circle cx="7" cy="7.5" r="1"/><circle cx="7" cy="16.5" r="1"/></svg>`,
    network: `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8"><path d="M5 12.55a11 11 0 0 1 14.08 0M8.53 16.11a6 6 0 0 1 6.95 0"/><circle cx="12" cy="19.5" r="1"/></svg>`,
    camera: `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8"><path d="M23 19a2 2 0 0 1-2 2H3a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h4l2-3h6l2 3h4a2 2 0 0 1 2 2z"/><circle cx="12" cy="13" r="4"/></svg>`,
    home: `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8"><path d="M3 10.5L12 3l9 7.5V20a1 1 0 0 1-1 1h-5v-6H9v6H4a1 1 0 0 1-1-1z"/></svg>`,
    chev: `<svg class="facet-chev" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"><path d="M6 9l6 6 6-6"/></svg>`,
  };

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
    collapsedGroups: new Set(),
    facetSearchText: {},
    suggestItems: [],
    suggestActiveIdx: -1,
    filter: makeEmptyFilter(),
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
  const fmtMoney = (cents) => "$" + ((cents || 0) / 100).toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 });
  const fmtInt = (n) => (n || 0).toLocaleString("en-US");
  const getUserId = () => Math.max(1, parseInt($("user-id-input").value, 10) || 42);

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

  // ================= API & INSPECTOR LOG =================
  async function api(url, opts) {
    const res = await fetch(url, opts);
    const data = await res.json();
    if (data && Array.isArray(data.queries)) {
      logTraces(data.queries);
    }
    if (!res.ok) {
      throw new Error(data.error || `HTTP ${res.status}`);
    }
    return data;
  }

  function classifyTrace(sql) {
    if (sql.startsWith("FACETS ") && sql.includes("[Bitmap]")) return { cls: "bitmap", label: "BITMAP" };
    if (sql.startsWith("FACETS ") || sql.startsWith("DISJUNCTIVE")) return { cls: "fetch", label: "FACETS" };
    if (sql.startsWith("EventStore::")) return { cls: "event", label: "EVENT" };
    return { cls: "sql", label: "SQL" };
  }

  function logTraces(traces) {
    for (const t of traces) {
      state.logs.unshift(t);
    }
    if (state.logs.length > 150) state.logs.length = 150;
    renderInspector();
  }

  function renderInspector() {
    const el = $("inspector-log");
    const lastMs = state.logs.length ? state.logs[0].ms.toFixed(2) : "0.00";
    $("inspector-summary").textContent = `${state.logs.length} ops · latest ${lastMs} ms`;
    el.innerHTML = state.logs
      .map((t) => {
        const tag = classifyTrace(t.sql);
        const msCls = t.ms > 15 ? "insp-ms slow" : "insp-ms";
        return `<div class="insp-row">
          <span class="insp-tag ${tag.cls}">${tag.label}</span>
          <span class="${msCls}">${t.ms.toFixed(2)} ms</span>
          <span class="insp-rows">${fmtInt(t.rows)} rows</span>
          <span class="insp-sql" title="${esc(t.sql)}">${esc(t.sql)}</span>
        </div>`;
      })
      .join("");
  }

  // ================= URL SYNC =================
  function buildQueryParams() {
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

  function hydrateFromUrl() {
    const p = new URLSearchParams(window.location.search);
    const f = makeEmptyFilter();
    if (p.has("category")) f.category = parseInt(p.get("category"), 10) || null;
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
    state.filter = f;
    $("search-input").value = f.q;
    $("search-clear").classList.toggle("hidden", !f.q);
    $("sort-select").value = f.sort;
  }

  function syncUrl() {
    const p = buildQueryParams();
    p.delete("limit");
    const qs = p.toString();
    const target = qs ? `?${qs}` : window.location.pathname;
    window.history.replaceState(null, "", target);
  }

  // ================= CATALOG FETCH & RENDER =================
  let fetchSeq = 0;
  async function loadProducts() {
    const seq = ++fetchSeq;
    syncUrl();
    const p = buildQueryParams();
    try {
      const data = await api(`/api/products?${p.toString()}`);
      if (seq !== fetchSeq) return;
      state.products = data.items || [];
      state.total = data.total || 0;
      state.facetCounts = data.facets || null;
      state.facetPath = data.facet_path || "Bitmap";
      renderCategoryStrip();
      renderSidebar();
      renderActiveChips();
      renderCatalogHeader();
      renderProducts();
      renderPagination();
    } catch (err) {
      $("product-grid").innerHTML = `<div class="empty-state"><h3>Query Error</h3><p class="muted">${esc(err.message)}</p></div>`;
    }
  }

  function selectCategory(catId) {
    if (state.filter.category !== catId) {
      state.filter.category = catId;
      // Clear category-specific facets when switching categories
      state.filter.s = { s1: new Set(), s2: new Set(), s3: new Set(), s4: new Set(), s5: new Set(), s6: new Set() };
      state.filter.n = { n1: { min: null, max: null }, n2: { min: null, max: null } };
      state.filter.b = { b1: null, b2: null, b3: null };
      state.filter.min_price = null;
      state.filter.max_price = null;
      state.filter.page = 1;
      state.collapsedGroups.clear();
      const sc = currentCatSchema();
      if (sc) {
        sc.text_facets.forEach((tf) => { if (!tf.default_open) state.collapsedGroups.add(`text_${tf.key}`); });
        sc.num_facets.forEach((nf) => { if (!nf.default_open) state.collapsedGroups.add(`num_${nf.key}`); });
      }
      state.collapsedGroups.add("warranty");
      state.collapsedGroups.add("rating");
    }
    switchView("store");
    loadProducts();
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
    const countsById = new Map();
    if (state.facetCounts && state.facetCounts.categories) {
      for (const c of state.facetCounts.categories) countsById.set(c.id, c.count);
    }
    const allTotal = state.facetCounts && state.facetCounts.categories
      ? state.facetCounts.categories.reduce((acc, c) => acc + c.count, 0)
      : state.totalCatalog;

    let html = `<button class="cat-pill ${state.filter.category === null ? "active" : ""}" data-cat="">
      ${ICONS.all}<span>All Products</span><span class="cat-pill-cnt">${fmtInt(allTotal)}</span>
    </button>`;
    for (const c of state.categories) {
      const cnt = countsById.has(c.id) ? countsById.get(c.id) : c.product_count;
      const active = state.filter.category === c.id ? "active" : "";
      html += `<button class="cat-pill ${active}" data-cat="${c.id}">
        ${ICONS[c.icon] || ICONS.laptop}
        <span>${esc(c.name)}</span>
        <span class="cat-pill-cnt">${fmtInt(cnt)}</span>
      </button>`;
    }
    const strip = $("cat-strip");
    strip.innerHTML = html;
    strip.querySelectorAll(".cat-pill").forEach((btn) => {
      btn.addEventListener("click", () => {
        const val = btn.dataset.cat;
        selectCategory(val ? parseInt(val, 10) : null);
      });
    });
  }

  function renderCatalogHeader() {
    const sc = currentCatSchema();
    $("catalog-heading").textContent = sc ? sc.name : (state.filter.q ? `Search: "${state.filter.q}"` : "All Products");
    $("catalog-sub").textContent = sc
      ? `${sc.tagline} · ${sc.facet_count} parametric facets active (disjunctive OR within facet, AND across facets)`
      : "Choose any category above to unlock 17 domain-specific parametric facets powered by RizzDB roaring bitmaps.";
    $("result-count").textContent = `${fmtInt(state.total)} item${state.total === 1 ? "" : "s"}`;

    const pill = $("facet-engine-pill");
    pill.textContent = `Disjunctive · ${state.facetPath}`;
    pill.className = "engine-pill" + (state.facetPath === "Fetch" ? " fetch" : state.facetPath === "Bitmap" ? "" : " scan");
  }

  // ================= PARAMETRIC DISJUNCTIVE FACET SIDEBAR =================
  function facetGroupHtml(id, title, activeCount, bodyHtml) {
    const collapsed = state.collapsedGroups.has(id) ? "collapsed" : "";
    const badge = activeCount > 0 ? `<span class="facet-active-dot">${activeCount}</span>` : "";
    return `<div class="facet-group ${collapsed}" data-group="${id}">
      <button class="facet-head" type="button" data-toggle-group="${id}">
        <span class="facet-head-left">${esc(title)} ${badge}</span>
        ${ICONS.chev}
      </button>
      <div class="facet-content">${bodyHtml}</div>
    </div>`;
  }

  function rangeWidgetHtml(key, domainMin, domainMax, step, curMin, curMax, prefix, unit) {
    const lo = curMin !== null ? curMin : domainMin;
    const hi = curMax !== null ? curMax : domainMax;
    const span = Math.max(1, domainMax - domainMin);
    const leftPct = Math.max(0, Math.min(100, ((lo - domainMin) / span) * 100));
    const rightPct = Math.max(0, Math.min(100, ((hi - domainMin) / span) * 100));
    return `
      <div class="range-inputs">
        <input type="number" data-range-input="${key}:min" value="${lo}" min="${domainMin}" max="${domainMax}" step="${step}" aria-label="Min" />
        <span class="muted">–</span>
        <input type="number" data-range-input="${key}:max" value="${hi}" min="${domainMin}" max="${domainMax}" step="${step}" aria-label="Max" />
      </div>
      <div class="dual-slider">
        <div class="dual-track"></div>
        <div class="dual-fill" style="left:${leftPct}%;right:${100 - rightPct}%"></div>
        <input type="range" data-range-slider="${key}:min" min="${domainMin}" max="${domainMax}" step="${step}" value="${lo}" />
        <input type="range" data-range-slider="${key}:max" min="${domainMin}" max="${domainMax}" step="${step}" value="${hi}" />
      </div>
      <div class="prod-meta-row" style="margin-top:4px">
        <span>${prefix}${fmtInt(domainMin)}${unit}</span>
        <span>${prefix}${fmtInt(domainMax)}${unit}</span>
      </div>`;
  }

  function renderSidebar() {
    const fc = state.facetCounts;
    if (!fc) return;
    const f = state.filter;
    const sc = currentCatSchema();
    const sections = [];

    // 1. Availability + Category Boolean Toggles (Quick Features)
    const inStockCnt = fc.in_stock ? fc.in_stock.true : 0;
    let togglesHtml = `
      <label class="toggle-row ${inStockCnt === 0 && !f.in_stock ? "zero" : ""}">
        <span>In Stock Only <span class="facet-cnt">(${fmtInt(inStockCnt)})</span></span>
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
            <span>${esc(bf.label)} <span class="facet-cnt">(${fmtInt(cnt)})</span></span>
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
      "Price (USD)",
      priceActive,
      rangeWidgetHtml("price", pMin, pMax, 10, f.min_price, f.max_price, "$", "")
    ));

    // 3. Brand (multi-select checkboxes with search-within-facet)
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

    // 4. Category-Specific Text & Numeric Facets (11 more facets!)
    if (sc) {
      // Interleave first 3 text facets, then num facets, then remaining text facets
      sc.text_facets.slice(0, 3).forEach((tf) => {
        sections.push(renderCategoryTextFacet(tf, fc.text ? fc.text[tf.key] : [], f.s[tf.key]));
      });
      sc.num_facets.forEach((nf) => {
        const cur = f.n[nf.key];
        const active = (cur.min !== null || cur.max !== null) ? 1 : 0;
        const unit = nf.unit === '"' ? '"' : ` ${nf.unit}`;
        sections.push(facetGroupHtml(
          `num_${nf.key}`,
          `${nf.label} (${nf.unit})`,
          active,
          rangeWidgetHtml(nf.key, nf.min, nf.max, nf.step, cur.min, cur.max, "", unit)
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
      swatchHtml += `<button type="button" class="swatch-btn ${sel ? "selected" : ""} ${zero}" data-swatch="${esc(c.value)}" title="${esc(c.value)} (${c.count})">
        <span class="swatch-dot" style="background:${c.hex}"></span>
        <span class="swatch-name">${esc(c.value.split(" ")[0])}</span>
        <span class="facet-cnt">${c.count}</span>
      </button>`;
    }
    swatchHtml += `</div>`;
    sections.push(facetGroupHtml("color", "Finish / Color", f.colors.size, swatchHtml));

    // 6. Customer Rating Pills
    let ratingHtml = `<div class="rating-list">`;
    for (const r of (fc.ratings || [])) {
      const sel = f.min_rating === r.min;
      const fullStars = Math.floor(r.min / 10);
      const stars = "★".repeat(fullStars) + "☆".repeat(5 - fullStars);
      ratingHtml += `<button type="button" class="rating-btn ${sel ? "selected" : ""}" data-rating="${r.min}">
        <span><span class="stars">${stars}</span> ${r.label} &amp; up</span>
        <span class="facet-cnt">${fmtInt(r.count)}</span>
      </button>`;
    }
    ratingHtml += `</div>`;
    sections.push(facetGroupHtml("rating", "Customer Rating", f.min_rating ? 1 : 0, ratingHtml));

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

    const container = $("facet-list");
    container.innerHTML = sections.join("");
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
    // Accordion toggles
    root.querySelectorAll("[data-toggle-group]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const g = btn.dataset.toggleGroup;
        if (state.collapsedGroups.has(g)) state.collapsedGroups.delete(g);
        else state.collapsedGroups.add(g);
        btn.closest(".facet-group").classList.toggle("collapsed");
      });
    });

    // Search within facet (brand)
    root.querySelectorAll("[data-facet-search]").forEach((inp) => {
      inp.addEventListener("input", () => {
        state.facetSearchText[inp.dataset.facetSearch] = inp.value;
        const pos = inp.selectionStart;
        renderSidebar();
        const next = root.querySelector(`[data-facet-search="${inp.dataset.facetSearch}"]`);
        if (next) { next.focus(); next.setSelectionRange(pos, pos); }
      });
    });

    // Multi-select checkboxes
    root.querySelectorAll("input[data-multi]").forEach((cb) => {
      cb.addEventListener("change", () => {
        const key = cb.dataset.multi;
        const set = key === "brand" ? state.filter.brands : state.filter.s[key];
        if (cb.checked) set.add(cb.value); else set.delete(cb.value);
        state.filter.page = 1;
        loadProducts();
      });
    });

    // Multi-select chips
    root.querySelectorAll("button[data-chip]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const set = state.filter.s[btn.dataset.chip];
        const val = btn.dataset.val;
        if (set.has(val)) set.delete(val); else set.add(val);
        state.filter.page = 1;
        loadProducts();
      });
    });

    // Color swatches
    root.querySelectorAll("button[data-swatch]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const val = btn.dataset.swatch;
        if (state.filter.colors.has(val)) state.filter.colors.delete(val);
        else state.filter.colors.add(val);
        state.filter.page = 1;
        loadProducts();
      });
    });

    // Warranty chips
    root.querySelectorAll("button[data-warranty]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const val = parseInt(btn.dataset.warranty, 10);
        if (state.filter.warranties.has(val)) state.filter.warranties.delete(val);
        else state.filter.warranties.add(val);
        state.filter.page = 1;
        loadProducts();
      });
    });

    // Rating pills
    root.querySelectorAll("button[data-rating]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const val = parseInt(btn.dataset.rating, 10);
        state.filter.min_rating = state.filter.min_rating === val ? null : val;
        state.filter.page = 1;
        loadProducts();
      });
    });

    // Boolean toggles
    root.querySelectorAll("input[data-bool]").forEach((cb) => {
      cb.addEventListener("change", () => {
        const key = cb.dataset.bool;
        if (key === "in_stock") state.filter.in_stock = cb.checked ? true : null;
        else state.filter.b[key] = cb.checked ? true : null;
        state.filter.page = 1;
        loadProducts();
      });
    });

    // Dual-thumb range sliders + numeric inputs
    const applyRange = (key, bound, rawVal, immediate) => {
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
      rangeTimer = setTimeout(loadProducts, immediate ? 0 : 140);
    };

    root.querySelectorAll("[data-range-slider]").forEach((sl) => {
      sl.addEventListener("input", () => {
        const [key, bound] = sl.dataset.rangeSlider.split(":");
        const inp = root.querySelector(`[data-range-input="${key}:${bound}"]`);
        if (inp) inp.value = sl.value;
        applyRange(key, bound, sl.value, false);
      });
    });

    root.querySelectorAll("[data-range-input]").forEach((inp) => {
      inp.addEventListener("change", () => {
        const [key, bound] = inp.dataset.rangeInput.split(":");
        applyRange(key, bound, inp.value, true);
      });
    });
  }

  // ================= ACTIVE FILTER CHIPS =================
  function renderActiveChips() {
    const f = state.filter;
    const sc = currentCatSchema();
    const chips = [];

    if (f.q.trim()) {
      chips.push({ label: `Search: "${f.q.trim()}"`, remove: () => { f.q = ""; $("search-input").value = ""; $("search-clear").classList.add("hidden"); } });
    }
    if (f.in_stock === true) {
      chips.push({ label: "In Stock Only", remove: () => { f.in_stock = null; } });
    }
    if (f.min_price !== null || f.max_price !== null) {
      chips.push({
        label: `Price: $${f.min_price ?? "0"} – $${f.max_price ?? "∞"}`,
        remove: () => { f.min_price = null; f.max_price = null; },
      });
    }
    for (const b of f.brands) chips.push({ label: `Brand: ${b}`, remove: () => f.brands.delete(b) });
    for (const c of f.colors) chips.push({ label: `Color: ${c}`, remove: () => f.colors.delete(c) });
    for (const w of f.warranties) chips.push({ label: `Warranty: ${w / 12} yr`, remove: () => f.warranties.delete(w) });
    if (f.min_rating !== null) {
      chips.push({ label: `Rating: ${(f.min_rating / 10).toFixed(1)}★+`, remove: () => { f.min_rating = null; } });
    }
    if (sc) {
      sc.text_facets.forEach((tf) => {
        for (const v of f.s[tf.key]) {
          chips.push({ label: `${tf.label}: ${v}`, remove: () => f.s[tf.key].delete(v) });
        }
      });
      sc.num_facets.forEach((nf) => {
        const cur = f.n[nf.key];
        if (cur.min !== null || cur.max !== null) {
          chips.push({
            label: `${nf.label}: ${cur.min ?? nf.min}–${cur.max ?? nf.max}${nf.unit}`,
            remove: () => { cur.min = null; cur.max = null; },
          });
        }
      });
      sc.bool_facets.forEach((bf) => {
        if (f.b[bf.key] === true) {
          chips.push({ label: bf.label, remove: () => { f.b[bf.key] = null; } });
        }
      });
    }

    const bar = $("active-chips");
    const clearBtn = $("btn-sidebar-clear");
    const mobCnt = $("mobile-filter-count");
    clearBtn.classList.toggle("hidden", chips.length === 0);
    mobCnt.textContent = chips.length ? `(${chips.length})` : "";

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

  // ================= PRODUCT GRID & PAGINATION =================
  function renderProducts() {
    const grid = $("product-grid");
    if (!state.products.length) {
      grid.innerHTML = `<div class="empty-state">
        <h3>No products match these filters</h3>
        <p class="muted">Try removing one of the active filter chips or clearing your search.</p>
        <button class="btn-primary" id="btn-empty-reset">Reset Filters</button>
      </div>`;
      $("btn-empty-reset").addEventListener("click", () => resetAllFilters(true));
      return;
    }

    grid.innerHTML = state.products
      .map((p) => {
        const rating = (p.rating_tenths / 10).toFixed(1);
        const icon = ICONS[p.category_icon] || ICONS.laptop;
        const pills = (p.highlights || [])
          .map((h) => `<span class="spec-pill">${esc(h)}</span>`)
          .join("");
        const stockHtml = p.in_stock
          ? `<span class="stock-tag in">In stock (${p.stock})</span>`
          : `<span class="stock-tag out">Out of stock</span>`;
        return `<article class="product-card" data-pid="${p.id}">
          <div class="prod-art" style="color:${p.color_hex}">
            ${icon}
            <span class="prod-color-badge">
              <span class="prod-color-dot" style="background:${p.color_hex}"></span>
              ${esc(p.color.split(" ")[0])}
            </span>
            <span class="prod-rating-badge"><span>★</span> ${rating}</span>
          </div>
          <div class="prod-meta-row">
            <span class="prod-brand">${esc(p.brand)}</span>
            <span>${esc(p.sku)}</span>
          </div>
          <h3 class="prod-title">${esc(p.name)}</h3>
          <div class="prod-highlights">${pills}</div>
          <div class="prod-foot">
            <div>
              <div class="prod-price">${fmtMoney(p.price_cents)}</div>
              ${stockHtml}
            </div>
            <button class="btn-primary btn-add" type="button" data-add="${p.id}" ${p.in_stock ? "" : "disabled"}>
              + Cart
            </button>
          </div>
        </article>`;
      })
      .join("");

    grid.querySelectorAll(".product-card").forEach((card) => {
      card.addEventListener("click", (e) => {
        if (e.target.closest("[data-add]")) return;
        openProductDetail(parseInt(card.dataset.pid, 10));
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

  function renderPagination() {
    const pages = Math.max(1, Math.ceil(state.total / state.filter.limit));
    const cur = state.filter.page;
    const el = $("pagination");
    if (pages <= 1) { el.innerHTML = ""; return; }
    let html = `<button class="page-btn" data-pg="${cur - 1}" ${cur <= 1 ? "disabled" : ""}>&larr; Prev</button>`;
    const start = Math.max(1, cur - 2);
    const end = Math.min(pages, cur + 2);
    for (let i = start; i <= end; i++) {
      html += `<button class="page-btn ${i === cur ? "active" : ""}" data-pg="${i}">${i}</button>`;
    }
    html += `<span class="muted" style="margin:0 6px">Page ${cur} of ${pages}</span>`;
    html += `<button class="page-btn" data-pg="${cur + 1}" ${cur >= pages ? "disabled" : ""}>Next &rarr;</button>`;
    el.innerHTML = html;
    el.querySelectorAll("[data-pg]").forEach((btn) => {
      btn.addEventListener("click", () => {
        state.filter.page = parseInt(btn.dataset.pg, 10);
        loadProducts();
        window.scrollTo({ top: 0, behavior: "smooth" });
      });
    });
  }

  // ================= LIVE GROUPED TYPEAHEAD / AUTOCOMPLETE =================
  let suggestTimer = null;
  async function fetchSuggestions(q) {
    const trimmed = q.trim();
    const dd = $("suggest-dropdown");
    if (!trimmed) {
      closeSuggest();
      return;
    }
    const qs = new URLSearchParams({ q: trimmed });
    if (state.filter.category) qs.set("category", String(state.filter.category));
    try {
      const data = await api(`/api/suggest?${qs.toString()}`);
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
          <span class="sug-left">${ICONS[c.icon] || ICONS.laptop}<span><div class="sug-name">${highlightMatch(c.name, q)}</div><div class="sug-meta">${esc(c.tagline)}</div></span></span>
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
          <span class="sug-pill">Brand filter</span>
        </button>`;
      }
    }

    if (data.specs && data.specs.length) {
      html += `<div class="sug-section-title">Matching Specifications</div>`;
      for (const s of data.specs) {
        const idx = items.length;
        items.push({ type: "spec", data: s });
        html += `<button class="sug-item" data-sug-idx="${idx}" role="option">
          <span class="sug-left"><span class="sug-name">${highlightMatch(`${s.facet_label}: ${s.value}`, q)}</span></span>
          <span class="sug-pill">${esc(s.category_name)}</span>
        </button>`;
      }
    }

    if (data.products && data.products.length) {
      html += `<div class="sug-section-title">Top Matching Products</div>`;
      for (const p of data.products) {
        const idx = items.length;
        items.push({ type: "product", data: p });
        html += `<button class="sug-item" data-sug-idx="${idx}" role="option">
          <span class="sug-left">
            <span class="sug-swatch" style="background:${p.color_hex}"></span>
            <span>
              <div class="sug-name">${highlightMatch(p.name, q)}</div>
              <div class="sug-meta">${esc(p.category_name)} · ★ ${(p.rating_tenths / 10).toFixed(1)} · ${p.in_stock ? "In stock" : "Out of stock"}</div>
            </span>
          </span>
          <span class="sug-price">${fmtMoney(p.price_cents)}</span>
        </button>`;
      }
    }

    if (!items.length) {
      html = `<div class="sug-empty">No instant matches for "<strong>${esc(q)}</strong>". Press Enter to search full catalog.</div>`;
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
    closeSuggest();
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
      switchView("store");
      loadProducts();
    } else if (item.type === "spec") {
      state.filter.q = "";
      $("search-input").value = "";
      $("search-clear").classList.add("hidden");
      selectCategory(item.data.category_id);
      state.filter.s[item.data.facet_key].add(item.data.value);
      loadProducts();
    } else if (item.type === "product") {
      openProductDetail(item.data.id);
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

  // ================= PRODUCT DETAIL MODAL =================
  async function openProductDetail(productId) {
    const modal = $("product-modal");
    const body = $("product-modal-body");
    modal.classList.remove("hidden");
    body.innerHTML = `<div class="muted" style="padding:24px;text-align:center">Loading product #${productId}…</div>`;
    try {
      const data = await api(`/api/products/${productId}?user_id=${getUserId()}`);
      const p = data.product;
      const specRows = (p.specs || [])
        .map((s) => `<tr><td>${esc(s.label)}</td><td><strong>${esc(s.value)}</strong></td></tr>`)
        .join("");
      body.innerHTML = `
        <div class="detail-grid">
          <div class="detail-art" style="color:${p.color_hex}">${ICONS[p.category_icon] || ICONS.laptop}</div>
          <div>
            <div class="prod-meta-row" style="margin-bottom:6px">
              <span class="prod-brand">${esc(p.brand)} · ${esc(p.category_name)}</span>
              <span>SKU ${esc(p.sku)}</span>
            </div>
            <h2 style="margin:0 0 8px;font-size:20px">${esc(p.name)}</h2>
            <div style="display:flex;align-items:center;gap:12px;margin-bottom:12px;font-size:13px">
              <span><span class="stars">★</span> <strong>${(p.rating_tenths / 10).toFixed(1)}</strong> / 5.0</span>
              <span class="prod-color-badge" style="position:static">
                <span class="prod-color-dot" style="background:${p.color_hex}"></span>${esc(p.color)}
              </span>
              <span class="muted">${p.warranty_months / 12}-year warranty</span>
            </div>
            <div style="display:flex;align-items:center;gap:16px;margin-top:14px">
              <div>
                <div class="prod-price" style="font-size:26px">${fmtMoney(p.price_cents)}</div>
                <div class="stock-tag ${p.in_stock ? "in" : "out"}">${p.in_stock ? `In stock (${p.stock} available)` : "Out of stock"}</div>
              </div>
              <button class="btn-primary" id="btn-modal-add" ${p.in_stock ? "" : "disabled"}>Add to Cart</button>
            </div>
          </div>
        </div>
        <h3 style="margin:0 0 8px;font-size:14px">Full Technical Specifications</h3>
        <table class="spec-table"><tbody>${specRows}</tbody></table>
      `;
      $("btn-modal-add").addEventListener("click", () => {
        addToCart(p);
        modal.classList.add("hidden");
      });
    } catch (err) {
      body.innerHTML = `<p class="muted">Error: ${esc(err.message)}</p>`;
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
      body: JSON.stringify({ user_id: getUserId() }),
    }).catch(() => {});
  }

  function renderCart() {
    const count = state.cart.reduce((s, x) => s + x.qty, 0);
    $("cart-count").textContent = String(count);
    const total = state.cart.reduce((s, x) => s + x.price_cents * x.qty, 0);
    $("cart-total").textContent = fmtMoney(total);
    const list = $("cart-items");
    if (!state.cart.length) {
      list.innerHTML = `<p class="muted" style="text-align:center;margin-top:40px">Your cart is empty. Add products from the catalog!</p>`;
      return;
    }
    list.innerHTML = state.cart
      .map((item, idx) => `<div class="cart-item">
        <div>
          <div style="font-weight:600;font-size:13px">${esc(item.name)}</div>
          <div class="muted" style="font-size:12px">${fmtMoney(item.price_cents)} each</div>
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
          user_id: getUserId(),
          items: state.cart.map((x) => ({ product_id: x.id, qty: x.qty })),
        }),
      });
      state.cart = [];
      renderCart();
      msg.className = "checkout-msg ok";
      msg.textContent = `Order #${res.order_id} committed atomically (${fmtMoney(res.total_cents)}) + purchase event recorded!`;
      msg.classList.remove("hidden");
      loadProducts();
    } catch (err) {
      msg.className = "checkout-msg err";
      msg.textContent = `Rollback: ${err.message}`;
      msg.classList.remove("hidden");
    }
  }

  // ================= ANALYTICS, SQL, ORDERS =================
  async function loadAnalytics() {
    const data = await api("/api/analytics");
    $("analytics-kpis").innerHTML = `
      <div class="kpi-card"><div class="kpi-label">Total Orders</div><div class="kpi-val">${fmtInt(data.kpis.total_orders)}</div></div>
      <div class="kpi-card"><div class="kpi-label">Gross Revenue (Non-Cancelled)</div><div class="kpi-val">${fmtMoney(data.kpis.gross_revenue_cents)}</div></div>
      <div class="kpi-card"><div class="kpi-label">Catalog Products</div><div class="kpi-val">${fmtInt(state.totalCatalog)}</div></div>
      <div class="kpi-card"><div class="kpi-label">Active Funnel Buyers</div><div class="kpi-val">${fmtInt(data.funnel[3]?.users || 0)}</div></div>
    `;
    const maxF = Math.max(1, data.funnel[0]?.users || 1);
    $("analytics-funnel").innerHTML = data.funnel.map((s) => {
      const pct = ((s.users / maxF) * 100).toFixed(1);
      return `<div class="bar-row"><div class="bar-head"><strong>${esc(s.stage)}</strong><span>${fmtInt(s.users)} (${pct}%)</span></div>
        <div class="bar-track"><div class="bar-fill violet" style="width:${pct}%"></div></div></div>`;
    }).join("");

    const maxRev = Math.max(1, ...data.by_category.map((c) => c.revenue_cents));
    $("analytics-categories").innerHTML = data.by_category.map((c) => {
      const pct = ((c.revenue_cents / maxRev) * 100).toFixed(1);
      return `<div class="bar-row"><div class="bar-head"><strong>${esc(c.category)}</strong><span>${fmtMoney(c.revenue_cents)} · ${fmtInt(c.units)} units</span></div>
        <div class="bar-track"><div class="bar-fill" style="width:${pct}%"></div></div></div>`;
    }).join("");

    const cRows = data.cohort.rows || [];
    let cHtml = `<table class="data-table"><thead><tr><th>Cohort</th><th>Signups</th>${[0, 1, 2, 3, 4, 5, 6, 7].map((w) => `<th>W+${w}</th>`).join("")}</tr></thead><tbody>`;
    for (const r of cRows) {
      cHtml += `<tr><td><strong>Week ${r.bucket}</strong></td><td>${fmtInt(r.base_count)}</td>` +
        r.pct.map((p) => {
          const alpha = Math.max(0.06, Math.min(0.85, p / 100));
          const fg = p > 55 ? "#fff" : "#0f172a";
          return `<td class="cohort-cell" style="background:rgba(37,99,235,${alpha});color:${fg}">${p.toFixed(0)}%</td>`;
        }).join("") + `</tr>`;
    }
    cHtml += `</tbody></table>`;
    $("analytics-cohort").innerHTML = cHtml;

    $("analytics-top").innerHTML = `<table class="data-table"><thead><tr><th>Product</th><th>Brand</th><th>Units Sold</th><th>Revenue</th></tr></thead><tbody>` +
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
      sql: "SELECT attr_s1 AS processor, attr_s2 AS ram, COUNT(*) AS models, AVG(price_cents)/100 AS avg_usd\nFROM products\nWHERE category_id = 1 AND in_stock = true\nGROUP BY attr_s1, attr_s2\nORDER BY models DESC\nLIMIT 20",
    },
    {
      name: "EXPLAIN Bitmap Filter",
      sql: "EXPLAIN SELECT id, name, price_cents FROM products WHERE category_id = 1 AND brand = 'NordTech' AND attr_s2 = '64 GB'",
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

  async function runSql() {
    const sql = $("sql-input").value;
    const card = $("sql-result-card");
    try {
      const data = await api("/api/sql", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ sql }),
      });
      const ms = data.queries?.[0]?.ms?.toFixed(2) || "0";
      $("sql-meta").textContent = `${fmtInt(data.total_rows)} rows in ${ms} ms${data.truncated ? " (showing first 200)" : ""}`;
      let html = `<div class="table-scroll"><table class="data-table"><thead><tr>${data.columns.map((c) => `<th>${esc(c)}</th>`).join("")}</tr></thead><tbody>`;
      for (const row of data.rows) {
        html += `<tr>${row.map((v) => `<td>${esc(v === null ? "NULL" : v)}</td>`).join("")}</tr>`;
      }
      html += `</tbody></table></div>`;
      card.innerHTML = html;
    } catch (err) {
      $("sql-meta").textContent = "Error";
      card.innerHTML = `<div class="checkout-msg err">${esc(err.message)}</div>`;
    }
  }

  async function loadOrders() {
    const uid = getUserId();
    $("orders-user-label").textContent = String(uid);
    const data = await api(`/api/orders?user_id=${uid}&limit=30`);
    const list = $("orders-list");
    if (!data.orders.length) {
      list.innerHTML = `<p class="muted">No orders yet for User #${uid}. Add items to your cart and run transactional checkout!</p>`;
      return;
    }
    list.innerHTML = `<div class="table-scroll"><table class="data-table"><thead><tr><th>Order ID</th><th>Status</th><th>Week</th><th>Total</th></tr></thead><tbody>` +
      data.orders.map((o) => `<tr><td><strong>#${o.id}</strong></td><td>${esc(o.status)}</td><td>W${o.week}</td><td><strong>${fmtMoney(o.total_cents)}</strong></td></tr>`).join("") +
      `</tbody></table></div>`;
  }

  // ================= NAVIGATION & EVENTS =================
  function switchView(name) {
    state.view = name;
    document.querySelectorAll(".nav-tab").forEach((t) => t.classList.toggle("active", t.dataset.view === name));
    ["store", "analytics", "sql", "orders"].forEach((v) => {
      $(`view-${v}`).classList.toggle("hidden", v !== name);
    });
    $("cat-strip-wrap").classList.toggle("hidden", name !== "store");
    if (name === "analytics") loadAnalytics();
    if (name === "orders") loadOrders();
  }

  function bindGlobalEvents() {
    $("btn-home").addEventListener("click", () => {
      state.filter = makeEmptyFilter();
      $("search-input").value = "";
      $("search-clear").classList.add("hidden");
      $("sort-select").value = "featured";
      switchView("store");
      loadProducts();
    });

    document.querySelectorAll(".nav-tab").forEach((t) => {
      t.addEventListener("click", () => switchView(t.dataset.view));
    });

    // Search input + debounced typeahead + keyboard nav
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
          closeSuggest();
          state.filter.q = sInp.value.trim();
          state.filter.page = 1;
          switchView("store");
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

    // Global "/" shortcut to focus search
    document.addEventListener("keydown", (e) => {
      if (e.key === "/" && !["INPUT", "TEXTAREA", "SELECT"].includes(document.activeElement?.tagName)) {
        e.preventDefault();
        sInp.focus();
      }
    });

    $("sort-select").addEventListener("change", () => {
      state.filter.sort = $("sort-select").value;
      state.filter.page = 1;
      loadProducts();
    });

    $("btn-sidebar-clear").addEventListener("click", () => resetAllFilters(true));

    // Mobile filter drawer
    const toggleDrawer = (open) => {
      $("facet-sidebar").classList.toggle("open", open);
      $("drawer-backdrop").classList.toggle("hidden", !open);
    };
    $("btn-open-drawer").addEventListener("click", () => toggleDrawer(true));
    $("btn-close-drawer").addEventListener("click", () => toggleDrawer(false));
    $("drawer-backdrop").addEventListener("click", () => toggleDrawer(false));

    // Modals & Cart
    $("btn-close-modal").addEventListener("click", () => $("product-modal").classList.add("hidden"));
    $("product-modal").addEventListener("click", (e) => { if (e.target.id === "product-modal") $("product-modal").classList.add("hidden"); });
    $("btn-cart").addEventListener("click", () => { $("checkout-msg").classList.add("hidden"); $("cart-drawer").classList.remove("hidden"); });
    $("btn-close-cart").addEventListener("click", () => $("cart-drawer").classList.add("hidden"));
    $("cart-drawer").addEventListener("click", (e) => { if (e.target.id === "cart-drawer") $("cart-drawer").classList.add("hidden"); });
    $("btn-checkout").addEventListener("click", doCheckout);

    // Secondary views
    $("btn-refresh-analytics").addEventListener("click", loadAnalytics);
    $("btn-refresh-orders").addEventListener("click", loadOrders);
    $("btn-run-sql").addEventListener("click", runSql);
    $("sql-input").addEventListener("keydown", (e) => { if ((e.ctrlKey || e.metaKey) && e.key === "Enter") runSql(); });

    // Persistent bottom Inspector controls
    $("btn-insp-clear").addEventListener("click", () => { state.logs = []; renderInspector(); });
    $("btn-insp-toggle").addEventListener("click", () => {
      const collapsed = document.body.classList.toggle("insp-collapsed");
      $("btn-insp-toggle").textContent = collapsed ? "Show" : "Hide";
    });
    $("btn-insp-size").addEventListener("click", () => {
      document.body.classList.remove("insp-collapsed");
      $("btn-insp-toggle").textContent = "Hide";
      const expanded = document.body.classList.toggle("insp-expanded");
      $("btn-insp-size").textContent = expanded ? "Compact" : "Expand";
    });
  }

  // ================= BOOT =================
  async function boot() {
    bindGlobalEvents();
    initSqlPresets();
    renderCart();
    hydrateFromUrl();

    const [health, cats] = await Promise.all([api("/api/health"), api("/api/categories")]);
    state.categories = cats.categories || [];
    state.brands = cats.brands || [];
    state.colors = cats.colors || [];
    state.warranties = cats.warranties || [];
    state.totalCatalog = cats.total_products || health.stats.products;

    $("hdr-stats").textContent = `${fmtInt(health.stats.products)} products · ${fmtInt(health.stats.orders)} orders · embedded`;

    // Default collapsed state for secondary facet groups
    state.collapsedGroups.add("warranty");
    state.collapsedGroups.add("rating");
    const sc = currentCatSchema();
    if (sc) {
      sc.text_facets.forEach((tf) => { if (!tf.default_open) state.collapsedGroups.add(`text_${tf.key}`); });
      sc.num_facets.forEach((nf) => { if (!nf.default_open) state.collapsedGroups.add(`num_${nf.key}`); });
    }

    await loadProducts();
  }

  boot();
})();
