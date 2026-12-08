import { fmtInt } from "../lib/format";

export interface PaginationProps {
  total?: number | null;
  showingCount: number;
  hasMore: boolean;
  loadingMore?: boolean;
  pageSize?: number;
  itemLabel?: string;
  variant?: "bar" | "centered";
  onLoadMore: () => void;
}

export function Pagination({
  total = null,
  showingCount,
  hasMore,
  loadingMore = false,
  pageSize = 25,
  itemLabel,
  variant = "bar",
  onLoadMore,
}: PaginationProps) {
  const hasTotal = total !== null && total !== undefined;
  const remaining = hasTotal ? Math.max(0, total - showingCount) : pageSize;
  const nextBatch = hasTotal && remaining > 0 ? Math.min(pageSize, remaining) : pageSize;
  const suffix = itemLabel ? ` ${itemLabel}` : "";

  if (variant === "centered") {
    if (!hasMore && showingCount === 0) return null;
    return (
      <div class="load-more-wrap" id="load-more-wrap">
        <div class="load-more-meta">
          Showing <strong>{fmtInt(showingCount)}</strong>
          {hasTotal && (
            <>
              {" "}
              of <strong>{fmtInt(total)}</strong>
            </>
          )}
          {suffix}
        </div>
        {hasMore ? (
          <button
            type="button"
            class="btn-outline"
            disabled={loadingMore}
            onClick={onLoadMore}
          >
            {loadingMore ? "Loading..." : `Load ${fmtInt(nextBatch)} more`}
          </button>
        ) : (
          showingCount > 0 && (
            <span class="muted">
              All {fmtInt(hasTotal ? total : showingCount)}
              {suffix} loaded
            </span>
          )
        )}
      </div>
    );
  }

  return (
    <div class="admin-pager">
      <span class="muted">
        Showing <strong>{fmtInt(showingCount)}</strong>
        {hasTotal && (
          <>
            {" "}
            of <strong>{fmtInt(total)}</strong>
          </>
        )}
        {suffix}
      </span>
      <div class="pager-btns">
        {hasMore ? (
          <button
            type="button"
            class="btn-outline btn-sm"
            disabled={loadingMore}
            onClick={onLoadMore}
          >
            {loadingMore ? "Loading..." : `Load ${fmtInt(nextBatch)} more`}
          </button>
        ) : (
          (hasTotal ? total > 0 : showingCount > 0) && (
            <span class="muted">
              All {fmtInt(hasTotal ? total : showingCount)} loaded
            </span>
          )
        )}
      </div>
    </div>
  );
}
