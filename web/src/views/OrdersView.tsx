import { useEffect, useRef, useState } from "preact/hooks";
import { apiJson } from "../lib/api";
import { fmtDate, fmtMoney } from "../lib/format";
import type { CustomerSession } from "../lib/types";
import { Pagination } from "../components/Pagination";
import { StatusBadge } from "../components/StatusBadge";

const ORDERS_PAGE_SIZE = 25;

interface UserOrder {
  id: number;
  status: string;
  week: number;
  created_at_ms?: number;
  total_cents: number;
}

interface OrdersListResp {
  orders: UserOrder[];
  total: number;
  has_more: boolean;
  next_cursor: string | null;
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
  const [total, setTotal] = useState(0);
  const [hasMore, setHasMore] = useState(false);
  const [nextCursor, setNextCursor] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [loadingMore, setLoadingMore] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const reqSeqRef = useRef(0);

  const load = async () => {
    const seq = ++reqSeqRef.current;
    setLoading(true);
    setError(null);
    try {
      const data = await apiJson<OrdersListResp>(
        `/api/orders?user_id=${customer.id}&limit=${ORDERS_PAGE_SIZE}`,
      );
      if (seq !== reqSeqRef.current) return;
      setOrders(data.orders || []);
      setTotal(data.total ?? (data.orders?.length || 0));
      setHasMore(Boolean(data.has_more));
      setNextCursor(data.next_cursor || null);
    } catch (err) {
      if (seq !== reqSeqRef.current) return;
      setError(err instanceof Error ? err.message : "Could not load orders");
    } finally {
      if (seq === reqSeqRef.current) setLoading(false);
    }
  };

  const handleLoadMore = async () => {
    if (!hasMore || !nextCursor || loading || loadingMore) return;
    const seq = reqSeqRef.current;
    setLoadingMore(true);
    try {
      const data = await apiJson<OrdersListResp>(
        `/api/orders?user_id=${customer.id}&limit=${ORDERS_PAGE_SIZE}&after=${encodeURIComponent(nextCursor)}`,
      );
      if (seq !== reqSeqRef.current) return;
      const incoming = data.orders || [];
      setOrders((prev) => {
        const seen = new Set(prev.map((o) => o.id));
        const merged = prev.slice();
        for (const o of incoming) {
          if (!seen.has(o.id)) {
            seen.add(o.id);
            merged.push(o);
          }
        }
        return merged;
      });
      setTotal(data.total ?? total);
      setHasMore(Boolean(data.has_more));
      setNextCursor(data.next_cursor || null);
    } catch (err) {
      if (seq !== reqSeqRef.current) return;
      onToast(err instanceof Error ? err.message : "Could not load more orders");
    } finally {
      if (seq === reqSeqRef.current) setLoadingMore(false);
    }
  };

  useEffect(() => {
    void load();
  }, [customer.id, refreshNonce]);

  return (
    <section id="view-orders" class="panel-view">
      <div class="panel-head">
        <div>
          <h1>My Orders</h1>
          <p class="muted">
            Order history, tracking, and details for{" "}
            <strong id="orders-user-label">{customer.name}</strong>. Click any order to inspect items or cancel.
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
          <>
            <div class="table-scroll">
              <table class="data-table">
                <thead>
                  <tr>
                    <th>Order</th>
                    <th>Date</th>
                    <th>Status</th>
                    <th style={{ textAlign: "right" }}>Total</th>
                  </tr>
                </thead>
                <tbody>
                  {orders.map((o) => (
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
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
            <Pagination
              total={total}
              showingCount={orders.length}
              hasMore={hasMore}
              loadingMore={loadingMore}
              pageSize={ORDERS_PAGE_SIZE}
              itemLabel="orders"
              onLoadMore={() => void handleLoadMore()}
            />
          </>
        )}
      </div>
    </section>
  );
}
