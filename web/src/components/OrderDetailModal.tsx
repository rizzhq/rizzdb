import { useEffect, useState } from "preact/hooks";
import { apiJson } from "../lib/api";
import { fmtMoney } from "../lib/format";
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
  };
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

export function OrderDetailModal({
  orderId,
  onClose,
}: {
  orderId: number | null;
  onClose: () => void;
}) {
  const [data, setData] = useState<OrderDetailData | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (orderId === null) {
      setData(null);
      setError(null);
      return;
    }
    let alive = true;
    setData(null);
    setError(null);
    apiJson<OrderDetailData>(`/api/orders/${orderId}`)
      .then((res) => {
        if (alive) setData(res);
      })
      .catch((err) => {
        if (alive) setError(err instanceof Error ? err.message : "Could not load order");
      });
    return () => {
      alive = false;
    };
  }, [orderId]);

  if (orderId === null) return null;

  return (
    <div
      class="modal-backdrop"
      id="order-detail-modal"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div class="detail-modal-panel" role="dialog" aria-modal="true">
        <div class="cart-head">
          <h2 id="order-detail-title">Order #{orderId}</h2>
          <button
            type="button"
            class="modal-close"
            id="btn-close-order-detail"
            aria-label="Close"
            onClick={onClose}
          >
            ×
          </button>
        </div>

        <div class="detail-modal-body" id="order-detail-body">
          {error ? (
            <div class="checkout-msg err">{error}</div>
          ) : !data ? (
            <p class="muted">Loading order details...</p>
          ) : (
            <>
              <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", flexWrap: "wrap", gap: "10px" }}>
                <div>
                  <div style={{ fontSize: "14px" }}>
                    <strong>{data.order.user_name}</strong> ({data.order.user_email}) ·{" "}
                    {data.order.user_city}
                  </div>
                  <div class="muted" style={{ fontSize: "12.5px" }}>
                    Week W{data.order.week} · Total{" "}
                    <strong>{fmtMoney(data.order.total_cents)}</strong>
                  </div>
                </div>
                <StatusBadge status={data.order.status} />
              </div>

              <div>
                <h4 style={{ margin: "0 0 8px", fontSize: "13px" }}>Line Items</h4>
                <div class="table-scroll">
                  <table class="data-table">
                    <thead>
                      <tr>
                        <th>SKU</th>
                        <th>Product</th>
                        <th>Qty</th>
                        <th>Unit</th>
                        <th>Subtotal</th>
                      </tr>
                    </thead>
                    <tbody>
                      {data.items.map((it, idx) => (
                        <tr key={idx}>
                          <td><code>{it.sku}</code></td>
                          <td>{it.product_name}</td>
                          <td>{it.qty}</td>
                          <td>{fmtMoney(it.unit_price_cents)}</td>
                          <td><strong>{fmtMoney(it.line_total_cents)}</strong></td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              </div>

              <div>
                <h4 style={{ margin: "0 0 8px", fontSize: "13px" }}>Logistics &amp; Tracking</h4>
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

              <div>
                <h4 style={{ margin: "0 0 8px", fontSize: "13px" }}>Order Audit Timeline</h4>
                <div class="timeline">
                  {data.events.length === 0 ? (
                    <p class="muted">No events recorded.</p>
                  ) : (
                    data.events.map((ev) => (
                      <div key={ev.id} class="timeline-item">
                        <span class="timeline-dot" />
                        <div>
                          <div>
                            <strong>{ev.from_status ? `${ev.from_status} → ` : ""}{ev.to_status}</strong>{" "}
                            <span class="muted">by {ev.actor}</span>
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
      </div>
    </div>
  );
}
