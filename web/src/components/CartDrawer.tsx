import { useState } from "preact/hooks";
import { apiJson } from "../lib/api";
import { fmtMoney } from "../lib/format";
import type { CartItem, CustomerSession } from "../lib/types";
import { SlideDrawer } from "./SlideDrawer";

export interface CartDrawerProps {
  open: boolean;
  items: CartItem[];
  customer: CustomerSession;
  onClose: () => void;
  onOpenProduct?: (productId: number) => void;
  onUpdateQty: (productId: number, delta: number) => void;
  onRemoveItem: (productId: number) => void;
  onCheckoutSuccess: (orderId: number) => void;
}

export function CartDrawer({
  open,
  items,
  customer,
  onClose,
  onOpenProduct,
  onUpdateQty,
  onRemoveItem,
  onCheckoutSuccess,
}: CartDrawerProps) {
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState<{ kind: "ok" | "err"; text: string } | null>(null);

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
        text: `Order #${res.order_id} placed (${fmtMoney(res.total_cents)}).`,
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
    <SlideDrawer
      open={open}
      onClose={onClose}
      id="cart-drawer"
      ariaLabel="Shopping Cart"
      backdropClass="modal-backdrop"
      panelClass="cart-panel"
    >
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
            <div class="cart-empty">Your cart is empty. Browse the store to add products.</div>
          ) : (
            items.map((it) => (
              <div key={it.id} class="cart-item">
                <div class="cart-item-info">
                  {onOpenProduct ? (
                    <a
                      href={`/p/${it.id}`}
                      class="cart-item-name link-btn"
                      style={{ textAlign: "left", display: "inline-block" }}
                      onClick={(e) => {
                        if (e.metaKey || e.ctrlKey) return;
                        e.preventDefault();
                        onClose();
                        onOpenProduct(it.id);
                      }}
                    >
                      {it.name}
                    </a>
                  ) : (
                    <div class="cart-item-name">{it.name}</div>
                  )}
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
            <strong id="cart-customer-name">{customer.name}</strong>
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
            {busy ? "Placing order..." : "Place Order"}
          </button>
        </div>
    </SlideDrawer>
  );
}
