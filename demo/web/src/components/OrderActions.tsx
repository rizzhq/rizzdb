import { useState } from "preact/hooks";

interface ActionMeta {
  verb: string;
  confirmLabel: string;
  danger: boolean;
}

const ACTION_META: Record<string, ActionMeta> = {
  packed: { verb: "Pack", confirmLabel: "Mark as Packed?", danger: false },
  shipped: { verb: "Ship", confirmLabel: "Mark as Shipped?", danger: false },
  delivered: { verb: "Deliver", confirmLabel: "Mark as Delivered?", danger: false },
  cancelled: { verb: "Cancel", confirmLabel: "Cancel order?", danger: true },
  returned: { verb: "Return", confirmLabel: "Mark as Returned?", danger: true },
};

function ActionIcon({ nextStatus }: { nextStatus: string }) {
  switch (nextStatus) {
    case "packed":
      return (
        <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <path d="M21 16V8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16z" />
          <polyline points="3.27 6.96 12 12.01 20.73 6.96" />
          <line x1="12" y1="22.08" x2="12" y2="12" />
        </svg>
      );
    case "shipped":
      return (
        <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <rect x="1" y="3" width="15" height="13" />
          <polygon points="16 8 20 8 23 11 23 16 16 16 16 8" />
          <circle cx="5.5" cy="18.5" r="2.5" />
          <circle cx="18.5" cy="18.5" r="2.5" />
        </svg>
      );
    case "delivered":
      return (
        <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <path d="M22 11.08V12a10 10 0 1 1-5.93-9.14" />
          <polyline points="22 4 12 14.01 9 11.01" />
        </svg>
      );
    case "cancelled":
      return (
        <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <circle cx="12" cy="12" r="10" />
          <line x1="15" y1="9" x2="9" y2="15" />
          <line x1="9" y1="9" x2="15" y2="15" />
        </svg>
      );
    default:
      return (
        <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <polyline points="1 4 1 10 7 10" />
          <path d="M3.51 15a9 9 0 1 0 2.13-9.36L1 10" />
        </svg>
      );
  }
}

export interface OrderActionButtonsProps {
  orderId: number;
  transitions: string[];
  onConfirm: (orderId: number, nextStatus: string) => Promise<void> | void;
  compact?: boolean;
}

export function OrderActionButtons({
  orderId,
  transitions,
  onConfirm,
  compact = false,
}: OrderActionButtonsProps) {
  const [pendingNext, setPendingNext] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  if (!transitions || transitions.length === 0) return null;

  if (pendingNext) {
    const meta = ACTION_META[pendingNext] || {
      verb: pendingNext,
      confirmLabel: `Set to ${pendingNext}?`,
      danger: false,
    };
    return (
      <div
        class="order-confirm-bar"
        onClick={(e) => e.stopPropagation()}
      >
        <span class="order-confirm-text">{meta.confirmLabel}</span>
        <button
          type="button"
          class={`order-act-btn ${meta.danger ? "is-danger-solid" : "is-primary-solid"}`}
          disabled={busy}
          onClick={async (e) => {
            e.stopPropagation();
            setBusy(true);
            try {
              await onConfirm(orderId, pendingNext);
              setPendingNext(null);
            } finally {
              setBusy(false);
            }
          }}
        >
          {busy ? "Saving..." : "Confirm"}
        </button>
        <button
          type="button"
          class="order-act-btn is-neutral"
          disabled={busy}
          onClick={(e) => {
            e.stopPropagation();
            setPendingNext(null);
          }}
        >
          Back
        </button>
      </div>
    );
  }

  return (
    <div class={`action-btn-group${compact ? " is-compact" : ""}`} onClick={(e) => e.stopPropagation()}>
      {transitions.map((nextSt) => {
        const meta = ACTION_META[nextSt] || {
          verb: nextSt[0].toUpperCase() + nextSt.slice(1),
          confirmLabel: `Change to ${nextSt}?`,
          danger: nextSt === "cancelled" || nextSt === "returned",
        };
        return (
          <button
            key={nextSt}
            type="button"
            class={`order-act-btn ${meta.danger ? "is-danger" : "is-primary"}`}
            title={meta.confirmLabel}
            onClick={(e) => {
              e.stopPropagation();
              setPendingNext(nextSt);
            }}
          >
            <ActionIcon nextStatus={nextSt} />
            <span>{meta.verb}</span>
          </button>
        );
      })}
    </div>
  );
}
