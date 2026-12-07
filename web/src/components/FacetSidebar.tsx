import { useState } from "preact/hooks";
import { fmtInt } from "../lib/format";
import type { CategorySchema, ColorOption, FacetCounts, StoreFilter } from "../lib/types";

export interface FacetSidebarProps {
  filter: StoreFilter;
  schema: CategorySchema | null;
  facetCounts: FacetCounts | null;
  brands: string[];
  colors: ColorOption[];
  warranties: number[];
  mobileOpen: boolean;
  total: number;
  onCloseMobile: () => void;
  onUpdateFilter: (updater: (f: StoreFilter) => StoreFilter, trackDetail?: Record<string, unknown>) => void;
  onResetFilters: () => void;
}

function toggleIn<T>(arr: T[], val: T): T[] {
  return arr.includes(val) ? arr.filter((x) => x !== val) : [...arr, val];
}

export function FacetSidebar({
  filter,
  schema,
  facetCounts,
  brands,
  colors,
  warranties,
  mobileOpen,
  total,
  onCloseMobile,
  onUpdateFilter,
  onResetFilters,
}: FacetSidebarProps) {
  const [collapsed, setCollapsed] = useState<Record<string, boolean>>({
    warranty: true,
    rating: true,
    color: true,
  });
  const [expandedLists, setExpandedLists] = useState<Record<string, boolean>>({});
  const [facetSearch, setFacetSearch] = useState<Record<string, string>>({});

  const isCollapsed = (id: string, defaultOpen = true) =>
    id in collapsed ? collapsed[id] : !defaultOpen;
  const toggleGroup = (id: string, defaultOpen = true) =>
    setCollapsed((prev) => ({ ...prev, [id]: !isCollapsed(id, defaultOpen) }));

  const fc = facetCounts || {};
  const priceMinBound = fc.price?.min_cents != null ? Math.floor(fc.price.min_cents / 100) : 0;
  const priceMaxBound = fc.price?.max_cents != null ? Math.ceil(fc.price.max_cents / 100) : 5000;

  const brandRows =
    fc.brands || brands.map((b) => ({ value: b, count: 0 }));
  const colorRows =
    fc.colors || colors.map((c) => ({ value: c.name, hex: c.hex, count: 0 }));
  const warrantyRows =
    fc.warranties || warranties.map((w) => ({ value: w, count: 0 }));
  const ratingRows = fc.ratings || [
    { min_tenths: 45, label: "4.5★ & up", count: 0 },
    { min_tenths: 40, label: "4.0★ & up", count: 0 },
    { min_tenths: 35, label: "3.5★ & up", count: 0 },
    { min_tenths: 30, label: "3.0★ & up", count: 0 },
  ];

  const brandSearch = (facetSearch.brand || "").trim().toLowerCase();
  const visibleBrands = brandRows.filter(
    (b) => !brandSearch || String(b.value).toLowerCase().includes(brandSearch),
  );
  const showAllBrands = Boolean(expandedLists.brand) || brandSearch.length > 0;
  const shownBrands = showAllBrands ? visibleBrands : visibleBrands.slice(0, 6);

  return (
    <aside class={`sidebar${mobileOpen ? " mobile-open" : ""}`} id="sidebar">
      <div class="sidebar-top">
        <span class="sidebar-title">Filters</span>
        <div class="sidebar-top-actions">
          <button
            type="button"
            class="link-btn"
            id="btn-sidebar-clear"
            onClick={onResetFilters}
          >
            Reset
          </button>
          <button
            type="button"
            class="sidebar-close-mobile"
            id="btn-close-drawer"
            aria-label="Close filters"
            onClick={onCloseMobile}
          >
            ×
          </button>
        </div>
      </div>

      <div id="sidebar-facets" class="sidebar-facets">
        {/* Availability */}
        <div class="facet-group">
          <div class="facet-body" style={{ paddingTop: "2px" }}>
            <label class="toggle-row">
              <span class="toggle-label">
                In stock only{" "}
                <span class="facet-cnt">({fmtInt(fc.in_stock?.true || 0)})</span>
              </span>
              <input
                type="checkbox"
                checked={filter.in_stock === true}
                onChange={(e) => {
                  const checked = (e.currentTarget as HTMLInputElement).checked;
                  onUpdateFilter(
                    (f) => ({ ...f, in_stock: checked ? true : null, page: 1 }),
                    { filter: "in_stock", value: checked ? "true" : "all" },
                  );
                }}
              />
            </label>
          </div>
        </div>

        {/* Price range */}
        <div class={`facet-group${isCollapsed("price", true) ? " collapsed" : ""}`}>
          <button
            type="button"
            class="facet-head"
            onClick={() => toggleGroup("price", true)}
          >
            <span>Price</span>
            <span class="facet-chev">▾</span>
          </button>
          {!isCollapsed("price", true) && (
            <div class="facet-body">
              <div class="range-inputs">
                <input
                  type="number"
                  placeholder={`$${priceMinBound}`}
                  value={filter.min_price ?? ""}
                  onChange={(e) => {
                    const raw = (e.currentTarget as HTMLInputElement).value;
                    const v = raw === "" ? null : parseFloat(raw);
                    onUpdateFilter(
                      (f) => ({ ...f, min_price: Number.isNaN(v as number) ? null : v, page: 1 }),
                      { filter: "min_price", value: raw },
                    );
                  }}
                />
                <span class="muted">–</span>
                <input
                  type="number"
                  placeholder={`$${priceMaxBound}`}
                  value={filter.max_price ?? ""}
                  onChange={(e) => {
                    const raw = (e.currentTarget as HTMLInputElement).value;
                    const v = raw === "" ? null : parseFloat(raw);
                    onUpdateFilter(
                      (f) => ({ ...f, max_price: Number.isNaN(v as number) ? null : v, page: 1 }),
                      { filter: "max_price", value: raw },
                    );
                  }}
                />
              </div>
              {fc.price_buckets && fc.price_buckets.length > 0 && (
                <div class="chip-grid" style={{ marginTop: "8px" }}>
                  {fc.price_buckets.map((b) => {
                    const active =
                      filter.min_price === b.min && filter.max_price === b.max;
                    return (
                      <button
                        key={b.label}
                        type="button"
                        class={`facet-chip${active ? " active" : ""}`}
                        onClick={() =>
                          onUpdateFilter(
                            (f) => ({
                              ...f,
                              min_price: active ? null : b.min,
                              max_price: active ? null : b.max,
                              page: 1,
                            }),
                            { filter: "price", value: b.label },
                          )
                        }
                      >
                        <span>{b.label}</span>
                        <span class="chip-cnt">{fmtInt(b.count)}</span>
                      </button>
                    );
                  })}
                </div>
              )}
            </div>
          )}
        </div>

        {/* Brand */}
        <div class={`facet-group${isCollapsed("brand", true) ? " collapsed" : ""}`}>
          <button
            type="button"
            class="facet-head"
            onClick={() => toggleGroup("brand", true)}
          >
            <span>
              Brand
              {filter.brands.length > 0 && (
                <span class="facet-badge">{filter.brands.length}</span>
              )}
            </span>
            <span class="facet-chev">▾</span>
          </button>
          {!isCollapsed("brand", true) && (
            <div class="facet-body">
              {brandRows.length > 6 && (
                <input
                  type="text"
                  class="facet-search"
                  placeholder="Filter brands..."
                  value={facetSearch.brand || ""}
                  onInput={(e) =>
                    setFacetSearch((prev) => ({
                      ...prev,
                      brand: (e.currentTarget as HTMLInputElement).value,
                    }))
                  }
                />
              )}
              {shownBrands.map((b) => {
                const val = String(b.value);
                const checked = filter.brands.includes(val);
                return (
                  <label
                    key={val}
                    class={`facet-row${b.count === 0 && !checked ? " zero" : ""}`}
                  >
                    <input
                      type="checkbox"
                      checked={checked}
                      onChange={() =>
                        onUpdateFilter(
                          (f) => ({ ...f, brands: toggleIn(f.brands, val), page: 1 }),
                          { filter: "brand", value: val },
                        )
                      }
                    />
                    <span class="facet-val">{val}</span>
                    <span class="facet-cnt">{fmtInt(b.count)}</span>
                  </label>
                );
              })}
              {visibleBrands.length > 6 && !brandSearch && (
                <button
                  type="button"
                  class="facet-more"
                  onClick={() =>
                    setExpandedLists((prev) => ({ ...prev, brand: !prev.brand }))
                  }
                >
                  {showAllBrands ? "Show less" : `Show all ${visibleBrands.length}`}
                </button>
              )}
            </div>
          )}
        </div>

        {/* Category-specific text facets */}
        {schema &&
          schema.text_facets.map((tf) => {
            const gid = `text_${tf.key}`;
            const isCol = isCollapsed(gid, tf.default_open);
            const selected = filter.s[tf.key];
            const counts =
              fc.text?.[tf.key] || tf.values.map((v) => ({ value: v, count: 0 }));
            return (
              <div key={tf.key} class={`facet-group${isCol ? " collapsed" : ""}`}>
                <button
                  type="button"
                  class="facet-head"
                  onClick={() => toggleGroup(gid, tf.default_open)}
                >
                  <span>
                    {tf.label}
                    {selected.length > 0 && (
                      <span class="facet-badge">{selected.length}</span>
                    )}
                  </span>
                  <span class="facet-chev">▾</span>
                </button>
                {!isCol && (
                  <div class="facet-body">
                    {tf.widget === "chips" ? (
                      <div class="chip-grid">
                        {counts.map((item) => {
                          const v = String(item.value);
                          const active = selected.includes(v);
                          return (
                            <button
                              key={v}
                              type="button"
                              class={`facet-chip${active ? " active" : ""}${item.count === 0 && !active ? " zero" : ""}`}
                              onClick={() =>
                                onUpdateFilter(
                                  (f) => ({
                                    ...f,
                                    s: { ...f.s, [tf.key]: toggleIn(f.s[tf.key], v) },
                                    page: 1,
                                  }),
                                  { filter: tf.label, value: v },
                                )
                              }
                            >
                              <span>{v}</span>
                              <span class="chip-cnt">{fmtInt(item.count)}</span>
                            </button>
                          );
                        })}
                      </div>
                    ) : (
                      counts.map((item) => {
                        const v = String(item.value);
                        const checked = selected.includes(v);
                        return (
                          <label
                            key={v}
                            class={`facet-row${item.count === 0 && !checked ? " zero" : ""}`}
                          >
                            <input
                              type={tf.widget === "radio" ? "radio" : "checkbox"}
                              checked={checked}
                              onChange={() =>
                                onUpdateFilter(
                                  (f) => ({
                                    ...f,
                                    s: {
                                      ...f.s,
                                      [tf.key]:
                                        tf.widget === "radio"
                                          ? checked
                                            ? []
                                            : [v]
                                          : toggleIn(f.s[tf.key], v),
                                    },
                                    page: 1,
                                  }),
                                  { filter: tf.label, value: v },
                                )
                              }
                            />
                            <span class="facet-val">{v}</span>
                            <span class="facet-cnt">{fmtInt(item.count)}</span>
                          </label>
                        );
                      })
                    )}
                  </div>
                )}
              </div>
            );
          })}

        {/* Category-specific numeric range facets */}
        {schema &&
          schema.num_facets.map((nf) => {
            const gid = `num_${nf.key}`;
            const isCol = isCollapsed(gid, nf.default_open);
            const cur = filter.n[nf.key];
            return (
              <div key={nf.key} class={`facet-group${isCol ? " collapsed" : ""}`}>
                <button
                  type="button"
                  class="facet-head"
                  onClick={() => toggleGroup(gid, nf.default_open)}
                >
                  <span>
                    {nf.label} ({nf.unit})
                  </span>
                  <span class="facet-chev">▾</span>
                </button>
                {!isCol && (
                  <div class="facet-body">
                    <div class="range-inputs">
                      <input
                        type="number"
                        placeholder={String(nf.min)}
                        value={cur.min ?? ""}
                        onChange={(e) => {
                          const raw = (e.currentTarget as HTMLInputElement).value;
                          const v = raw === "" ? null : parseInt(raw, 10);
                          onUpdateFilter(
                            (f) => ({
                              ...f,
                              n: {
                                ...f.n,
                                [nf.key]: {
                                  ...f.n[nf.key],
                                  min: Number.isNaN(v as number) ? null : v,
                                },
                              },
                              page: 1,
                            }),
                            { filter: nf.label, value: `min:${raw}` },
                          );
                        }}
                      />
                      <span class="muted">–</span>
                      <input
                        type="number"
                        placeholder={String(nf.max)}
                        value={cur.max ?? ""}
                        onChange={(e) => {
                          const raw = (e.currentTarget as HTMLInputElement).value;
                          const v = raw === "" ? null : parseInt(raw, 10);
                          onUpdateFilter(
                            (f) => ({
                              ...f,
                              n: {
                                ...f.n,
                                [nf.key]: {
                                  ...f.n[nf.key],
                                  max: Number.isNaN(v as number) ? null : v,
                                },
                              },
                              page: 1,
                            }),
                            { filter: nf.label, value: `max:${raw}` },
                          );
                        }}
                      />
                    </div>
                  </div>
                )}
              </div>
            );
          })}

        {/* Category-specific boolean feature toggles */}
        {schema && schema.bool_facets.length > 0 && (
          <div class="facet-group">
            <div class="facet-head" style={{ cursor: "default" }}>
              <span>Features</span>
            </div>
            <div class="facet-body">
              {schema.bool_facets.map((bf) => {
                const cnt = fc.bools?.[bf.key]?.true || 0;
                return (
                  <label key={bf.key} class="toggle-row">
                    <span class="toggle-label">
                      {bf.label} <span class="facet-cnt">({fmtInt(cnt)})</span>
                    </span>
                    <input
                      type="checkbox"
                      checked={filter.b[bf.key] === true}
                      onChange={(e) => {
                        const checked = (e.currentTarget as HTMLInputElement).checked;
                        onUpdateFilter(
                          (f) => ({
                            ...f,
                            b: { ...f.b, [bf.key]: checked ? true : null },
                            page: 1,
                          }),
                          { filter: bf.label, value: checked ? "true" : "any" },
                        );
                      }}
                    />
                  </label>
                );
              })}
            </div>
          </div>
        )}

        {/* Color swatches */}
        <div class={`facet-group${isCollapsed("color", false) ? " collapsed" : ""}`}>
          <button
            type="button"
            class="facet-head"
            onClick={() => toggleGroup("color", false)}
          >
            <span>
              Color
              {filter.colors.length > 0 && (
                <span class="facet-badge">{filter.colors.length}</span>
              )}
            </span>
            <span class="facet-chev">▾</span>
          </button>
          {!isCollapsed("color", false) && (
            <div class="facet-body">
              <div class="swatch-grid">
                {colorRows.map((c) => {
                  const name = String(c.value);
                  const active = filter.colors.includes(name);
                  const hex =
                    c.hex || colors.find((x) => x.name === name)?.hex || "#64748b";
                  return (
                    <button
                      key={name}
                      type="button"
                      class={`swatch-btn${active ? " active" : ""}`}
                      title={`${name} (${fmtInt(c.count)})`}
                      onClick={() =>
                        onUpdateFilter(
                          (f) => ({ ...f, colors: toggleIn(f.colors, name), page: 1 }),
                          { filter: "color", value: name },
                        )
                      }
                    >
                      <span class="swatch-dot" style={{ background: hex }} />
                      <span class="swatch-name">{name}</span>
                      <span class="facet-cnt">{fmtInt(c.count)}</span>
                    </button>
                  );
                })}
              </div>
            </div>
          )}
        </div>

        {/* Rating */}
        <div class={`facet-group${isCollapsed("rating", false) ? " collapsed" : ""}`}>
          <button
            type="button"
            class="facet-head"
            onClick={() => toggleGroup("rating", false)}
          >
            <span>Minimum Rating</span>
            <span class="facet-chev">▾</span>
          </button>
          {!isCollapsed("rating", false) && (
            <div class="facet-body">
              {ratingRows.map((r) => {
                const minVal = r.min ?? r.min_tenths ?? 0;
                const active = filter.min_rating === minVal;
                return (
                  <label key={minVal} class="facet-row">
                    <input
                      type="radio"
                      name="min_rating"
                      checked={active}
                      onClick={(e) => {
                        e.preventDefault();
                        onUpdateFilter(
                          (f) => ({
                            ...f,
                            min_rating: active ? null : minVal,
                            page: 1,
                          }),
                          { filter: "rating", value: r.label },
                        );
                      }}
                    />
                    <span class="facet-val">★ {r.label}+</span>
                    <span class="facet-cnt">{fmtInt(r.count)}</span>
                  </label>
                );
              })}
            </div>
          )}
        </div>

        {/* Warranty */}
        <div class={`facet-group${isCollapsed("warranty", false) ? " collapsed" : ""}`}>
          <button
            type="button"
            class="facet-head"
            onClick={() => toggleGroup("warranty", false)}
          >
            <span>
              Warranty
              {filter.warranties.length > 0 && (
                <span class="facet-badge">{filter.warranties.length}</span>
              )}
            </span>
            <span class="facet-chev">▾</span>
          </button>
          {!isCollapsed("warranty", false) && (
            <div class="facet-body">
              <div class="chip-grid">
                {warrantyRows.map((w) => {
                  const months = Number(w.value);
                  const active = filter.warranties.includes(months);
                  return (
                    <button
                      key={months}
                      type="button"
                      class={`facet-chip${active ? " active" : ""}`}
                      onClick={() =>
                        onUpdateFilter(
                          (f) => ({
                            ...f,
                            warranties: toggleIn(f.warranties, months),
                            page: 1,
                          }),
                          { filter: "warranty", value: `${months}m` },
                        )
                      }
                    >
                      <span>{months} mo</span>
                      <span class="chip-cnt">{fmtInt(w.count)}</span>
                    </button>
                  );
                })}
              </div>
            </div>
          )}
        </div>
      </div>

      <div class="drawer-footer">
        <button
          type="button"
          class="btn-primary btn-block"
          id="btn-drawer-apply"
          onClick={onCloseMobile}
        >
          Show {fmtInt(total)} results
        </button>
      </div>
    </aside>
  );
}
