import { fmtInt } from "../lib/format";

export interface PaginationProps {
  total: number;
  showingCount: number;
  hasPrev: boolean;
  hasMore: boolean;
  prevCursor: string | null;
  nextCursor: string | null;
  onFirst: () => void;
  onPrev: (cursor: string) => void;
  onNext: (cursor: string) => void;
}

export function Pagination({
  total,
  showingCount,
  hasPrev,
  hasMore,
  prevCursor,
  nextCursor,
  onFirst,
  onPrev,
  onNext,
}: PaginationProps) {
  return (
    <div class="admin-pager">
      <span class="muted">
        Showing <strong>{fmtInt(showingCount)}</strong> of <strong>{fmtInt(total)}</strong>
      </span>
      <div class="pager-btns">
        <button
          type="button"
          class="btn-xs"
          disabled={!hasPrev}
          onClick={onFirst}
        >
          ⇤ First
        </button>
        <button
          type="button"
          class="btn-xs"
          disabled={!hasPrev || !prevCursor}
          onClick={() => prevCursor && onPrev(prevCursor)}
        >
          ← Prev
        </button>
        <button
          type="button"
          class="btn-xs"
          disabled={!hasMore || !nextCursor}
          onClick={() => nextCursor && onNext(nextCursor)}
        >
          Next →
        </button>
      </div>
    </div>
  );
}
