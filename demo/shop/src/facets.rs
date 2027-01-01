//! Per-category parametric facet definitions, color swatches, and widget metadata.
//!
//! Every one of the 8 e-shop categories exposes **17 facets** (6 shared + 11 category-specific:
//! 6 categorical, 2 numeric ranges, 3 boolean toggles) across **6 widget types** (`range`,
//! `checkbox`, `chips`, `swatch`, `toggle`, `rating`). Shared facets live in scalar `BITMAP` /
//! `ORDERED` columns on `products`, while all category-specific attributes live in `products.specs`
//! (`JSON NOT NULL`) with real semantic per-category keys backed by dynamic `JsonShredded`
//! subcolumns and a `USING BITMAP (specs)` dynamic JSON path roaring-bitmap index (`docs/internals/indexes-and-segments.md`).

use serde_json::json;

/// Named color swatch with display hex code.
#[derive(Clone, Copy, Debug)]
pub struct ColorDef {
    /// Stored value in `products.color`.
    pub name: &'static str,
    /// CSS hex color for the swatch circle.
    pub hex: &'static str,
}

/// Available product finishes / colors across the catalog.
pub const COLORS: &[ColorDef] = &[
    ColorDef {
        name: "Obsidian Black",
        hex: "#18181b",
    },
    ColorDef {
        name: "Space Gray",
        hex: "#52525b",
    },
    ColorDef {
        name: "Silver Frost",
        hex: "#d4d4d8",
    },
    ColorDef {
        name: "Arctic White",
        hex: "#f8fafc",
    },
    ColorDef {
        name: "Midnight Blue",
        hex: "#1e3a8a",
    },
    ColorDef {
        name: "Titanium",
        hex: "#8c8a85",
    },
    ColorDef {
        name: "Emerald",
        hex: "#047857",
    },
    ColorDef {
        name: "Crimson",
        hex: "#b91c1c",
    },
];

/// Warranty options in months (`products.warranty_months`).
pub const WARRANTIES: &[i64] = &[12, 24, 36, 60];

/// Categorical text facet definition stored in `products.specs` JSON.
#[derive(Clone, Copy, Debug)]
pub struct TextFacetDef {
    /// API query parameter key (e.g. `"s1"`).
    pub key: &'static str,
    /// Semantic JSON key inside `products.specs` (e.g. `"processor"`, `"audio_codec"`).
    pub path: &'static str,
    /// Human-readable label shown in the sidebar and product spec sheet.
    pub label: &'static str,
    /// UI widget style: `"checkbox"` or `"chips"`.
    pub widget: &'static str,
    /// Whether expanded by default in the sidebar.
    pub default_open: bool,
    /// Domain values seeded for this category.
    pub values: &'static [&'static str],
}

/// Numeric range facet definition stored in `products.specs` JSON.
#[derive(Clone, Copy, Debug)]
pub struct NumFacetDef {
    /// API query parameter key (`"n1"` or `"n2"`).
    pub key: &'static str,
    /// Semantic JSON key inside `products.specs` (e.g. `"screen_size_in"`, `"weight_g"`).
    pub path: &'static str,
    /// Human-readable label.
    pub label: &'static str,
    /// Display unit (e.g. `"in"`, `"g"`, `"hrs"`, `"Hz"`).
    pub unit: &'static str,
    /// Slider step size.
    pub step: i64,
    /// Whether expanded by default in the sidebar.
    pub default_open: bool,
    /// Realistic discrete values sampled by the seeder.
    pub values: &'static [i64],
}

/// Boolean toggle facet definition stored in `products.specs` JSON.
#[derive(Clone, Copy, Debug)]
pub struct BoolFacetDef {
    /// API query parameter key (`"b1"`, `"b2"`, or `"b3"`).
    pub key: &'static str,
    /// Semantic JSON key inside `products.specs` (e.g. `"touchscreen"`, `"anc"`).
    pub path: &'static str,
    /// Human-readable label.
    pub label: &'static str,
    /// Probability (0..=100) that a seeded product has this feature enabled.
    pub true_prob_pct: u8,
}

/// Complete schema and domain metadata for one store category.
#[derive(Clone, Copy, Debug)]
pub struct CategorySchema {
    /// Category ID (`1..=8`).
    pub id: i64,
    /// URL slug.
    pub slug: &'static str,
    /// Display name.
    pub name: &'static str,
    /// Short marketing subtitle.
    pub tagline: &'static str,
    /// Category icon key for the frontend SVG set.
    pub icon: &'static str,
    /// Realistic `(min_cents, max_cents)` price range for seeding.
    pub price_range_cents: (i64, i64),
    /// Product model noun templates.
    pub nouns: &'static [&'static str],
    /// Words that name the category, seeded into every product's `tags` column with the
    /// category name and full-text indexed (product names do not contain them: "Kinetix Apex
    /// Book 17" is a laptop). Singular forms: the index stems plurals.
    pub tags: &'static [&'static str],
    /// 6 categorical text facets in `products.specs`.
    pub text_facets: [TextFacetDef; 6],
    /// 2 numeric range facets in `products.specs`.
    pub num_facets: [NumFacetDef; 2],
    /// 3 boolean feature facets in `products.specs`.
    pub bool_facets: [BoolFacetDef; 3],
}

impl CategorySchema {
    /// Serializes category metadata and all 17 facet definitions for the frontend.
    pub fn to_json(&self) -> serde_json::Value {
        let text: Vec<serde_json::Value> = self
            .text_facets
            .iter()
            .map(|f| {
                json!({
                    "key": f.key,
                    "path": f.path,
                    "label": f.label,
                    "widget": f.widget,
                    "default_open": f.default_open,
                    "values": f.values,
                })
            })
            .collect();
        let nums: Vec<serde_json::Value> = self
            .num_facets
            .iter()
            .map(|f| {
                let min = f.values.iter().copied().min().unwrap_or(0);
                let max = f.values.iter().copied().max().unwrap_or(0);
                json!({
                    "key": f.key,
                    "path": f.path,
                    "label": f.label,
                    "widget": "range",
                    "unit": f.unit,
                    "min": min,
                    "max": max,
                    "step": f.step,
                    "default_open": f.default_open,
                })
            })
            .collect();
        let bools: Vec<serde_json::Value> = self
            .bool_facets
            .iter()
            .map(|f| {
                json!({
                    "key": f.key,
                    "path": f.path,
                    "label": f.label,
                    "widget": "toggle",
                })
            })
            .collect();
        json!({
            "id": self.id,
            "slug": self.slug,
            "name": self.name,
            "tagline": self.tagline,
            "icon": self.icon,
            "price_min_cents": self.price_range_cents.0,
            "price_max_cents": self.price_range_cents.1,
            "facet_count": 6 + self.text_facets.len() + self.num_facets.len() + self.bool_facets.len(),
            "text_facets": text,
            "num_facets": nums,
            "bool_facets": bools,
        })
    }
}

/// Looks up a category schema by ID (`1..=8`).
pub fn category_by_id(id: i64) -> Option<&'static CategorySchema> {
    CATEGORY_SCHEMAS.iter().find(|c| c.id == id)
}

/// Color hex lookup for a stored color name.
pub fn color_hex(name: &str) -> &'static str {
    COLORS
        .iter()
        .find(|c| c.name == name)
        .map_or("#64748b", |c| c.hex)
}

/// All 8 category schemas with 17 facets each.
pub const CATEGORY_SCHEMAS: &[CategorySchema] = &[
    // 1. Laptops & Ultrabooks
    CategorySchema {
        id: 1,
        slug: "laptops",
        name: "Laptops & Ultrabooks",
        tagline: "Workstations, ultrabooks & creator machines",
        icon: "laptop",
        price_range_cents: (69_900, 389_900),
        nouns: &[
            "Book 14",
            "Book 16",
            "Workstation",
            "Blade",
            "Ultrabook",
            "StudioBook",
        ],
        tags: &["laptop", "notebook", "ultrabook", "computer"],
        text_facets: [
            TextFacetDef {
                key: "s1",
                path: "processor",
                label: "Processor",
                widget: "checkbox",
                default_open: true,
                values: &[
                    "M4 Pro",
                    "M4 Max",
                    "Core Ultra 9",
                    "Core Ultra 7",
                    "Ryzen AI 9",
                    "Ryzen 7",
                ],
            },
            TextFacetDef {
                key: "s2",
                path: "ram",
                label: "Memory (RAM)",
                widget: "chips",
                default_open: true,
                values: &["16 GB", "24 GB", "32 GB", "64 GB", "128 GB"],
            },
            TextFacetDef {
                key: "s3",
                path: "storage",
                label: "SSD Storage",
                widget: "chips",
                default_open: true,
                values: &["512 GB", "1 TB", "2 TB", "4 TB"],
            },
            TextFacetDef {
                key: "s4",
                path: "display_panel",
                label: "Display Panel",
                widget: "checkbox",
                default_open: false,
                values: &["OLED 120Hz", "Mini-LED", "IPS 165Hz", "Retina IPS"],
            },
            TextFacetDef {
                key: "s5",
                path: "gpu",
                label: "Graphics (GPU)",
                widget: "checkbox",
                default_open: false,
                values: &[
                    "Integrated",
                    "RTX 4060",
                    "RTX 4070",
                    "RTX 4090",
                    "Radeon RX",
                ],
            },
            TextFacetDef {
                key: "s6",
                path: "os",
                label: "Operating System",
                widget: "checkbox",
                default_open: false,
                values: &["macOS", "Windows 11 Pro", "Linux Fedora", "No OS"],
            },
        ],
        num_facets: [
            NumFacetDef {
                key: "n1",
                path: "screen_size_in",
                label: "Screen Size",
                unit: "\"",
                step: 1,
                default_open: true,
                values: &[13, 14, 15, 16, 17],
            },
            NumFacetDef {
                key: "n2",
                path: "weight_g",
                label: "Weight",
                unit: "g",
                step: 100,
                default_open: false,
                values: &[950, 1200, 1400, 1650, 1950, 2300, 2600],
            },
        ],
        bool_facets: [
            BoolFacetDef {
                key: "b1",
                path: "backlit_keyboard",
                label: "Backlit Keyboard",
                true_prob_pct: 82,
            },
            BoolFacetDef {
                key: "b2",
                path: "touchscreen",
                label: "Touchscreen",
                true_prob_pct: 36,
            },
            BoolFacetDef {
                key: "b3",
                path: "thunderbolt4",
                label: "Thunderbolt 4 / USB4",
                true_prob_pct: 74,
            },
        ],
    },
    // 2. Headphones & Audio
    CategorySchema {
        id: 2,
        slug: "audio",
        name: "Headphones & Audio",
        tagline: "ANC headphones, planar cans, earbuds & DACs",
        icon: "audio",
        price_range_cents: (4_900, 149_900),
        nouns: &[
            "ANC Headset",
            "TWS Earbuds",
            "DAC Amp",
            "Studio Cans",
            "Planar Monitor",
            "Reference Speaker",
        ],
        tags: &["headphone", "headset", "earbud", "earphone", "audio"],
        text_facets: [
            TextFacetDef {
                key: "s1",
                path: "form_factor",
                label: "Form Factor",
                widget: "checkbox",
                default_open: true,
                values: &[
                    "Over-Ear",
                    "In-Ear TWS",
                    "On-Ear",
                    "Open-Back",
                    "Desktop DAC",
                    "Bookshelf",
                ],
            },
            TextFacetDef {
                key: "s2",
                path: "connectivity",
                label: "Connectivity",
                widget: "checkbox",
                default_open: true,
                values: &[
                    "Bluetooth 5.4",
                    "USB-C + 3.5mm",
                    "Balanced 4.4mm",
                    "2.4 GHz + BT",
                    "XLR / Optical",
                ],
            },
            TextFacetDef {
                key: "s3",
                path: "audio_codec",
                label: "Audio Codec",
                widget: "chips",
                default_open: true,
                values: &["LDAC", "aptX Lossless", "AAC", "LC3 LE Audio", "PCM 32-bit"],
            },
            TextFacetDef {
                key: "s4",
                path: "water_resistance",
                label: "Water Resistance",
                widget: "chips",
                default_open: false,
                values: &["None", "IPX4", "IPX5", "IP55", "IP67"],
            },
            TextFacetDef {
                key: "s5",
                path: "driver_type",
                label: "Driver Type",
                widget: "checkbox",
                default_open: false,
                values: &["Dynamic", "Planar Magnetic", "Balanced Armature", "Hybrid"],
            },
            TextFacetDef {
                key: "s6",
                path: "acoustic_design",
                label: "Acoustic Design",
                widget: "checkbox",
                default_open: false,
                values: &["Closed-Back", "Open-Back", "Semi-Open", "In-Ear Sealed"],
            },
        ],
        num_facets: [
            NumFacetDef {
                key: "n1",
                path: "battery_life_hrs",
                label: "Battery Life",
                unit: "hrs",
                step: 4,
                default_open: true,
                values: &[8, 12, 24, 36, 48, 60, 80],
            },
            NumFacetDef {
                key: "n2",
                path: "driver_size_mm",
                label: "Driver Size",
                unit: "mm",
                step: 2,
                default_open: false,
                values: &[8, 11, 30, 40, 45, 50],
            },
        ],
        bool_facets: [
            BoolFacetDef {
                key: "b1",
                path: "anc",
                label: "Active Noise Cancelling",
                true_prob_pct: 64,
            },
            BoolFacetDef {
                key: "b2",
                path: "microphone",
                label: "Built-in Microphone",
                true_prob_pct: 78,
            },
            BoolFacetDef {
                key: "b3",
                path: "multipoint",
                label: "Multipoint Pairing",
                true_prob_pct: 58,
            },
        ],
    },
    // 3. Monitors & Displays
    CategorySchema {
        id: 3,
        slug: "monitors",
        name: "Monitors & Displays",
        tagline: "4K OLED, 5K Retina & high-refresh ultrawides",
        icon: "monitor",
        price_range_cents: (24_900, 219_900),
        nouns: &[
            "4K Pro Display",
            "QD-OLED 32\"",
            "Ultrawide 34\"",
            "5K Studio",
            "240Hz Gaming",
            "Creator 27\"",
        ],
        tags: &["monitor", "display", "screen"],
        text_facets: [
            TextFacetDef {
                key: "s1",
                path: "resolution",
                label: "Resolution",
                widget: "checkbox",
                default_open: true,
                values: &[
                    "1440p QHD",
                    "4K UHD",
                    "5K Retina",
                    "3440x1440 UW",
                    "5120x1440 DQHD",
                ],
            },
            TextFacetDef {
                key: "s2",
                path: "panel_type",
                label: "Panel Type",
                widget: "checkbox",
                default_open: true,
                values: &["QD-OLED", "WOLED", "IPS Black", "Fast IPS", "Mini-LED VA"],
            },
            TextFacetDef {
                key: "s3",
                path: "refresh_rate",
                label: "Refresh Rate",
                widget: "chips",
                default_open: true,
                values: &["60 Hz", "120 Hz", "144 Hz", "240 Hz", "360 Hz"],
            },
            TextFacetDef {
                key: "s4",
                path: "aspect_ratio",
                label: "Aspect Ratio",
                widget: "chips",
                default_open: false,
                values: &["16:9", "21:9", "32:9", "16:10"],
            },
            TextFacetDef {
                key: "s5",
                path: "hdr_tier",
                label: "HDR Tier",
                widget: "checkbox",
                default_open: false,
                values: &["HDR400", "HDR600", "TrueBlack 400", "HDR1000", "SDR"],
            },
            TextFacetDef {
                key: "s6",
                path: "primary_input",
                label: "Primary Input",
                widget: "checkbox",
                default_open: false,
                values: &[
                    "USB-C 96W PD",
                    "DisplayPort 2.1",
                    "HDMI 2.1",
                    "Thunderbolt 4",
                ],
            },
        ],
        num_facets: [
            NumFacetDef {
                key: "n1",
                path: "screen_size_in",
                label: "Screen Size",
                unit: "\"",
                step: 1,
                default_open: true,
                values: &[24, 27, 32, 34, 38, 42, 49],
            },
            NumFacetDef {
                key: "n2",
                path: "brightness_nits",
                label: "Peak Brightness",
                unit: "nits",
                step: 50,
                default_open: false,
                values: &[300, 400, 600, 800, 1000, 1200],
            },
        ],
        bool_facets: [
            BoolFacetDef {
                key: "b1",
                path: "curved",
                label: "Curved Display",
                true_prob_pct: 38,
            },
            BoolFacetDef {
                key: "b2",
                path: "kvm_switch",
                label: "Built-in KVM Switch",
                true_prob_pct: 52,
            },
            BoolFacetDef {
                key: "b3",
                path: "height_adjustable",
                label: "Height-Adjustable Stand",
                true_prob_pct: 84,
            },
        ],
    },
    // 4. Mechanical Keyboards
    CategorySchema {
        id: 4,
        slug: "keyboards",
        name: "Mechanical Keyboards",
        tagline: "Custom CNC aluminum, Hall-effect & QMK/VIA boards",
        icon: "keyboard",
        price_range_cents: (7_900, 44_900),
        nouns: &[
            "65% Custom",
            "75% Aluminum",
            "TKL Wireless",
            "Split Ergo",
            "Hall-Effect 80%",
            "Low-Profile 60%",
        ],
        tags: &["keyboard"],
        text_facets: [
            TextFacetDef {
                key: "s1",
                path: "layout",
                label: "Layout",
                widget: "chips",
                default_open: true,
                values: &["60%", "65%", "75%", "TKL 80%", "Full 100%", "Split Ergo"],
            },
            TextFacetDef {
                key: "s2",
                path: "switch_type",
                label: "Switch Type",
                widget: "checkbox",
                default_open: true,
                values: &[
                    "Linear Red",
                    "Tactile Brown",
                    "Clicky Blue",
                    "Hall Effect",
                    "Silent Tactile",
                    "Low-Profile",
                ],
            },
            TextFacetDef {
                key: "s3",
                path: "case_material",
                label: "Case Material",
                widget: "checkbox",
                default_open: true,
                values: &[
                    "CNC Aluminum",
                    "Polycarbonate",
                    "ABS Plastic",
                    "Brass + Alu",
                ],
            },
            TextFacetDef {
                key: "s4",
                path: "keycaps",
                label: "Keycaps",
                widget: "checkbox",
                default_open: false,
                values: &["Double-Shot PBT", "Dye-Sub PBT", "ABS Shine-Thru", "POM"],
            },
            TextFacetDef {
                key: "s5",
                path: "mounting_style",
                label: "Mounting Style",
                widget: "checkbox",
                default_open: false,
                values: &["Gasket Mount", "Top Mount", "Tray Mount", "Leaf-Spring"],
            },
            TextFacetDef {
                key: "s6",
                path: "firmware",
                label: "Firmware",
                widget: "chips",
                default_open: false,
                values: &["QMK / VIA", "ZMK Wireless", "VIAL", "Proprietary"],
            },
        ],
        num_facets: [
            NumFacetDef {
                key: "n1",
                path: "polling_rate_hz",
                label: "Polling Rate",
                unit: "Hz",
                step: 125,
                default_open: true,
                values: &[125, 1000, 2000, 4000, 8000],
            },
            NumFacetDef {
                key: "n2",
                path: "actuation_force_gf",
                label: "Actuation Force",
                unit: "gf",
                step: 5,
                default_open: false,
                values: &[35, 42, 45, 50, 55, 62, 67],
            },
        ],
        bool_facets: [
            BoolFacetDef {
                key: "b1",
                path: "hot_swap",
                label: "Hot-Swappable PCB",
                true_prob_pct: 86,
            },
            BoolFacetDef {
                key: "b2",
                path: "tri_mode_wireless",
                label: "Tri-Mode Wireless",
                true_prob_pct: 68,
            },
            BoolFacetDef {
                key: "b3",
                path: "per_key_rgb",
                label: "Per-Key RGB",
                true_prob_pct: 72,
            },
        ],
    },
    // 5. SSDs & Storage
    CategorySchema {
        id: 5,
        slug: "storage",
        name: "SSDs & Storage",
        tagline: "PCIe 5.0 NVMe drives, USB4 externals & NAS arrays",
        icon: "storage",
        price_range_cents: (5_900, 129_900),
        nouns: &[
            "NVMe Gen5",
            "NVMe Pro",
            "USB4 Portable SSD",
            "4-Bay NAS",
            "Workstation Drive",
            "Rugged SSD",
        ],
        tags: &["ssd", "storage", "drive", "nvme"],
        text_facets: [
            TextFacetDef {
                key: "s1",
                path: "form_factor",
                label: "Form Factor",
                widget: "checkbox",
                default_open: true,
                values: &[
                    "M.2 2280",
                    "M.2 2230",
                    "2.5\" SATA",
                    "External USB4",
                    "4-Bay NAS",
                ],
            },
            TextFacetDef {
                key: "s2",
                path: "interface",
                label: "Interface",
                widget: "checkbox",
                default_open: true,
                values: &[
                    "PCIe 5.0 x4",
                    "PCIe 4.0 x4",
                    "USB4 40Gbps",
                    "Thunderbolt 4",
                    "SATA III",
                ],
            },
            TextFacetDef {
                key: "s3",
                path: "capacity",
                label: "Capacity",
                widget: "chips",
                default_open: true,
                values: &["500 GB", "1 TB", "2 TB", "4 TB", "8 TB"],
            },
            TextFacetDef {
                key: "s4",
                path: "nand_type",
                label: "NAND Type",
                widget: "chips",
                default_open: false,
                values: &["TLC 3D NAND", "QLC 3D NAND", "MLC Pro"],
            },
            TextFacetDef {
                key: "s5",
                path: "endurance_class",
                label: "Endurance Class",
                widget: "checkbox",
                default_open: false,
                values: &["Consumer", "Prosumer", "Workstation", "NAS 24/7"],
            },
            TextFacetDef {
                key: "s6",
                path: "encryption",
                label: "Encryption",
                widget: "checkbox",
                default_open: false,
                values: &["AES-256 TCG Opal", "Hardware AES", "Software Only"],
            },
        ],
        num_facets: [
            NumFacetDef {
                key: "n1",
                path: "read_speed_mbps",
                label: "Seq. Read Speed",
                unit: "MB/s",
                step: 500,
                default_open: true,
                values: &[550, 2000, 3800, 5200, 7400, 12400, 14500],
            },
            NumFacetDef {
                key: "n2",
                path: "endurance_tbw",
                label: "Endurance",
                unit: "TBW",
                step: 100,
                default_open: false,
                values: &[300, 600, 1200, 2400, 4000, 6000],
            },
        ],
        bool_facets: [
            BoolFacetDef {
                key: "b1",
                path: "heatsink",
                label: "Integrated Heatsink",
                true_prob_pct: 48,
            },
            BoolFacetDef {
                key: "b2",
                path: "dram_cache",
                label: "DRAM Cache",
                true_prob_pct: 74,
            },
            BoolFacetDef {
                key: "b3",
                path: "ip67_rugged",
                label: "IP67 Ruggedized",
                true_prob_pct: 28,
            },
        ],
    },
    // 6. Routers & Networking
    CategorySchema {
        id: 6,
        slug: "networking",
        name: "Routers & Networking",
        tagline: "Wi-Fi 7 routers, 10GbE SFP+ switches & PoE gateways",
        icon: "network",
        price_range_cents: (6_900, 119_900),
        nouns: &[
            "Wi-Fi 7 Router",
            "10G Managed Switch",
            "Mesh Tri-Band",
            "PoE Gateway",
            "SFP+ Aggregation",
            "Fiber NIC",
        ],
        tags: &["router", "networking", "wifi"],
        text_facets: [
            TextFacetDef {
                key: "s1",
                path: "wifi_standard",
                label: "Wi-Fi Standard",
                widget: "chips",
                default_open: true,
                values: &["Wi-Fi 7", "Wi-Fi 6E", "Wi-Fi 6", "Wired Only"],
            },
            TextFacetDef {
                key: "s2",
                path: "device_type",
                label: "Device Type",
                widget: "checkbox",
                default_open: true,
                values: &[
                    "Router",
                    "Mesh System",
                    "Managed Switch",
                    "PoE Gateway",
                    "NIC / Adapter",
                ],
            },
            TextFacetDef {
                key: "s3",
                path: "wan_uplink",
                label: "WAN / Uplink",
                widget: "chips",
                default_open: true,
                values: &["10G SFP+", "10G RJ45", "2.5G RJ45", "1G RJ45"],
            },
            TextFacetDef {
                key: "s4",
                path: "frequency_bands",
                label: "Frequency Bands",
                widget: "checkbox",
                default_open: false,
                values: &["Quad-Band", "Tri-Band 6GHz", "Dual-Band", "Wired Only"],
            },
            TextFacetDef {
                key: "s5",
                path: "management",
                label: "Management",
                widget: "checkbox",
                default_open: false,
                values: &[
                    "Web + CLI",
                    "Cloud Controller",
                    "OpenWrt Ready",
                    "Unmanaged",
                ],
            },
            TextFacetDef {
                key: "s6",
                path: "form_factor",
                label: "Form Factor",
                widget: "checkbox",
                default_open: false,
                values: &["Desktop", "Rackmount 1U", "Wall / Ceiling", "PCIe Card"],
            },
        ],
        num_facets: [
            NumFacetDef {
                key: "n1",
                path: "lan_ports",
                label: "LAN Ports",
                unit: "ports",
                step: 1,
                default_open: true,
                values: &[1, 2, 4, 8, 12, 16, 24],
            },
            NumFacetDef {
                key: "n2",
                path: "max_throughput_mbps",
                label: "Max Throughput",
                unit: "Mbps",
                step: 1000,
                default_open: false,
                values: &[1000, 2500, 5400, 10000, 18000, 24000],
            },
        ],
        bool_facets: [
            BoolFacetDef {
                key: "b1",
                path: "poe_support",
                label: "PoE / PoE+ Support",
                true_prob_pct: 54,
            },
            BoolFacetDef {
                key: "b2",
                path: "wireguard_vpn",
                label: "WireGuard VPN",
                true_prob_pct: 72,
            },
            BoolFacetDef {
                key: "b3",
                path: "multi_gig_ports",
                label: "Multi-Gig 2.5G+ Ports",
                true_prob_pct: 68,
            },
        ],
    },
    // 7. Cameras & Optics
    CategorySchema {
        id: 7,
        slug: "cameras",
        name: "Cameras & Optics",
        tagline: "Full-frame mirrorless bodies, fast primes & cinema rigs",
        icon: "camera",
        price_range_cents: (29_900, 449_900),
        nouns: &[
            "Mirrorless Body",
            "35mm f/1.4 Prime",
            "50mm f/1.2",
            "24-70mm f/2.8",
            "8K Cinema Cam",
            "Action Pro",
        ],
        tags: &["camera", "lens", "optics"],
        text_facets: [
            TextFacetDef {
                key: "s1",
                path: "sensor_format",
                label: "Sensor Format",
                widget: "checkbox",
                default_open: true,
                values: &[
                    "Full Frame",
                    "APS-C",
                    "Micro Four Thirds",
                    "1-inch",
                    "Medium Format",
                ],
            },
            TextFacetDef {
                key: "s2",
                path: "lens_mount",
                label: "Lens Mount",
                widget: "chips",
                default_open: true,
                values: &[
                    "E-Mount",
                    "RF-Mount",
                    "Z-Mount",
                    "L-Mount",
                    "X-Mount",
                    "Fixed Lens",
                ],
            },
            TextFacetDef {
                key: "s3",
                path: "product_type",
                label: "Product Type",
                widget: "checkbox",
                default_open: true,
                values: &[
                    "Mirrorless Body",
                    "Prime Lens",
                    "Zoom Lens",
                    "Action Cam",
                    "Cinema Rig",
                ],
            },
            TextFacetDef {
                key: "s4",
                path: "max_video",
                label: "Max Video",
                widget: "chips",
                default_open: false,
                values: &["8K 30p", "6K Open Gate", "4K 120p", "4K 60p", "Photo Only"],
            },
            TextFacetDef {
                key: "s5",
                path: "card_slot",
                label: "Card Slot",
                widget: "checkbox",
                default_open: false,
                values: &[
                    "Dual CFexpress B",
                    "Dual SD UHS-II",
                    "CFexpress + SD",
                    "microSD",
                ],
            },
            TextFacetDef {
                key: "s6",
                path: "autofocus",
                label: "Autofocus",
                widget: "checkbox",
                default_open: false,
                values: &[
                    "AI Subject Track",
                    "Dual Pixel Phase",
                    "Hybrid Contrast",
                    "Manual Focus",
                ],
            },
        ],
        num_facets: [
            NumFacetDef {
                key: "n1",
                path: "resolution_mp",
                label: "Resolution",
                unit: "MP",
                step: 2,
                default_open: true,
                values: &[12, 24, 33, 45, 50, 61],
            },
            NumFacetDef {
                key: "n2",
                path: "weight_g",
                label: "Weight",
                unit: "g",
                step: 50,
                default_open: false,
                values: &[160, 320, 480, 650, 820, 1050, 1200],
            },
        ],
        bool_facets: [
            BoolFacetDef {
                key: "b1",
                path: "ibis",
                label: "In-Body Stabilization",
                true_prob_pct: 66,
            },
            BoolFacetDef {
                key: "b2",
                path: "weather_sealed",
                label: "Weather Sealed",
                true_prob_pct: 74,
            },
            BoolFacetDef {
                key: "b3",
                path: "articulating_screen",
                label: "Articulating Screen",
                true_prob_pct: 62,
            },
        ],
    },
    // 8. Smart Home & IoT
    CategorySchema {
        id: 8,
        slug: "smart-home",
        name: "Smart Home & IoT",
        tagline: "Matter over Thread, Zigbee sensors & local-first automation",
        icon: "home",
        price_range_cents: (2_900, 49_900),
        nouns: &[
            "Matter Thermostat",
            "Thread Hub",
            "Smart Lock Pro",
            "Air Quality Sensor",
            "LED Light Strip",
            "PoE Security Cam",
        ],
        tags: &["smart", "home", "smarthome", "iot", "hub"],
        text_facets: [
            TextFacetDef {
                key: "s1",
                path: "protocol",
                label: "Protocol",
                widget: "checkbox",
                default_open: true,
                values: &[
                    "Matter / Thread",
                    "Zigbee 3.0",
                    "Wi-Fi 6",
                    "Z-Wave LR",
                    "Bluetooth Mesh",
                ],
            },
            TextFacetDef {
                key: "s2",
                path: "ecosystem",
                label: "Ecosystem",
                widget: "checkbox",
                default_open: true,
                values: &[
                    "Home Assistant",
                    "Apple Home",
                    "Google Home",
                    "Amazon Alexa",
                    "Universal Matter",
                ],
            },
            TextFacetDef {
                key: "s3",
                path: "device_class",
                label: "Device Class",
                widget: "checkbox",
                default_open: true,
                values: &[
                    "Thermostat",
                    "Smart Lock",
                    "Hub / Bridge",
                    "Air Sensor",
                    "Lighting",
                    "Security Cam",
                ],
            },
            TextFacetDef {
                key: "s4",
                path: "power_source",
                label: "Power Source",
                widget: "chips",
                default_open: false,
                values: &[
                    "USB-C / Mains",
                    "Battery AA/CR",
                    "Rechargeable",
                    "PoE",
                    "Hardwired 24V",
                ],
            },
            TextFacetDef {
                key: "s5",
                path: "mounting",
                label: "Mounting",
                widget: "checkbox",
                default_open: false,
                values: &[
                    "Wall Flush",
                    "Tabletop",
                    "Door / Mortise",
                    "Magnetic",
                    "Outdoor IP65",
                ],
            },
            TextFacetDef {
                key: "s6",
                path: "local_control",
                label: "Local Control",
                widget: "chips",
                default_open: false,
                values: &["100% Local API", "Local + Cloud", "Cloud Required"],
            },
        ],
        num_facets: [
            NumFacetDef {
                key: "n1",
                path: "battery_life_mo",
                label: "Battery Life",
                unit: "mo",
                step: 1,
                default_open: true,
                values: &[0, 3, 6, 12, 18, 24],
            },
            NumFacetDef {
                key: "n2",
                path: "operating_range_m",
                label: "Operating Range",
                unit: "m",
                step: 10,
                default_open: false,
                values: &[15, 30, 50, 80, 120, 150],
            },
        ],
        bool_facets: [
            BoolFacetDef {
                key: "b1",
                path: "matter_certified",
                label: "Matter Certified",
                true_prob_pct: 68,
            },
            BoolFacetDef {
                key: "b2",
                path: "works_offline",
                label: "Works Offline / Local",
                true_prob_pct: 78,
            },
            BoolFacetDef {
                key: "b3",
                path: "outdoor_ip65",
                label: "Outdoor Rated (IP65)",
                true_prob_pct: 34,
            },
        ],
    },
];
