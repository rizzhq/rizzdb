import "../styles/shop.css";
import { render } from "preact";
import { useEffect, useRef, useState } from "preact/hooks";
import { AppHeader } from "../components/AppHeader";
import { CartDrawer } from "../components/CartDrawer";
import { OrderDetailModal } from "../components/OrderDetailModal";
import { SearchBox, type SuggestChoice } from "../components/SearchBox";
import { TelemetryDock } from "../components/TelemetryDock";
import { apiJson, getOrCreateSessionId, trackProductEvent } from "../lib/api";
import { fmtInt } from "../lib/format";
import type {
  AdminTab,
  AppSection,
  CartItem,
  CategorySchema,
  ColorOption,
  CustomerSession,
  FacetCounts,
  Product,
  StoreFilter,
} from "../lib/types";
import {
  ADMIN_TABS,
  type AdminQueryState,
  buildAdminUrl,
  buildStoreApiParams,
  buildStoreUrl,
  makeEmptyAdminQuery,
  makeEmptyFilter,
  parseRoute,
} from "../lib/url";
import { AdminView } from "../views/AdminView";
import { OrdersView } from "../views/OrdersView";
import { ProductDetailView } from "../views/ProductDetailView";
import { StoreView } from "../views/StoreView";

const CUSTOMER_KEY = "rizzshop.customer_id";

type ActiveView = "store" | "product" | "orders" | "admin";

function ShopAppRoot() {
  const sessionId = useRef(getOrCreateSessionId()).current;

  const [ready, setReady] = useState(false);
  const [categories, setCategories] = useState<CategorySchema[]>([]);
  const [brands, setBrands] = useState<string[]>([]);
  const [colors, setColors] = useState<ColorOption[]>([]);
  const [warranties, setWarranties] = useState<number[]>([]);
  const [totalCatalog, setTotalCatalog] = useState(0);

  const [customer, setCustomer] = useState<CustomerSession>({
    id: 1,
    name: "Demo Customer",
    email: "demo@rizzshop.dev",
    city: "Prague",
  });

  const [view, setView] = useState<ActiveView>("store");
  const [productId, setProductId] = useState<number>(1);
  const [adminTab, setAdminTab] = useState<AdminTab>("dashboard");
  const [adminQuery, setAdminQuery] = useState<AdminQueryState>(() => makeEmptyAdminQuery());
  const [adminRefreshNonce, setAdminRefreshNonce] = useState(0);
  const [ordersRefreshNonce, setOrdersRefreshNonce] = useState(0);

  const [filter, setFilter] = useState<StoreFilter>(() => makeEmptyFilter());
  const [searchInput, setSearchInput] = useState("");
  const [products, setProducts] = useState<Product[]>([]);
  const [total, setTotal] = useState(0);
  const [hasMoreProducts, setHasMoreProducts] = useState(false);
  const [nextProductsCursor, setNextProductsCursor] = useState<string | null>(null);
  const [facetCounts, setFacetCounts] = useState<FacetCounts | null>(null);
  const [loadingProducts, setLoadingProducts] = useState(false);
  const [loadingMoreProducts, setLoadingMoreProducts] = useState(false);
  const [productsError, setProductsError] = useState<string | null>(null);

  const [cart, setCart] = useState<CartItem[]>([]);
  const [cartOpen, setCartOpen] = useState(false);
  const [detailOrderId, setDetailOrderId] = useState<number | null>(null);
  const [inspectCustomerId, setInspectCustomerId] = useState<number | null>(null);
  const [editProductId, setEditProductId] = useState<number | null>(null);
  const [toasts, setToasts] = useState<
    Array<{
      id: number;
      message: string;
      action?: { label: string; onClick: () => void };
    }>
  >([]);

  const fetchSeqRef = useRef(0);
  const toastSeqRef = useRef(0);
  const toastTimersRef = useRef<Map<number, number>>(new Map());

  const dismissToast = (id: number) => {
    const timer = toastTimersRef.current.get(id);
    if (timer !== undefined) {
      window.clearTimeout(timer);
      toastTimersRef.current.delete(id);
    }
    setToasts((prev) => prev.filter((t) => t.id !== id));
  };

  const showToast = (msg: string, action?: { label: string; onClick: () => void }) => {
    const id = ++toastSeqRef.current;
    setToasts((prev) => {
      const next = [...prev, { id, message: msg, action }];
      if (next.length > 4) {
        const dropped = next.splice(0, next.length - 4);
        for (const d of dropped) {
          const t = toastTimersRef.current.get(d.id);
          if (t !== undefined) {
            window.clearTimeout(t);
            toastTimersRef.current.delete(d.id);
          }
        }
      }
      return next;
    });
    const timer = window.setTimeout(() => dismissToast(id), action ? 4800 : 3500);
    toastTimersRef.current.set(id, timer);
  };

  const fetchProducts = async (
    f: StoreFilter,
    opts: { append?: boolean; after?: string | null; syncUrl?: boolean; cats?: CategorySchema[] } = {},
  ) => {
    const seq = ++fetchSeqRef.current;
    const catList = opts.cats || categories;
    if (opts.syncUrl !== false) {
      window.history.replaceState(null, "", buildStoreUrl(f, catList));
    }
    if (opts.append) {
      setLoadingMoreProducts(true);
    } else {
      setLoadingProducts(true);
      setProductsError(null);
    }
    try {
      const qs = buildStoreApiParams(f, opts.append ? opts.after : null);
      const data = await apiJson<{
        items: Product[];
        total: number;
        has_more: boolean;
        next_cursor: string | null;
        facets: FacetCounts;
      }>(`/api/products?${qs.toString()}`);
      if (seq !== fetchSeqRef.current) return;
      const incoming = data.items || [];
      setProducts((prev) => {
        if (!opts.append) return incoming;
        const seen = new Set(prev.map((p) => p.id));
        const merged = prev.slice();
        for (const item of incoming) {
          if (!seen.has(item.id)) {
            seen.add(item.id);
            merged.push(item);
          }
        }
        return merged;
      });
      setTotal(data.total || 0);
      setHasMoreProducts(Boolean(data.has_more));
      setNextProductsCursor(data.next_cursor || null);
      if (!opts.append || data.facets) setFacetCounts(data.facets || null);
    } catch (err) {
      if (seq !== fetchSeqRef.current) return;
      if (opts.append) {
        showToast(err instanceof Error ? err.message : "Could not load more products");
      } else {
        setProductsError(err instanceof Error ? err.message : "Could not load catalog");
      }
    } finally {
      if (seq === fetchSeqRef.current) {
        setLoadingProducts(false);
        setLoadingMoreProducts(false);
      }
    }
  };

  // Boot: load categories + automatic demo customer session from RizzDB.
  useEffect(() => {
    let savedCid: string | null = null;
    try {
      savedCid = window.localStorage.getItem(CUSTOMER_KEY);
    } catch {
      /* ignore */
    }
    const custUrl = savedCid
      ? `/api/session/customer?user_id=${encodeURIComponent(savedCid)}`
      : "/api/session/customer";

    Promise.all([
      apiJson<{
        categories: CategorySchema[];
        brands: string[];
        colors: ColorOption[];
        warranties: number[];
        total_products: number;
      }>("/api/categories"),
      apiJson<{ customer: CustomerSession }>(custUrl).catch(() => null),
    ])
      .then(([catRes, custRes]) => {
        const cats = catRes.categories || [];
        setCategories(cats);
        setBrands(catRes.brands || []);
        setColors(catRes.colors || []);
        setWarranties(catRes.warranties || []);
        setTotalCatalog(catRes.total_products || 0);

        let resolvedCust = customer;
        if (custRes?.customer?.id) {
          resolvedCust = custRes.customer;
          setCustomer(resolvedCust);
          try {
            window.localStorage.setItem(CUSTOMER_KEY, String(resolvedCust.id));
          } catch {
            /* ignore */
          }
        }

        const route = parseRoute(cats);
        if (route.view === "store") {
          setView("store");
          setFilter(route.filter);
          setSearchInput(route.filter.q);
          void fetchProducts(route.filter, { syncUrl: false, cats });
          trackProductEvent(sessionId, resolvedCust.id, "page_view", {
            categoryId: route.filter.category || 0,
            detail: { page: "store" },
          });
        } else if (route.view === "product") {
          setView("product");
          setProductId(route.productId);
          trackProductEvent(sessionId, resolvedCust.id, "product_view", {
            productId: route.productId,
            detail: { page: "product" },
          });
        } else if (route.view === "orders") {
          setView("orders");
        } else {
          setView("admin");
          setAdminTab(route.adminTab);
          setAdminQuery(route.adminQuery);
        }

        setReady(true);
        document.body.classList.remove("booting");
      })
      .catch((err) => {
        setProductsError(err instanceof Error ? err.message : "Failed to initialize demo store");
        setReady(true);
        document.body.classList.remove("booting");
      });
  }, []);

  // Browser back/forward navigation.
  useEffect(() => {
    const onPop = () => {
      if (!categories.length) return;
      const route = parseRoute(categories);
      if (route.view === "store") {
        setView("store");
        setFilter(route.filter);
        setSearchInput(route.filter.q);
        void fetchProducts(route.filter, { syncUrl: false });
      } else if (route.view === "product") {
        setView("product");
        setProductId(route.productId);
      } else if (route.view === "orders") {
        setView("orders");
      } else {
        setView("admin");
        setAdminTab(route.adminTab);
        setAdminQuery(route.adminQuery);
      }
    };
    window.addEventListener("popstate", onPop);
    return () => window.removeEventListener("popstate", onPop);
  }, [categories]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setCartOpen(false);
        setDetailOrderId(null);
      }
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, []);

  const navigateStore = (nextFilter: StoreFilter, push = true) => {
    setView("store");
    setFilter(nextFilter);
    setSearchInput(nextFilter.q);
    const url = buildStoreUrl(nextFilter, categories);
    if (push) window.history.pushState(null, "", url);
    void fetchProducts(nextFilter, { syncUrl: false });
  };

  const selectCategory = (catId: number | null) => {
    // Switching categories starts a clean category view without carrying stale filters.
    const next = makeEmptyFilter(catId);
    const sc = catId !== null ? categories.find((c) => c.id === catId) : null;
    navigateStore(next, true);
    trackProductEvent(sessionId, customer.id, "category_select", {
      pagePath: buildStoreUrl(next, categories),
      categoryId: catId || 0,
      detail: { category: sc ? sc.name : "All" },
    });
  };

  const handleUpdateFilter = (
    updater: (f: StoreFilter) => StoreFilter,
    trackDetail?: Record<string, unknown>,
  ) => {
    const next = updater(filter);
    setFilter(next);
    setSearchInput(next.q);
    void fetchProducts(next, { syncUrl: true });
    if (trackDetail) {
      const evType = "sort" in trackDetail ? "sort_change" : "filter_apply";
      trackProductEvent(sessionId, customer.id, evType, {
        categoryId: next.category || 0,
        detail: trackDetail,
      });
    }
  };

  const handleResetFilters = (keepCategory = true) => {
    const next = makeEmptyFilter(keepCategory ? filter.category : null);
    navigateStore(next, false);
  };

  const handleLoadMore = () => {
    if (!hasMoreProducts || !nextProductsCursor || loadingProducts || loadingMoreProducts) return;
    void fetchProducts(filter, { append: true, after: nextProductsCursor, syncUrl: false });
  };

  const handleOpenProduct = (id: number) => {
    setView("product");
    setProductId(id);
    window.history.pushState(null, "", `/p/${id}`);
    window.scrollTo({ top: 0, behavior: "smooth" });
    trackProductEvent(sessionId, customer.id, "product_view", {
      pagePath: `/p/${id}`,
      productId: id,
    });
  };

  const handleOpenOrders = (e?: MouseEvent) => {
    e?.preventDefault();
    setView("orders");
    window.history.pushState(null, "", "/orders");
    setOrdersRefreshNonce((n) => n + 1);
  };

  const handleOpenAdmin = (tab: AdminTab = adminTab, nextQuery?: Partial<AdminQueryState>) => {
    const merged: AdminQueryState = { ...makeEmptyAdminQuery(), ...(nextQuery || {}) };
    setView("admin");
    setAdminTab(tab);
    setAdminQuery(merged);
    window.history.pushState(null, "", buildAdminUrl(tab, merged));
  };

  const handleUpdateAdminQuery = (
    updater: (cur: AdminQueryState) => AdminQueryState,
    push = false,
  ) => {
    setAdminQuery((prev) => {
      const next = updater(prev);
      const url = buildAdminUrl(adminTab, next);
      if (push) window.history.pushState(null, "", url);
      else window.history.replaceState(null, "", url);
      return next;
    });
  };

  const handleNavigateSection = (target: AppSection, e: MouseEvent) => {
    if (target === "monitoring") {
      // Full navigation to /monitoring served by the monitoring bundle.
      return;
    }
    e.preventDefault();
    if (target === "store") {
      navigateStore(filter, true);
    } else if (target === "admin") {
      handleOpenAdmin(adminTab);
    }
  };

  const handleSuggestion = (choice: SuggestChoice) => {
    if (choice.type === "query") {
      const next = { ...makeEmptyFilter(null), q: choice.query };
      navigateStore(next, true);
      if (choice.query) {
        trackProductEvent(sessionId, customer.id, "search", { detail: { query: choice.query } });
      }
    } else if (choice.type === "category") {
      selectCategory(choice.id);
    } else if (choice.type === "brand") {
      const next = { ...makeEmptyFilter(null), brands: [choice.brand] };
      navigateStore(next, true);
    } else if (choice.type === "spec") {
      const next = makeEmptyFilter(choice.category_id);
      next.s[choice.facet_key] = [choice.value];
      navigateStore(next, true);
    } else if (choice.type === "product") {
      handleOpenProduct(choice.product.id);
    }
  };

  const handleSubmitSearch = (query: string) => {
    const next = { ...makeEmptyFilter(null), q: query };
    navigateStore(next, true);
    if (query) {
      trackProductEvent(sessionId, customer.id, "search", { detail: { query } });
    }
  };

  const handleAddToCart = (p: Product) => {
    setCart((prev) => {
      const existing = prev.find((i) => i.id === p.id);
      if (existing) {
        return prev.map((i) =>
          i.id === p.id ? { ...i, qty: Math.min(p.stock || 99, i.qty + 1) } : i,
        );
      }
      return [
        ...prev,
        {
          id: p.id,
          sku: p.sku,
          name: p.name,
          brand: p.brand,
          price_cents: p.price_cents,
          qty: 1,
          stock: p.stock,
        },
      ];
    });
    showToast(`Added "${p.name}" to cart.`, {
      label: "View cart",
      onClick: () => setCartOpen(true),
    });
    trackProductEvent(sessionId, customer.id, "add_to_cart", {
      categoryId: p.category_id,
      productId: p.id,
      detail: { price_cents: p.price_cents },
    });
    fetch("/api/cart/event", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ user_id: customer.id }),
    }).catch(() => {});
  };

  const cartCount = cart.reduce((sum, it) => sum + it.qty, 0);
  const currentSection: AppSection = view === "admin" ? "admin" : "store";

  // Category navigation strip always shows catalog totals because filters do not carry across categories.
  const storeSubbar = (
    <div class="cat-strip-wrap" id="cat-strip-wrap">
      <div class="cat-strip" id="cat-strip" role="navigation" aria-label="Categories">
        <a
          href="/"
          class={`cat-pill${filter.category === null ? " active" : ""}`}
          onClick={(e) => {
            if (e.metaKey || e.ctrlKey) return;
            e.preventDefault();
            selectCategory(null);
          }}
        >
          <span>All</span>
          <span class="cat-pill-cnt">{fmtInt(totalCatalog)}</span>
        </a>
        {categories.map((c) => (
          <a
            key={c.id}
            href={`/c/${c.slug}`}
            class={`cat-pill${filter.category === c.id ? " active" : ""}`}
            onClick={(e) => {
              if (e.metaKey || e.ctrlKey) return;
              e.preventDefault();
              selectCategory(c.id);
            }}
          >
            <span>{c.name.split(" & ")[0]}</span>
            <span class="cat-pill-cnt">{fmtInt(c.product_count)}</span>
          </a>
        ))}
      </div>
    </div>
  );

  const adminSubbar = (
    <div class="subbar-wrap" id="admin-subbar-wrap">
      <div class="subbar-inner">
        <div class="admin-subtabs" id="admin-tabs" role="tablist">
          {ADMIN_TABS.map((t) => (
            <button
              key={t.id}
              type="button"
              class={`admin-subtab${adminTab === t.id ? " active" : ""}`}
              onClick={() => handleOpenAdmin(t.id)}
            >
              {t.label}
            </button>
          ))}
        </div>
      </div>
    </div>
  );

  return (
    <>
      <div class={`top-progress${loadingProducts ? " active" : ""}`} id="top-progress" />

      <AppHeader
        section={currentSection}
        contextBadge={view === "admin" ? "Administration" : undefined}
        onBrandClick={(e) => {
          e.preventDefault();
          navigateStore(makeEmptyFilter(null), true);
        }}
        onNavigateSection={handleNavigateSection}
        centerSlot={
          view !== "admin" ? (
            <SearchBox
              value={searchInput}
              onChange={setSearchInput}
              onSubmitSearch={handleSubmitSearch}
              onSelectSuggestion={handleSuggestion}
            />
          ) : undefined
        }
        rightSlot={
          view !== "admin" ? (
            <div class="store-utils" id="store-utils">
              <a
                href="/orders"
                class={`util-link${view === "orders" ? " active" : ""}`}
                onClick={handleOpenOrders}
              >
                My Orders
              </a>
              <button
                type="button"
                class="cart-btn"
                id="btn-cart"
                aria-label="Open cart"
                onClick={() => setCartOpen(true)}
              >
                <svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2">
                  <path d="M6 6h15l-1.5 9h-12z" />
                  <circle cx="9" cy="20" r="1.5" />
                  <circle cx="18" cy="20" r="1.5" />
                  <path d="M6 6 5 3H2" />
                </svg>
                <span>Cart</span>
                {cartCount > 0 && (
                  <span class="cart-badge" id="cart-count">{cartCount}</span>
                )}
              </button>
            </div>
          ) : undefined
        }
        subbar={view === "admin" ? adminSubbar : view === "store" ? storeSubbar : undefined}
      />

      <main class="main-shell">
        {ready && view === "store" && (
          <StoreView
            filter={filter}
            categories={categories}
            brands={brands}
            colors={colors}
            warranties={warranties}
            products={products}
            total={total}
            hasMore={hasMoreProducts}
            facetCounts={facetCounts}
            loading={loadingProducts}
            loadingMore={loadingMoreProducts}
            error={productsError}
            onUpdateFilter={handleUpdateFilter}
            onResetFilters={handleResetFilters}
            onLoadMore={handleLoadMore}
            onOpenProduct={handleOpenProduct}
            onAddToCart={handleAddToCart}
            onRetry={() => void fetchProducts(filter, { syncUrl: false })}
          />
        )}

        {ready && view === "product" && (
          <ProductDetailView
            productId={productId}
            customer={customer}
            onBackToStore={(cid) => selectCategory(cid ?? null)}
            onOpenProduct={handleOpenProduct}
            onAddToCart={handleAddToCart}
            onToast={showToast}
          />
        )}

        {ready && view === "orders" && (
          <OrdersView
            customer={customer}
            refreshNonce={ordersRefreshNonce}
            onOpenOrderDetail={(id) => setDetailOrderId(id)}
            onToast={showToast}
          />
        )}

        {ready && view === "admin" && (
          <AdminView
            tab={adminTab}
            query={adminQuery}
            categories={categories}
            refreshNonce={adminRefreshNonce}
            inspectCustomerId={inspectCustomerId}
            editProductId={editProductId}
            onInspectCustomer={(id) => {
              if (id !== null) {
                setDetailOrderId(null);
                setEditProductId(null);
              }
              setInspectCustomerId(id);
            }}
            onEditProduct={(id) => {
              if (id !== null) {
                setDetailOrderId(null);
                setInspectCustomerId(null);
              }
              setEditProductId(id);
            }}
            onSwitchTab={handleOpenAdmin}
            onUpdateQuery={handleUpdateAdminQuery}
            onOpenOrderDetail={(id) => {
              setInspectCustomerId(null);
              setEditProductId(null);
              setDetailOrderId(id);
            }}
            onToast={showToast}
          />
        )}
      </main>

      <CartDrawer
        open={cartOpen}
        items={cart}
        customer={customer}
        onClose={() => setCartOpen(false)}
        onOpenProduct={(pid) => handleOpenProduct(pid)}
        onUpdateQty={(id, delta) =>
          setCart((prev) =>
            prev
              .map((it) => (it.id === id ? { ...it, qty: it.qty + delta } : it))
              .filter((it) => it.qty > 0),
          )
        }
        onRemoveItem={(id) => setCart((prev) => prev.filter((it) => it.id !== id))}
        onCheckoutSuccess={(orderId) => {
          setCart([]);
          setCartOpen(false);
          setOrdersRefreshNonce((n) => n + 1);
          showToast(`Order #${orderId} placed successfully.`, {
            label: "View order",
            onClick: () => setDetailOrderId(orderId),
          });
          if (view === "store") void fetchProducts(filter, { syncUrl: false });
        }}
      />

      <OrderDetailModal
        orderId={detailOrderId}
        allowAdminActions={view === "admin"}
        customerId={customer.id}
        onOpenCustomer={
          view === "admin"
            ? (uid) => {
                setDetailOrderId(null);
                setEditProductId(null);
                setInspectCustomerId(uid);
              }
            : undefined
        }
        onOpenProduct={(pid) => {
          setDetailOrderId(null);
          if (view === "admin") {
            setInspectCustomerId(null);
            setEditProductId(pid);
          } else {
            handleOpenProduct(pid);
          }
        }}
        onOrderUpdated={() => {
          setAdminRefreshNonce((n) => n + 1);
          setOrdersRefreshNonce((n) => n + 1);
        }}
        onToast={showToast}
        onClose={() => setDetailOrderId(null)}
      />

      <TelemetryDock />

      {toasts.length > 0 && (
        <div class="toast-viewport" id="toast-viewport" aria-live="polite" aria-atomic="false">
          {toasts.map((t) => {
            const isError = /failed|error|could not|invalid|enter a valid/i.test(t.message);
            return (
              <div
                key={t.id}
                class={`toast${isError ? " toast-error" : ""}`}
                role="status"
              >
                <span class={`toast-icon${isError ? " is-error" : ""}`} aria-hidden="true">
                  {isError ? (
                    <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
                      <circle cx="12" cy="12" r="10" />
                      <line x1="12" y1="8" x2="12" y2="12" />
                      <line x1="12" y1="16" x2="12.01" y2="16" />
                    </svg>
                  ) : (
                    <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round">
                      <circle cx="12" cy="12" r="10" />
                      <polyline points="9 12 11.2 14.2 15.5 9.8" />
                    </svg>
                  )}
                </span>
                <span class="toast-msg">{t.message}</span>
                {t.action && (
                  <button
                    type="button"
                    class="toast-action"
                    onClick={() => {
                      const act = t.action;
                      dismissToast(t.id);
                      act?.onClick();
                    }}
                  >
                    {t.action.label}
                  </button>
                )}
                <button
                  type="button"
                  class="toast-close"
                  aria-label="Dismiss notification"
                  onClick={() => dismissToast(t.id)}
                >
                  ×
                </button>
              </div>
            );
          })}
        </div>
      )}
    </>
  );
}

const mount = document.getElementById("app");
if (mount) {
  render(<ShopAppRoot />, mount);
}
