import { fmtInt } from "../lib/format";

export interface PaginationProps {
  total: number;
  showingCount: number;
  hasMore: boolean;
  loadingMore?: boolean;
  pageSize?: number;
  onLoadMore: () => void;
}

export function Pagination({
  total,
  showingCount,
  hasMore,
  loadingMore = false,
  pageSize = 25,
  onLoadMore,
}: PaginationProps) {
  const remaining = Math.max(0, total - showingCount);
  const nextBatch = remaining > 0 ? Math.min(pageSize, remaining) : pageSize;
  return (
    <div class="admin-pager">
      <span class="muted">
        Showing <strong>{fmtInt(showingCount)}</strong> of <strong>{fmtInt(total)}</strong>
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
          total > 0 && <span class="muted">All {fmtInt(total)} loaded</span>
        )}
      </div>
    </div>
  );
}
