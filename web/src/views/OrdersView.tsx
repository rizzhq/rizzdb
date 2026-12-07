import { useEffect, useState } from "preact/hooks";
import { apiJson } from "../lib/api";
import { fmtMoney } from "../lib/format";
import type { CustomerSession } from "../lib/types";
import { StatusBadge } from "../components/StatusBadge";

interface OrderRow {
  id: number;
  status: string;
  week: number;
  total_cents: number;
}

export interface OrdersViewProps {
  customer: CustomerSession;
  refreshNonce: number;
  onOpenOrderDetail: (orderId: number) => void;
  onToast: (msg: string) => void;
}

export function OrdersView({
  customer,
  refreshNonce,
  onOpenOrderDetail,
  onToast,
}: OrdersViewProps) {
  const [orders, setOrders] = useState<OrderRow[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  const load = async () => {
    setLoading(true);
    setError(null);
    try {
      const res = await apiJson<{ orders: OrderRow[] }>(
        `/api/orders?user_id=${customer.id}&limit=30`,
      );
      setOrders(res.orders || []);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Could not load orders");
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    void load();
  }, [customer.id, refreshNonce]);

  const cancelOrder = async (orderId: number) => {
    try {
      const res = await apiJson<{ stock_restored_units: number }>(
        `/api/orders/${orderId}/cancel`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ user_id: customer.id }),
        },
      );
      onToast(
        `Order #${orderId} cancelled (${res.stock_restored_units} units returned to inventory).`,
      );
      await load();
    } catch (err) {
      onToast(err instanceof Error ? err.message : "Cancellation failed");
    }
  };

  const customerLabel = customer.name.includes(`#${customer.id}`)
    ? customer.name
    : `${customer.name} (#${customer.id})`;

  return (
    <section id="view-orders" class="panel-view">
      <div class="panel-head">
        <div>
          <h1>My Orders</h1>
          <p class="muted">
            Order history, tracking, and self-service cancellation for{" "}
            <strong id="orders-user-label">{customerLabel}</strong>.
          </p>
        </div>
        <div class="orders-controls">
          <button type="button" class="btn-outline" id="btn-refresh-orders" onClick={load}>
            Refresh
          </button>
        </div>
      </div>

      <div class="card" id="orders-list">
        {error ? (
          <div class="empty-state">
            <h3>Could not load orders</h3>
            <p class="muted">{error}</p>
            <button type="button" class="btn-primary" onClick={load}>
              Retry
            </button>
          </div>
        ) : loading ? (
          <p class="muted" style={{ padding: "14px" }}>
            Loading orders...
          </p>
        ) : orders.length === 0 ? (
          <p class="muted" style={{ padding: "14px" }}>
            No orders yet for {customer.name} (#{customer.id}). Add an item to Cart to place one.
          </p>
        ) : (
          <div class="table-scroll">
            <table class="data-table">
              <thead>
                <tr>
                  <th>Order</th>
                  <th>Status</th>
                  <th>Week</th>
                  <th>Total</th>
                  <th>Actions</th>
                </tr>
              </thead>
              <tbody>
                {orders.map((o) => {
                  const canCancel = o.status === "paid" || o.status === "pending";
                  return (
                    <tr key={o.id}>
                      <td><strong>#{o.id}</strong></td>
                      <td><StatusBadge status={o.status} /></td>
                      <td>W{o.week}</td>
                      <td><strong>{fmtMoney(o.total_cents)}</strong></td>
                      <td>
                        <div class="action-group">
                          <button
                            type="button"
                            class="btn-xs"
                            onClick={() => onOpenOrderDetail(o.id)}
                          >
                            Details
                          </button>
                          {canCancel && (
                            <button
                              type="button"
                              class="btn-xs danger"
                              onClick={() => cancelOrder(o.id)}
                            >
                              Cancel
                            </button>
                          )}
                        </div>
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        )}
      </div>
    </section>
  );
}
