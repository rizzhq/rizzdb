import { useEffect, useState } from "preact/hooks";
import { apiJson } from "../lib/api";
import { fmtDateTimeShort, fmtMoney, fmtStatus } from "../lib/format";
import { OrderActionButtons } from "./OrderActions";
import { StatusBadge } from "./StatusBadge";

interface OrderDetailData {
  order: {
    id: number;
    user_name: string;
    user_email: string;
    user_city: string;
    status: string;
    total_cents: number;
    week: number;
    created_at_ms?: number;
  };
  allowed_transitions?: string[];
  items: {
    sku: string;
    product_name: string;
    qty: number;
    unit_price_cents: number;
    line_total_cents: number;
  }[];
  shipment: {
    carrier: string;
    tracking_no: string;
    warehouse_code: string;
    warehouse_name: string;
    status: string;
  } | null;
  events: {
    id: number;
    from_status: string;
    to_status: string;
    actor: string;
    note: string;
  }[];
}

function allowedForStatus(status: string): string[] {
  switch (status.toLowerCase()) {
    case "paid":
      return ["packed", "shipped", "cancelled"];
    case "packed":
      return ["shipped", "cancelled"];
    case "shipped":
      return ["delivered", "returned"];
    case "delivered":
      return ["returned"];
    default:
      return [];
  }
}

export function OrderDetailModal({
  orderId,
  allowAdminActions = false,
  onOrderUpdated,
  onToast,
  onClose,
}: {
  orderId: number | null;
  allowAdminActions?: boolean;
  onOrderUpdated?: () => void;
  onToast?: (msg: string) => void;
  onClose: () => void;
}) {
  const [data, setData] = useState<OrderDetailData | null>(null);
  const [error, setError] = useState<string | null>(null);

  const load = async (id: number) => {
    setError(null);
    try {
      const res = await apiJson<OrderDetailData>(`/api/orders/${id}`);
      setData(res);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Could not load order");
    }
  };

  useEffect(() => {
    if (orderId === null) {
      setData(null);
      setError(null);
      return;
    }
    setData(null);
    void load(orderId);
  }, [orderId]);

  useEffect(() => {
    if (orderId === null) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [orderId, onClose]);

  if (orderId === null) return null;

  const transitions = data
    ? data.allowed_transitions || allowedForStatus(data.order.status)
    : [];

  const handleTransition = async (id: number, nextStatus: string) => {
    try {
      const res = await apiJson<{ status: string; tracking_no?: string }>(
        `/api/admin/orders/${id}/status`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ status: nextStatus, actor: "admin" }),
        },
      );
      if (onToast) {
        onToast(
          `Order #${id} → ${fmtStatus(res.status)}${res.tracking_no ? ` (${res.tracking_no})` : ""}.`,
        );
      }
      await load(id);
      if (onOrderUpdated) onOrderUpdated();
    } catch (err) {
      if (onToast) onToast(err instanceof Error ? err.message : "Order update failed");
    }
  };

  return (
    <div
      class="admin-drawer-backdrop"
      id="order-detail-modal"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <aside class="admin-drawer" role="dialog" aria-modal="true" aria-label={`Order #${orderId}`}>
        <div class="admin-drawer-head">
          <div>
            <div style={{ display: "flex", alignItems: "center", gap: "10px" }}>
              <h2 id="order-detail-title" style={{ margin: 0, fontSize: "17px" }}>
                Order #{orderId}
              </h2>
              {data && <StatusBadge status={data.order.status} />}
            </div>
            {data && (
              <div class="muted" style={{ fontSize: "12px", marginTop: "3px" }}>
                <strong>{data.order.user_name}</strong> ({data.order.user_email}) · {data.order.user_city}
                {data.order.created_at_ms ? ` · ${fmtDateTimeShort(data.order.created_at_ms)}` : ""}
              </div>
            )}
          </div>
          <button
            type="button"
            class="icon-close-btn"
            id="btn-close-order-detail"
            aria-label="Close"
            onClick={onClose}
          >
            ×
          </button>
        </div>

        <div class="admin-drawer-body" id="order-detail-body">
          {error ? (
            <div class="checkout-msg err">{error}</div>
          ) : !data ? (
            <p class="muted">Loading order details...</p>
          ) : (
            <>
              <div class="drawer-stat-grid">
                <div class="drawer-stat">
                  <span class="muted">Order Total</span>
                  <strong>{fmtMoney(data.order.total_cents)}</strong>
                </div>
                <div class="drawer-stat">
                  <span class="muted">Items</span>
                  <strong>{data.items.reduce((acc, it) => acc + it.qty, 0)} units</strong>
                </div>
                <div class="drawer-stat">
                  <span class="muted">Placed</span>
                  <strong>{fmtDateTimeShort(data.order.created_at_ms)}</strong>
                </div>
              </div>

              {allowAdminActions && transitions.length > 0 && (
                <div class="drawer-section">
                  <h4 class="drawer-section-title">Update Fulfillment Status</h4>
                  <OrderActionButtons
                    orderId={data.order.id}
                    transitions={transitions}
                    onConfirm={handleTransition}
                  />
                </div>
              )}

              <div class="drawer-section">
                <h4 class="drawer-section-title">Line Items ({data.items.length})</h4>
                <div class="table-wrap">
                  <table class="data-table">
                    <thead>
                      <tr>
                        <th>SKU</th>
                        <th>Product</th>
                        <th style={{ textAlign: "right" }}>Qty</th>
                        <th style={{ textAlign: "right" }}>Unit</th>
                        <th style={{ textAlign: "right" }}>Subtotal</th>
                      </tr>
                    </thead>
                    <tbody>
                      {data.items.map((it, idx) => (
                        <tr key={idx}>
                          <td><code>{it.sku}</code></td>
                          <td>{it.product_name}</td>
                          <td style={{ textAlign: "right" }}>{it.qty}</td>
                          <td style={{ textAlign: "right" }}>{fmtMoney(it.unit_price_cents)}</td>
                          <td style={{ textAlign: "right" }}><strong>{fmtMoney(it.line_total_cents)}</strong></td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              </div>

              <div class="drawer-section">
                <h4 class="drawer-section-title">Logistics &amp; Tracking</h4>
                {data.shipment ? (
                  <div class="admin-mini-card">
                    <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", marginBottom: "6px" }}>
                      <strong>{data.shipment.carrier}</strong>
                      <StatusBadge status={data.shipment.status} />
                    </div>
                    <div class="muted" style={{ fontSize: "12.5px" }}>
                      Tracking: <code>{data.shipment.tracking_no}</code> · Hub:{" "}
                      {data.shipment.warehouse_code} ({data.shipment.warehouse_name})
                    </div>
                  </div>
                ) : (
                  <p class="muted">No shipment dispatched yet.</p>
                )}
              </div>

              <div class="drawer-section">
                <h4 class="drawer-section-title">Order Audit Timeline</h4>
                <div class="timeline">
                  {data.events.length === 0 ? (
                    <p class="muted">No events recorded.</p>
                  ) : (
                    data.events.map((ev) => (
                      <div key={ev.id} class="timeline-item">
                        <span class="timeline-dot" />
                        <div>
                          <div>
                            <strong>
                              {ev.from_status ? `${fmtStatus(ev.from_status)} → ` : ""}
                              {fmtStatus(ev.to_status)}
                            </strong>{" "}
                            <span class="muted">by {fmtStatus(ev.actor)}</span>
                          </div>
                          <div class="muted" style={{ fontSize: "12px" }}>{ev.note}</div>
                        </div>
                      </div>
                    ))
                  )}
                </div>
              </div>
            </>
          )}
        </div>
      </aside>
    </div>
  );
}
