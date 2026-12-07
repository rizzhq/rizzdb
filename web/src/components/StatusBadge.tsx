export function StatusBadge({ status }: { status: string | null | undefined }) {
  const raw = String(status || "");
  const key = raw.toLowerCase().replace(/[^a-z0-9_]/g, "_");
  const label = raw.replace(/_/g, " ");
  return <span class={`st-badge st-${key}`}>{label}</span>;
}
