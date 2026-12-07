import type { AdminTab, CategorySchema, StoreFilter } from "./types";

export const ADMIN_TABS: { id: AdminTab; label: string }[] = [
  { id: "dashboard", label: "Dashboard" },
  { id: "products", label: "Products" },
  { id: "orders", label: "Orders" },
  { id: "customers", label: "Customers" },
];

export function makeEmptyFilter(category: number | null = null): StoreFilter {
  return {
    category,
    brands: [],
    colors: [],
    warranties: [],
    in_stock: null,
    min_rating: null,
    min_price: null,
    max_price: null,
    s: { s1: [], s2: [], s3: [], s4: [], s5: [], s6: [] },
    n: { n1: { min: null, max: null }, n2: { min: null, max: null } },
    b: { b1: null, b2: null, b3: null },
    q: "",
    sort: "featured",
    page: 1,
    limit: 24,
  };
}

export function buildStoreApiParams(f: StoreFilter): URLSearchParams {
  const p = new URLSearchParams();
  if (f.category !== null) p.set("category", String(f.category));
  if (f.brands.length) p.set("brand", f.brands.join(","));
  if (f.colors.length) p.set("color", f.colors.join(","));
  if (f.warranties.length) p.set("warranty", f.warranties.join(","));
  if (f.in_stock !== null) p.set("in_stock", String(f.in_stock));
  if (f.min_rating !== null) p.set("min_rating", String(f.min_rating));
  if (f.min_price !== null) p.set("min_price", String(Math.round(f.min_price * 100)));
  if (f.max_price !== null) p.set("max_price", String(Math.round(f.max_price * 100)));
  for (const k of ["s1", "s2", "s3", "s4", "s5", "s6"] as const) {
    if (f.s[k].length) p.set(k, f.s[k].join(","));
  }
  for (const k of ["n1", "n2"] as const) {
    if (f.n[k].min !== null) p.set(`min_${k}`, String(f.n[k].min));
    if (f.n[k].max !== null) p.set(`max_${k}`, String(f.n[k].max));
  }
  for (const k of ["b1", "b2", "b3"] as const) {
    if (f.b[k] !== null) p.set(k, String(f.b[k]));
  }
  if (f.q.trim()) p.set("q", f.q.trim());
  if (f.sort && f.sort !== "featured") p.set("sort", f.sort);
  p.set("page", String(f.page));
  p.set("limit", String(f.limit));
  return p;
}

export function buildStoreUrl(f: StoreFilter, categories: CategorySchema[]): string {
  const sc = f.category !== null ? categories.find((c) => c.id === f.category) : null;
  const basePath = sc ? `/c/${sc.slug}` : "/";
  const p = new URLSearchParams();
  if (f.brands.length) p.set("brand", f.brands.join(","));
  if (f.colors.length) p.set("color", f.colors.join(","));
  if (f.warranties.length) p.set("warranty", f.warranties.join(","));
  if (f.in_stock !== null) p.set("in_stock", String(f.in_stock));
  if (f.min_rating !== null) p.set("min_rating", String(f.min_rating));
  if (f.min_price !== null) p.set("min_price", String(f.min_price));
  if (f.max_price !== null) p.set("max_price", String(f.max_price));
  for (const k of ["s1", "s2", "s3", "s4", "s5", "s6"] as const) {
    if (f.s[k].length) p.set(k, f.s[k].join(","));
  }
  for (const k of ["n1", "n2"] as const) {
    if (f.n[k].min !== null) p.set(`min_${k}`, String(f.n[k].min));
    if (f.n[k].max !== null) p.set(`max_${k}`, String(f.n[k].max));
  }
  for (const k of ["b1", "b2", "b3"] as const) {
    if (f.b[k] !== null) p.set(k, String(f.b[k]));
  }
  if (f.q.trim()) p.set("q", f.q.trim());
  if (f.sort && f.sort !== "featured") p.set("sort", f.sort);
  const qs = p.toString();
  return qs ? `${basePath}?${qs}` : basePath;
}

export interface AdminQueryState {
  window: "24h" | "7d" | "30d";
  q: string;
  category: number | null;
  stock: "all" | "low" | "out";
  status: string;
  role: string;
  online: boolean;
  event: string;
  from_ms: number | null;
  to_ms: number | null;
  after: string;
  before: string;
}

export function makeEmptyAdminQuery(): AdminQueryState {
  return {
    window: "7d",
    q: "",
    category: null,
    stock: "all",
    status: "",
    role: "",
    online: false,
    event: "",
    from_ms: null,
    to_ms: null,
    after: "",
    before: "",
  };
}

export function parseAdminQuery(search: string): AdminQueryState {
  const qs = new URLSearchParams(search);
  const out = makeEmptyAdminQuery();
  const win = qs.get("window");
  if (win === "24h" || win === "7d" || win === "30d") out.window = win;
  out.q = qs.get("q") || "";
  if (qs.get("category")) {
    const cid = parseInt(qs.get("category")!, 10);
    if (!Number.isNaN(cid) && cid > 0) out.category = cid;
  }
  const st = qs.get("stock");
  if (st === "low" || st === "out") out.stock = st;
  out.status = qs.get("status") || "";
  out.role = qs.get("role") || "";
  out.online = qs.get("online") === "1" || qs.get("online") === "true";
  out.event = qs.get("event") || "";
  if (qs.get("from_ms")) {
    const v = parseInt(qs.get("from_ms")!, 10);
    if (!Number.isNaN(v)) out.from_ms = v;
  }
  if (qs.get("to_ms")) {
    const v = parseInt(qs.get("to_ms")!, 10);
    if (!Number.isNaN(v)) out.to_ms = v;
  }
  const after = qs.get("after")?.trim() || "";
  const before = qs.get("before")?.trim() || "";
  if (after) {
    out.after = after;
  } else if (before) {
    out.before = before;
  }
  return out;
}

export function buildAdminUrl(tab: AdminTab, q: Partial<AdminQueryState> = {}): string {
  const base = tab === "dashboard" ? "/admin" : `/admin/${tab}`;
  const p = new URLSearchParams();
  if (tab === "dashboard") {
    if (q.window && q.window !== "7d") p.set("window", q.window);
  } else if (tab === "products") {
    if (q.q?.trim()) p.set("q", q.q.trim());
    if (q.category != null) p.set("category", String(q.category));
    if (q.stock && q.stock !== "all") p.set("stock", q.stock);
    if (q.after) p.set("after", q.after);
    else if (q.before) p.set("before", q.before);
  } else if (tab === "orders") {
    if (q.q?.trim()) p.set("q", q.q.trim());
    if (q.status) p.set("status", q.status);
    if (q.from_ms != null) p.set("from_ms", String(q.from_ms));
    if (q.to_ms != null) p.set("to_ms", String(q.to_ms));
    if (q.after) p.set("after", q.after);
    else if (q.before) p.set("before", q.before);
  } else if (tab === "customers") {
    if (q.q?.trim()) p.set("q", q.q.trim());
    if (q.role) p.set("role", q.role);
    if (q.online) p.set("online", "1");
    if (q.event) p.set("event", q.event);
    if (q.from_ms != null) p.set("from_ms", String(q.from_ms));
    if (q.after) p.set("after", q.after);
    else if (q.before) p.set("before", q.before);
  }
  const s = p.toString();
  return s ? `${base}?${s}` : base;
}

export type ParsedRoute =
  | { view: "store"; filter: StoreFilter }
  | { view: "product"; productId: number }
  | { view: "orders" }
  | { view: "admin"; adminTab: AdminTab; adminQuery: AdminQueryState };

function resolveAdminTab(slug: string): AdminTab {
  switch (slug) {
    case "dashboard":
    case "overview":
    case "analytics":
    case "":
      return "dashboard";
    case "products":
    case "inventory":
    case "reviews":
      return "products";
    case "orders":
    case "logistics":
      return "orders";
    case "customers":
    case "users":
      return "customers";
    default:
      return "dashboard";
  }
}

export function parseRoute(categories: CategorySchema[]): ParsedRoute {
  const path = window.location.pathname;
  const qs = new URLSearchParams(window.location.search);

  if (path === "/analytics") {
    return { view: "admin", adminTab: "dashboard", adminQuery: parseAdminQuery(window.location.search) };
  }
  if (path === "/orders") return { view: "orders" };
  if (path === "/admin" || path.startsWith("/admin/")) {
    const raw = path.slice("/admin".length).replace(/^\/+/, "");
    return {
      view: "admin",
      adminTab: resolveAdminTab(raw),
      adminQuery: parseAdminQuery(window.location.search),
    };
  }
  if (path.startsWith("/p/")) {
    const id = parseInt(path.slice(3), 10);
    if (!Number.isNaN(id) && id > 0) return { view: "product", productId: id };
  }

  const f = makeEmptyFilter();
  if (path.startsWith("/c/")) {
    const slug = path.slice(3).replace(/\/$/, "");
    const cat = categories.find((c) => c.slug === slug);
    if (cat) f.category = cat.id;
  } else if (qs.get("category")) {
    const cid = parseInt(qs.get("category")!, 10);
    if (!Number.isNaN(cid)) f.category = cid;
  }
  const splitCsv = (v: string | null) =>
    v ? v.split(",").map((x) => x.trim()).filter(Boolean) : [];
  f.brands = splitCsv(qs.get("brand"));
  f.colors = splitCsv(qs.get("color"));
  f.warranties = splitCsv(qs.get("warranty")).map((v) => parseInt(v, 10)).filter((v) => !Number.isNaN(v));
  if (qs.get("in_stock") === "true") f.in_stock = true;
  if (qs.get("in_stock") === "false") f.in_stock = false;
  if (qs.get("min_rating")) f.min_rating = parseInt(qs.get("min_rating")!, 10);
  if (qs.get("min_price")) f.min_price = parseFloat(qs.get("min_price")!);
  if (qs.get("max_price")) f.max_price = parseFloat(qs.get("max_price")!);
  for (const k of ["s1", "s2", "s3", "s4", "s5", "s6"] as const) {
    f.s[k] = splitCsv(qs.get(k));
  }
  for (const k of ["n1", "n2"] as const) {
    if (qs.get(`min_${k}`)) f.n[k].min = parseInt(qs.get(`min_${k}`)!, 10);
    if (qs.get(`max_${k}`)) f.n[k].max = parseInt(qs.get(`max_${k}`)!, 10);
  }
  for (const k of ["b1", "b2", "b3"] as const) {
    if (qs.get(k) === "true") f.b[k] = true;
    if (qs.get(k) === "false") f.b[k] = false;
  }
  f.q = qs.get("q") || "";
  f.sort = qs.get("sort") || "featured";
  return { view: "store", filter: f };
}
