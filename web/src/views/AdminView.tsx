import { useEffect, useState } from "preact/hooks";
import { apiJson } from "../lib/api";
import { fmtInt, fmtMoney, fmtShortTime } from "../lib/format";
import type { AdminTab } from "../lib/types";
import { Pagination } from "../components/Pagination";
import { StatusBadge } from "../components/StatusBadge";

const SQL_PRESETS = [
  {
    label: "Top 10 Brands by Revenue",
    sql: "SELECT p.brand, COUNT(oi.id) AS items, SUM(oi.line_total_cents) / 100 AS revenue_usd FROM order_items oi JOIN products p ON p.id = oi.product_id GROUP BY p.brand ORDER BY revenue_usd DESC LIMIT 10",
  },
  {
    label: "Orders by Status",
    sql: "SELECT status, COUNT(*) AS orders, SUM(total_cents) / 100 AS total_usd FROM orders GROUP BY status ORDER BY orders DESC",
  },
  {
    label: "Low Stock SKUs",
    sql: "SELECT id, sku, name, brand, stock, price_cents / 100 AS price_usd FROM products WHERE stock <= 10 ORDER BY stock ASC, id ASC LIMIT 20",
  },
  {
    label: "Recent Product Events",
    sql: "SELECT id, event_type, page_path, session_id, detail_json FROM product_events ORDER BY id DESC LIMIT 20",
  },
];

export interface AdminViewProps {
  tab: AdminTab;
  refreshNonce: number;
  onOpenOrderDetail: (orderId: number) => void;
  onToast: (msg: string) => void;
}

export function AdminView({
  tab,
  refreshNonce,
  onOpenOrderDetail,
  onToast,
}: AdminViewProps) {
  return (
    <section id="view-admin" class="panel-view">
      <div id="admin-content">
        {tab === "overview" && <AdminOverviewTab nonce={refreshNonce} onToast={onToast} />}
        {tab === "analytics" && <AdminAnalyticsTab nonce={refreshNonce} />}
        {tab === "orders" && (
          <AdminOrdersTab
            nonce={refreshNonce}
            onOpenOrderDetail={onOpenOrderDetail}
            onToast={onToast}
          />
        )}
        {tab === "inventory" && <AdminInventoryTab nonce={refreshNonce} onToast={onToast} />}
        {tab === "logistics" && (
          <AdminLogisticsTab
            nonce={refreshNonce}
            onOpenOrderDetail={onOpenOrderDetail}
            onToast={onToast}
          />
        )}
        {tab === "users" && <AdminUsersTab nonce={refreshNonce} onToast={onToast} />}
        {tab === "reviews" && <AdminReviewsTab nonce={refreshNonce} onToast={onToast} />}
        {tab === "sql" && <AdminSqlTab />}
      </div>
    </section>
  );
}

function LoadError({ message, onRetry }: { message: string; onRetry: () => void }) {
  return (
    <div class="empty-state">
      <h3>Could not load this view</h3>
      <p class="muted">{message}</p>
      <button type="button" class="btn-primary" onClick={onRetry}>
        Retry
      </button>
    </div>
  );
}

/* ==================== OVERVIEW ==================== */
function AdminOverviewTab({ nonce, onToast }: { nonce: number; onToast: (m: string) => void }) {
  const [data, setData] = useState<any>(null);
  const [err, setErr] = useState<string | null>(null);

  const load = async () => {
    setErr(null);
    try {
      setData(await apiJson("/api/admin/overview"));
    } catch (e) {
      setErr(e instanceof Error ? e.message : "Load failed");
    }
  };
  useEffect(() => {
    void load();
  }, [nonce]);

  if (err) return <LoadError message={err} onRetry={load} />;
  if (!data) return <p class="muted">Loading live executive overview...</p>;

  const k = data.kpis;
  return (
    <>
      <div class="kpi-grid">
        <div class="kpi-card">
          <div class="kpi-label">Active Revenue</div>
          <div class="kpi-val">{fmtMoney(k.active_revenue_cents)}</div>
          <div class="kpi-sub">{fmtInt(k.total_orders)} total orders</div>
        </div>
        <div class="kpi-card">
          <div class="kpi-label">Pending Fulfillment</div>
          <div class="kpi-val">{fmtInt(k.pending_fulfillment)}</div>
          <div class="kpi-sub">{fmtInt(k.in_transit_shipments)} in transit</div>
        </div>
        <div class="kpi-card">
          <div class="kpi-label">Low Stock SKUs (&le;10)</div>
          <div class="kpi-val">{fmtInt(k.low_stock_skus)}</div>
          <div class="kpi-sub">{data.warehouses.length} fulfillment hubs</div>
        </div>
        <div class="kpi-card">
          <div class="kpi-label">Customers &amp; Reviews</div>
          <div class="kpi-val">{fmtInt(k.total_users)}</div>
          <div class="kpi-sub">
            {Number(k.avg_review_rating ?? 0).toFixed(2)}★ avg · {fmtInt(k.pending_reviews ?? 0)} pending
          </div>
        </div>
      </div>

      <div class="admin-grid-2">
        <div class="card">
          <div class="card-head">
            <h3>Order Pipeline</h3>
            <span class="pill-blue">Live SQL GROUP BY</span>
          </div>
          <div class="table-scroll">
            <table class="data-table">
              <thead>
                <tr>
                  <th>Status</th>
                  <th>Orders</th>
                  <th>Revenue</th>
                </tr>
              </thead>
              <tbody>
                {(data.orders_by_status || []).map((r: any) => (
                  <tr key={r.status}>
                    <td><StatusBadge status={r.status} /></td>
                    <td><strong>{fmtInt(r.orders)}</strong></td>
                    <td>{fmtMoney(r.revenue_cents)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </div>

        <div class="card">
          <div class="card-head">
            <h3>Carrier &amp; Warehouse Fulfillment</h3>
          </div>
          <div class="table-scroll">
            <table class="data-table">
              <thead>
                <tr>
                  <th>Carrier</th>
                  <th>Total</th>
                  <th>In Transit</th>
                  <th>Delivered</th>
                </tr>
              </thead>
              <tbody>
                {(data.carriers || []).map((c: any) => (
                  <tr key={c.carrier}>
                    <td><strong>{c.carrier}</strong></td>
                    <td>{fmtInt(c.total)}</td>
                    <td>{fmtInt(c.in_transit)}</td>
                    <td>{fmtInt(c.delivered)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </div>
      </div>

      <div class="card" style={{ marginTop: "16px" }}>
        <div class="card-head">
          <h3>Low Stock Alerts</h3>
          <span class="pill-blue">stock &le; 10</span>
        </div>
        <div class="table-scroll">
          <table class="data-table">
            <thead>
              <tr>
                <th>SKU</th>
                <th>Product</th>
                <th>Brand</th>
                <th>Stock</th>
                <th>Quick Restock</th>
              </tr>
            </thead>
            <tbody>
              {(data.low_stock_items || []).map((p: any) => (
                <tr key={p.id}>
                  <td><code>{p.sku}</code></td>
                  <td><strong>{p.name}</strong></td>
                  <td>{p.brand}</td>
                  <td><strong style={{ color: "var(--red)" }}>{fmtInt(p.stock)}</strong></td>
                  <td>
                    <button
                      type="button"
                      class="btn-xs ok"
                      onClick={async () => {
                        try {
                          const res = await apiJson<any>("/api/admin/inventory/adjust", {
                            method: "POST",
                            headers: { "Content-Type": "application/json" },
                            body: JSON.stringify({
                              product_id: p.id,
                              warehouse_id: 1,
                              delta_qty: 25,
                              reason: "low_stock_restock",
                            }),
                          });
                          onToast(`Product #${p.id} restocked to ${res.new_stock} units.`);
                          await load();
                        } catch (e) {
                          onToast(e instanceof Error ? e.message : "Restock failed");
                        }
                      }}
                    >
                      +25 units
                    </button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </div>
    </>
  );
}

/* ==================== PRODUCT ANALYTICS ==================== */
function AdminAnalyticsTab({ nonce }: { nonce: number }) {
  const [pa, setPa] = useState<any>(null);
  const [bi, setBi] = useState<any>(null);
  const [err, setErr] = useState<string | null>(null);

  const load = async () => {
    setErr(null);
    try {
      const [pRes, bRes] = await Promise.all([
        apiJson("/api/admin/product-analytics"),
        apiJson("/api/analytics"),
      ]);
      setPa(pRes);
      setBi(bRes);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "Load failed");
    }
  };
  useEffect(() => {
    void load();
  }, [nonce]);

  if (err) return <LoadError message={err} onRetry={load} />;
  if (!pa || !bi) return <p class="muted">Computing live product journey analytics...</p>;

  const k = pa.kpis;
  return (
    <>
      <div class="kpi-grid">
        <div class="kpi-card">
          <div class="kpi-label">Product Events</div>
          <div class="kpi-val">{fmtInt(k.total_events)}</div>
          <div class="kpi-sub">Column-primary `product_events`</div>
        </div>
        <div class="kpi-card">
          <div class="kpi-label">Tracked Sessions</div>
          <div class="kpi-val">{fmtInt(k.unique_sessions)}</div>
          <div class="kpi-sub">Zero-ETL real-time funnel</div>
        </div>
        <div class="kpi-card">
          <div class="kpi-label">Purchases</div>
          <div class="kpi-val">{fmtInt(k.purchases)}</div>
          <div class="kpi-sub">{fmtInt(k.shipped)} shipped · {fmtInt(k.delivered)} delivered</div>
        </div>
        <div class="kpi-card">
          <div class="kpi-label">Catalog Revenue (HTAP)</div>
          <div class="kpi-val">{fmtMoney(bi.kpis?.revenue_cents || 0)}</div>
          <div class="kpi-sub">{fmtInt(bi.kpis?.orders || 0)} orders</div>
        </div>
      </div>

      <div class="card" style={{ marginBottom: "16px" }}>
        <div class="card-head">
          <h3>Storefront &amp; Fulfillment Journey Funnel</h3>
          <span class="pill-blue">Live from RizzDB</span>
        </div>
        <div class="pa-funnel">
          {(pa.journey_funnel || []).map((st: any) => (
            <div key={st.key} class="pa-funnel-row">
              <div class="pa-funnel-meta">
                <strong>{st.stage}</strong>
                <span class="muted">
                  {fmtInt(st.sessions)} sessions · {fmtInt(st.events)} events ({st.pct_of_visits}%)
                </span>
              </div>
              <div class="pa-bar-track">
                <div
                  class="pa-bar-fill"
                  style={{ width: `${Math.max(2, Math.min(100, st.pct_of_visits || 0))}%` }}
                />
              </div>
            </div>
          ))}
        </div>
      </div>

      <div class="admin-grid-3" style={{ marginBottom: "16px" }}>
        <div class="card">
          <div class="card-head"><h3>Top Filters</h3></div>
          <div class="pa-list">
            {(pa.top_filters || []).map((x: any) => (
              <div key={x.label} class="pa-list-row">
                <span>{x.label}</span>
                <strong>{fmtInt(x.count)}</strong>
              </div>
            ))}
          </div>
        </div>
        <div class="card">
          <div class="card-head"><h3>Top Searches</h3></div>
          <div class="pa-list">
            {(pa.top_searches || []).map((x: any) => (
              <div key={x.label} class="pa-list-row">
                <span>{x.label}</span>
                <strong>{fmtInt(x.count)}</strong>
              </div>
            ))}
          </div>
        </div>
        <div class="card">
          <div class="card-head"><h3>Top Sorts</h3></div>
          <div class="pa-list">
            {(pa.top_sorts || []).map((x: any) => (
              <div key={x.label} class="pa-list-row">
                <span>{x.label}</span>
                <strong>{fmtInt(x.count)}</strong>
              </div>
            ))}
          </div>
        </div>
      </div>

      <div class="card">
        <div class="card-head">
          <h3>Recent Live Event Stream</h3>
          <span class="muted">Newest 40 storefront &amp; fulfillment events</span>
        </div>
        <div class="table-scroll">
          <table class="data-table">
            <thead>
              <tr>
                <th>Time</th>
                <th>Event</th>
                <th>Path</th>
                <th>Session</th>
                <th>Detail</th>
              </tr>
            </thead>
            <tbody>
              {(pa.recent_events || []).map((ev: any) => (
                <tr key={ev.id}>
                  <td class="muted">{fmtShortTime(ev.created_at_ms)}</td>
                  <td><StatusBadge status={ev.event_type} /></td>
                  <td><code>{ev.page_path}</code></td>
                  <td class="muted">{ev.session_id}</td>
                  <td><code>{JSON.stringify(ev.detail || {})}</code></td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </div>
    </>
  );
}

/* ==================== ORDERS ==================== */
function AdminOrdersTab({
  nonce,
  onOpenOrderDetail,
  onToast,
}: {
  nonce: number;
  onOpenOrderDetail: (id: number) => void;
  onToast: (m: string) => void;
}) {
  const [status, setStatus] = useState("");
  const [page, setPage] = useState(1);
  const [data, setData] = useState<any>(null);
  const [err, setErr] = useState<string | null>(null);

  const load = async () => {
    setErr(null);
    const qs = new URLSearchParams({ page: String(page), limit: "25" });
    if (status) qs.set("status", status);
    try {
      setData(await apiJson(`/api/admin/orders?${qs.toString()}`));
    } catch (e) {
      setErr(e instanceof Error ? e.message : "Load failed");
    }
  };
  useEffect(() => {
    void load();
  }, [status, page, nonce]);

  if (err) return <LoadError message={err} onRetry={load} />;
  const statuses = ["", "paid", "packed", "shipped", "delivered", "cancelled", "returned"];

  return (
    <>
      <div class="admin-toolbar">
        <div class="admin-pills">
          {statuses.map((st) => (
            <button
              key={st || "all"}
              type="button"
              class={`admin-pill${status === st ? " active" : ""}`}
              onClick={() => {
                setStatus(st);
                setPage(1);
              }}
            >
              {st || "All"}
            </button>
          ))}
        </div>
        {data && <span class="muted" style={{ fontSize: "12.5px" }}>{fmtInt(data.total)} orders</span>}
      </div>

      <div class="card">
        {!data ? (
          <p class="muted" style={{ padding: "14px" }}>Loading orders...</p>
        ) : (
          <>
            <div class="table-scroll">
              <table class="data-table">
                <thead>
                  <tr>
                    <th>Order</th>
                    <th>Customer</th>
                    <th>Status</th>
                    <th>Total</th>
                    <th>Shipment</th>
                    <th>Lifecycle Actions</th>
                  </tr>
                </thead>
                <tbody>
                  {(data.orders || []).map((o: any) => (
                    <tr key={o.id}>
                      <td><strong>#{o.id}</strong></td>
                      <td>
                        {o.user_name}{" "}
                        <span class="muted">(#{o.user_id}, {o.user_city})</span>
                      </td>
                      <td><StatusBadge status={o.status} /></td>
                      <td><strong>{fmtMoney(o.total_cents)}</strong></td>
                      <td>
                        {o.shipment ? (
                          <>
                            <code>{o.shipment.tracking_no}</code> ({o.shipment.carrier})
                          </>
                        ) : (
                          <span class="muted">—</span>
                        )}
                      </td>
                      <td>
                        <div class="action-group">
                          <button
                            type="button"
                            class="btn-xs"
                            onClick={() => onOpenOrderDetail(o.id)}
                          >
                            Details
                          </button>
                          {(o.allowed_transitions || []).map((nxt: string) => (
                            <button
                              key={nxt}
                              type="button"
                              class={nxt === "cancelled" || nxt === "returned" ? "btn-xs danger" : "btn-xs ok"}
                              onClick={async () => {
                                try {
                                  const res = await apiJson<any>(
                                    `/api/admin/orders/${o.id}/transition`,
                                    {
                                      method: "POST",
                                      headers: { "Content-Type": "application/json" },
                                      body: JSON.stringify({
                                        to_status: nxt,
                                        actor: "admin:1",
                                        warehouse_id: 1,
                                        carrier: "DHL Express",
                                      }),
                                    },
                                  );
                                  const extra =
                                    res.stock_restored_units > 0
                                      ? ` (${res.stock_restored_units} units restored)`
                                      : "";
                                  onToast(`Order #${o.id} transitioned to ${nxt}${extra}.`);
                                  await load();
                                } catch (e) {
                                  onToast(e instanceof Error ? e.message : "Transition failed");
                                }
                              }}
                            >
                              {nxt.charAt(0).toUpperCase() + nxt.slice(1)}
                            </button>
                          ))}
                        </div>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
            <Pagination
              page={data.page}
              totalPages={data.total_pages}
              total={data.total}
              showingCount={(data.orders || []).length}
              onPageChange={setPage}
            />
          </>
        )}
      </div>
    </>
  );
}

/* ==================== INVENTORY ==================== */
function AdminInventoryTab({ nonce, onToast }: { nonce: number; onToast: (m: string) => void }) {
  const [lowStock, setLowStock] = useState(false);
  const [page, setPage] = useState(1);
  const [movPage, setMovPage] = useState(1);
  const [data, setData] = useState<any>(null);
  const [err, setErr] = useState<string | null>(null);
  const [pid, setPid] = useState("1");
  const [whId, setWhId] = useState("1");
  const [delta, setDelta] = useState("10");
  const [reason, setReason] = useState("supplier_delivery");

  const load = async () => {
    setErr(null);
    const qs = new URLSearchParams({
      page: String(page),
      limit: "25",
      mov_page: String(movPage),
      mov_limit: "25",
    });
    if (lowStock) qs.set("low_stock", "true");
    try {
      setData(await apiJson(`/api/admin/inventory?${qs.toString()}`));
    } catch (e) {
      setErr(e instanceof Error ? e.message : "Load failed");
    }
  };
  useEffect(() => {
    void load();
  }, [lowStock, page, movPage, nonce]);

  if (err) return <LoadError message={err} onRetry={load} />;
  if (!data) return <p class="muted">Loading inventory ledger...</p>;

  const quickAdjust = async (productId: number, deltaQty: number) => {
    try {
      const res = await apiJson<any>("/api/admin/inventory/adjust", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          product_id: productId,
          warehouse_id: 1,
          delta_qty: deltaQty,
          reason: "quick_adjustment",
        }),
      });
      onToast(`Product #${res.product_id} stock: ${res.new_stock}.`);
      await load();
    } catch (e) {
      onToast(e instanceof Error ? e.message : "Adjustment failed");
    }
  };

  return (
    <>
      <div class="admin-grid-3">
        {(data.warehouses || []).map((w: any) => (
          <div key={w.id} class="admin-mini-card">
            <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
              <span class="admin-mini-code">{w.code}</span>
              <span class="muted" style={{ fontSize: "12px" }}>{w.city}</span>
            </div>
            <div style={{ fontWeight: 600, marginTop: "6px" }}>{w.name}</div>
            <div class="muted" style={{ fontSize: "12px", marginTop: "4px" }}>
              {fmtInt(w.movements)} ledger entries · net <strong>{fmtInt(w.net_units)}</strong> units
            </div>
          </div>
        ))}
      </div>

      <div class="card" style={{ marginBottom: "16px" }}>
        <div class="card-head">
          <h3>Manual Stock Adjustment (ACID Ledger)</h3>
          <span class="pill-blue">products + inventory_movements</span>
        </div>
        <form
          class="admin-form-grid"
          onSubmit={async (e) => {
            e.preventDefault();
            try {
              const res = await apiJson<any>("/api/admin/inventory/adjust", {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({
                  product_id: parseInt(pid, 10),
                  warehouse_id: parseInt(whId, 10),
                  delta_qty: parseInt(delta, 10),
                  reason: reason.trim(),
                }),
              });
              onToast(
                `Product #${res.product_id} stock updated: ${res.previous_stock} -> ${res.new_stock}.`,
              );
              await load();
            } catch (ex) {
              onToast(ex instanceof Error ? ex.message : "Adjustment failed");
            }
          }}
        >
          <label class="admin-field">
            <span>Product ID</span>
            <input type="number" min="1" value={pid} onInput={(e) => setPid((e.currentTarget as HTMLInputElement).value)} required />
          </label>
          <label class="admin-field">
            <span>Warehouse</span>
            <select value={whId} onChange={(e) => setWhId((e.currentTarget as HTMLSelectElement).value)}>
              {(data.warehouses || []).map((w: any) => (
                <option key={w.id} value={w.id}>{w.code} — {w.name}</option>
              ))}
            </select>
          </label>
          <label class="admin-field">
            <span>Delta Qty (+/-)</span>
            <input type="number" value={delta} onInput={(e) => setDelta((e.currentTarget as HTMLInputElement).value)} required />
          </label>
          <label class="admin-field">
            <span>Reason</span>
            <input type="text" value={reason} onInput={(e) => setReason((e.currentTarget as HTMLInputElement).value)} required />
          </label>
          <button type="submit" class="btn-primary">Apply Adjustment</button>
        </form>
      </div>

      <div class="admin-toolbar">
        <div class="admin-pills">
          <button
            type="button"
            class={`admin-pill${!lowStock ? " active" : ""}`}
            onClick={() => {
              setLowStock(false);
              setPage(1);
            }}
          >
            All Stock (Lowest First)
          </button>
          <button
            type="button"
            class={`admin-pill${lowStock ? " active" : ""}`}
            onClick={() => {
              setLowStock(true);
              setPage(1);
            }}
          >
            Low Stock (&le;10)
          </button>
        </div>
      </div>

      <div class="card" style={{ marginBottom: "16px" }}>
        <div class="card-head"><h3>SKU Stock Levels</h3></div>
        <div class="table-scroll">
          <table class="data-table">
            <thead>
              <tr>
                <th>ID</th>
                <th>SKU</th>
                <th>Product</th>
                <th>Price</th>
                <th>Stock</th>
                <th>Adjust</th>
              </tr>
            </thead>
            <tbody>
              {(data.products || []).map((p: any) => (
                <tr key={p.id}>
                  <td>#{p.id}</td>
                  <td><code>{p.sku}</code></td>
                  <td><strong>{p.name}</strong></td>
                  <td>{fmtMoney(p.price_cents)}</td>
                  <td>
                    <strong style={{ color: p.stock <= 10 ? "var(--red)" : "var(--green)" }}>
                      {fmtInt(p.stock)}
                    </strong>
                  </td>
                  <td>
                    <div class="action-group">
                      <button type="button" class="btn-xs ok" onClick={() => quickAdjust(p.id, 20)}>+20</button>
                      <button type="button" class="btn-xs" onClick={() => quickAdjust(p.id, -5)}>-5</button>
                    </div>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        <Pagination
          page={data.page}
          totalPages={data.total_pages}
          total={data.total}
          showingCount={(data.products || []).length}
          onPageChange={setPage}
        />
      </div>

      <div class="card">
        <div class="card-head"><h3>Recent Inventory Movement Ledger</h3></div>
        <div class="table-scroll">
          <table class="data-table">
            <thead>
              <tr>
                <th>ID</th>
                <th>Hub</th>
                <th>Product</th>
                <th>Delta</th>
                <th>Reason</th>
                <th>Order</th>
              </tr>
            </thead>
            <tbody>
              {(data.movements || []).map((m: any) => (
                <tr key={m.id}>
                  <td>#{m.id}</td>
                  <td><span class="admin-mini-code">{m.warehouse_code}</span></td>
                  <td><code>{m.sku}</code> {m.product_name}</td>
                  <td>
                    <strong style={{ color: m.delta_qty >= 0 ? "var(--green)" : "var(--red)" }}>
                      {m.delta_qty >= 0 ? `+${m.delta_qty}` : m.delta_qty}
                    </strong>
                  </td>
                  <td>{m.reason}</td>
                  <td>{m.ref_order_id ? `#${m.ref_order_id}` : "—"}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        <Pagination
          page={data.mov_page}
          totalPages={data.mov_total_pages}
          total={data.mov_total}
          showingCount={(data.movements || []).length}
          onPageChange={setMovPage}
        />
      </div>
    </>
  );
}

/* ==================== LOGISTICS ==================== */
function AdminLogisticsTab({
  nonce,
  onOpenOrderDetail,
  onToast,
}: {
  nonce: number;
  onOpenOrderDetail: (id: number) => void;
  onToast: (m: string) => void;
}) {
  const [status, setStatus] = useState("");
  const [page, setPage] = useState(1);
  const [data, setData] = useState<any>(null);
  const [err, setErr] = useState<string | null>(null);

  const load = async () => {
    setErr(null);
    const qs = new URLSearchParams({ page: String(page), limit: "25" });
    if (status) qs.set("status", status);
    try {
      setData(await apiJson(`/api/admin/shipments?${qs.toString()}`));
    } catch (e) {
      setErr(e instanceof Error ? e.message : "Load failed");
    }
  };
  useEffect(() => {
    void load();
  }, [status, page, nonce]);

  if (err) return <LoadError message={err} onRetry={load} />;
  const statuses = ["", "label_created", "in_transit", "out_for_delivery", "delivered", "exception"];

  const updateShipment = async (sid: number, st: string) => {
    try {
      const res = await apiJson<any>(`/api/admin/shipments/${sid}/status`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ status: st, actor: "logistics-hub" }),
      });
      onToast(`Shipment #${sid} -> ${st} (Order #${res.order_id}: ${res.order_status}).`);
      await load();
    } catch (e) {
      onToast(e instanceof Error ? e.message : "Update failed");
    }
  };

  return (
    <>
      <div class="admin-toolbar">
        <div class="admin-pills">
          {statuses.map((st) => (
            <button
              key={st || "all"}
              type="button"
              class={`admin-pill${status === st ? " active" : ""}`}
              onClick={() => {
                setStatus(st);
                setPage(1);
              }}
            >
              {st ? st.replace(/_/g, " ") : "All"}
            </button>
          ))}
        </div>
      </div>

      <div class="card">
        {!data ? (
          <p class="muted" style={{ padding: "14px" }}>Loading shipments...</p>
        ) : (
          <>
            <div class="table-scroll">
              <table class="data-table">
                <thead>
                  <tr>
                    <th>Shipment</th>
                    <th>Order</th>
                    <th>Hub</th>
                    <th>Carrier</th>
                    <th>Tracking</th>
                    <th>Shipment Status</th>
                    <th>Order Status</th>
                    <th>Actions</th>
                  </tr>
                </thead>
                <tbody>
                  {(data.shipments || []).map((s: any) => (
                    <tr key={s.id}>
                      <td><strong>#{s.id}</strong></td>
                      <td>
                        <button type="button" class="btn-xs" onClick={() => onOpenOrderDetail(s.order_id)}>
                          Order #{s.order_id}
                        </button>
                      </td>
                      <td><span class="admin-mini-code">{s.warehouse_code}</span></td>
                      <td>{s.carrier}</td>
                      <td><code>{s.tracking_no}</code></td>
                      <td><StatusBadge status={s.status} /></td>
                      <td><StatusBadge status={s.order_status} /></td>
                      <td>
                        <div class="action-group">
                          {s.status === "label_created" && (
                            <button type="button" class="btn-xs ok" onClick={() => updateShipment(s.id, "in_transit")}>
                              Dispatch
                            </button>
                          )}
                          {s.status === "in_transit" && (
                            <button type="button" class="btn-xs" onClick={() => updateShipment(s.id, "out_for_delivery")}>
                              Out for Delivery
                            </button>
                          )}
                          {s.status !== "delivered" ? (
                            <button type="button" class="btn-xs ok" onClick={() => updateShipment(s.id, "delivered")}>
                              Mark Delivered
                            </button>
                          ) : (
                            <span class="muted">Complete</span>
                          )}
                        </div>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
            <Pagination
              page={data.page}
              totalPages={data.total_pages}
              total={data.total}
              showingCount={(data.shipments || []).length}
              onPageChange={setPage}
            />
          </>
        )}
      </div>
    </>
  );
}

/* ==================== USERS ==================== */
function AdminUsersTab({ nonce, onToast }: { nonce: number; onToast: (m: string) => void }) {
  const [roleFilter, setRoleFilter] = useState("");
  const [searchInput, setSearchInput] = useState("");
  const [searchApplied, setSearchApplied] = useState("");
  const [page, setPage] = useState(1);
  const [data, setData] = useState<any>(null);
  const [err, setErr] = useState<string | null>(null);
  const [drafts, setDrafts] = useState<Record<number, { role: string; status: string }>>({});

  const load = async () => {
    setErr(null);
    const qs = new URLSearchParams({ page: String(page), limit: "25" });
    if (roleFilter) qs.set("role", roleFilter);
    if (searchApplied) qs.set("q", searchApplied);
    try {
      const res = await apiJson<any>(`/api/admin/users?${qs.toString()}`);
      setData(res);
      setDrafts({});
    } catch (e) {
      setErr(e instanceof Error ? e.message : "Load failed");
    }
  };
  useEffect(() => {
    void load();
  }, [roleFilter, searchApplied, page, nonce]);

  if (err) return <LoadError message={err} onRetry={load} />;

  return (
    <>
      <div class="admin-toolbar">
        <div class="admin-pills">
          {["", "admin", "staff", "customer"].map((r) => (
            <button
              key={r || "all"}
              type="button"
              class={`admin-pill${roleFilter === r ? " active" : ""}`}
              onClick={() => {
                setRoleFilter(r);
                setPage(1);
              }}
            >
              {r || "All roles"}
            </button>
          ))}
        </div>
        <form
          style={{ display: "flex", gap: "6px" }}
          onSubmit={(e) => {
            e.preventDefault();
            setSearchApplied(searchInput.trim());
            setPage(1);
          }}
        >
          <input
            class="admin-inline-select"
            style={{ width: "200px", padding: "6px 10px" }}
            placeholder="Search ID, name, city..."
            value={searchInput}
            onInput={(e) => setSearchInput((e.currentTarget as HTMLInputElement).value)}
          />
          <button type="submit" class="btn-xs">Filter</button>
        </form>
      </div>

      <div class="card">
        {!data ? (
          <p class="muted" style={{ padding: "14px" }}>Loading accounts...</p>
        ) : (
          <>
            <div class="table-scroll">
              <table class="data-table">
                <thead>
                  <tr>
                    <th>ID</th>
                    <th>Account</th>
                    <th>Location</th>
                    <th>Tier</th>
                    <th>Lifetime Orders</th>
                    <th>Role</th>
                    <th>Status</th>
                    <th />
                  </tr>
                </thead>
                <tbody>
                  {(data.users || []).map((u: any) => {
                    const cur = drafts[u.id] || { role: u.role, status: u.status };
                    return (
                      <tr key={u.id}>
                        <td><strong>#{u.id}</strong></td>
                        <td>
                          <div><strong>{u.name}</strong></div>
                          <div class="muted" style={{ fontSize: "12px" }}>{u.email}</div>
                        </td>
                        <td>{u.city}, {u.country}</td>
                        <td><StatusBadge status={u.loyalty_tier} /></td>
                        <td>
                          {fmtInt(u.order_count)} · <strong>{fmtMoney(u.lifetime_spend_cents)}</strong>
                        </td>
                        <td>
                          <select
                            class="admin-inline-select"
                            value={cur.role}
                            onChange={(e) =>
                              setDrafts((d) => ({
                                ...d,
                                [u.id]: { ...cur, role: (e.currentTarget as HTMLSelectElement).value },
                              }))
                            }
                          >
                            {["customer", "staff", "admin"].map((r) => (
                              <option key={r} value={r}>{r}</option>
                            ))}
                          </select>
                        </td>
                        <td>
                          <select
                            class="admin-inline-select"
                            value={cur.status}
                            onChange={(e) =>
                              setDrafts((d) => ({
                                ...d,
                                [u.id]: { ...cur, status: (e.currentTarget as HTMLSelectElement).value },
                              }))
                            }
                          >
                            {["active", "suspended"].map((s) => (
                              <option key={s} value={s}>{s}</option>
                            ))}
                          </select>
                        </td>
                        <td>
                          <button
                            type="button"
                            class="btn-xs ok"
                            onClick={async () => {
                              try {
                                await apiJson(`/api/admin/users/${u.id}/update`, {
                                  method: "POST",
                                  headers: { "Content-Type": "application/json" },
                                  body: JSON.stringify(cur),
                                });
                                onToast(`Account #${u.id} updated (${cur.role}, ${cur.status}).`);
                                await load();
                              } catch (e) {
                                onToast(e instanceof Error ? e.message : "Update failed");
                              }
                            }}
                          >
                            Save
                          </button>
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
            <Pagination
              page={data.page}
              totalPages={data.total_pages}
              total={data.total}
              showingCount={(data.users || []).length}
              onPageChange={setPage}
            />
          </>
        )}
      </div>
    </>
  );
}

/* ==================== REVIEWS ==================== */
function AdminReviewsTab({ nonce, onToast }: { nonce: number; onToast: (m: string) => void }) {
  const [status, setStatus] = useState("");
  const [page, setPage] = useState(1);
  const [data, setData] = useState<any>(null);
  const [err, setErr] = useState<string | null>(null);

  const load = async () => {
    setErr(null);
    const qs = new URLSearchParams({ page: String(page), limit: "25" });
    if (status) qs.set("status", status);
    try {
      setData(await apiJson(`/api/admin/reviews?${qs.toString()}`));
    } catch (e) {
      setErr(e instanceof Error ? e.message : "Load failed");
    }
  };
  useEffect(() => {
    void load();
  }, [status, page, nonce]);

  if (err) return <LoadError message={err} onRetry={load} />;

  const moderate = async (rid: number, newStatus: string) => {
    try {
      const res = await apiJson<any>(`/api/admin/reviews/${rid}/moderate`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ status: newStatus }),
      });
      onToast(
        `Review #${rid} set to ${newStatus} (product rating ${(res.new_rating_tenths / 10).toFixed(1)}★).`,
      );
      await load();
    } catch (e) {
      onToast(e instanceof Error ? e.message : "Moderation failed");
    }
  };

  return (
    <>
      <div class="admin-toolbar">
        <div class="admin-pills">
          {["", "pending", "published", "hidden"].map((st) => (
            <button
              key={st || "all"}
              type="button"
              class={`admin-pill${status === st ? " active" : ""}`}
              onClick={() => {
                setStatus(st);
                setPage(1);
              }}
            >
              {st || "All"}
            </button>
          ))}
        </div>
      </div>

      <div class="card">
        {!data ? (
          <p class="muted" style={{ padding: "14px" }}>Loading reviews...</p>
        ) : (
          <>
            <div class="table-scroll">
              <table class="data-table">
                <thead>
                  <tr>
                    <th>ID</th>
                    <th>Product</th>
                    <th>Rating</th>
                    <th>Review</th>
                    <th>Author</th>
                    <th>Status</th>
                    <th>Moderation</th>
                  </tr>
                </thead>
                <tbody>
                  {(data.reviews || []).map((r: any) => (
                    <tr key={r.id}>
                      <td>#{r.id}</td>
                      <td>
                        <code>{r.sku}</code>
                        <div style={{ fontSize: "12px" }} class="muted">{r.product_name}</div>
                      </td>
                      <td><span class="stars">{"★".repeat(r.rating)}</span></td>
                      <td>
                        <strong>{r.title}</strong>
                        <div class="muted" style={{ fontSize: "12px" }}>{r.body}</div>
                      </td>
                      <td>
                        {r.user_name}
                        {r.verified_purchase && (
                          <> <span class="verified-pill">Verified</span></>
                        )}
                      </td>
                      <td><StatusBadge status={r.status} /></td>
                      <td>
                        <div class="action-group">
                          {r.status !== "published" && (
                            <button type="button" class="btn-xs ok" onClick={() => moderate(r.id, "published")}>
                              Approve
                            </button>
                          )}
                          {r.status !== "hidden" && (
                            <button type="button" class="btn-xs danger" onClick={() => moderate(r.id, "hidden")}>
                              Hide
                            </button>
                          )}
                        </div>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
            <Pagination
              page={data.page}
              totalPages={data.total_pages}
              total={data.total}
              showingCount={(data.reviews || []).length}
              onPageChange={setPage}
            />
          </>
        )}
      </div>
    </>
  );
}

/* ==================== SQL PLAYGROUND ==================== */
function AdminSqlTab() {
  const [sql, setSql] = useState(SQL_PRESETS[0].sql);
  const [result, setResult] = useState<any>(null);
  const [err, setErr] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const run = async (queryText = sql) => {
    setBusy(true);
    setErr(null);
    try {
      setResult(
        await apiJson("/api/sql", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ sql: queryText }),
        }),
      );
    } catch (e) {
      setErr(e instanceof Error ? e.message : "Query failed");
      setResult(null);
    } finally {
      setBusy(false);
    }
  };

  useEffect(() => {
    void run(SQL_PRESETS[0].sql);
  }, []);

  return (
    <div class="card">
      <div class="card-head">
        <h3>Read-Only SQL Playground</h3>
        <span class="pill-blue">Live RizzDB Execution</span>
      </div>
      <div class="sql-presets">
        {SQL_PRESETS.map((p) => (
          <button
            key={p.label}
            type="button"
            class="admin-pill"
            onClick={() => {
              setSql(p.sql);
              void run(p.sql);
            }}
          >
            {p.label}
          </button>
        ))}
      </div>
      <textarea
        class="sql-editor"
        rows={4}
        value={sql}
        onInput={(e) => setSql((e.currentTarget as HTMLTextAreaElement).value)}
        onKeyDown={(e) => {
          if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
            e.preventDefault();
            void run();
          }
        }}
      />
      <div style={{ display: "flex", alignItems: "center", gap: "12px", margin: "10px 0 14px" }}>
        <button type="button" class="btn-primary" disabled={busy} onClick={() => run()}>
          {busy ? "Running..." : "Run Query (Ctrl+Enter)"}
        </button>
        {result && (
          <span class="muted" style={{ fontSize: "12.5px" }}>
            {result.rows?.length || 0} rows · {Number(result.elapsed_ms || 0).toFixed(2)} ms
            {result.plan ? ` · ${result.plan}` : ""}
          </span>
        )}
      </div>
      {err && <div class="checkout-msg err">{err}</div>}
      {result && result.columns && (
        <div class="table-scroll">
          <table class="data-table">
            <thead>
              <tr>
                {result.columns.map((c: string) => (
                  <th key={c}>{c}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {(result.rows || []).map((row: unknown[], idx: number) => (
                <tr key={idx}>
                  {row.map((cell, ci) => (
                    <td key={ci}>
                      {cell === null ? <span class="muted">NULL</span> : String(cell)}
                    </td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}
