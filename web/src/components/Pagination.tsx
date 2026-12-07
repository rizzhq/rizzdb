import { fmtInt } from "../lib/format";

export interface PaginationProps {
  page: number;
  totalPages: number;
  total: number;
  showingCount: number;
  onPageChange: (page: number) => void;
}

export function Pagination({
  page,
  totalPages,
  total,
  showingCount,
  onPageChange,
}: PaginationProps) {
  const p = Math.max(1, page || 1);
  const tp = Math.max(1, totalPages || 1);
  return (
    <div class="admin-pager">
      <span class="muted">
        Showing {fmtInt(showingCount)} of {fmtInt(total)} · Page <strong>{fmtInt(p)}</strong> of{" "}
        <strong>{fmtInt(tp)}</strong>
      </span>
      <div class="pager-btns">
        <button
          type="button"
          class="btn-xs"
          disabled={p <= 1}
          onClick={() => onPageChange(p - 1)}
        >
          ← Prev
        </button>
        <button
          type="button"
          class="btn-xs"
          disabled={p >= tp}
          onClick={() => onPageChange(p + 1)}
        >
          Next →
        </button>
      </div>
    </div>
  );
}
