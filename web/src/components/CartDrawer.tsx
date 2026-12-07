import { useState } from "preact/hooks";
import { apiJson } from "../lib/api";
import { fmtMoney } from "../lib/format";
import type { CartItem, CustomerSession } from "../lib/types";

export interface CartDrawerProps {
  open: boolean;
  items: CartItem[];
  customer: CustomerSession;
  onClose: () => void;
  onUpdateQty: (productId: number, delta: number) => void;
  onRemoveItem: (productId: number) => void;
  onCheckoutSuccess: (orderId: number) => void;
}

export function CartDrawer({
  open,
  items,
  customer,
  onClose,
  onUpdateQty,
  onRemoveItem,
  onCheckoutSuccess,
}: CartDrawerProps) {
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState<{ kind: "ok" | "err"; text: string } | null>(null);

  if (!open) return null;

  const totalCents = items.reduce((acc, it) => acc + it.price_cents * it.qty, 0);

  const handleCheckout = async () => {
    if (!items.length || busy) return;
    setBusy(true);
    setMsg(null);
    try {
      const res = await apiJson<{ order_id: number; total_cents: number }>("/api/checkout", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          user_id: customer.id,
          items: items.map((i) => ({ product_id: i.id, qty: i.qty })),
        }),
      });
      setMsg({
        kind: "ok",
        text: `Order #${res.order_id} committed (${fmtMoney(res.total_cents)}) via ACID transaction.`,
      });
      onCheckoutSuccess(res.order_id);
    } catch (err) {
      setMsg({
        kind: "err",
        text: err instanceof Error ? err.message : "Checkout failed",
      });
    } finally {
      setBusy(false);
    }
  };

  return (
    <div
      class="modal-backdrop"
      id="cart-drawer"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div class="cart-panel" role="dialog" aria-modal="true">
        <div class="cart-head">
          <h2>Cart</h2>
          <button
            type="button"
            class="modal-close"
            id="btn-close-cart"
            aria-label="Close"
            onClick={onClose}
          >
            ×
          </button>
        </div>

        <div class="cart-items" id="cart-items">
          {items.length === 0 ? (
            <div class="cart-empty">Your cart is empty. Add any in-stock product to test ACID checkout.</div>
          ) : (
            items.map((it) => (
              <div key={it.id} class="cart-item">
                <div class="cart-item-info">
                  <div class="cart-item-name">{it.name}</div>
                  <div class="cart-item-meta">
                    {it.brand} · {fmtMoney(it.price_cents)} each
                  </div>
                </div>
                <div class="cart-qty">
                  <button
                    type="button"
                    class="qty-btn"
                    onClick={() => onUpdateQty(it.id, -1)}
                    aria-label="Decrease quantity"
                  >
                    −
                  </button>
                  <span>{it.qty}</span>
                  <button
                    type="button"
                    class="qty-btn"
                    onClick={() => onUpdateQty(it.id, 1)}
                    aria-label="Increase quantity"
                  >
                    +
                  </button>
                  <button
                    type="button"
                    class="qty-btn"
                    title="Remove"
                    onClick={() => onRemoveItem(it.id)}
                  >
                    ×
                  </button>
                </div>
              </div>
            ))
          )}
        </div>

        <div class="cart-foot">
          <div class="cart-user-row">
            <span class="muted">Signed in as</span>
            <strong id="cart-customer-name">
              {customer.name.includes(`#${customer.id}`)
                ? customer.name
                : `${customer.name} (#${customer.id})`}
            </strong>
          </div>
          <div class="cart-total-row">
            <span>Total</span>
            <strong id="cart-total">{fmtMoney(totalCents)}</strong>
          </div>
          {msg && (
            <div id="checkout-msg" class={`checkout-msg ${msg.kind}`}>
              {msg.text}
            </div>
          )}
          <button
            type="button"
            class="btn-primary btn-block"
            id="btn-checkout"
            disabled={busy || items.length === 0}
            onClick={handleCheckout}
          >
            {busy ? "Committing..." : "Checkout (ACID Transaction)"}
          </button>
        </div>
      </div>
    </div>
  );
}
