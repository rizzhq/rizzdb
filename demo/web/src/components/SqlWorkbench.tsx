import { useEffect, useState } from "preact/hooks";
import { fmtBytes, fmtInt, fmtMs } from "../lib/format";

export interface SqlWorkbenchProps {
  open: boolean;
  initialSql?: string;
  autoRunMode?: "run" | "explain" | null;
  onClose: () => void;
}

interface SqlProfile {
  phases?: [string, number, number][];
  counters?: Record<string, number>;
}

interface SqlResp {
  columns: string[];
  rows: unknown[][];
  total_rows: number;
  truncated: boolean;
  queries?: { sql: string; ms: number; rows: number; profile?: SqlProfile }[];
  error?: string;
}

const PRESETS: { label: string; sql: string; mode?: "run" | "explain" }[] = [
  {
    label: "7d Revenue by Category",
    sql: `SELECT c.name AS category, COUNT(*) AS lines, SUM(oi.qty) AS units, SUM(oi.line_total_cents) / 100 AS revenue_usd
FROM order_items oi
JOIN orders o ON o.id = oi.order_id
JOIN categories c ON c.id = oi.category_id
WHERE o.status != 'cancelled'
GROUP BY c.name
ORDER BY revenue_usd DESC`,
  },
  {
    label: "Top Customers",
    sql: `SELECT u.id, u.name, u.city, COUNT(*) AS orders, SUM(o.total_cents) / 100 AS spend_usd
FROM orders o
JOIN users u ON u.id = o.user_id
WHERE o.status != 'cancelled'
GROUP BY u.id, u.name, u.city
ORDER BY spend_usd DESC
LIMIT 15`,
  },
  {
    label: "Low-Stock SKUs",
    sql: `SELECT id, sku, name, brand, price_cents / 100 AS price_usd, stock
FROM products
WHERE stock <= 10
ORDER BY stock ASC, id ASC
LIMIT 25`,
  },
  {
    label: "Laptop Specs (JSON)",
    sql: `SELECT specs->>'processor' AS processor, specs->>'ram' AS ram, COUNT(*) AS models, AVG(price_cents) / 100.0 AS avg_usd
FROM products
WHERE category_id = 1 AND in_stock = true
GROUP BY specs->>'processor', specs->>'ram'
ORDER BY models DESC
LIMIT 20`,
  },
  {
    label: "EXPLAIN Filtered Scan",
    mode: "explain",
    sql: `SELECT category_id, COUNT(*) AS cnt, AVG(price_cents) / 100.0 AS avg_usd
FROM products
WHERE in_stock = true AND rating_tenths >= 45
GROUP BY category_id`,
  },
  {
    label: "Recent Events",
    sql: `SELECT id, session_id, user_id, event_type, page_path, created_at_ms
FROM product_events
ORDER BY created_at_ms DESC
LIMIT 25`,
  },
];

const SCHEMA_TABLES = [
  "products (id, sku, name, category_id, brand, color, warranty_months, price_cents, stock, in_stock, rating_tenths, specs)",
  "categories (id, slug, name)",
  "orders (id, user_id, status, total_cents, week, created_at_ms)",
  "order_items (id, order_id, product_id, category_id, qty, unit_price_cents, line_total_cents)",
  "users (id, email, name, city, signup_week)",
  "user_profiles (user_id, role, status, loyalty_tier, address, country)",
  "inventory_movements (id, product_id, warehouse_id, delta_qty, reason, ref_order_id, created_at_ms)",
  "shipments (id, order_id, warehouse_id, carrier, tracking_no, status, shipped_at_ms, delivered_at_ms)",
  "reviews (id, product_id, user_id, rating, title, body, verified_purchase, status, created_at_ms)",
  "product_events (id, session_id, user_id, event_type, page_path, category_id, product_id, order_id, created_at_ms)",
];

const PHASE_COLORS: Record<string, string> = {
  plan: "#6366f1",
  scan: "#2563eb",
  file_read: "#d97706",
  index: "#0891b2",
  aggregate: "#16a34a",
  join: "#7c3aed",
  sort: "#db2777",
  materialize: "#64748b",
  other: "#94a3b8",
};

function stripExplainPrefix(sql: string): string {
  return sql.trim().replace(/^EXPLAIN(\s+ANALYZE)?\s+/i, "");
}

export function SqlWorkbench({
  open,
  initialSql,
  autoRunMode,
  onClose,
}: SqlWorkbenchProps) {
  const [sql, setSql] = useState(initialSql || PRESETS[0].sql);
  const [running, setRunning] = useState(false);
  const [result, setResult] = useState<SqlResp | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [showSchema, setShowSchema] = useState(false);

  const execute = async (rawQuery: string, mode: "run" | "explain") => {
    const clean = rawQuery.trim();
    if (!clean) return;
    const finalSql =
      mode === "explain"
        ? /^EXPLAIN\b/i.test(clean)
          ? clean
          : `EXPLAIN ANALYZE ${clean}`
        : stripExplainPrefix(clean);
    setSql(finalSql);
    setRunning(true);
    setError(null);
    try {
      const resp = await fetch("/api/sql", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ sql: finalSql }),
      });
      const data = (await resp.json()) as SqlResp;
      if (!resp.ok) {
        setError(data.error || `HTTP ${resp.status}`);
        setResult(null);
      } else {
        setResult(data);
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : "Query execution failed");
      setResult(null);
    } finally {
      setRunning(false);
    }
  };

  useEffect(() => {
    if (!open) return;
    if (initialSql && initialSql.trim()) {
      const mode = autoRunMode || "run";
      void execute(initialSql, mode);
    }
  }, [open, initialSql, autoRunMode]);

  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, onClose]);

  if (!open) return null;

  const trace = result?.queries?.[0];
  const phases = trace?.profile?.phases || [];
  const totalPhaseMs = phases.reduce((acc, p) => acc + (p[1] || 0), 0) || 1;
  const counters = trace?.profile?.counters || {};
  const isExplain =
    result &&
    result.columns.length === 1 &&
    result.columns[0].toUpperCase() === "QUERY PLAN";

  return (
    <div
      class="sql-drawer-backdrop"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <aside class="sql-drawer" role="dialog" aria-label="SQL & EXPLAIN Workbench">
        <div class="sql-drawer-head">
          <div>
            <h2 style={{ margin: 0, fontSize: "16.5px" }}>SQL &amp; EXPLAIN Workbench</h2>
            <span class="muted">
              Read-only RizzDB SQL inspector — execute queries or run EXPLAIN ANALYZE directly from any trace span.
            </span>
          </div>
          <div style={{ display: "flex", gap: "8px", alignItems: "center" }}>
            <button
              type="button"
              class="btn-outline"
              onClick={() => setShowSchema((s) => !s)}
            >
              {showSchema ? "Hide Schema" : "Schema"}
            </button>
            <button type="button" class="sql-close-btn" aria-label="Close SQL workbench" onClick={onClose}>
              ×
            </button>
          </div>
        </div>

        <div class="sql-drawer-body">
          {showSchema && (
            <div class="sql-schema-box">
              {SCHEMA_TABLES.map((t) => (
                <div key={t} class="mono" style={{ fontSize: "11.5px", padding: "2px 0" }}>
                  {t}
                </div>
              ))}
            </div>
          )}

          <div class="sql-presets">
            {PRESETS.map((pr) => (
              <button
                key={pr.label}
                type="button"
                class="preset-chip"
                onClick={() => void execute(pr.sql, pr.mode || "run")}
              >
                {pr.label}
              </button>
            ))}
          </div>

          <div class="sql-editor-wrap">
            <textarea
              class="sql-textarea"
              rows={5}
              value={sql}
              onInput={(e) => setSql((e.currentTarget as HTMLTextAreaElement).value)}
              onKeyDown={(e) => {
                if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
                  e.preventDefault();
                  void execute(sql, "run");
                }
              }}
              spellcheck={false}
            />
            <div class="sql-editor-actions">
              <div style={{ display: "flex", gap: "8px", flexWrap: "wrap" }}>
                <button
                  type="button"
                  class="btn-primary"
                  disabled={running}
                  onClick={() => void execute(sql, "run")}
                >
                  {running ? "Running..." : "▶ Run Query"}
                </button>
                <button
                  type="button"
                  class="btn-explain"
                  disabled={running}
                  onClick={() => void execute(sql, "explain")}
                >
                  EXPLAIN ANALYZE
                </button>
              </div>
              <span class="muted">Ctrl/⌘ + Enter to run · SELECT / WITH / EXPLAIN only</span>
            </div>
          </div>

          {error && (
            <div class="sql-error-box">
              <strong>Query Error:</strong> {error}
            </div>
          )}

          {result && (
            <div class="sql-result-card">
              <div class="sql-metrics-bar">
                <span>
                  Elapsed: <strong>{fmtMs(trace?.ms ?? 0)}</strong>
                </span>
                <span>
                  Rows: <strong>{fmtInt(result.total_rows)}</strong>
                  {result.truncated ? " (showing 200)" : ""}
                </span>
                {counters.scan_rows_examined != null && (
                  <span>
                    Examined: <strong>{fmtInt(counters.scan_rows_examined)}</strong>
                  </span>
                )}
                {(counters.block_cache_hits != null || counters.block_cache_misses != null) && (
                  <span>
                    Cache:{" "}
                    <strong>
                      {fmtInt(counters.block_cache_hits || 0)} hit /{" "}
                      {fmtInt(counters.block_cache_misses || 0)} miss
                    </strong>
                  </span>
                )}
                {counters.memory_bytes != null && (
                  <span>
                    Mem: <strong>{fmtBytes(counters.memory_bytes)}</strong>
                  </span>
                )}
              </div>

              {phases.length > 0 && (
                <div class="sql-phases-wrap">
                  <div class="sql-phase-bar">
                    {phases.map(([name, ms]) => {
                      const pct = Math.max(1.5, ((ms || 0) / totalPhaseMs) * 100);
                      return (
                        <div
                          key={name}
                          style={{
                            width: `${pct}%`,
                            background: PHASE_COLORS[name] || "#94a3b8",
                          }}
                          title={`${name}: ${fmtMs(ms)}`}
                        />
                      );
                    })}
                  </div>
                  <div class="sql-phase-legend">
                    {phases.map(([name, ms]) => (
                      <span key={name}>
                        <i style={{ background: PHASE_COLORS[name] || "#94a3b8" }} />
                        {name} {fmtMs(ms)}
                      </span>
                    ))}
                  </div>
                </div>
              )}

              {isExplain ? (
                <pre class="sql-explain-pre">
                  {(result.rows ?? []).map((r) => String(r?.[0] ?? "")).join("\n")}
                </pre>
              ) : (
                <div class="table-wrap" style={{ maxHeight: "380px" }}>
                  <table>
                    <thead>
                      <tr>
                        {result.columns.map((c) => (
                          <th key={c}>{c}</th>
                        ))}
                      </tr>
                    </thead>
                    <tbody>
                      {result.rows.length === 0 ? (
                        <tr>
                          <td colSpan={Math.max(1, result.columns.length)} class="muted">
                            0 rows returned.
                          </td>
                        </tr>
                      ) : (
                        result.rows.map((row, ri) => (
                          <tr key={ri}>
                            {row.map((cell, ci) => (
                              <td key={ci} class="mono">
                                {cell === null || cell === undefined
                                  ? "NULL"
                                  : typeof cell === "object"
                                    ? JSON.stringify(cell)
                                    : String(cell)}
                              </td>
                            ))}
                          </tr>
                        ))
                      )}
                    </tbody>
                  </table>
                </div>
              )}
            </div>
          )}
        </div>
      </aside>
    </div>
  );
}
