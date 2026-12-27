interface ProductIllustrationProps {
  categoryId: number;
  categorySlug?: string;
  colorHex?: string;
  size?: "card" | "pdp" | "mini";
}

function resolveKind(categoryId: number, slug?: string): string {
  const s = (slug || "").toLowerCase();
  if (s.includes("laptop") || categoryId === 1) return "laptop";
  if (s.includes("audio") || s.includes("headphone") || categoryId === 2) return "audio";
  if (s.includes("monitor") || categoryId === 3) return "monitor";
  if (s.includes("keyboard") || categoryId === 4) return "keyboard";
  if (s.includes("storage") || s.includes("ssd") || categoryId === 5) return "storage";
  if (s.includes("network") || s.includes("router") || categoryId === 6) return "network";
  if (s.includes("camera") || categoryId === 7) return "camera";
  return "smarthome";
}

function isVeryLightHex(hex: string): boolean {
  const clean = hex.replace("#", "").trim();
  if (clean.length !== 6) return false;
  const r = parseInt(clean.slice(0, 2), 16);
  const g = parseInt(clean.slice(2, 4), 16);
  const b = parseInt(clean.slice(4, 6), 16);
  if (Number.isNaN(r) || Number.isNaN(g) || Number.isNaN(b)) return false;
  const lum = (0.299 * r + 0.587 * g + 0.114 * b) / 255;
  return lum > 0.78;
}

export function ProductIllustration({
  categoryId,
  categorySlug,
  colorHex = "#334155",
  size = "card",
}: ProductIllustrationProps) {
  const body = colorHex || "#334155";
  const lightSurface = isVeryLightHex(body);
  const stroke = lightSurface ? "#94a3b8" : "rgba(15, 23, 42, 0.22)";
  const accent = lightSurface ? "#cbd5e1" : "#f8fafc";
  const kind = resolveKind(categoryId, categorySlug);
  const cls = `product-svg product-svg-${size}`;

  switch (kind) {
    case "laptop":
      return (
        <svg class={cls} viewBox="0 0 140 110" fill="none" aria-hidden="true">
          <rect x="20" y="16" width="100" height="64" rx="7" fill={body} stroke={stroke} stroke-width="1.6" />
          <rect x="25" y="21" width="90" height="54" rx="4" fill="#1e293b" />
          <path d="M25 21h90v54L60 21z" fill="rgba(255,255,255,0.07)" />
          <circle cx="70" cy="18.5" r="1.2" fill="#94a3b8" />
          <path
            d="M10 82h120l-4 7a4 4 0 0 1-3.5 2H17.5a4 4 0 0 1-3.5-2l-4-7z"
            fill={body}
            stroke={stroke}
            stroke-width="1.3"
            opacity="0.94"
          />
          <rect x="56" y="82.5" width="28" height="3" rx="1.5" fill={accent} opacity="0.65" />
        </svg>
      );
    case "audio":
      return (
        <svg class={cls} viewBox="0 0 140 110" fill="none" aria-hidden="true">
          <path d="M36 58v-6a34 34 0 0 1 68 0v6" stroke={body} stroke-width="7.5" stroke-linecap="round" />
          {lightSurface && (
            <path d="M36 58v-6a34 34 0 0 1 68 0v6" stroke={stroke} stroke-width="1.2" stroke-linecap="round" />
          )}
          <path d="M40 58v-6a30 30 0 0 1 60 0v6" stroke={accent} stroke-width="2" opacity="0.45" />
          <rect x="26" y="54" width="20" height="34" rx="9" fill={body} stroke={stroke} stroke-width="1.4" />
          <rect x="42" y="57" width="7" height="28" rx="3.5" fill="#1f2937" />
          <rect x="94" y="54" width="20" height="34" rx="9" fill={body} stroke={stroke} stroke-width="1.4" />
          <rect x="91" y="57" width="7" height="28" rx="3.5" fill="#1f2937" />
        </svg>
      );
    case "monitor":
      return (
        <svg class={cls} viewBox="0 0 140 110" fill="none" aria-hidden="true">
          <rect x="14" y="16" width="112" height="64" rx="6" fill={body} stroke={stroke} stroke-width="1.5" />
          <rect x="18" y="20" width="104" height="54" rx="3" fill="#0f172a" />
          <path d="M18 20h104L72 74H18V20z" fill="rgba(59,130,246,0.16)" />
          <rect x="64" y="80" width="12" height="14" fill={body} stroke={stroke} stroke-width="1.2" opacity="0.9" />
          <rect x="44" y="92" width="52" height="5" rx="2.5" fill={body} stroke={stroke} stroke-width="1.2" />
        </svg>
      );
    case "keyboard":
      return (
        <svg class={cls} viewBox="0 0 140 110" fill="none" aria-hidden="true">
          <rect x="14" y="30" width="112" height="52" rx="8" fill={body} stroke={stroke} stroke-width="1.5" />
          <rect x="20" y="36" width="100" height="40" rx="4" fill={lightSurface ? "#e2e8f0" : "rgba(255,255,255,0.08)"} />
          <g fill={lightSurface ? "#64748b" : accent} opacity="0.88">
            <rect x="24" y="40" width="9" height="7" rx="1.5" /><rect x="36" y="40" width="9" height="7" rx="1.5" />
            <rect x="48" y="40" width="9" height="7" rx="1.5" /><rect x="60" y="40" width="9" height="7" rx="1.5" />
            <rect x="72" y="40" width="9" height="7" rx="1.5" /><rect x="84" y="40" width="9" height="7" rx="1.5" />
            <rect x="96" y="40" width="9" height="7" rx="1.5" /><rect x="108" y="40" width="8" height="7" rx="1.5" />
            <rect x="24" y="51" width="12" height="7" rx="1.5" /><rect x="39" y="51" width="9" height="7" rx="1.5" />
            <rect x="51" y="51" width="9" height="7" rx="1.5" /><rect x="63" y="51" width="9" height="7" rx="1.5" />
            <rect x="75" y="51" width="9" height="7" rx="1.5" /><rect x="87" y="51" width="9" height="7" rx="1.5" />
            <rect x="99" y="51" width="17" height="7" rx="1.5" />
            <rect x="24" y="62" width="14" height="7" rx="1.5" /><rect x="42" y="62" width="48" height="7" rx="1.5" />
            <rect x="94" y="62" width="10" height="7" rx="1.5" /><rect x="107" y="62" width="9" height="7" rx="1.5" />
          </g>
        </svg>
      );
    case "storage":
      return (
        <svg class={cls} viewBox="0 0 140 110" fill="none" aria-hidden="true">
          <rect x="22" y="34" width="96" height="42" rx="7" fill={body} stroke={stroke} stroke-width="1.5" />
          <rect x="30" y="42" width="22" height="26" rx="3" fill={lightSurface ? "#cbd5e1" : "rgba(255,255,255,0.18)"} />
          <rect x="58" y="42" width="22" height="26" rx="3" fill={lightSurface ? "#cbd5e1" : "rgba(255,255,255,0.18)"} />
          <rect x="86" y="45" width="22" height="8" rx="2" fill="#3b82f6" opacity="0.85" />
          <rect x="86" y="57" width="14" height="4" rx="1.5" fill={lightSurface ? "#64748b" : accent} opacity="0.55" />
          <rect x="118" y="44" width="6" height="22" rx="1.5" fill="#d97706" />
        </svg>
      );
    case "network":
      return (
        <svg class={cls} viewBox="0 0 140 110" fill="none" aria-hidden="true">
          <path d="M36 52l-6-26M104 52l6-26M70 52V22" stroke={lightSurface ? "#64748b" : body} stroke-width="4" stroke-linecap="round" />
          <rect x="20" y="52" width="100" height="32" rx="8" fill={body} stroke={stroke} stroke-width="1.5" />
          <circle cx="36" cy="68" r="3" fill="#10b981" />
          <circle cx="48" cy="68" r="3" fill="#3b82f6" />
          <circle cx="60" cy="68" r="3" fill="#3b82f6" opacity="0.5" />
          <rect x="86" y="64" width="22" height="8" rx="2" fill={lightSurface ? "#cbd5e1" : "rgba(255,255,255,0.18)"} />
        </svg>
      );
    case "camera":
      return (
        <svg class={cls} viewBox="0 0 140 110" fill="none" aria-hidden="true">
          <path d="M46 30l6-10h26l6 10" fill={body} stroke={stroke} stroke-width="1.4" />
          <rect x="22" y="30" width="96" height="58" rx="10" fill={body} stroke={stroke} stroke-width="1.5" />
          <circle cx="72" cy="59" r="22" fill="#111827" stroke={accent} stroke-width="2.5" opacity="0.92" />
          <circle cx="72" cy="59" r="14" fill="#1e293b" />
          <circle cx="72" cy="59" r="7" fill="#0f172a" />
          <circle cx="67" cy="54" r="3" fill="rgba(255,255,255,0.35)" />
          <circle cx="104" cy="41" r="3.5" fill="#ef4444" opacity="0.85" />
        </svg>
      );
    default:
      return (
        <svg class={cls} viewBox="0 0 140 110" fill="none" aria-hidden="true">
          <circle cx="70" cy="55" r="36" fill={body} stroke={stroke} stroke-width="1.6" />
          <circle cx="70" cy="55" r="29" fill="#0f172a" />
          <circle cx="70" cy="55" r="22" stroke="#3b82f6" stroke-width="3" stroke-dasharray="95 45" stroke-linecap="round" />
          <text x="70" y="61" text-anchor="middle" fill="#fff" font-size="16" font-weight="700" font-family="Inter,sans-serif">
            21°
          </text>
        </svg>
      );
  }
}
