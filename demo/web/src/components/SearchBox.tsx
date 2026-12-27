import { useEffect, useRef, useState } from "preact/hooks";
import { apiJson } from "../lib/api";
import { fmtInt, fmtMoney, splitHighlight } from "../lib/format";
import type { Product, SuggestResponse } from "../lib/types";

export type SuggestChoice =
  | { type: "query"; query: string }
  | { type: "category"; id: number }
  | { type: "brand"; brand: string }
  | {
      type: "spec";
      category_id: number;
      facet_key: "s1" | "s2" | "s3" | "s4" | "s5" | "s6";
      value: string;
    }
  | { type: "product"; product: Product };

export interface SearchBoxProps {
  value: string;
  onChange: (value: string) => void;
  onSubmitSearch: (query: string) => void;
  onSelectSuggestion: (choice: SuggestChoice) => void;
}

function HighlightedText({ text, query }: { text: string; query: string }) {
  const segs = splitHighlight(text, query);
  return (
    <>
      {segs.map((s, i) =>
        s.match ? <mark key={i}>{s.text}</mark> : <span key={i}>{s.text}</span>,
      )}
    </>
  );
}

export function SearchBox({
  value,
  onChange,
  onSubmitSearch,
  onSelectSuggestion,
}: SearchBoxProps) {
  const [open, setOpen] = useState(false);
  const [data, setData] = useState<SuggestResponse | null>(null);
  const [activeIdx, setActiveIdx] = useState(-1);
  const seqRef = useRef(0);
  const timerRef = useRef<number | null>(null);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (
        e.key === "/" &&
        !["INPUT", "TEXTAREA", "SELECT"].includes((document.activeElement?.tagName || "").toUpperCase())
      ) {
        e.preventDefault();
        inputRef.current?.focus();
      }
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, []);

  const fetchSuggest = async (q: string) => {
    const trimmed = q.trim();
    const seq = ++seqRef.current;
    const url = trimmed
      ? `/api/suggest?${new URLSearchParams({ q: trimmed }).toString()}`
      : "/api/suggest";
    try {
      const res = await apiJson<SuggestResponse>(url);
      if (seq !== seqRef.current) return;
      setData(res);
      setActiveIdx(-1);
      setOpen(true);
    } catch {
      setOpen(false);
    }
  };

  const scheduleSuggest = (q: string, delay = 80) => {
    if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    if (delay === 0) {
      void fetchSuggest(q);
    } else {
      timerRef.current = window.setTimeout(() => void fetchSuggest(q), delay);
    }
  };

  const close = () => {
    if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    seqRef.current++;
    setOpen(false);
    setActiveIdx(-1);
  };

  const trimmed = value.trim();
  const isZero = !trimmed && Boolean(data?.zero_state);
  const flatItems: SuggestChoice[] = [];
  if (data) {
    if (isZero && data.popular_searches) {
      for (const ps of data.popular_searches) flatItems.push({ type: "query", query: ps.query });
    }
    const cats = isZero ? (data.categories || []).slice(0, 4) : data.categories || [];
    for (const c of cats) flatItems.push({ type: "category", id: c.id });
    for (const b of data.brands || []) flatItems.push({ type: "brand", brand: b.brand });
    for (const s of data.specs || []) {
      flatItems.push({
        type: "spec",
        category_id: s.category_id,
        facet_key: s.facet_key,
        value: s.value,
      });
    }
    for (const p of data.products || []) flatItems.push({ type: "product", product: p });
  }

  const pick = (choice: SuggestChoice) => {
    close();
    onSelectSuggestion(choice);
  };

  let cursor = 0;

  return (
    <div class="search-wrap" id="search-wrap">
      <div class="search-box">
        <svg class="search-ico" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <circle cx="11" cy="11" r="7" />
          <path d="m20 20-3.5-3.5" />
        </svg>
        <input
          ref={inputRef}
          id="search-input"
          type="text"
          autocomplete="off"
          spellcheck={false}
          placeholder="Search products, brands, specs, SKU (e.g. OLED, M4 Pro, Wi-Fi 7)..."
          aria-label="Search catalog"
          value={value}
          onFocus={() => scheduleSuggest(value, 0)}
          onInput={(e) => {
            const next = (e.currentTarget as HTMLInputElement).value;
            onChange(next);
            scheduleSuggest(next, 80);
          }}
          onBlur={() => window.setTimeout(() => setOpen(false), 140)}
          onKeyDown={(e) => {
            if (e.key === "ArrowDown" && flatItems.length) {
              e.preventDefault();
              setActiveIdx((i) => (i + 1) % flatItems.length);
            } else if (e.key === "ArrowUp" && flatItems.length) {
              e.preventDefault();
              setActiveIdx((i) => (i - 1 + flatItems.length) % flatItems.length);
            } else if (e.key === "Enter") {
              e.preventDefault();
              if (activeIdx >= 0 && flatItems[activeIdx]) {
                pick(flatItems[activeIdx]);
              } else {
                close();
                onSubmitSearch(value.trim());
              }
            } else if (e.key === "Escape") {
              close();
              inputRef.current?.blur();
            }
          }}
        />
        {value && (
          <button
            type="button"
            class="search-clear"
            id="search-clear"
            title="Clear search"
            onClick={() => {
              onChange("");
              close();
              onSubmitSearch("");
              inputRef.current?.focus();
            }}
          >
            ×
          </button>
        )}
        <kbd class="search-kbd">/</kbd>
      </div>

      {open && data && (
        <div class="suggest-dropdown" id="suggest-dropdown" role="listbox">
          {isZero && data.popular_searches && data.popular_searches.length > 0 && (
            <>
              <div class="sug-section-title">Popular Searches</div>
              {data.popular_searches.map((ps) => {
                const idx = cursor++;
                return (
                  <button
                    key={`q-${ps.query}`}
                    type="button"
                    class={`sug-item${activeIdx === idx ? " active" : ""}`}
                    role="option"
                    onMouseDown={(e) => {
                      e.preventDefault();
                      pick({ type: "query", query: ps.query });
                    }}
                  >
                    <span class="sug-left">
                      <span class="sug-name">{ps.query}</span>
                    </span>
                    <span class="sug-pill">{fmtInt(ps.count)} searches</span>
                  </button>
                );
              })}
            </>
          )}

          {data.categories && data.categories.length > 0 && (
            <>
              <div class="sug-section-title">{isZero ? "Browse Categories" : "Categories"}</div>
              {(isZero ? data.categories.slice(0, 4) : data.categories).map((c) => {
                const idx = cursor++;
                return (
                  <button
                    key={`c-${c.id}`}
                    type="button"
                    class={`sug-item${activeIdx === idx ? " active" : ""}`}
                    role="option"
                    onMouseDown={(e) => {
                      e.preventDefault();
                      pick({ type: "category", id: c.id });
                    }}
                  >
                    <span class="sug-left">
                      <span>
                        <div class="sug-name">
                          <HighlightedText text={c.name} query={trimmed} />
                        </div>
                        <div class="sug-meta">{c.tagline}</div>
                      </span>
                    </span>
                    <span class="sug-pill">
                      {c.product_count != null ? fmtInt(c.product_count) : "Category"}
                    </span>
                  </button>
                );
              })}
            </>
          )}

          {data.brands && data.brands.length > 0 && (
            <>
              <div class="sug-section-title">Brands</div>
              {data.brands.map((b) => {
                const idx = cursor++;
                return (
                  <button
                    key={`b-${b.brand}`}
                    type="button"
                    class={`sug-item${activeIdx === idx ? " active" : ""}`}
                    role="option"
                    onMouseDown={(e) => {
                      e.preventDefault();
                      pick({ type: "brand", brand: b.brand });
                    }}
                  >
                    <span class="sug-left">
                      <span class="sug-name">
                        <HighlightedText text={b.brand} query={trimmed} />
                      </span>
                    </span>
                    <span class="sug-pill">Brand</span>
                  </button>
                );
              })}
            </>
          )}

          {data.specs && data.specs.length > 0 && (
            <>
              <div class="sug-section-title">Filter by Spec</div>
              {data.specs.map((s) => {
                const idx = cursor++;
                return (
                  <button
                    key={`s-${s.category_id}-${s.facet_key}-${s.value}`}
                    type="button"
                    class={`sug-item${activeIdx === idx ? " active" : ""}`}
                    role="option"
                    onMouseDown={(e) => {
                      e.preventDefault();
                      pick({
                        type: "spec",
                        category_id: s.category_id,
                        facet_key: s.facet_key,
                        value: s.value,
                      });
                    }}
                  >
                    <span class="sug-left">
                      <span class="sug-name">
                        <HighlightedText text={`${s.facet_label}: ${s.value}`} query={trimmed} />
                      </span>
                    </span>
                    <span class="sug-pill">{s.category_name.split(" & ")[0]}</span>
                  </button>
                );
              })}
            </>
          )}

          {data.products && data.products.length > 0 && (
            <>
              <div class="sug-section-title">{isZero ? "Top Rated Products" : "Products"}</div>
              {data.products.map((p) => {
                const idx = cursor++;
                return (
                  <button
                    key={`p-${p.id}`}
                    type="button"
                    class={`sug-item${activeIdx === idx ? " active" : ""}`}
                    role="option"
                    onMouseDown={(e) => {
                      e.preventDefault();
                      pick({ type: "product", product: p });
                    }}
                  >
                    <span class="sug-left">
                      <span class="sug-swatch" style={{ background: p.color_hex }} />
                      <span>
                        <div class="sug-name">
                          <HighlightedText text={p.name} query={trimmed} />
                        </div>
                        <div class="sug-meta">
                          {p.category_name.split(" & ")[0]} · ★ {(p.rating_tenths / 10).toFixed(1)}
                        </div>
                      </span>
                    </span>
                    <span class="sug-price">{fmtMoney(p.price_cents)}</span>
                  </button>
                );
              })}
            </>
          )}

          {flatItems.length === 0 && (
            <div class="sug-empty">
              No instant matches for &ldquo;{trimmed}&rdquo;. Press Enter to search all products.
            </div>
          )}
        </div>
      )}
    </div>
  );
}
