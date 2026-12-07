import { useState } from "preact/hooks";
import { fmtInt, fmtMoney } from "../lib/format";
import type { CategorySchema, ColorOption, FacetCounts, Product, StoreFilter } from "../lib/types";
import { FacetSidebar } from "../components/FacetSidebar";
import { ProductIllustration } from "../components/ProductIllustration";

export interface StoreViewProps {
  filter: StoreFilter;
  categories: CategorySchema[];
  brands: string[];
  colors: ColorOption[];
  warranties: number[];
  products: Product[];
  total: number;
  facetCounts: FacetCounts | null;
  loading: boolean;
  error: string | null;
  onUpdateFilter: (
    updater: (f: StoreFilter) => StoreFilter,
    trackDetail?: Record<string, unknown>,
  ) => void;
  onResetFilters: (keepCategory?: boolean) => void;
  onLoadMore: () => void;
  onOpenProduct: (productId: number) => void;
  onAddToCart: (product: Product) => void;
  onRetry: () => void;
}

export function StoreView({
  filter,
  categories,
  brands,
  colors,
  warranties,
  products,
  total,
  facetCounts,
  loading,
  error,
  onUpdateFilter,
  onResetFilters,
  onLoadMore,
  onOpenProduct,
  onAddToCart,
  onRetry,
}: StoreViewProps) {
  const [mobileDrawerOpen, setMobileDrawerOpen] = useState(false);

  const schema =
    filter.category !== null
      ? categories.find((c) => c.id === filter.category) || null
      : null;

  // Build active filter chips.
  const chips: { label: string; remove: () => void }[] = [];
  if (filter.q.trim()) {
    chips.push({
      label: `Search: "${filter.q.trim()}"`,
      remove: () => onUpdateFilter((f) => ({ ...f, q: "", page: 1 })),
    });
  }
  for (const b of filter.brands) {
    chips.push({
      label: `Brand: ${b}`,
      remove: () =>
        onUpdateFilter((f) => ({ ...f, brands: f.brands.filter((x) => x !== b), page: 1 })),
    });
  }
  for (const c of filter.colors) {
    chips.push({
      label: `Color: ${c}`,
      remove: () =>
        onUpdateFilter((f) => ({ ...f, colors: f.colors.filter((x) => x !== c), page: 1 })),
    });
  }
  for (const w of filter.warranties) {
    chips.push({
      label: `Warranty: ${w} mo`,
      remove: () =>
        onUpdateFilter((f) => ({ ...f, warranties: f.warranties.filter((x) => x !== w), page: 1 })),
    });
  }
  if (filter.in_stock === true) {
    chips.push({
      label: "In stock",
      remove: () => onUpdateFilter((f) => ({ ...f, in_stock: null, page: 1 })),
    });
  }
  if (filter.min_rating !== null) {
    chips.push({
      label: `${(filter.min_rating / 10).toFixed(1)}★ & up`,
      remove: () => onUpdateFilter((f) => ({ ...f, min_rating: null, page: 1 })),
    });
  }
  if (filter.min_price !== null || filter.max_price !== null) {
    chips.push({
      label: `Price: ${filter.min_price != null ? `$${filter.min_price}` : "$0"}–${filter.max_price != null ? `$${filter.max_price}` : "∞"}`,
      remove: () => onUpdateFilter((f) => ({ ...f, min_price: null, max_price: null, page: 1 })),
    });
  }
  if (schema) {
    for (const tf of schema.text_facets) {
      for (const v of filter.s[tf.key]) {
        chips.push({
          label: `${tf.label}: ${v}`,
          remove: () =>
            onUpdateFilter((f) => ({
              ...f,
              s: { ...f.s, [tf.key]: f.s[tf.key].filter((x) => x !== v) },
              page: 1,
            })),
        });
      }
    }
    for (const nf of schema.num_facets) {
      const cur = filter.n[nf.key];
      if (cur.min !== null || cur.max !== null) {
        chips.push({
          label: `${nf.label}: ${cur.min ?? nf.min}–${cur.max ?? nf.max} ${nf.unit}`,
          remove: () =>
            onUpdateFilter((f) => ({
              ...f,
              n: { ...f.n, [nf.key]: { min: null, max: null } },
              page: 1,
            })),
        });
      }
    }
    for (const bf of schema.bool_facets) {
      if (filter.b[bf.key] === true) {
        chips.push({
          label: bf.label,
          remove: () =>
            onUpdateFilter((f) => ({ ...f, b: { ...f.b, [bf.key]: null }, page: 1 })),
        });
      }
    }
  }

  const remaining = Math.max(0, total - products.length);

  return (
    <section id="view-store" class="store-layout">
      {mobileDrawerOpen && (
        <div
          class="drawer-backdrop"
          id="drawer-backdrop"
          onClick={() => setMobileDrawerOpen(false)}
        />
      )}

      <FacetSidebar
        filter={filter}
        schema={schema}
        facetCounts={facetCounts}
        brands={brands}
        colors={colors}
        warranties={warranties}
        mobileOpen={mobileDrawerOpen}
        total={total}
        onCloseMobile={() => setMobileDrawerOpen(false)}
        onUpdateFilter={onUpdateFilter}
        onResetFilters={() => onResetFilters(true)}
      />

      <div class="catalog-main">
        <div class="catalog-head">
          <div class="catalog-head-left">
            <button
              type="button"
              class="btn-outline mobile-filter-btn"
              id="btn-mobile-filters"
              onClick={() => setMobileDrawerOpen(true)}
            >
              Filters
              {chips.length > 0 && <span class="badge-pill">{chips.length}</span>}
            </button>
            <div>
              <h1 id="catalog-title">
                {filter.q.trim()
                  ? `Search: "${filter.q.trim()}"`
                  : schema
                    ? schema.name
                    : "All Products"}
              </h1>
              <p class="catalog-sub" id="catalog-sub">
                {fmtInt(total)} products
                {schema && !filter.q.trim() ? ` · ${schema.tagline}` : ""}
              </p>
            </div>
          </div>

          <div class="catalog-head-right">
            <label class="sort-wrap">
              <span class="muted">Sort</span>
              <select
                id="sort-select"
                value={filter.sort}
                onChange={(e) => {
                  const sort = (e.currentTarget as HTMLSelectElement).value;
                  onUpdateFilter((f) => ({ ...f, sort, page: 1 }), { sort });
                }}
              >
                <option value="featured">Recommended</option>
                <option value="-rating">Top Rated</option>
                <option value="price">Price: Low to High</option>
                <option value="-price">Price: High to Low</option>
              </select>
            </label>
          </div>
        </div>

        {/* Quick filter bar */}
        <div class="quick-filters" id="quick-filters">
          <button
            type="button"
            class={`qf-pill${filter.in_stock === true ? " active" : ""}`}
            onClick={() =>
              onUpdateFilter(
                (f) => ({ ...f, in_stock: f.in_stock === true ? null : true, page: 1 }),
                { filter: "in_stock", value: filter.in_stock === true ? "all" : "true" },
              )
            }
          >
            In Stock
          </button>
          <button
            type="button"
            class={`qf-pill${filter.min_rating === 45 ? " active" : ""}`}
            onClick={() =>
              onUpdateFilter(
                (f) => ({ ...f, min_rating: f.min_rating === 45 ? null : 45, page: 1 }),
                { filter: "rating", value: "4.5+" },
              )
            }
          >
            ★ 4.5+
          </button>
          <button
            type="button"
            class={`qf-pill${filter.max_price === 500 && filter.min_price === null ? " active" : ""}`}
            onClick={() =>
              onUpdateFilter(
                (f) => ({
                  ...f,
                  min_price: null,
                  max_price: f.max_price === 500 && f.min_price === null ? null : 500,
                  page: 1,
                }),
                { filter: "price", value: "<=500" },
              )
            }
          >
            Under $500
          </button>
          {schema &&
            schema.bool_facets.slice(0, 2).map((bf) => (
              <button
                key={bf.key}
                type="button"
                class={`qf-pill${filter.b[bf.key] === true ? " active" : ""}`}
                onClick={() =>
                  onUpdateFilter(
                    (f) => ({
                      ...f,
                      b: { ...f.b, [bf.key]: f.b[bf.key] === true ? null : true },
                      page: 1,
                    }),
                    { filter: bf.label, value: filter.b[bf.key] === true ? "any" : "true" },
                  )
                }
              >
                {bf.label}
              </button>
            ))}
        </div>

        {/* Active filter chips */}
        {chips.length > 0 && (
          <div class="active-chips" id="active-chips">
            {chips.map((ch, idx) => (
              <span key={idx} class="active-chip">
                {ch.label}
                <button type="button" onClick={ch.remove} aria-label={`Remove ${ch.label}`}>
                  ×
                </button>
              </span>
            ))}
            <button
              type="button"
              class="link-btn"
              onClick={() => onResetFilters(true)}
            >
              Clear all
            </button>
          </div>
        )}

        {/* Product grid */}
        <div class="product-grid" id="product-grid">
          {error ? (
            <div class="empty-state">
              <h3>Could not load products</h3>
              <p class="muted">{error}</p>
              <button type="button" class="btn-primary" onClick={onRetry}>
                Retry
              </button>
            </div>
          ) : loading && products.length === 0 ? (
            <div class="empty-state">
              <p class="muted">Loading catalog...</p>
            </div>
          ) : products.length === 0 ? (
            <div class="empty-state">
              <h3>No matching products</h3>
              <p class="muted">Try removing a filter or searching across all categories.</p>
              <button
                type="button"
                class="btn-primary"
                onClick={() => onResetFilters(false)}
              >
                Reset all filters
              </button>
            </div>
          ) : (
            products.map((p) => (
              <article key={p.id} class="p-card">
                <a
                  href={`/p/${p.id}`}
                  class="p-card-link"
                  onClick={(e) => {
                    if (e.metaKey || e.ctrlKey) return;
                    e.preventDefault();
                    onOpenProduct(p.id);
                  }}
                >
                  <div class="p-visual">
                    <ProductIllustration
                      categoryId={p.category_id}
                      categorySlug={p.category_name}
                      colorHex={p.color_hex}
                      size="card"
                    />
                    <span class="p-brand-pill">{p.brand}</span>
                    {!p.in_stock && <span class="p-oos-pill">Sold out</span>}
                  </div>
                  <div class="p-body">
                    <div class="p-cat">{p.category_name.split(" & ")[0]}</div>
                    <h3 class="p-title">{p.name}</h3>
                    {p.specs && p.specs.length > 0 && (
                      <div class="p-specs">
                        {p.specs.slice(0, 3).map((s, idx) => (
                          <span key={idx} class="p-spec-pill">
                            {s.value}
                          </span>
                        ))}
                      </div>
                    )}
                    <div class="p-meta">
                      <span class="p-rating">★ {(p.rating_tenths / 10).toFixed(1)}</span>
                      <span class="p-stock">
                        {p.in_stock ? `${fmtInt(p.stock)} in stock` : "Out of stock"}
                      </span>
                    </div>
                  </div>
                </a>
                <div class="p-foot">
                  <strong class="p-price">{fmtMoney(p.price_cents)}</strong>
                  <button
                    type="button"
                    class="btn-add"
                    disabled={!p.in_stock}
                    onClick={() => onAddToCart(p)}
                  >
                    {p.in_stock ? "Add to Cart" : "Sold Out"}
                  </button>
                </div>
              </article>
            ))
          )}
        </div>

        {/* Load more */}
        {remaining > 0 && !error && (
          <div class="load-more-wrap" id="load-more-wrap">
            <div class="load-more-meta">
              Showing <strong>{fmtInt(products.length)}</strong> of{" "}
              <strong>{fmtInt(total)}</strong> products
            </div>
            <button
              type="button"
              class="btn-outline"
              disabled={loading}
              onClick={onLoadMore}
            >
              {loading ? "Loading..." : `Load ${fmtInt(Math.min(24, remaining))} more`}
            </button>
          </div>
        )}
      </div>
    </section>
  );
}
