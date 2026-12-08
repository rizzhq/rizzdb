export interface TextFacetDef {
  key: "s1" | "s2" | "s3" | "s4" | "s5" | "s6";
  path?: string;
  label: string;
  widget: "checkbox" | "chips" | "radio";
  default_open: boolean;
  values: string[];
}

export interface NumFacetDef {
  key: "n1" | "n2";
  path?: string;
  label: string;
  unit: string;
  min: number;
  max: number;
  step: number;
  default_open: boolean;
}

export interface BoolFacetDef {
  key: "b1" | "b2" | "b3";
  path?: string;
  label: string;
}

export interface CategorySchema {
  id: number;
  slug: string;
  name: string;
  tagline: string;
  icon: string;
  product_count: number;
  text_facets: TextFacetDef[];
  num_facets: NumFacetDef[];
  bool_facets: BoolFacetDef[];
}

export interface ColorOption {
  name: string;
  hex: string;
}

export interface ProductSpec {
  label: string;
  value: string;
}

export interface Product {
  id: number;
  sku: string;
  name: string;
  category_id: number;
  category_slug?: string;
  category_name: string;
  brand: string;
  color: string;
  color_hex: string;
  warranty_months?: number;
  price_cents: number;
  stock: number;
  in_stock: boolean;
  rating_tenths: number;
  specs?: ProductSpec[];
}

export interface FacetValueCount {
  value: string | number;
  count: number;
  hex?: string;
}

export interface FacetCounts {
  categories?: { id: number; name?: string; slug?: string; count: number }[];
  brands?: FacetValueCount[];
  colors?: FacetValueCount[];
  warranties?: FacetValueCount[];
  in_stock?: { true: number; false: number };
  ratings?: { min?: number; min_tenths?: number; label: string; count: number }[];
  price?: { min_cents: number; max_cents: number };
  price_buckets?: { label: string; min: number; max: number; count: number }[];
  text?: Record<string, FacetValueCount[]>;
  num?: Record<string, { min: number; max: number }>;
  bools?: Record<string, { true: number; false: number }>;
}

export interface StoreFilter {
  category: number | null;
  brands: string[];
  colors: string[];
  warranties: number[];
  in_stock: boolean | null;
  min_rating: number | null;
  min_price: number | null;
  max_price: number | null;
  s: Record<"s1" | "s2" | "s3" | "s4" | "s5" | "s6", string[]>;
  n: Record<"n1" | "n2", { min: number | null; max: number | null }>;
  b: Record<"b1" | "b2" | "b3", boolean | null>;
  q: string;
  sort: string;
  page: number;
  limit: number;
}

export interface SuggestResponse {
  query: string;
  zero_state?: boolean;
  popular_searches?: { query: string; count: number }[];
  categories: { id: number; slug: string; name: string; tagline: string; product_count?: number }[];
  brands: { brand: string }[];
  specs: { category_id: number; category_name: string; facet_key: "s1" | "s2" | "s3" | "s4" | "s5" | "s6"; facet_label: string; value: string }[];
  products: Product[];
}

export interface CustomerSession {
  id: number;
  name: string;
  email: string;
  city: string;
}

export interface CartItem {
  id: number;
  sku: string;
  name: string;
  brand: string;
  price_cents: number;
  qty: number;
  stock: number;
}

export interface OtelOverview {
  window_secs: number;
  services: string[];
  kpis: {
    total_requests: number;
    error_requests: number;
    error_rate_pct: number;
    throughput_rps: number;
    p50_ms: number;
    p95_ms: number;
    p99_ms: number;
    avg_ms: number;
    total_spans: number;
    db_spans: number;
    avg_db_ms: number;
    total_logs: number;
    error_logs: number;
    total_metrics: number;
  };
  buckets: {
    ts_ms: number;
    requests: number;
    errors: number;
    p50_ms: number;
    p95_ms: number;
    p99_ms: number;
    avg_db_ms: number;
  }[];
  routes: {
    route: string;
    requests: number;
    errors: number;
    error_rate_pct: number;
    p50_ms: number;
    p95_ms: number;
    p99_ms: number;
  }[];
  engine: {
    wal_appended_bytes: number;
    wal_retained_bytes: number;
    wal_segment_size_bytes?: number;
    assigned_ts?: number;
    durable_ts?: number;
    visible_ts?: number;
    durability_lag?: number;
    lsm_flushes: number;
    lsm_flush_bytes?: number;
    lsm_flush_failures?: number;
    lsm_compactions: number;
    lsm_compaction_bytes?: number;
    lsm_write_amp?: number | null;
    lsm_memtable_bytes?: number;
    lsm_write_buffer_bytes?: number;
    lsm_stalls?: number;
    lsm_stall_timeouts?: number;
    lsm_stall_ms?: number;
    lsm_open_run_files?: number;
    lsm_max_open_runs?: number;
    lsm_run_file_reopens?: number;
    lsm_run_file_evictions?: number;
    lsm_corrupt_trees?: number;
    lsm_checkpoint_task_dead?: boolean;
    cache_hit_pct: number;
    cache_bytes: number;
    cache_capacity_bytes?: number;
    cache_blocks?: number;
    cache_hits?: number;
    cache_misses?: number;
    cache_evictions?: number;
    bloom_probes?: number;
    bloom_negatives?: number;
    bloom_skip_pct?: number | null;
    query_memory_used_bytes?: number;
    query_memory_limit_bytes?: number | null;
    index_representation_bytes?: number;
    index_scans?: number;
    index_candidates?: number;
    index_false_positives?: number;
    active_pins: number;
    pins_read_write?: number;
    pins_read_only?: number;
    oldest_rw_pin_ms?: number;
    oldest_ro_pin_ms?: number;
    horizon_lag?: number;
    retention_retained_bytes?: number;
    retention_live_bytes?: number;
    retention_budget_bytes?: number;
    retention_over_budget?: boolean;
    snapshot_revocations?: number;
    txn_expirations?: number;
    gc_passes: number;
    gc_versions_removed?: number;
    scan_rows_examined?: number;
    scan_rows_skipped?: number;
    zone_map_skip_pct?: number | null;
    status?: "healthy" | "warning" | "degraded";
    status_reasons?: string[];
  };
  system?: OtelSystemResources;
}

export interface OtelSystemHistoryPoint {
  ts_ms: number;
  cpu_pct: number | null;
  mem_pct: number | null;
  cache_hit_pct: number;
}

export interface OtelSystemResources {
  cpu_utilization_pct: number | null;
  cpu_user_pct: number | null;
  cpu_sys_pct: number | null;
  cpu_count: number | null;
  rss_bytes: number | null;
  peak_rss_bytes: number | null;
  memory_used_bytes: number | null;
  memory_peak_bytes: number | null;
  memory_limit_bytes: number | null;
  memory_available_bytes: number | null;
  memory_utilization_pct: number | null;
  memory_source: "cgroup" | "host" | "unknown";
  disk_total_bytes: number | null;
  disk_used_bytes: number | null;
  disk_available_bytes: number | null;
  disk_utilization_pct: number | null;
  db_total_bytes: number | null;
  db_data_bytes: number | null;
  db_wal_bytes: number | null;
  db_index_bytes: number | null;
  db_other_bytes: number | null;
  db_file_count: number | null;
  uptime_secs: number;
  open_ms: number | null;
  threads: number | null;
  open_fds: number | null;
  max_fds: number | null;
  history: OtelSystemHistoryPoint[];
}

export interface OtelTraceSummary {
  trace_id: string;
  service: string;
  name: string;
  route: string;
  http_status: number;
  status: "ok" | "error";
  start_ms: number;
  duration_ms: number;
  span_count: number;
  db_span_count: number;
}

export interface OtelSpanDetail {
  span_id: string;
  parent_span_id: string;
  service: string;
  name: string;
  kind: number;
  start_ms?: number;
  offset_ms?: number;
  duration_ms: number;
  status?: string;
  status_code?: number;
  http_method: string;
  http_route: string;
  http_status: number;
  db_system?: string;
  db_statement: string;
  db_plan: string;
  attributes: Record<string, unknown>;
}

export interface OtelLogEntry {
  id?: number;
  timestamp_ms: number;
  service: string;
  severity_num?: number;
  severity_text?: string;
  severity?: string;
  trace_id?: string;
  span_id: string;
  body: string;
  attributes: Record<string, unknown>;
}

export type AppSection = "store" | "admin" | "monitoring";
export type AdminTab = "dashboard" | "products" | "orders" | "customers";
