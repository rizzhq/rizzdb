import { useEffect, useState } from "preact/hooks";
import { apiJson } from "../lib/api";
import { fmtDate, fmtMoney } from "../lib/format";
import type { CustomerSession } from "../lib/types";
import { StatusBadge } from "../components/StatusBadge";

interface UserOrder {
  id: number;
  status: string;
  week: number;
  created_at_ms?: number;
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
  const [orders, setOrders] = useState<UserOrder[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [confirmCancelId, setConfirmCancelId] = useState<number | null>(null);

  const load = async () => {
    setLoading(true);
    setError(null);
    try {
      const data = await apiJson<{ orders: UserOrder[] }>(
        `/api/orders?user_id=${customer.id}&limit=40`,
      );
      setOrders(data.orders || []);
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
      setConfirmCancelId(null);
      onToast(
        `Order #${orderId} cancelled (${res.stock_restored_units} units returned to inventory).`,
      );
      await load();
    } catch (err) {
      onToast(err instanceof Error ? err.message : "Cancellation failed");
    }
  };

  return (
    <section id="view-orders" class="panel-view">
      <div class="panel-head">
        <div>
          <h1>My Orders</h1>
          <p class="muted">
            Order history, tracking, and self-service cancellation for{" "}
            <strong id="orders-user-label">{customer.name}</strong>.
          </p>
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
            No orders yet for {customer.name}. Add an item to Cart to place one.
          </p>
        ) : (
          <div class="table-scroll">
            <table class="data-table">
              <thead>
                <tr>
                  <th>Order</th>
                  <th>Date</th>
                  <th>Status</th>
                  <th style={{ textAlign: "right" }}>Total</th>
                  <th>Actions</th>
                </tr>
              </thead>
              <tbody>
                {orders.map((o) => {
                  const canCancel = o.status === "paid" || o.status === "pending";
                  const confirming = confirmCancelId === o.id;
                  return (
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
                      </td>
                      <td class="muted">{fmtDate(o.created_at_ms)}</td>
                      <td><StatusBadge status={o.status} /></td>
                      <td style={{ textAlign: "right" }}><strong>{fmtMoney(o.total_cents)}</strong></td>
                      <td onClick={(e) => e.stopPropagation()}>
                        {confirming ? (
                          <div class="order-confirm-bar">
                            <span class="order-confirm-text">Cancel order?</span>
                            <button
                              type="button"
                              class="order-act-btn is-danger-solid"
                              onClick={() => void cancelOrder(o.id)}
                            >
                              Confirm
                            </button>
                            <button
                              type="button"
                              class="order-act-btn is-neutral"
                              onClick={() => setConfirmCancelId(null)}
                            >
                              Back
                            </button>
                          </div>
                        ) : (
                          <div class="action-btn-group">
                            {canCancel ? (
                              <button
                                type="button"
                                class="order-act-btn is-danger"
                                onClick={() => setConfirmCancelId(o.id)}
                              >
                                Cancel Order
                              </button>
                            ) : (
                              <span class="muted" style={{ fontSize: "12px" }}>View details →</span>
                            )}
                          </div>
                        )}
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
