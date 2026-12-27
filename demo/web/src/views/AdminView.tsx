import { useEffect, useRef, useState } from "preact/hooks";
import { Pagination } from "../components/Pagination";
import { ProductIllustration } from "../components/ProductIllustration";
import { SlideDrawer } from "../components/SlideDrawer";
import { StatusBadge } from "../components/StatusBadge";
import { apiJson } from "../lib/api";
import { fmtDateTimeShort, fmtInt, fmtMoney, fmtShortTime, fmtStatus } from "../lib/format";
import type { AdminTab, CategorySchema } from "../lib/types";
import type { AdminQueryState } from "../lib/url";

export interface AdminViewProps {
  tab: AdminTab;
  query: AdminQueryState;
  categories: CategorySchema[];
  refreshNonce: number;
  inspectCustomerId: number | null;
  editProductId: number | null;
  onInspectCustomer: (userId: number | null) => void;
  onEditProduct: (productId: number | null) => void;
  onSwitchTab: (tab: AdminTab, nextQuery?: Partial<AdminQueryState>) => void;
  onUpdateQuery: (updater: (cur: AdminQueryState) => AdminQueryState, push?: boolean) => void;
  onOpenOrderDetail: (orderId: number) => void;
  onToast: (msg: string) => void;
}

type DashboardWindow = "24h" | "7d" | "30d";

interface DashboardResp {
  window: DashboardWindow;
  window_start_ms?: number;
  window_end_ms?: number;
  online_cutoff_ms?: number;
  online_end_ms?: number;
  bucket_ms?: number;
  kpis: {
    revenue_cents: number;
    prev_revenue_cents: number;
    revenue_delta_pct: number | null;
    orders: number;
    prev_orders: number;
    orders_delta_pct: number | null;
    cancelled_orders: number;
    aov_cents: number;
    prev_aov_cents: number;
    aov_delta_pct: number | null;
    online_sessions: number;
    online_users: number;
    events_5m: number;
    conversion_pct: number;
    tracked_customers?: number;
    tracked_sessions: number;
    pending_fulfillment: number;
    low_stock_count: number;
  };
  series: {
    ts_ms: number;
    revenue_cents: number;
    prev_revenue_cents: number;
    orders: number;
  }[];
  top_categories: {
    category_id: number;
    name: string;
    units: number;
    revenue_cents: number;
    lines: number;
    share_pct: number;
  }[];
  top_products: {
    id: number;
    sku: string;
    name: string;
    category_id: number;
    category_name: string;
    brand: string;
    price_cents: number;
    stock: number;
    units_sold: number;
    revenue_cents: number;
  }[];
  funnel: {
    key: string;
    stage: string;
    customers?: number;
    sessions: number;
    events: number;
    pct: number;
  }[];
  active_pages: { path: string; sessions: number }[];
}

interface AdminProductRow {
  id: number;
  sku: string;
  name: string;
  category_id: number;
  category_name: string;
  brand: string;
  color: string;
  color_hex: string;
  warranty_months: number;
  price_cents: number;
  stock: number;
  in_stock: boolean;
  rating_tenths: number;
}

interface CursorPageMeta {
  limit: number;
  total: number;
  has_more: boolean;
  has_prev: boolean;
  next_cursor: string | null;
  prev_cursor: string | null;
}

interface AdminProductsResp extends CursorPageMeta {
  products: AdminProductRow[];
}

interface AdminProductDetailResp {
  product: AdminProductRow & {
    tags?: string;
    specs?: Record<string, string | number | boolean>;
  };
  sales: {
    units_7d: number;
    revenue_7d_cents: number;
    units_30d: number;
    revenue_30d_cents: number;
    units_all: number;
    revenue_all_cents: number;
  };
  movements: {
    id: number;
    warehouse_code: string;
    delta_qty: number;
    reason: string;
    ref_order_id: number;
    created_at_ms: number;
  }[];
  reviews: {
    id: number;
    user_id: number;
    user_name: string;
    rating: number;
    title: string;
    body: string;
    verified_purchase: boolean;
    status: string;
    created_at_ms: number;
  }[];
  warehouses: { id: number; code: string; name: string; city: string }[];
  colors: { name: string; hex: string }[];
  brands?: string[];
  warranties?: number[];
}

interface AdminOrdersResp extends CursorPageMeta {
  total_revenue_cents?: number;
  orders: {
    id: number;
    user_id: number;
    user_name: string;
    user_city: string;
    status: string;
    total_cents: number;
    created_at_ms: number;
    shipment: {
      id: number;
      carrier: string;
      tracking_no: string;
      status: string;
      warehouse_code?: string;
    } | null;
    allowed_transitions: string[];
  }[];
}

interface AdminUsersResp extends CursorPageMeta {
  customers: {
    id: number;
    name: string;
    email: string;
    city: string;
    country: string;
    role: string;
    status: string;
    loyalty_tier: string;
    order_count: number;
    lifetime_spend_cents?: number;
    total_spend_cents?: number;
  }[];
}

interface AdminCustomerDetailResp {
  customer: {
    id: number;
    name: string;
    email: string;
    city: string;
    country: string;
    address: string;
    role: string;
    status: string;
    loyalty_tier: string;
  };
  stats: {
    active_orders: number;
    cancelled_orders: number;
    total_orders: number;
    total_spend_cents: number;
    aov_cents: number;
    last_order_ms: number;
    events_count: number;
  };
  orders: {
    id: number;
    status: string;
    total_cents: number;
    created_at_ms: number;
    items: {
      product_id: number;
      sku: string;
      name: string;
      qty: number;
      unit_price_cents: number;
      line_total_cents: number;
    }[];
  }[];
  events: {
    id: number;
    session_id: string;
    event_type: string;
    page_path: string;
    category_id: number;
    product_id: number;
    order_id: number;
    detail: Record<string, unknown>;
    created_at_ms: number;
  }[];
}

const FUNNEL_STAGE_LABELS: Record<string, string> = {
  page_view: "Page View",
  explore: "Explore (Search / Filter)",
  product_view: "Product View",
  add_to_cart: "Add to Cart",
  purchase: "Purchase",
};

function fmtDateShort(ms: number | null | undefined): string {
  if (!ms) return "—";
  try {
    return new Date(ms).toLocaleDateString("en-US", {
      month: "short",
      day: "numeric",
    });
  } catch {
    return "—";
  }
}

function fmtDateTime(ms: number | null | undefined): string {
  if (!ms) return "—";
  try {
    const d = new Date(ms);
    return `${d.toLocaleDateString("en-US", { month: "short", day: "numeric" })} ${fmtShortTime(ms)}`;
  } catch {
    return "—";
  }
}

function isLocalMidnight(ms: number): boolean {
  const d = new Date(ms);
  return (
    d.getHours() === 0 &&
    d.getMinutes() === 0 &&
    d.getSeconds() === 0 &&
    d.getMilliseconds() === 0
  );
}

function fmtClockHHMM(ms: number): string {
  return new Date(ms).toLocaleTimeString([], {
    hour12: false,
    hour: "2-digit",
    minute: "2-digit",
  });
}

function fmtPeriodRange(fromMs: number | null, toMs: number | null): string {
  if (fromMs !== null && toMs !== null) {
    if (toMs > fromMs && isLocalMidnight(fromMs) && isLocalMidnight(toMs)) {
      const start = new Date(fromMs);
      const endInc = new Date(toMs - 1);
      if (
        start.getFullYear() === endInc.getFullYear() &&
        start.getMonth() === endInc.getMonth() &&
        start.getDate() === endInc.getDate()
      ) {
        return fmtDateShort(fromMs);
      }
      return `${fmtDateShort(fromMs)} – ${fmtDateShort(toMs - 1)}`;
    }
    const start = new Date(fromMs);
    const end = new Date(toMs);
    if (
      start.getFullYear() === end.getFullYear() &&
      start.getMonth() === end.getMonth() &&
      start.getDate() === end.getDate()
    ) {
      return `${fmtDateShort(fromMs)}, ${fmtClockHHMM(fromMs)} – ${fmtClockHHMM(toMs)}`;
    }
    return `${fmtDateTimeShort(fromMs)} – ${fmtDateTimeShort(toMs)}`;
  }
  if (fromMs !== null) {
    return `Since ${isLocalMidnight(fromMs) ? fmtDateShort(fromMs) : fmtDateTimeShort(fromMs)}`;
  }
  if (toMs !== null) {
    return `Until ${isLocalMidnight(toMs) ? fmtDateShort(toMs - 1) : fmtDateTimeShort(toMs)}`;
  }
  return "";
}

function DeltaBadge({ pct, label }: { pct: number | null | undefined; label: string }) {
  if (pct == null || Number.isNaN(pct)) {
    return <span class="muted">vs {label}</span>;
  }
  const pos = pct >= 0;
  return (
    <span class={`delta-pill ${pos ? "delta-up" : "delta-down"}`}>
      {pos ? "↑" : "↓"} {Math.abs(pct).toFixed(1)}% vs {label}
    </span>
  );
}

function RevenueChart({
  series,
  windowKey,
  onSelectBucket,
}: {
  series: DashboardResp["series"];
  windowKey: DashboardWindow;
  onSelectBucket?: (tsMs: number) => void;
}) {
  if (!series.length) {
    return <div class="muted" style={{ padding: "36px 0", textAlign: "center" }}>No orders in this window yet.</div>;
  }
  const W = 720;
  const H = 190;
  const padL = 56;
  const padR = 14;
  const padT = 14;
  const padB = 26;
  const plotW = W - padL - padR;
  const plotH = H - padT - padB;

  const maxRev = Math.max(
    10_000,
    ...series.map((s) => Math.max(s.revenue_cents, s.prev_revenue_cents)),
  );
  const step = plotW / series.length;
  const barW = Math.max(5, Math.min(28, step * 0.56));
  const yOf = (cents: number) => padT + plotH - (cents / maxRev) * plotH;
  const xCenter = (i: number) => padL + step * i + step / 2;

  const prevPts = series
    .map((s, i) => `${xCenter(i).toFixed(1)},${yOf(s.prev_revenue_cents).toFixed(1)}`)
    .join(" ");

  const firstTs = series[0].ts_ms;
  const midTs = series[Math.floor(series.length / 2)].ts_ms;
  const lastTs = series[series.length - 1].ts_ms;
  const fmtAxisTs = (ms: number) =>
    windowKey === "24h"
      ? new Date(ms).toLocaleTimeString([], { hour12: false, hour: "2-digit", minute: "2-digit" })
      : fmtDateShort(ms);

  const fmtAxisMoney = (cents: number) => {
    const d = cents / 100;
    if (d >= 1_000_000) return `$${(d / 1_000_000).toFixed(1)}M`;
    if (d >= 1_000) return `$${(d / 1_000).toFixed(0)}k`;
    return `$${Math.round(d)}`;
  };

  return (
    <svg viewBox={`0 0 ${W} ${H}`} class="admin-svg-chart" role="img" aria-label="Revenue over time">
      {[0, 0.5, 1].map((frac) => {
        const y = padT + plotH * (1 - frac);
        return (
          <g key={frac}>
            <line x1={padL} y1={y} x2={W - padR} y2={y} stroke="#eef1f5" stroke-width="1" />
            <text x={padL - 8} y={y + 4} text-anchor="end" fill="#64748b" font-size="10.5">
              {fmtAxisMoney(maxRev * frac)}
            </text>
          </g>
        );
      })}

      {series.map((s, i) => {
        const y = yOf(s.revenue_cents);
        const h = Math.max(s.revenue_cents > 0 ? 2 : 0, padT + plotH - y);
        return (
          <g
            key={i}
            class={onSelectBucket ? "chart-bar-hit" : undefined}
            onClick={() => onSelectBucket?.(s.ts_ms)}
          >
            <title>{`${fmtAxisTs(s.ts_ms)}: ${fmtMoney(s.revenue_cents)} (${s.orders} orders) · prev ${fmtMoney(s.prev_revenue_cents)} — click to view orders`}</title>
            <rect
              class="chart-bar-bg"
              x={padL + step * i}
              y={padT}
              width={step}
              height={plotH}
              fill="transparent"
            />
            <rect
              class="chart-bar-rect"
              x={xCenter(i) - barW / 2}
              y={y}
              width={barW}
              height={h}
              rx={3}
              fill="#2563eb"
              opacity="0.86"
            />
          </g>
        );
      })}

      <polyline
        fill="none"
        stroke="#94a3b8"
        stroke-width="2"
        stroke-dasharray="4 3"
        points={prevPts}
        style={{ pointerEvents: "none" }}
      />

      <text x={padL} y={H - 6} fill="#64748b" font-size="10.5">
        {fmtAxisTs(firstTs)}
      </text>
      <text x={padL + plotW / 2} y={H - 6} text-anchor="middle" fill="#64748b" font-size="10.5">
        {fmtAxisTs(midTs)}
      </text>
      <text x={W - padR} y={H - 6} text-anchor="end" fill="#64748b" font-size="10.5">
        {fmtAxisTs(lastTs)}
      </text>
    </svg>
  );
}

function describeEvent(ev: AdminCustomerDetailResp["events"][number]): {
  badge: string;
  cls: string;
  summary: string;
} {
  const d = ev.detail || {};
  switch (ev.event_type) {
    case "page_view":
      return { badge: "Page View", cls: "ev-neutral", summary: `Visited ${ev.page_path}` };
    case "category_select":
      return {
        badge: "Category",
        cls: "ev-blue",
        summary: `Browsed ${String(d.category || ev.page_path)}`,
      };
    case "filter_apply":
      return {
        badge: "Filter",
        cls: "ev-blue",
        summary: `Filtered ${String(d.filter || "spec")}${d.value ? `: ${String(d.value)}` : ""}`,
      };
    case "search":
      return {
        badge: "Search",
        cls: "ev-purple",
        summary: `Searched "${String(d.query || "")}"`,
      };
    case "sort_change":
      return {
        badge: "Sort",
        cls: "ev-neutral",
        summary: `Sorted by ${String(d.sort || "featured")}`,
      };
    case "product_view":
      return {
        badge: "Product",
        cls: "ev-blue",
        summary: `Viewed product #${ev.product_id || ""} (${ev.page_path})`,
      };
    case "add_to_cart":
      return {
        badge: "Add to Cart",
        cls: "ev-amber",
        summary: `Added product #${ev.product_id || ""} to cart${d.qty ? ` (×${String(d.qty)})` : ""}`,
      };
    case "purchase":
      return {
        badge: "Purchase",
        cls: "ev-green",
        summary: `Completed order #${ev.order_id || ""}`,
      };
    case "order_shipped":
      return {
        badge: "Shipped",
        cls: "ev-purple",
        summary: `Order #${ev.order_id || ""} shipped${d.carrier ? ` via ${String(d.carrier)}` : ""}`,
      };
    case "order_delivered":
      return {
        badge: "Delivered",
        cls: "ev-green",
        summary: `Order #${ev.order_id || ""} delivered`,
      };
    default:
      return { badge: ev.event_type, cls: "ev-neutral", summary: ev.page_path };
  }
}

export function AdminView({
  tab,
  query,
  categories,
  refreshNonce,
  inspectCustomerId,
  editProductId,
  onInspectCustomer,
  onEditProduct,
  onSwitchTab,
  onUpdateQuery,
  onOpenOrderDetail,
  onToast,
}: AdminViewProps) {
  const setInspectCustomerId = onInspectCustomer;
  const setEditProductId = onEditProduct;
  const [loading, setLoading] = useState(false);
  const [loadingMore, setLoadingMore] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [localNonce, setLocalNonce] = useState(0);
  const reqSeqRef = useRef(0);

  // Dashboard data
  const dashWin = query.window;
  const [dashboard, setDashboard] = useState<DashboardResp | null>(null);

  // Controlled search input drafts (synced with URL query.q on navigation / popstate)
  const [prodInputQ, setProdInputQ] = useState(query.q);
  const [ordInputQ, setOrdInputQ] = useState(query.q);
  const [custInputQ, setCustInputQ] = useState(query.q);

  useEffect(() => {
    if (tab === "products") setProdInputQ(query.q);
    else if (tab === "orders") setOrdInputQ(query.q);
    else if (tab === "customers") setCustInputQ(query.q);
  }, [tab, query.q]);

  const [productsData, setProductsData] = useState<AdminProductsResp | null>(null);
  const [ordersData, setOrdersData] = useState<AdminOrdersResp | null>(null);
  const [customersData, setCustomersData] = useState<AdminUsersResp | null>(null);

  // Product Editor Drawer state (accessible from Dashboard, Products, Order Detail, Customer 360°)
  const [prodDetail, setProdDetail] = useState<AdminProductDetailResp | null>(null);
  const [loadingProdDetail, setLoadingProdDetail] = useState(false);
  const [editSku, setEditSku] = useState("");
  const [editName, setEditName] = useState("");
  const [editCategoryId, setEditCategoryId] = useState(1);
  const [editBrand, setEditBrand] = useState("");
  const [editPriceDollars, setEditPriceDollars] = useState("");
  const [editWarranty, setEditWarranty] = useState("24");
  const [editColor, setEditColor] = useState("");
  const [editTags, setEditTags] = useState("");
  const [editSpecs, setEditSpecs] = useState<Record<string, string | number | boolean>>({});
  const [editStockDelta, setEditStockDelta] = useState("0");
  const [editWarehouse, setEditWarehouse] = useState(1);
  const [editReason, setEditReason] = useState("supplier_delivery");
  const [savingProduct, setSavingProduct] = useState(false);

  // Customer 360° Drawer state (accessible from Customers, Orders, Order Detail, Product Reviews)
  const [custDetail, setCustDetail] = useState<AdminCustomerDetailResp | null>(null);
  const [loadingCustDetail, setLoadingCustDetail] = useState(false);
  const [custDrawerTab, setCustDrawerTab] = useState<"orders" | "events" | "edit">("orders");
  const [editCustName, setEditCustName] = useState("");
  const [editCustEmail, setEditCustEmail] = useState("");
  const [editCustCity, setEditCustCity] = useState("");
  const [editCustCountry, setEditCustCountry] = useState("");
  const [editCustAddress, setEditCustAddress] = useState("");
  const [editCustRole, setEditCustRole] = useState("customer");
  const [editCustStatus, setEditCustStatus] = useState("active");
  const [editCustTier, setEditCustTier] = useState("bronze");
  const [savingCustomer, setSavingCustomer] = useState(false);

  const buildSpecsForCategory = (
    catId: number,
    existing: Record<string, string | number | boolean> = {},
  ): Record<string, string | number | boolean> => {
    const schema = categories.find((c) => c.id === catId);
    if (!schema) return { ...existing };
    const next: Record<string, string | number | boolean> = {};
    for (const tf of schema.text_facets) {
      const k = tf.path || tf.key;
      const cur = existing[k];
      next[k] = typeof cur === "string" && cur.length > 0 ? cur : tf.values[0] || "";
    }
    for (const nf of schema.num_facets) {
      const k = nf.path || nf.key;
      const cur = existing[k];
      next[k] = typeof cur === "number" && !Number.isNaN(cur) ? cur : nf.min;
    }
    for (const bf of schema.bool_facets) {
      const k = bf.path || bf.key;
      const cur = existing[k];
      next[k] = typeof cur === "boolean" ? cur : false;
    }
    return next;
  };

  const buildListUrl = (targetTab: AdminTab, afterCursor?: string) => {
    if (targetTab === "products") {
      const qs = new URLSearchParams({ view: "table", limit: "25" });
      if (afterCursor) qs.set("after", afterCursor);
      if (query.q.trim()) qs.set("q", query.q.trim());
      if (query.category !== null) qs.set("category_id", String(query.category));
      if (query.stock !== "all") qs.set("stock", query.stock);
      return `/api/products?${qs.toString()}`;
    }
    if (targetTab === "orders") {
      const qs = new URLSearchParams({ limit: "25" });
      if (afterCursor) qs.set("after", afterCursor);
      if (query.status) qs.set("status", query.status);
      if (query.q.trim()) qs.set("q", query.q.trim());
      if (query.from_ms !== null) qs.set("from_ms", String(query.from_ms));
      if (query.to_ms !== null) qs.set("to_ms", String(query.to_ms));
      return `/api/orders?${qs.toString()}`;
    }
    const qs = new URLSearchParams({ limit: "25" });
    if (afterCursor) qs.set("after", afterCursor);
    if (query.role) qs.set("role", query.role);
    if (query.q.trim()) qs.set("q", query.q.trim());
    if (query.online) qs.set("online", "1");
    if (query.event) qs.set("event", query.event);
    if (query.from_ms !== null) qs.set("from_ms", String(query.from_ms));
    if (query.to_ms !== null) qs.set("to_ms", String(query.to_ms));
    return `/api/customers?${qs.toString()}`;
  };

  // Load main active tab data driven by unified URL query state
  useEffect(() => {
    const seq = ++reqSeqRef.current;
    let cancelled = false;
    const run = async () => {
      setLoading(true);
      setLoadingMore(false);
      setError(null);
      try {
        if (tab === "dashboard") {
          const tzOffsetMin = new Date().getTimezoneOffset();
          const d = await apiJson<DashboardResp>(
            `/api/dashboard?window=${query.window}&tz_offset_min=${tzOffsetMin}`,
          );
          if (!cancelled && seq === reqSeqRef.current) setDashboard(d);
        } else if (tab === "products") {
          const d = await apiJson<AdminProductsResp>(buildListUrl("products"));
          if (!cancelled && seq === reqSeqRef.current) setProductsData(d);
        } else if (tab === "orders") {
          const d = await apiJson<AdminOrdersResp>(buildListUrl("orders"));
          if (!cancelled && seq === reqSeqRef.current) setOrdersData(d);
        } else if (tab === "customers") {
          const d = await apiJson<AdminUsersResp>(buildListUrl("customers"));
          if (!cancelled && seq === reqSeqRef.current) setCustomersData(d);
        }
      } catch (err) {
        if (!cancelled && seq === reqSeqRef.current) {
          setError(err instanceof Error ? err.message : "Failed to load admin view");
        }
      } finally {
        if (!cancelled && seq === reqSeqRef.current) setLoading(false);
      }
    };
    void run();
    return () => {
      cancelled = true;
    };
  }, [
    tab,
    refreshNonce,
    localNonce,
    query.window,
    query.q,
    query.category,
    query.stock,
    query.status,
    query.role,
    query.online,
    query.event,
    query.from_ms,
    query.to_ms,
  ]);

  const handleLoadMore = async () => {
    if (loading || loadingMore) return;
    const seq = reqSeqRef.current;
    if (tab === "products") {
      if (!productsData?.has_more || !productsData.next_cursor) return;
      setLoadingMore(true);
      try {
        const next = await apiJson<AdminProductsResp>(
          buildListUrl("products", productsData.next_cursor),
        );
        if (seq !== reqSeqRef.current) return;
        setProductsData((prev) => {
          if (!prev) return next;
          const seen = new Set(prev.products.map((p) => p.id));
          return {
            ...next,
            products: [...prev.products, ...next.products.filter((p) => !seen.has(p.id))],
          };
        });
      } catch (err) {
        if (seq === reqSeqRef.current) {
          onToast(err instanceof Error ? err.message : "Could not load more products");
        }
      } finally {
        if (seq === reqSeqRef.current) setLoadingMore(false);
      }
    } else if (tab === "orders") {
      if (!ordersData?.has_more || !ordersData.next_cursor) return;
      setLoadingMore(true);
      try {
        const next = await apiJson<AdminOrdersResp>(
          buildListUrl("orders", ordersData.next_cursor),
        );
        if (seq !== reqSeqRef.current) return;
        setOrdersData((prev) => {
          if (!prev) return next;
          const seen = new Set(prev.orders.map((o) => o.id));
          return {
            ...next,
            orders: [...prev.orders, ...next.orders.filter((o) => !seen.has(o.id))],
          };
        });
      } catch (err) {
        if (seq === reqSeqRef.current) {
          onToast(err instanceof Error ? err.message : "Could not load more orders");
        }
      } finally {
        if (seq === reqSeqRef.current) setLoadingMore(false);
      }
    } else if (tab === "customers") {
      if (!customersData?.has_more || !customersData.next_cursor) return;
      setLoadingMore(true);
      try {
        const next = await apiJson<AdminUsersResp>(
          buildListUrl("customers", customersData.next_cursor),
        );
        if (seq !== reqSeqRef.current) return;
        setCustomersData((prev) => {
          if (!prev) return next;
          const seen = new Set(prev.customers.map((u) => u.id));
          return {
            ...next,
            customers: [...prev.customers, ...next.customers.filter((u) => !seen.has(u.id))],
          };
        });
      } catch (err) {
        if (seq === reqSeqRef.current) {
          onToast(err instanceof Error ? err.message : "Could not load more customers");
        }
      } finally {
        if (seq === reqSeqRef.current) setLoadingMore(false);
      }
    }
  };

  // Load Product Editor Drawer
  const loadProductDetail = async (id: number) => {
    setLoadingProdDetail(true);
    try {
      const d = await apiJson<AdminProductDetailResp>(`/api/products/${id}?view=manage`);
      setProdDetail(d);
      setEditSku(d.product.sku);
      setEditName(d.product.name);
      setEditCategoryId(d.product.category_id);
      setEditBrand(d.product.brand);
      setEditPriceDollars((d.product.price_cents / 100).toFixed(2));
      setEditWarranty(String(d.product.warranty_months ?? 24));
      setEditColor(d.product.color);
      setEditTags(d.product.tags || "");
      setEditSpecs(buildSpecsForCategory(d.product.category_id, d.product.specs || {}));
      setEditStockDelta("0");
    } catch (err) {
      onToast(err instanceof Error ? err.message : "Could not load product");
      setEditProductId(null);
    } finally {
      setLoadingProdDetail(false);
    }
  };

  useEffect(() => {
    if (editProductId === null) {
      return;
    }
    void loadProductDetail(editProductId);
  }, [editProductId]);

  const loadCustomerDetail = async (id: number) => {
    setLoadingCustDetail(true);
    try {
      const d = await apiJson<AdminCustomerDetailResp>(`/api/customers/${id}`);
      setCustDetail(d);
      setEditCustName(d.customer.name);
      setEditCustEmail(d.customer.email);
      setEditCustCity(d.customer.city);
      setEditCustCountry(d.customer.country);
      setEditCustAddress(d.customer.address);
      setEditCustRole(d.customer.role);
      setEditCustStatus(d.customer.status);
      setEditCustTier(d.customer.loyalty_tier);
    } catch (err) {
      onToast(err instanceof Error ? err.message : "Could not load customer");
      setInspectCustomerId(null);
    } finally {
      setLoadingCustDetail(false);
    }
  };

  // Load Customer 360° Drawer
  useEffect(() => {
    if (inspectCustomerId === null) {
      return;
    }
    void loadCustomerDetail(inspectCustomerId);
  }, [inspectCustomerId]);

  const handleSaveProduct = async (e: Event) => {
    e.preventDefault();
    if (editProductId === null || savingProduct) return;
    const priceCents = Math.round(parseFloat(editPriceDollars) * 100);
    if (Number.isNaN(priceCents) || priceCents <= 0) {
      onToast("Enter a valid positive price.");
      return;
    }
    const stockDelta = parseInt(editStockDelta, 10) || 0;
    const warranty = parseInt(editWarranty, 10);
    setSavingProduct(true);
    try {
      await apiJson(`/api/products/${editProductId}`, {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          sku: editSku.trim(),
          name: editName.trim(),
          category_id: editCategoryId,
          brand: editBrand.trim(),
          price_cents: priceCents,
          warranty_months: Number.isNaN(warranty) ? 24 : warranty,
          color: editColor,
          tags: editTags.trim(),
          specs: editSpecs,
          stock_delta: stockDelta,
          warehouse_id: editWarehouse,
          reason: editReason.trim() || "catalog_edit",
        }),
      });
      onToast(
        stockDelta !== 0
          ? `Saved product #${editProductId} (${stockDelta > 0 ? "+" : ""}${stockDelta} stock).`
          : `Saved changes to product #${editProductId}.`,
      );
      await loadProductDetail(editProductId);
      setLocalNonce((n) => n + 1);
    } catch (err) {
      onToast(err instanceof Error ? err.message : "Failed to save product");
    } finally {
      setSavingProduct(false);
    }
  };

  const handleSaveCustomer = async (e: Event) => {
    e.preventDefault();
    if (inspectCustomerId === null || savingCustomer) return;
    setSavingCustomer(true);
    try {
      await apiJson(`/api/customers/${inspectCustomerId}`, {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          name: editCustName.trim(),
          email: editCustEmail.trim(),
          city: editCustCity.trim(),
          country: editCustCountry.trim(),
          address: editCustAddress.trim(),
          role: editCustRole,
          status: editCustStatus,
          loyalty_tier: editCustTier,
        }),
      });
      onToast(`Saved changes to customer #${inspectCustomerId}.`);
      await loadCustomerDetail(inspectCustomerId);
      setLocalNonce((n) => n + 1);
    } catch (err) {
      onToast(err instanceof Error ? err.message : "Failed to save customer");
    } finally {
      setSavingCustomer(false);
    }
  };

  const handleModerateReview = async (reviewId: number, status: string) => {
    try {
      await apiJson(`/api/reviews/${reviewId}/moderate`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ status }),
      });
      onToast(`Review #${reviewId} marked ${status}.`);
      if (editProductId !== null) await loadProductDetail(editProductId);
    } catch (err) {
      onToast(err instanceof Error ? err.message : "Moderation failed");
    }
  };

  const periodLabel = dashWin === "24h" ? "prev 24h" : dashWin === "7d" ? "prev 7d" : "prev 30d";

  return (
    <section id="view-admin" class="panel-view">
      {error && (
        <div class="card" style={{ marginBottom: "16px", borderColor: "#fecaca", background: "#fef2f2" }}>
          <strong style={{ color: "#b91c1c" }}>Could not load this view: </strong>
          <span class="muted">{error}</span>
        </div>
      )}

      {/* ==================== TAB 1: DASHBOARD ==================== */}
      {tab === "dashboard" && (
        <div class="admin-stack">
          <div class="admin-header-bar">
            <div>
              <h1 class="admin-page-title">Business Dashboard</h1>
              <p class="muted" style={{ margin: "2px 0 0" }}>
                Live revenue, top sellers, storefront funnel, and active shoppers directly from RizzDB.
              </p>
            </div>
            <div class="admin-header-controls">
              {dashboard && (
                <button
                  type="button"
                  class="online-badge online-badge-btn"
                  title="View active customers in the last 5 minutes"
                  onClick={() =>
                    onSwitchTab("customers", {
                      online: true,
                      from_ms: dashboard.online_cutoff_ms ?? null,
                      to_ms: dashboard.online_end_ms ?? dashboard.window_end_ms ?? null,
                    })
                  }
                >
                  <span class="online-dot" />
                  <strong>{fmtInt(dashboard.kpis.online_users)}</strong> online now →
                </button>
              )}
              <div class="segmented-ctrl" role="group" aria-label="Time window">
                {(["24h", "7d", "30d"] as const).map((w) => (
                  <button
                    key={w}
                    type="button"
                    class={`seg-btn${dashWin === w ? " active" : ""}`}
                    onClick={() => onUpdateQuery((cur) => ({ ...cur, window: w }), false)}
                  >
                    {w === "24h" ? "24h" : w === "7d" ? "7 days" : "30 days"}
                  </button>
                ))}
              </div>
            </div>
          </div>

          {!dashboard ? (
            <div class="card muted" style={{ padding: "32px", textAlign: "center" }}>
              Loading live dashboard...
            </div>
          ) : (
            <>
              {/* Operational Quick Alerts */}
              {(dashboard.kpis.pending_fulfillment > 0 || dashboard.kpis.low_stock_count > 0) && (
                <div class="ops-alert-strip">
                  {dashboard.kpis.pending_fulfillment > 0 && (
                    <button
                      type="button"
                      class="ops-alert-pill"
                      onClick={() => onSwitchTab("orders", { status: "paid,packed" })}
                    >
                      <strong>{fmtInt(dashboard.kpis.pending_fulfillment)}</strong> orders waiting fulfillment →
                    </button>
                  )}
                  {dashboard.kpis.low_stock_count > 0 && (
                    <button
                      type="button"
                      class="ops-alert-pill ops-alert-warn"
                      onClick={() => onSwitchTab("products", { stock: "low" })}
                    >
                      <strong>{fmtInt(dashboard.kpis.low_stock_count)}</strong> low-stock SKUs (≤10) →
                    </button>
                  )}
                </div>
              )}

              {/* 4 KPI Cards */}
              <div class="kpi-row">
                <button
                  type="button"
                  class="kpi-card kpi-clickable"
                  title={`View active (non-cancelled) orders in the last ${dashWin}`}
                  onClick={() =>
                    onSwitchTab("orders", {
                      status: "active",
                      from_ms: dashboard.window_start_ms ?? null,
                      to_ms: dashboard.window_end_ms ?? null,
                    })
                  }
                >
                  <div class="kpi-label">Revenue ({dashWin}) <span class="kpi-drill-hint">→</span></div>
                  <div class="kpi-val">{fmtMoney(dashboard.kpis.revenue_cents)}</div>
                  <div class="kpi-sub">
                    <DeltaBadge pct={dashboard.kpis.revenue_delta_pct} label={periodLabel} />
                  </div>
                </button>
                <button
                  type="button"
                  class="kpi-card kpi-clickable"
                  title={`View active (non-cancelled) orders in the last ${dashWin}`}
                  onClick={() =>
                    onSwitchTab("orders", {
                      status: "active",
                      from_ms: dashboard.window_start_ms ?? null,
                      to_ms: dashboard.window_end_ms ?? null,
                    })
                  }
                >
                  <div class="kpi-label">Orders ({dashWin}) <span class="kpi-drill-hint">→</span></div>
                  <div class="kpi-val">{fmtInt(dashboard.kpis.orders)}</div>
                  <div class="kpi-sub">
                    <DeltaBadge pct={dashboard.kpis.orders_delta_pct} label={periodLabel} />
                  </div>
                </button>
                <div class="kpi-card">
                  <div class="kpi-label">Avg Order Value</div>
                  <div class="kpi-val">{fmtMoney(dashboard.kpis.aov_cents)}</div>
                  <div class="kpi-sub">
                    <DeltaBadge pct={dashboard.kpis.aov_delta_pct} label={periodLabel} />
                  </div>
                </div>
                <button
                  type="button"
                  class="kpi-card kpi-clickable"
                  title="View active online customers"
                  onClick={() =>
                    onSwitchTab("customers", {
                      online: true,
                      from_ms: dashboard.online_cutoff_ms ?? null,
                      to_ms: dashboard.online_end_ms ?? dashboard.window_end_ms ?? null,
                    })
                  }
                >
                  <div class="kpi-label">Online &amp; Conversion <span class="kpi-drill-hint">→</span></div>
                  <div class="kpi-val">{fmtInt(dashboard.kpis.online_users)} online</div>
                  <div class="kpi-sub">
                    {fmtInt(dashboard.kpis.online_sessions)} sessions ·{" "}
                    {Number(dashboard.kpis.conversion_pct || 0).toFixed(1)}% conv ·{" "}
                    {fmtInt(dashboard.kpis.events_5m)} events / 5m
                  </div>
                </button>
              </div>

              {/* Revenue Trend Chart */}
              <div class="card">
                <div class="card-head">
                  <div>
                    <h3>Revenue Trend ({dashWin} vs {periodLabel})</h3>
                    <span class="muted">
                      Current: {fmtMoney(dashboard.kpis.revenue_cents)} · Previous:{" "}
                      {fmtMoney(dashboard.kpis.prev_revenue_cents)} · Click any bar to filter orders
                    </span>
                  </div>
                  <div class="chart-legend">
                    <span><i style={{ background: "#2563eb" }} />Current {dashWin}</span>
                    <span><i style={{ background: "#94a3b8" }} />Previous {dashWin}</span>
                  </div>
                </div>
                <RevenueChart
                  series={dashboard.series}
                  windowKey={dashWin}
                  onSelectBucket={(tsMs) => {
                    const spanMs = dashboard.bucket_ms || (dashWin === "24h" ? 3_600_000 : 86_400_000);
                    onSwitchTab("orders", { status: "active", from_ms: tsMs, to_ms: tsMs + spanMs });
                  }}
                />
              </div>

              {/* Top Categories + Top Products */}
              <div class="admin-grid-2">
                <div class="card">
                  <div class="card-head">
                    <h3>Top Categories ({dashWin})</h3>
                    <span class="muted">click to browse category SKUs</span>
                  </div>
                  <div class="cat-bars-list">
                    {dashboard.top_categories.map((c) => (
                      <button
                        key={c.category_id}
                        type="button"
                        class="cat-bar-row is-clickable"
                        onClick={() => onSwitchTab("products", { category: c.category_id })}
                      >
                        <div class="cat-bar-meta">
                          <strong>{c.name}</strong>
                          <span>
                            <strong>{fmtMoney(c.revenue_cents)}</strong>{" "}
                            <span class="muted">· {fmtInt(c.units)} units ({c.share_pct}%)</span>
                          </span>
                        </div>
                        <div class="pa-bar-track">
                          <div class="pa-bar-fill" style={{ width: `${Math.max(2, c.share_pct)}%` }} />
                        </div>
                      </button>
                    ))}
                  </div>
                </div>

                <div class="card">
                  <div class="card-head">
                    <h3>Top Selling Products ({dashWin})</h3>
                    <span class="muted">click to edit</span>
                  </div>
                  <div class="table-wrap">
                    <table class="data-table">
                      <thead>
                        <tr>
                          <th>Product</th>
                          <th style={{ textAlign: "right" }}>Units</th>
                          <th style={{ textAlign: "right" }}>Revenue</th>
                          <th style={{ textAlign: "right" }}>Stock</th>
                        </tr>
                      </thead>
                      <tbody>
                        {dashboard.top_products.map((p) => (
                          <tr
                            key={p.id}
                            class="row-clickable"
                            onClick={() => setEditProductId(p.id)}
                          >
                            <td>
                              <strong>{p.name}</strong>
                              <div class="muted" style={{ fontSize: "11.5px" }}>
                                <code>{p.sku}</code> ·{" "}
                                <button
                                  type="button"
                                  class="link-btn"
                                  style={{ fontSize: "11.5px" }}
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    onSwitchTab("products", { category: p.category_id });
                                  }}
                                >
                                  {p.category_name.split(" & ")[0]}
                                </button>
                              </div>
                            </td>
                            <td style={{ textAlign: "right" }}><strong>{fmtInt(p.units_sold)}</strong></td>
                            <td style={{ textAlign: "right" }}><strong>{fmtMoney(p.revenue_cents)}</strong></td>
                            <td style={{ textAlign: "right" }}>
                              <span style={{ color: p.stock <= 10 ? "#dc2626" : "#15803d", fontWeight: 600 }}>
                                {fmtInt(p.stock)}
                              </span>
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                </div>
              </div>

              {/* Funnel + Active Pages */}
              <div class="admin-grid-2">
                <div class="card">
                  <div class="card-head">
                    <h3>Storefront Conversion Funnel ({dashWin})</h3>
                    <span class="muted">
                      {fmtInt(dashboard.kpis.tracked_customers ?? dashboard.kpis.tracked_sessions)}{" "}
                      customers · click stage to drill down
                    </span>
                  </div>
                  <div class="pa-funnel">
                    {dashboard.funnel.map((st) => (
                      <button
                        key={st.key}
                        type="button"
                        class="pa-funnel-row is-clickable"
                        onClick={() =>
                          onSwitchTab("customers", {
                            event: st.key,
                            from_ms: dashboard.window_start_ms ?? null,
                            to_ms: dashboard.window_end_ms ?? null,
                          })
                        }
                      >
                        <div class="pa-funnel-meta">
                          <strong>{st.stage}</strong>
                          <span class="muted">
                            {fmtInt(st.customers ?? st.sessions)} customers · {fmtInt(st.sessions)} sessions ({st.pct}%)
                          </span>
                        </div>
                        <div class="pa-bar-track">
                          <div class="pa-bar-fill" style={{ width: `${Math.max(2, st.pct)}%` }} />
                        </div>
                      </button>
                    ))}
                  </div>
                </div>

                <div class="card">
                  <div class="card-head">
                    <h3>Live Active Pages (Last 5m)</h3>
                    <button
                      type="button"
                      class="online-badge-sm online-badge-btn"
                      onClick={() =>
                        onSwitchTab("customers", {
                          online: true,
                          from_ms: dashboard.online_cutoff_ms ?? null,
                          to_ms: dashboard.window_end_ms ?? null,
                        })
                      }
                    >
                      <span class="online-dot" />
                      {fmtInt(dashboard.kpis.online_users)} online
                    </button>
                  </div>
                  {dashboard.active_pages.length === 0 ? (
                    <p class="muted">No active page views in the last 5 minutes.</p>
                  ) : (
                    <div class="pa-list">
                      {dashboard.active_pages.map((ap) => (
                        <a
                          key={ap.path}
                          href={ap.path}
                          target="_blank"
                          rel="noreferrer"
                          class="pa-list-row pa-list-link"
                        >
                          <code>{ap.path}</code>
                          <strong>{fmtInt(ap.sessions)} active ↗</strong>
                        </a>
                      ))}
                    </div>
                  )}
                </div>
              </div>
            </>
          )}
        </div>
      )}

      {/* ==================== TAB 2: PRODUCTS (SEARCH & EDIT) ==================== */}
      {tab === "products" && (
        <div class="admin-stack">
          <div class="admin-header-bar">
            <div>
              <h1 class="admin-page-title">Catalog &amp; Inventory</h1>
              <p class="muted" style={{ margin: "2px 0 0" }}>
                Search any product by name, brand, or SKU and click to edit all fields, specs, stock, or moderate reviews.
              </p>
            </div>
          </div>

          <div class="admin-toolbar">
            <form
              class="admin-search-form"
              onSubmit={(e) => {
                e.preventDefault();
                onUpdateQuery((cur) => ({ ...cur, q: prodInputQ.trim() }), false);
              }}
            >
              <input
                type="search"
                class="admin-search-input"
                placeholder="Search product name, SKU (RZ-01-000042), brand, or #id..."
                value={prodInputQ}
                onInput={(e) => setProdInputQ((e.currentTarget as HTMLInputElement).value)}
              />
              <select
                class="admin-select"
                value={query.category === null ? "" : String(query.category)}
                onChange={(e) => {
                  const v = (e.currentTarget as HTMLSelectElement).value;
                  onUpdateQuery(
                    (cur) => ({ ...cur, category: v ? parseInt(v, 10) : null }),
                    false,
                  );
                }}
              >
                <option value="">All Categories</option>
                {categories.map((c) => (
                  <option key={c.id} value={String(c.id)}>
                    {c.name}
                  </option>
                ))}
              </select>
              <button type="submit" class="btn-primary btn-sm">Search</button>
              {(query.q || query.category !== null || query.stock !== "all") && (
                <button
                  type="button"
                  class="btn-outline btn-sm"
                  onClick={() => {
                    setProdInputQ("");
                    onUpdateQuery(
                      (cur) => ({ ...cur, q: "", category: null, stock: "all" }),
                      false,
                    );
                  }}
                >
                  Clear
                </button>
              )}
            </form>

            <div class="admin-pills">
              {(
                [
                  ["all", "All Stock"],
                  ["low", "Low Stock (≤10)"],
                  ["out", "Out of Stock"],
                ] as const
              ).map(([k, label]) => (
                <button
                  key={k}
                  type="button"
                  class={`admin-pill${query.stock === k ? " active" : ""}`}
                  onClick={() => onUpdateQuery((cur) => ({ ...cur, stock: k }), false)}
                >
                  {label}
                </button>
              ))}
            </div>
          </div>

          <div class="card">
            <div class="card-head">
              <h3>Products</h3>
              <span class="muted">
                {productsData ? `${fmtInt(productsData.total)} matching` : loading ? "Loading..." : ""}
              </span>
            </div>
            <div class="table-wrap">
              <table class="data-table">
                <thead>
                  <tr>
                    <th>SKU</th>
                    <th>Product</th>
                    <th>Category</th>
                    <th style={{ textAlign: "right" }}>Price</th>
                    <th style={{ textAlign: "right" }}>Stock</th>
                    <th style={{ textAlign: "right" }}>Rating</th>
                    <th />
                  </tr>
                </thead>
                <tbody>
                  {!productsData || productsData.products.length === 0 ? (
                    <tr>
                      <td colSpan={7} class="muted" style={{ textAlign: "center", padding: "24px" }}>
                        {loading ? "Searching catalog..." : "No matching products found."}
                      </td>
                    </tr>
                  ) : (
                    productsData.products.map((p) => (
                      <tr
                        key={p.id}
                        class="row-clickable"
                        onClick={() => setEditProductId(p.id)}
                      >
                        <td><code>{p.sku}</code></td>
                        <td>
                          <div style={{ display: "flex", alignItems: "center", gap: "10px" }}>
                            <div class="admin-prod-thumb" title={p.color}>
                              <ProductIllustration
                                categoryId={p.category_id}
                                categorySlug={p.category_name}
                                colorHex={p.color_hex}
                                size="mini"
                              />
                            </div>
                            <div>
                              <strong>{p.name}</strong>
                              <div class="muted" style={{ fontSize: "11.5px" }}>{p.brand} · #{p.id}</div>
                            </div>
                          </div>
                        </td>
                        <td>
                          <button
                            type="button"
                            class="link-btn"
                            onClick={(e) => {
                              e.stopPropagation();
                              onUpdateQuery((cur) => ({ ...cur, category: p.category_id }), false);
                            }}
                          >
                            {p.category_name.split(" & ")[0]}
                          </button>
                        </td>
                        <td style={{ textAlign: "right" }}><strong>{fmtMoney(p.price_cents)}</strong></td>
                        <td style={{ textAlign: "right" }}>
                          <span
                            class={`st-badge ${
                              p.stock === 0
                                ? "st-cancelled"
                                : p.stock <= 10
                                  ? "st-pending"
                                  : "st-delivered"
                            }`}
                          >
                            {fmtInt(p.stock)}
                          </span>
                        </td>
                        <td style={{ textAlign: "right" }} class="stars">
                          ★ {(p.rating_tenths / 10).toFixed(1)}
                        </td>
                        <td style={{ textAlign: "right" }}>
                          <button
                            type="button"
                            class="btn-outline btn-sm"
                            onClick={(e) => {
                              e.stopPropagation();
                              setEditProductId(p.id);
                            }}
                          >
                            Edit
                          </button>
                        </td>
                      </tr>
                    ))
                  )}
                </tbody>
              </table>
            </div>
            {productsData && (
              <Pagination
                total={productsData.total}
                showingCount={productsData.products.length}
                hasMore={productsData.has_more}
                loadingMore={loadingMore}
                onLoadMore={() => void handleLoadMore()}
              />
            )}
          </div>
        </div>
      )}

      {/* ==================== TAB 3: ORDERS & FULFILLMENT ==================== */}
      {tab === "orders" && (
        <div class="admin-stack">
          <div class="admin-header-bar">
            <div>
              <h1 class="admin-page-title">Orders &amp; Fulfillment</h1>
              <p class="muted" style={{ margin: "2px 0 0" }}>
                Track order pipeline, shipments, and carrier transitions in one place.
              </p>
            </div>
          </div>

          <div class="admin-toolbar">
            <form
              class="admin-search-form"
              onSubmit={(e) => {
                e.preventDefault();
                onUpdateQuery((cur) => ({ ...cur, q: ordInputQ.trim() }), false);
              }}
            >
              <input
                type="search"
                class="admin-search-input"
                placeholder="Search #order ID, customer name, or tracking RZ-..."
                value={ordInputQ}
                onInput={(e) => setOrdInputQ((e.currentTarget as HTMLInputElement).value)}
              />
              <button type="submit" class="btn-primary btn-sm">Search</button>
              {(query.q || query.status || query.from_ms !== null || query.to_ms !== null) && (
                <button
                  type="button"
                  class="btn-outline btn-sm"
                  onClick={() => {
                    setOrdInputQ("");
                    onUpdateQuery(
                      (cur) => ({
                        ...cur,
                        q: "",
                        status: "",
                        from_ms: null,
                        to_ms: null,
                      }),
                      false,
                    );
                  }}
                >
                  Clear
                </button>
              )}
            </form>

            <div class="admin-pills">
              {(
                [
                  ["", "All"],
                  ["active", "Active"],
                  ["paid,packed", "Awaiting Fulfillment"],
                  ["paid", "Paid"],
                  ["packed", "Packed"],
                  ["shipped", "Shipped"],
                  ["delivered", "Delivered"],
                  ["cancelled", "Cancelled"],
                  ["returned", "Returned"],
                ] as const
              ).map(([st, label]) => (
                <button
                  key={st || "all"}
                  type="button"
                  class={`admin-pill${query.status === st ? " active" : ""}`}
                  onClick={() => onUpdateQuery((cur) => ({ ...cur, status: st }), false)}
                >
                  {label}
                </button>
              ))}
            </div>
          </div>

          {(query.from_ms !== null || query.to_ms !== null) && (
            <div class="drill-chips-bar">
              <button
                type="button"
                class="drill-chip"
                onClick={() =>
                  onUpdateQuery((cur) => ({ ...cur, from_ms: null, to_ms: null }), false)
                }
              >
                <span>Period: {fmtPeriodRange(query.from_ms, query.to_ms)}</span>
                <span class="drill-chip-x" aria-label="Remove period filter">×</span>
              </button>
            </div>
          )}

          <div class="card">
            <div class="card-head">
              <h3>Orders</h3>
              <span class="muted">
                {ordersData
                  ? `${fmtInt(ordersData.total)} orders${ordersData.total_revenue_cents != null ? ` · ${fmtMoney(ordersData.total_revenue_cents)}` : ""}`
                  : loading
                    ? "Loading..."
                    : ""}
              </span>
            </div>
            <div class="table-wrap">
              <table class="data-table">
                <thead>
                  <tr>
                    <th>Order</th>
                    <th>Customer</th>
                    <th>Status</th>
                    <th style={{ textAlign: "right" }}>Total</th>
                    <th>Shipment &amp; Hub</th>
                  </tr>
                </thead>
                <tbody>
                  {!ordersData || ordersData.orders.length === 0 ? (
                    <tr>
                      <td colSpan={5} class="muted" style={{ textAlign: "center", padding: "24px" }}>
                        {loading ? "Loading orders..." : "No matching orders."}
                      </td>
                    </tr>
                  ) : (
                    ordersData.orders.map((o) => (
                      <tr
                        key={o.id}
                        class="row-clickable"
                        onClick={() => onOpenOrderDetail(o.id)}
                      >
                        <td>
                          <button
                            type="button"
                            class="link-btn"
                            style={{ fontWeight: 700 }}
                            onClick={(e) => {
                              e.stopPropagation();
                              onOpenOrderDetail(o.id);
                            }}
                          >
                            #{o.id}
                          </button>
                          <div class="muted" style={{ fontSize: "11.5px" }}>
                            {fmtDateShort(o.created_at_ms)}
                          </div>
                        </td>
                        <td>
                          <button
                            type="button"
                            class="link-btn"
                            onClick={(e) => {
                              e.stopPropagation();
                              setCustDrawerTab("orders");
                              setInspectCustomerId(o.user_id);
                            }}
                          >
                            {o.user_name}
                          </button>
                          <div class="muted" style={{ fontSize: "11.5px" }}>{o.user_city}</div>
                        </td>
                        <td><StatusBadge status={o.status} /></td>
                        <td style={{ textAlign: "right" }}><strong>{fmtMoney(o.total_cents)}</strong></td>
                        <td>
                          {o.shipment ? (
                            <div style={{ fontSize: "12px" }}>
                              <code>{o.shipment.tracking_no}</code>
                              <div class="muted">
                                {o.shipment.warehouse_code ? `${o.shipment.warehouse_code} · ` : ""}
                                {o.shipment.carrier} ({fmtStatus(o.shipment.status)})
                              </div>
                            </div>
                          ) : (
                            <span class="muted">Not dispatched</span>
                          )}
                        </td>
                      </tr>
                    ))
                  )}
                </tbody>
              </table>
            </div>
            {ordersData && (
              <Pagination
                total={ordersData.total}
                showingCount={ordersData.orders.length}
                hasMore={ordersData.has_more}
                loadingMore={loadingMore}
                onLoadMore={() => void handleLoadMore()}
              />
            )}
          </div>
        </div>
      )}

      {/* ==================== TAB 4: CUSTOMERS (360° VIEW) ==================== */}
      {tab === "customers" && (
        <div class="admin-stack">
          <div class="admin-header-bar">
            <div>
              <h1 class="admin-page-title">Customers</h1>
              <p class="muted" style={{ margin: "2px 0 0" }}>
                Find any customer to inspect their complete purchase history, behavioral timeline, or edit profile details.
              </p>
            </div>
          </div>

          <div class="admin-toolbar">
            <form
              class="admin-search-form"
              onSubmit={(e) => {
                e.preventDefault();
                onUpdateQuery((cur) => ({ ...cur, q: custInputQ.trim() }), false);
              }}
            >
              <input
                type="search"
                class="admin-search-input"
                placeholder="Search customer ID, name, email, or city..."
                value={custInputQ}
                onInput={(e) => setCustInputQ((e.currentTarget as HTMLInputElement).value)}
              />
              <button type="submit" class="btn-primary btn-sm">Search</button>
              {(query.q || query.role || query.online || query.event || query.from_ms !== null || query.to_ms !== null) && (
                <button
                  type="button"
                  class="btn-outline btn-sm"
                  onClick={() => {
                    setCustInputQ("");
                    onUpdateQuery(
                      (cur) => ({
                        ...cur,
                        q: "",
                        role: "",
                        online: false,
                        event: "",
                        from_ms: null,
                        to_ms: null,
                      }),
                      false,
                    );
                  }}
                >
                  Clear
                </button>
              )}
            </form>

            <div class="admin-pills">
              {["", "customer", "staff", "admin"].map((r) => (
                <button
                  key={r || "all"}
                  type="button"
                  class={`admin-pill${query.role === r ? " active" : ""}`}
                  onClick={() => onUpdateQuery((cur) => ({ ...cur, role: r }), false)}
                >
                  {r ? fmtStatus(r) : "All Roles"}
                </button>
              ))}
            </div>
          </div>

          {(query.online || query.event || query.from_ms !== null || query.to_ms !== null) && (
            <div class="drill-chips-bar">
              {query.online && (
                <button
                  type="button"
                  class="drill-chip drill-chip-green"
                  onClick={() =>
                    onUpdateQuery((cur) => ({ ...cur, online: false, from_ms: null, to_ms: null }), false)
                  }
                >
                  <span class="online-dot" style={{ width: "6px", height: "6px" }} />
                  <span>Online Now (last 5m)</span>
                  <span class="drill-chip-x" aria-label="Remove online filter">×</span>
                </button>
              )}
              {query.event && (
                <button
                  type="button"
                  class="drill-chip"
                  onClick={() =>
                    onUpdateQuery((cur) => ({ ...cur, event: "", from_ms: null, to_ms: null }), false)
                  }
                >
                  <span>Funnel: {FUNNEL_STAGE_LABELS[query.event] || query.event}</span>
                  <span class="drill-chip-x" aria-label="Remove funnel filter">×</span>
                </button>
              )}
              {!query.online && (query.from_ms !== null || query.to_ms !== null) && (
                <button
                  type="button"
                  class="drill-chip"
                  onClick={() => onUpdateQuery((cur) => ({ ...cur, from_ms: null, to_ms: null }), false)}
                >
                  <span>Period: {fmtPeriodRange(query.from_ms, query.to_ms)}</span>
                  <span class="drill-chip-x" aria-label="Remove date filter">×</span>
                </button>
              )}
            </div>
          )}

          <div class="card">
            <div class="card-head">
              <h3>Customer Directory</h3>
              <span class="muted">
                {customersData ? `${fmtInt(customersData.total)} customers` : loading ? "Loading..." : ""}
              </span>
            </div>
            <div class="table-wrap">
              <table class="data-table">
                <thead>
                  <tr>
                    <th>Customer</th>
                    <th>Location</th>
                    <th>Tier</th>
                    <th style={{ textAlign: "right" }}>Orders</th>
                    <th style={{ textAlign: "right" }}>Lifetime Spend</th>
                    <th />
                  </tr>
                </thead>
                <tbody>
                  {!customersData || customersData.customers.length === 0 ? (
                    <tr>
                      <td colSpan={6} class="muted" style={{ textAlign: "center", padding: "24px" }}>
                        {loading ? "Loading customers..." : "No matching customers."}
                      </td>
                    </tr>
                  ) : (
                    customersData.customers.map((u) => (
                      <tr
                        key={u.id}
                        class="row-clickable"
                        onClick={() => {
                          setCustDrawerTab("orders");
                          setInspectCustomerId(u.id);
                        }}
                      >
                        <td>
                          <strong>{u.name}</strong>{" "}
                          <span class="muted" style={{ fontSize: "11.5px" }}>#{u.id}</span>
                          <div class="muted" style={{ fontSize: "12px" }}>{u.email}</div>
                        </td>
                        <td>{u.city}, {u.country}</td>
                        <td><span class="tier-pill">{fmtStatus(u.loyalty_tier)}</span></td>
                        <td style={{ textAlign: "right" }}>{fmtInt(u.order_count)}</td>
                        <td style={{ textAlign: "right" }}>
                          <strong>{fmtMoney(u.lifetime_spend_cents ?? u.total_spend_cents ?? 0)}</strong>
                        </td>
                        <td style={{ textAlign: "right" }}>
                          <button
                            type="button"
                            class="btn-outline btn-sm"
                            onClick={(e) => {
                              e.stopPropagation();
                              setCustDrawerTab("orders");
                              setInspectCustomerId(u.id);
                            }}
                          >
                            View 360° →
                          </button>
                        </td>
                      </tr>
                    ))
                  )}
                </tbody>
              </table>
            </div>
            {customersData && (
              <Pagination
                total={customersData.total}
                showingCount={customersData.customers.length}
                hasMore={customersData.has_more}
                loadingMore={loadingMore}
                onLoadMore={() => void handleLoadMore()}
              />
            )}
          </div>
        </div>
      )}

      {/* ==================== PRODUCT EDITOR DRAWER ==================== */}
      <SlideDrawer
        open={editProductId !== null}
        onClose={() => setEditProductId(null)}
        ariaLabel="Edit Product"
      >
            <div class="admin-drawer-head">
              <div>
                <h2 style={{ margin: 0, fontSize: "17px" }}>
                  {prodDetail ? prodDetail.product.name : `Product #${editProductId ?? ""}`}
                </h2>
                {prodDetail && (
                  <div class="muted" style={{ fontSize: "12px", marginTop: "2px" }}>
                    <code>{prodDetail.product.sku}</code> · {prodDetail.product.brand} ·{" "}
                    <button
                      type="button"
                      class="link-btn"
                      style={{ fontSize: "12px" }}
                      onClick={() => {
                        const cid = prodDetail.product.category_id;
                        setEditProductId(null);
                        onSwitchTab("products", { category: cid });
                      }}
                    >
                      {prodDetail.product.category_name}
                    </button>
                  </div>
                )}
              </div>
              <button
                type="button"
                class="icon-close-btn"
                aria-label="Close product editor"
                onClick={() => setEditProductId(null)}
              >
                ×
              </button>
            </div>

            <div class="admin-drawer-body">
              {loadingProdDetail || !prodDetail ? (
                <p class="muted">Loading product details...</p>
              ) : (() => {
                const editCatSchema = categories.find((c) => c.id === editCategoryId) || null;
                const editColorHex =
                  prodDetail.colors.find((c) => c.name === editColor)?.hex ||
                  prodDetail.product.color_hex;
                const brandOptions = Array.from(
                  new Set([
                    ...(prodDetail.brands || []),
                    prodDetail.product.brand,
                    editBrand,
                  ].filter(Boolean)),
                );
                return (
                <>
                  {/* Live Product Illustration + Sales Summary */}
                  <div class="drawer-prod-hero">
                    <div class="drawer-prod-visual">
                      <ProductIllustration
                        categoryId={editCategoryId}
                        categorySlug={editCatSchema?.name || prodDetail.product.category_name}
                        colorHex={editColorHex}
                        size="card"
                      />
                    </div>
                    <div class="drawer-stat-grid" style={{ flex: 1, marginBottom: 0 }}>
                      <div class="drawer-stat">
                        <span class="muted">7d Sales</span>
                        <strong>{fmtMoney(prodDetail.sales.revenue_7d_cents)}</strong>
                        <span class="muted">{fmtInt(prodDetail.sales.units_7d)} units</span>
                      </div>
                      <div class="drawer-stat">
                        <span class="muted">30d Sales</span>
                        <strong>{fmtMoney(prodDetail.sales.revenue_30d_cents)}</strong>
                        <span class="muted">{fmtInt(prodDetail.sales.units_30d)} units</span>
                      </div>
                      <div class="drawer-stat">
                        <span class="muted">In Stock</span>
                        <strong style={{ color: prodDetail.product.stock <= 10 ? "#dc2626" : "#15803d" }}>
                          {fmtInt(prodDetail.product.stock)} units
                        </strong>
                        <span class="muted">★ {(prodDetail.product.rating_tenths / 10).toFixed(1)}</span>
                      </div>
                    </div>
                  </div>

                  {/* Edit Form */}
                  <form class="drawer-form" onSubmit={handleSaveProduct}>
                    <h4 class="drawer-section-title">Edit Product &amp; Stock</h4>
                    <label class="admin-field">
                      <span>Product Name</span>
                      <input
                        type="text"
                        value={editName}
                        onInput={(e) => setEditName((e.currentTarget as HTMLInputElement).value)}
                        required
                      />
                    </label>
                    <div class="drawer-form-row">
                      <label class="admin-field">
                        <span>SKU</span>
                        <input
                          type="text"
                          value={editSku}
                          onInput={(e) => setEditSku((e.currentTarget as HTMLInputElement).value)}
                          required
                        />
                      </label>
                      <label class="admin-field">
                        <span>Brand / Manufacturer</span>
                        <select
                          value={editBrand}
                          onChange={(e) => setEditBrand((e.currentTarget as HTMLSelectElement).value)}
                        >
                          {brandOptions.map((b) => (
                            <option key={b} value={b}>{b}</option>
                          ))}
                        </select>
                      </label>
                      <label class="admin-field">
                        <span>Category</span>
                        <select
                          value={String(editCategoryId)}
                          onChange={(e) => {
                            const nextCat = parseInt((e.currentTarget as HTMLSelectElement).value, 10);
                            setEditCategoryId(nextCat);
                            setEditSpecs((prev) => buildSpecsForCategory(nextCat, prev));
                          }}
                        >
                          {categories.map((c) => (
                            <option key={c.id} value={String(c.id)}>{c.name}</option>
                          ))}
                        </select>
                      </label>
                    </div>
                    <div class="drawer-form-row">
                      <label class="admin-field">
                        <span>Price (USD)</span>
                        <input
                          type="number"
                          step="0.01"
                          min="0.01"
                          value={editPriceDollars}
                          onInput={(e) => setEditPriceDollars((e.currentTarget as HTMLInputElement).value)}
                          required
                        />
                      </label>
                      <label class="admin-field">
                        <span>Warranty (months)</span>
                        <input
                          type="number"
                          min="0"
                          max="120"
                          value={editWarranty}
                          onInput={(e) => setEditWarranty((e.currentTarget as HTMLInputElement).value)}
                        />
                      </label>
                      <label class="admin-field">
                        <span>Color</span>
                        <select
                          value={editColor}
                          onChange={(e) => setEditColor((e.currentTarget as HTMLSelectElement).value)}
                        >
                          {prodDetail.colors.map((c) => (
                            <option key={c.name} value={c.name}>{c.name}</option>
                          ))}
                        </select>
                      </label>
                    </div>

                    <label class="admin-field">
                      <span>Search Tags</span>
                      <input
                        type="text"
                        value={editTags}
                        onInput={(e) => setEditTags((e.currentTarget as HTMLInputElement).value)}
                        placeholder="Space-separated keywords..."
                      />
                    </label>

                    {editCatSchema && (
                      <div class="drawer-specs-box">
                        <div class="drawer-specs-title">
                          Technical Specifications ({editCatSchema.name.split(" & ")[0]})
                        </div>
                        <div class="drawer-specs-grid">
                          {editCatSchema.text_facets.map((tf) => {
                            const specKey = tf.path || tf.key;
                            const val = String(editSpecs[specKey] ?? tf.values[0] ?? "");
                            const opts = tf.values.includes(val) || !val ? tf.values : [val, ...tf.values];
                            return (
                              <label key={specKey} class="admin-field">
                                <span>{tf.label}</span>
                                <select
                                  value={val}
                                  onChange={(e) => {
                                    const v = (e.currentTarget as HTMLSelectElement).value;
                                    setEditSpecs((prev) => ({ ...prev, [specKey]: v }));
                                  }}
                                >
                                  {opts.map((opt) => (
                                    <option key={opt} value={opt}>{opt}</option>
                                  ))}
                                </select>
                              </label>
                            );
                          })}
                          {editCatSchema.num_facets.map((nf) => {
                            const specKey = nf.path || nf.key;
                            const val = editSpecs[specKey] ?? nf.min;
                            return (
                              <label key={specKey} class="admin-field">
                                <span>{nf.label} ({nf.unit})</span>
                                <input
                                  type="number"
                                  value={String(val)}
                                  onInput={(e) => {
                                    const parsed = parseInt((e.currentTarget as HTMLInputElement).value, 10);
                                    setEditSpecs((prev) => ({
                                      ...prev,
                                      [specKey]: Number.isNaN(parsed) ? 0 : parsed,
                                    }));
                                  }}
                                />
                              </label>
                            );
                          })}
                        </div>
                        {editCatSchema.bool_facets.length > 0 && (
                          <div class="drawer-bool-row">
                            {editCatSchema.bool_facets.map((bf) => {
                              const specKey = bf.path || bf.key;
                              const checked = Boolean(editSpecs[specKey]);
                              return (
                                <label key={specKey} class="drawer-bool-check">
                                  <input
                                    type="checkbox"
                                    checked={checked}
                                    onChange={(e) => {
                                      const next = (e.currentTarget as HTMLInputElement).checked;
                                      setEditSpecs((prev) => ({ ...prev, [specKey]: next }));
                                    }}
                                  />
                                  <span>{bf.label}</span>
                                </label>
                              );
                            })}
                          </div>
                        )}
                      </div>
                    )}

                    <div class="drawer-form-row">
                      <label class="admin-field">
                        <span>Stock Adjustment (+/-)</span>
                        <input
                          type="number"
                          value={editStockDelta}
                          onInput={(e) => setEditStockDelta((e.currentTarget as HTMLInputElement).value)}
                        />
                      </label>
                      <label class="admin-field">
                        <span>Warehouse</span>
                        <select
                          value={editWarehouse}
                          onChange={(e) => setEditWarehouse(parseInt((e.currentTarget as HTMLSelectElement).value, 10))}
                        >
                          {prodDetail.warehouses.map((w) => (
                            <option key={w.id} value={w.id}>{w.code} ({w.city})</option>
                          ))}
                        </select>
                      </label>
                      <label class="admin-field">
                        <span>Ledger Reason</span>
                        <input
                          type="text"
                          value={editReason}
                          onInput={(e) => setEditReason((e.currentTarget as HTMLInputElement).value)}
                        />
                      </label>
                    </div>

                    <div style={{ display: "flex", gap: "8px", alignItems: "center" }}>
                      <button type="submit" class="btn-primary" disabled={savingProduct}>
                        {savingProduct ? "Saving..." : "Save Changes"}
                      </button>
                      <a
                        href={`/p/${prodDetail.product.id}`}
                        class="btn-outline btn-sm"
                        target="_blank"
                        rel="noreferrer"
                      >
                        View in Storefront ↗
                      </a>
                    </div>
                  </form>

                  {/* Recent Stock Ledger */}
                  <div class="drawer-section">
                    <h4 class="drawer-section-title">Recent Stock Movements ({prodDetail.movements.length})</h4>
                    {prodDetail.movements.length === 0 ? (
                      <p class="muted">No inventory movements recorded yet.</p>
                    ) : (
                      <div class="mini-ledger">
                        {prodDetail.movements.map((m) => (
                          <div key={m.id} class="mini-ledger-row">
                            <span style={{ color: m.delta_qty >= 0 ? "#15803d" : "#dc2626", fontWeight: 700, minWidth: "46px" }}>
                              {m.delta_qty > 0 ? `+${m.delta_qty}` : m.delta_qty}
                            </span>
                            <span class="tier-pill">{m.warehouse_code}</span>
                            <span style={{ flex: 1 }}>
                              {m.reason.replace(/_/g, " ")}
                              {m.ref_order_id > 0 && (
                                <>
                                  {" · "}
                                  <button
                                    type="button"
                                    class="link-btn"
                                    style={{ fontSize: "12px", fontWeight: 600 }}
                                    onClick={() => onOpenOrderDetail(m.ref_order_id)}
                                  >
                                    Order #{m.ref_order_id} →
                                  </button>
                                </>
                              )}
                            </span>
                            <span class="muted">{fmtDateShort(m.created_at_ms)}</span>
                          </div>
                        ))}
                      </div>
                    )}
                  </div>

                  {/* Product Reviews with inline Moderation */}
                  <div class="drawer-section">
                    <h4 class="drawer-section-title">Product Reviews ({prodDetail.reviews.length})</h4>
                    {prodDetail.reviews.length === 0 ? (
                      <p class="muted">No customer reviews for this product.</p>
                    ) : (
                      <div class="drawer-reviews">
                        {prodDetail.reviews.map((rv) => (
                          <div key={rv.id} class="drawer-review-card">
                            <div class="review-head">
                              <div class="review-head-main">
                                <span class="stars">{"★".repeat(rv.rating)}</span>
                                <strong>{rv.title}</strong>
                                <StatusBadge status={rv.status} />
                              </div>
                              <div class="action-btn-group">
                                {rv.status !== "published" && (
                                  <button
                                    type="button"
                                    class="btn-success-soft btn-sm"
                                    onClick={() => void handleModerateReview(rv.id, "published")}
                                  >
                                    Approve
                                  </button>
                                )}
                                {rv.status !== "hidden" && (
                                  <button
                                    type="button"
                                    class="btn-danger-soft btn-sm"
                                    onClick={() => void handleModerateReview(rv.id, "hidden")}
                                  >
                                    Hide
                                  </button>
                                )}
                              </div>
                            </div>
                            <p class="muted" style={{ margin: "4px 0" }}>{rv.body}</p>
                            <div class="muted" style={{ fontSize: "11.5px", display: "flex", alignItems: "center", gap: "6px", flexWrap: "wrap" }}>
                              <button
                                type="button"
                                class="link-btn"
                                style={{ fontSize: "11.5px", fontWeight: 600 }}
                                title="Open customer 360° profile"
                                onClick={() => {
                                  setEditProductId(null);
                                  setCustDrawerTab("orders");
                                  setInspectCustomerId(rv.user_id);
                                }}
                              >
                                {rv.user_name} →
                              </button>
                              {rv.verified_purchase && <span>· Verified Purchase</span>}
                              {rv.created_at_ms > 0 && <span>· {fmtDateShort(rv.created_at_ms)}</span>}
                            </div>
                          </div>
                        ))}
                      </div>
                    )}
                  </div>
                </>
                );
              })()}
            </div>
      </SlideDrawer>

      {/* ==================== CUSTOMER 360° DRAWER ==================== */}
      <SlideDrawer
        open={inspectCustomerId !== null}
        onClose={() => setInspectCustomerId(null)}
        ariaLabel="Customer 360 Profile"
      >
            <div class="admin-drawer-head">
              <div>
                <h2 style={{ margin: 0, fontSize: "17px" }}>
                  {custDetail ? custDetail.customer.name : `Customer #${inspectCustomerId ?? ""}`}
                </h2>
                {custDetail && (
                  <div class="muted" style={{ fontSize: "12px", marginTop: "2px" }}>
                    {custDetail.customer.email} · {custDetail.customer.city},{" "}
                    {custDetail.customer.country} ·{" "}
                    <span class="tier-pill">{fmtStatus(custDetail.customer.loyalty_tier)}</span>
                  </div>
                )}
              </div>
              <button
                type="button"
                class="icon-close-btn"
                aria-label="Close customer profile"
                onClick={() => setInspectCustomerId(null)}
              >
                ×
              </button>
            </div>

            <div class="admin-drawer-body">
              {loadingCustDetail || !custDetail ? (
                <p class="muted">Loading customer history &amp; events...</p>
              ) : (
                <>
                  <div class="drawer-stat-grid drawer-stat-4">
                    <div class="drawer-stat">
                      <span class="muted">Lifetime Spend</span>
                      <strong>{fmtMoney(custDetail.stats.total_spend_cents)}</strong>
                    </div>
                    <div class="drawer-stat">
                      <span class="muted">Orders</span>
                      <strong>{fmtInt(custDetail.stats.active_orders)}</strong>
                      {custDetail.stats.cancelled_orders > 0 && (
                        <span class="muted">{custDetail.stats.cancelled_orders} cancelled</span>
                      )}
                    </div>
                    <div class="drawer-stat">
                      <span class="muted">Avg Order</span>
                      <strong>{fmtMoney(custDetail.stats.aov_cents)}</strong>
                    </div>
                    <div class="drawer-stat">
                      <span class="muted">Tracked Events</span>
                      <strong>{fmtInt(custDetail.stats.events_count)}</strong>
                    </div>
                  </div>

                  <div class="drawer-tabs">
                    <button
                      type="button"
                      class={`drawer-tab${custDrawerTab === "orders" ? " active" : ""}`}
                      onClick={() => setCustDrawerTab("orders")}
                    >
                      Order History ({custDetail.orders.length})
                    </button>
                    <button
                      type="button"
                      class={`drawer-tab${custDrawerTab === "events" ? " active" : ""}`}
                      onClick={() => setCustDrawerTab("events")}
                    >
                      Event Timeline ({custDetail.events.length})
                    </button>
                    <button
                      type="button"
                      class={`drawer-tab${custDrawerTab === "edit" ? " active" : ""}`}
                      onClick={() => setCustDrawerTab("edit")}
                    >
                      Edit Profile
                    </button>
                  </div>

                  {custDrawerTab === "orders" ? (
                    custDetail.orders.length === 0 ? (
                      <p class="muted">This customer has not placed any orders yet.</p>
                    ) : (
                      <div class="cust-orders-list">
                        {custDetail.orders.map((ord) => (
                          <div key={ord.id} class="cust-order-card">
                            <div class="cust-order-head">
                              <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
                                <button
                                  type="button"
                                  class="link-btn"
                                  style={{ fontWeight: 700 }}
                                  onClick={() => onOpenOrderDetail(ord.id)}
                                >
                                  Order #{ord.id}
                                </button>
                                <StatusBadge status={ord.status} />
                                <span class="muted">{fmtDateShort(ord.created_at_ms)}</span>
                              </div>
                              <strong>{fmtMoney(ord.total_cents)}</strong>
                            </div>
                            <div class="cust-order-items">
                              {ord.items.map((it, idx) => (
                                <div key={idx} class="cust-order-item">
                                  <button
                                    type="button"
                                    class="link-btn"
                                    style={{ textAlign: "left" }}
                                    onClick={() => {
                                      setInspectCustomerId(null);
                                      setEditProductId(it.product_id);
                                    }}
                                  >
                                    {it.name}
                                  </button>
                                  <span class="muted">
                                    ×{it.qty} · {fmtMoney(it.line_total_cents)}
                                  </span>
                                </div>
                              ))}
                            </div>
                          </div>
                        ))}
                      </div>
                    )
                  ) : custDrawerTab === "events" ? (
                    custDetail.events.length === 0 ? (
                      <p class="muted">No tracked storefront events for this customer yet.</p>
                    ) : (
                      <div class="event-timeline">
                        {custDetail.events.map((ev) => {
                          const info = describeEvent(ev);
                          return (
                            <div key={ev.id} class="event-tl-row">
                              <span class="event-tl-time">{fmtDateTime(ev.created_at_ms)}</span>
                              <span class={`ev-pill ${info.cls}`}>{info.badge}</span>
                              <span class="event-tl-desc">
                                {info.summary}
                                {ev.order_id > 0 && (
                                  <>
                                    {" · "}
                                    <button
                                      type="button"
                                      class="link-btn"
                                      style={{ fontSize: "12px", fontWeight: 600 }}
                                      onClick={() => onOpenOrderDetail(ev.order_id)}
                                    >
                                      Order #{ev.order_id} →
                                    </button>
                                  </>
                                )}
                                {ev.product_id > 0 && (
                                  <>
                                    {" · "}
                                    <button
                                      type="button"
                                      class="link-btn"
                                      style={{ fontSize: "12px", fontWeight: 600 }}
                                      onClick={() => {
                                        setInspectCustomerId(null);
                                        setEditProductId(ev.product_id);
                                      }}
                                    >
                                      Product #{ev.product_id} →
                                    </button>
                                  </>
                                )}
                                {ev.category_id > 0 && ev.product_id === 0 && ev.order_id === 0 && (
                                  <>
                                    {" · "}
                                    <button
                                      type="button"
                                      class="link-btn"
                                      style={{ fontSize: "12px", fontWeight: 600 }}
                                      onClick={() => {
                                        setInspectCustomerId(null);
                                        onSwitchTab("products", { category: ev.category_id });
                                      }}
                                    >
                                      Category →
                                    </button>
                                  </>
                                )}
                              </span>
                            </div>
                          );
                        })}
                      </div>
                    )
                  ) : (
                    <form class="drawer-form" onSubmit={handleSaveCustomer}>
                      <h4 class="drawer-section-title">Edit Customer Profile</h4>
                      <div class="drawer-form-row drawer-form-row-2">
                        <label class="admin-field">
                          <span>Full Name</span>
                          <input
                            type="text"
                            value={editCustName}
                            onInput={(e) => setEditCustName((e.currentTarget as HTMLInputElement).value)}
                            required
                          />
                        </label>
                        <label class="admin-field">
                          <span>Email</span>
                          <input
                            type="email"
                            value={editCustEmail}
                            onInput={(e) => setEditCustEmail((e.currentTarget as HTMLInputElement).value)}
                            required
                          />
                        </label>
                      </div>
                      <div class="drawer-form-row drawer-form-row-2">
                        <label class="admin-field">
                          <span>City</span>
                          <input
                            type="text"
                            value={editCustCity}
                            onInput={(e) => setEditCustCity((e.currentTarget as HTMLInputElement).value)}
                            required
                          />
                        </label>
                        <label class="admin-field">
                          <span>Country</span>
                          <input
                            type="text"
                            value={editCustCountry}
                            onInput={(e) => setEditCustCountry((e.currentTarget as HTMLInputElement).value)}
                            required
                          />
                        </label>
                      </div>
                      <label class="admin-field">
                        <span>Shipping Address</span>
                        <input
                          type="text"
                          value={editCustAddress}
                          onInput={(e) => setEditCustAddress((e.currentTarget as HTMLInputElement).value)}
                          required
                        />
                      </label>
                      <div class="drawer-form-row">
                        <label class="admin-field">
                          <span>Role</span>
                          <select
                            value={editCustRole}
                            onChange={(e) => setEditCustRole((e.currentTarget as HTMLSelectElement).value)}
                          >
                            <option value="customer">Customer</option>
                            <option value="staff">Staff</option>
                            <option value="admin">Admin</option>
                          </select>
                        </label>
                        <label class="admin-field">
                          <span>Status</span>
                          <select
                            value={editCustStatus}
                            onChange={(e) => setEditCustStatus((e.currentTarget as HTMLSelectElement).value)}
                          >
                            <option value="active">Active</option>
                            <option value="suspended">Suspended</option>
                          </select>
                        </label>
                        <label class="admin-field">
                          <span>Loyalty Tier</span>
                          <select
                            value={editCustTier}
                            onChange={(e) => setEditCustTier((e.currentTarget as HTMLSelectElement).value)}
                          >
                            <option value="bronze">Bronze</option>
                            <option value="silver">Silver</option>
                            <option value="gold">Gold</option>
                            <option value="platinum">Platinum</option>
                          </select>
                        </label>
                      </div>
                      <div>
                        <button type="submit" class="btn-primary" disabled={savingCustomer}>
                          {savingCustomer ? "Saving..." : "Save Customer"}
                        </button>
                      </div>
                    </form>
                  )}
                </>
              )}
            </div>
      </SlideDrawer>
    </section>
  );
}
