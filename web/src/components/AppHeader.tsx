import type { ComponentChildren } from "preact";
import type { AppSection } from "../lib/types";

export interface AppHeaderProps {
  section: AppSection;
  contextBadge?: string;
  centerSlot?: ComponentChildren;
  rightSlot?: ComponentChildren;
  subbar?: ComponentChildren;
  onBrandClick?: (e: MouseEvent) => void;
  onNavigateSection?: (section: AppSection, e: MouseEvent) => void;
  /** When standalone in rizzdb-otel (not under /monitoring), hide Store/Admin links if desired; default true shows unified switcher. */
  showAllSections?: boolean;
}

export function AppHeader({
  section,
  contextBadge,
  centerSlot,
  rightSlot,
  subbar,
  onBrandClick,
  onNavigateSection,
  showAllSections = true,
}: AppHeaderProps) {
  const handleNav = (target: AppSection) => (e: MouseEvent) => {
    if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    if (onNavigateSection) {
      onNavigateSection(target, e);
    }
  };

  return (
    <header class="topbar">
      <div class="topbar-inner">
        <div class="topbar-left">
          <a
            href="/"
            class="brand"
            id="btn-home"
            onClick={(e) => {
              if (e.metaKey || e.ctrlKey) return;
              if (onBrandClick) onBrandClick(e);
            }}
          >
            <span class="brand-mark">R</span>
            <span class="brand-name">RizzShop</span>
          </a>
          {contextBadge && <span class="context-badge">{contextBadge}</span>}
        </div>

        {centerSlot}

        <nav class="top-nav" aria-label="Primary sections">
          {rightSlot}
          {showAllSections && (
            <div class="section-switcher" role="navigation" aria-label="Workspace sections">
              <a
                href="/"
                class={`nav-tab${section === "store" ? " active" : ""}`}
                onClick={handleNav("store")}
              >
                Store
              </a>
              <a
                href="/admin"
                class={`nav-tab${section === "admin" ? " active" : ""}`}
                onClick={handleNav("admin")}
              >
                Admin
              </a>
              <a
                href="/monitoring"
                class={`nav-tab${section === "monitoring" ? " active" : ""}`}
                onClick={handleNav("monitoring")}
              >
                Monitoring
              </a>
            </div>
          )}
        </nav>
      </div>
      {subbar}
    </header>
  );
}
