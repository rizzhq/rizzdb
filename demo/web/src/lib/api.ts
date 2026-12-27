const SESSION_KEY = "rizzshop.session_id";

export function getOrCreateSessionId(): string {
  try {
    let sid = window.localStorage.getItem(SESSION_KEY);
    if (!sid) {
      sid = `s_${Date.now().toString(36)}_${Math.random().toString(36).slice(2, 8)}`;
      window.localStorage.setItem(SESSION_KEY, sid);
    }
    return sid;
  } catch {
    return `s_${Date.now().toString(36)}`;
  }
}

let onApiActivity: (() => void) | null = null;
export function setApiActivityListener(fn: (() => void) | null): void {
  onApiActivity = fn;
}

export async function apiJson<T = Record<string, unknown>>(
  url: string,
  opts?: RequestInit,
): Promise<T> {
  let res: Response;
  try {
    res = await fetch(url, opts);
  } catch {
    throw new Error(
      "Network error: the demo server could not be reached. Check your connection and try again.",
    );
  }
  const text = await res.text();
  let data: Record<string, unknown> | null = null;
  try {
    data = JSON.parse(text) as Record<string, unknown>;
  } catch {
    data = null;
  }
  if (onApiActivity && !url.startsWith("/api/otel/")) {
    onApiActivity();
  }
  if (!res.ok) {
    if (data && typeof data.error === "string") throw new Error(data.error);
    if (res.status === 503 || res.status === 502 || res.status === 504) {
      throw new Error("The demo server is busy or restarting. Try again in a few seconds.");
    }
    throw new Error(`Request failed (HTTP ${res.status}).`);
  }
  if (data === null) {
    throw new Error("The server sent an unreadable response. Try again.");
  }
  return data as T;
}

export function trackProductEvent(
  sessionId: string,
  userId: number,
  eventType: string,
  opts: {
    pagePath?: string;
    categoryId?: number;
    productId?: number;
    orderId?: number;
    detail?: Record<string, unknown>;
  } = {},
): void {
  const payload = {
    session_id: sessionId,
    user_id: userId,
    event_type: eventType,
    page_path: opts.pagePath || window.location.pathname + window.location.search,
    category_id: opts.categoryId || 0,
    product_id: opts.productId || 0,
    order_id: opts.orderId || 0,
    detail: opts.detail || {},
  };
  fetch("/api/events/track", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
    keepalive: true,
  }).catch(() => {});
}
