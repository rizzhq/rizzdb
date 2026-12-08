import { useEffect, useRef, useState } from "preact/hooks";
import { Pagination } from "../components/Pagination";
import { ProductIllustration } from "../components/ProductIllustration";
import { apiJson } from "../lib/api";
import { fmtInt, fmtMoney } from "../lib/format";
import type { CustomerSession, Product } from "../lib/types";

const REVIEWS_PAGE_SIZE = 20;

interface ProductReview {
  id: number;
  user_name: string;
  user_city: string;
  rating: number;
  title: string;
  body: string;
  verified_purchase: boolean;
}

interface ProductDetailResp {
  product: Product;
  related: Product[];
}

interface ReviewsResp {
  total?: number;
  count: number;
  avg_rating: number;
  has_more?: boolean;
  next_cursor?: string | null;
  reviews: ProductReview[];
}

export interface ProductDetailViewProps {
  productId: number;
  customer: CustomerSession;
  onBackToStore: (categoryId?: number | null) => void;
  onOpenProduct: (id: number) => void;
  onAddToCart: (p: Product) => void;
  onToast: (msg: string) => void;
}

export function ProductDetailView({
  productId,
  customer,
  onBackToStore,
  onOpenProduct,
  onAddToCart,
  onToast,
}: ProductDetailViewProps) {
  const [detail, setDetail] = useState<ProductDetailResp | null>(null);
  const [reviews, setReviews] = useState<ReviewsResp | null>(null);
  const [loadingMoreReviews, setLoadingMoreReviews] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [rating, setRating] = useState(5);
  const [title, setTitle] = useState("");
  const [body, setBody] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const reqSeqRef = useRef(0);

  const load = async () => {
    const seq = ++reqSeqRef.current;
    setError(null);
    setLoadingMoreReviews(false);
    try {
      const [d, r] = await Promise.all([
        apiJson<ProductDetailResp>(`/api/products/${productId}?user_id=${customer.id}`),
        apiJson<ReviewsResp>(`/api/products/${productId}/reviews?limit=${REVIEWS_PAGE_SIZE}`).catch(() => ({
          total: 0,
          count: 0,
          avg_rating: 0,
          has_more: false,
          next_cursor: null,
          reviews: [],
        })),
      ]);
      if (seq !== reqSeqRef.current) return;
      setDetail(d);
      setReviews(r);
    } catch (err) {
      if (seq !== reqSeqRef.current) return;
      setError(err instanceof Error ? err.message : "Could not load product");
    }
  };

  const handleLoadMoreReviews = async () => {
    if (!reviews?.has_more || !reviews.next_cursor || loadingMoreReviews) return;
    const seq = reqSeqRef.current;
    setLoadingMoreReviews(true);
    try {
      const next = await apiJson<ReviewsResp>(
        `/api/products/${productId}/reviews?limit=${REVIEWS_PAGE_SIZE}&after=${encodeURIComponent(reviews.next_cursor)}`,
      );
      if (seq !== reqSeqRef.current) return;
      setReviews((prev) => {
        if (!prev) return next;
        const seen = new Set(prev.reviews.map((rv) => rv.id));
        const merged = prev.reviews.slice();
        for (const rv of next.reviews || []) {
          if (!seen.has(rv.id)) {
            seen.add(rv.id);
            merged.push(rv);
          }
        }
        return {
          ...next,
          reviews: merged,
        };
      });
    } catch (err) {
      if (seq !== reqSeqRef.current) return;
      onToast(err instanceof Error ? err.message : "Could not load more reviews");
    } finally {
      if (seq === reqSeqRef.current) setLoadingMoreReviews(false);
    }
  };

  useEffect(() => {
    setDetail(null);
    setReviews(null);
    void load();
  }, [productId, customer.id]);

  const handleSubmitReview = async (e: Event) => {
    e.preventDefault();
    if (!title.trim() || !body.trim() || submitting) return;
    setSubmitting(true);
    try {
      const res = await apiJson<{ new_rating_tenths: number }>(
        `/api/products/${productId}/reviews`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            user_id: customer.id,
            rating,
            title: title.trim(),
            body: body.trim(),
          }),
        },
      );
      setTitle("");
      setBody("");
      onToast(
        `Review published — product rating updated to ${(res.new_rating_tenths / 10).toFixed(1)}★.`,
      );
      await load();
    } catch (err) {
      onToast(err instanceof Error ? err.message : "Could not submit review");
    } finally {
      setSubmitting(false);
    }
  };

  if (error) {
    return (
      <section class="panel-view">
        <div class="empty-state">
          <h3>Could not load product</h3>
          <p class="muted">{error}</p>
          <button type="button" class="btn-primary" onClick={() => onBackToStore(null)}>
            Back to Store
          </button>
        </div>
      </section>
    );
  }

  if (!detail) {
    return (
      <section class="panel-view">
        <p class="muted">Loading product details...</p>
      </section>
    );
  }

  const p = detail.product;

  return (
    <section id="view-product" class="pdp-view">
      <div class="pdp-breadcrumb">
        <button type="button" class="link-btn" onClick={() => onBackToStore(null)}>
          All Products
        </button>
        <span>/</span>
        <button type="button" class="link-btn" onClick={() => onBackToStore(p.category_id)}>
          {p.category_name}
        </button>
        <span>/</span>
        <span class="muted">{p.sku}</span>
      </div>

      <div class="pdp-hero card">
        <div class="pdp-visual">
          <ProductIllustration
            categoryId={p.category_id}
            categorySlug={p.category_name}
            colorHex={p.color_hex}
            size="pdp"
          />
          <div class="muted" style={{ marginTop: "12px", fontSize: "12.5px" }}>
            {p.color} · <code>{p.sku}</code>
          </div>
        </div>

        <div class="pdp-info">
          <div class="pdp-brand-row">
            <span class="pill-blue">{p.brand}</span>
            <span class="stars">★ {(p.rating_tenths / 10).toFixed(1)}</span>
            <span class="muted">{reviews?.count || 0} reviews</span>
          </div>
          <h1 style={{ margin: "10px 0 8px", fontSize: "24px" }}>{p.name}</h1>
          <div class="pdp-price-row">
            <strong style={{ fontSize: "26px" }}>{fmtMoney(p.price_cents)}</strong>
            <span class={`st-badge ${p.in_stock ? "st-delivered" : "st-cancelled"}`}>
              {p.in_stock ? `${fmtInt(p.stock)} in stock` : "Out of stock"}
            </span>
          </div>
          {p.warranty_months != null && (
            <p class="muted" style={{ margin: "8px 0 16px" }}>
              Includes {p.warranty_months}-month manufacturer warranty · Fast tracked dispatch.
            </p>
          )}
          <div style={{ display: "flex", gap: "10px" }}>
            <button
              type="button"
              class="btn-primary"
              disabled={!p.in_stock}
              onClick={() => onAddToCart(p)}
            >
              {p.in_stock ? "Add to Cart" : "Sold Out"}
            </button>
            <button
              type="button"
              class="btn-outline"
              onClick={() => onBackToStore(p.category_id)}
            >
              More in {p.category_name.split(" & ")[0]}
            </button>
          </div>
        </div>
      </div>

      {p.specs && p.specs.length > 0 && (
        <div class="card" style={{ marginTop: "18px" }}>
          <div class="card-head">
            <h3>Technical Specifications</h3>
          </div>
          <div class="pdp-specs-grid">
            {p.specs.map((s, idx) => (
              <div key={idx} class="pdp-spec-item">
                <span class="muted">{s.label}</span>
                <strong>{s.value}</strong>
              </div>
            ))}
          </div>
        </div>
      )}

      {/* Customer Reviews */}
      <div class="card pdp-section">
        <div class="card-head">
          <h3>Customer Reviews ({reviews?.count || 0})</h3>
          {reviews && reviews.count > 0 && (
            <span class="stars">Average {Number(reviews.avg_rating || 0).toFixed(1)}★</span>
          )}
        </div>

        <form class="review-form" onSubmit={handleSubmitReview}>
          <strong style={{ fontSize: "13px" }}>
            Write a Review ({customer.name})
          </strong>
          <div class="review-form-row">
            <select
              value={rating}
              onChange={(e) => setRating(parseInt((e.currentTarget as HTMLSelectElement).value, 10))}
            >
              {[5, 4, 3, 2, 1].map((r) => (
                <option key={r} value={r}>
                  {"★".repeat(r)} ({r})
                </option>
              ))}
            </select>
            <input
              type="text"
              placeholder="Summary headline..."
              value={title}
              onInput={(e) => setTitle((e.currentTarget as HTMLInputElement).value)}
              required
            />
          </div>
          <textarea
            rows={2}
            placeholder="Share your experience with this product..."
            value={body}
            onInput={(e) => setBody((e.currentTarget as HTMLTextAreaElement).value)}
            required
          />
          <div>
            <button type="submit" class="btn-primary" disabled={submitting}>
              {submitting ? "Submitting..." : "Submit Review"}
            </button>
          </div>
        </form>

        <div class="review-list">
          {!reviews || reviews.reviews.length === 0 ? (
            <p class="muted" style={{ padding: "12px 0" }}>
              No published reviews yet — be the first to review this item.
            </p>
          ) : (
            reviews.reviews.map((rv) => (
              <div key={rv.id} class="review-item">
                <div class="review-head">
                  <div class="review-head-main">
                    <span class="stars">{"★".repeat(rv.rating)}</span>
                    <strong>{rv.title}</strong>
                  </div>
                  {rv.verified_purchase && <span class="verified-pill">Verified Purchase</span>}
                </div>
                <p class="review-body">{rv.body}</p>
                <div class="muted" style={{ fontSize: "12px" }}>
                  {rv.user_name} · {rv.user_city}
                </div>
              </div>
            ))
          )}
        </div>
        {reviews && reviews.count > 0 && (
          <Pagination
            total={reviews.total ?? reviews.count}
            showingCount={reviews.reviews.length}
            hasMore={Boolean(reviews.has_more)}
            loadingMore={loadingMoreReviews}
            pageSize={REVIEWS_PAGE_SIZE}
            itemLabel="reviews"
            onLoadMore={() => void handleLoadMoreReviews()}
          />
        )}
      </div>

      {/* Related products */}
      {detail.related && detail.related.length > 0 && (
        <div style={{ marginTop: "22px" }}>
          <h3 style={{ margin: "0 0 12px" }}>Related Products</h3>
          <div class="product-grid">
            {detail.related.slice(0, 4).map((rp) => (
              <article key={rp.id} class="p-card">
                <a
                  href={`/p/${rp.id}`}
                  class="p-card-link"
                  onClick={(e) => {
                    if (e.metaKey || e.ctrlKey) return;
                    e.preventDefault();
                    onOpenProduct(rp.id);
                  }}
                >
                  <div class="p-visual">
                    <ProductIllustration
                      categoryId={rp.category_id}
                      categorySlug={rp.category_name}
                      colorHex={rp.color_hex}
                      size="card"
                    />
                    <span class="p-brand-pill">{rp.brand}</span>
                  </div>
                  <div class="p-body">
                    <h3 class="p-title">{rp.name}</h3>
                    <div class="p-meta">
                      <span class="p-rating">★ {(rp.rating_tenths / 10).toFixed(1)}</span>
                      <strong>{fmtMoney(rp.price_cents)}</strong>
                    </div>
                  </div>
                </a>
              </article>
            ))}
          </div>
        </div>
      )}
    </section>
  );
}
