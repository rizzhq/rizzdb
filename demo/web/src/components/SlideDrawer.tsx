import type { ComponentChildren } from "preact";
import { useEffect, useRef, useState } from "preact/hooks";

const CLOSE_MS = 210;

export interface SlideDrawerProps {
  open: boolean;
  onClose: () => void;
  ariaLabel: string;
  id?: string;
  backdropClass?: string;
  panelClass?: string;
  children: ComponentChildren;
}

/**
 * Right-hand slide-over drawer that animates smoothly on both open and close,
 * keeping the last rendered content intact during the exit transition.
 */
export function SlideDrawer({
  open,
  onClose,
  ariaLabel,
  id,
  backdropClass = "admin-drawer-backdrop",
  panelClass = "admin-drawer",
  children,
}: SlideDrawerProps) {
  const [mounted, setMounted] = useState(open);
  const [closing, setClosing] = useState(false);
  const lastChildrenRef = useRef<ComponentChildren>(children);

  if (open) {
    lastChildrenRef.current = children;
  }

  useEffect(() => {
    if (open) {
      setMounted(true);
      setClosing(false);
      return;
    }
    if (!mounted) return;
    setClosing(true);
    const timer = window.setTimeout(() => {
      setMounted(false);
      setClosing(false);
    }, CLOSE_MS);
    return () => window.clearTimeout(timer);
  }, [open, mounted]);

  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, onClose]);

  if (!mounted) return null;

  return (
    <div
      class={`${backdropClass}${closing ? " is-closing" : ""}`}
      id={id}
      onClick={(e) => {
        if (e.target === e.currentTarget && !closing) onClose();
      }}
    >
      <aside
        class={`${panelClass}${closing ? " is-closing" : ""}`}
        role="dialog"
        aria-modal="true"
        aria-label={ariaLabel}
      >
        {open ? children : lastChildrenRef.current}
      </aside>
    </div>
  );
}
