//! Schema definition and deterministic realistic e-shop data generator.

use std::sync::Arc;

use rizzdb::{Database, Durability, Result, Value};
use rizzdb_events::EventStore;

use crate::facets::{CATEGORY_SCHEMAS, COLORS, WARRANTIES};

/// Preset dataset scale for the demo e-shop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scale {
    /// Minimal fast-test preset: 100 products, 48 users, 36 orders (covers all categories,
    /// facets, FTS, pagination, and hot-SKU checkout in < 1 s in debug builds).
    Tiny,
    /// Fast smoke/test preset: 1k products, 1k users, 3k orders.
    Small,
    /// Cloud Run default preset: 10k products, 10k users, 40k orders (~100k order items).
    Medium,
    /// Stress preset: 50k products, 20k users, 100k orders (~250k order items).
    Large,
    /// 1M-product challenge preset: 1,000,000 products, 20k users, 50k orders (~125k order items).
    Xl,
    /// Out-of-RAM 2.5M-product preset: 2,500,000 products, 25k users, 60k orders (~1.1-1.3 GB on disk).
    Xxl,
    /// 10M-product scale preset: 10,000,000 products, 50k users, 100k orders.
    TenM,
}

impl Scale {
    /// Parses `"tiny"`, `"small"`, `"medium"`, `"large"`, `"xl"` / `"1m"`, `"xxl"` / `"2.5m"`, or
    /// `"10m"` / `"tenm"` (ASCII case-insensitive).
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "tiny" => Some(Self::Tiny),
            "small" => Some(Self::Small),
            "medium" => Some(Self::Medium),
            "large" => Some(Self::Large),
            "xl" | "1m" => Some(Self::Xl),
            "xxl" | "2.5m" => Some(Self::Xxl),
            "10m" | "tenm" => Some(Self::TenM),
            _ => None,
        }
    }

    /// `(products, users, orders)` counts for this scale.
    pub const fn counts(self) -> (usize, usize, usize) {
        match self {
            Self::Tiny => (100, 48, 36),
            Self::Small => (1_000, 1_000, 3_000),
            Self::Medium => (10_000, 10_000, 40_000),
            Self::Large => (50_000, 20_000, 100_000),
            Self::Xl => (1_000_000, 20_000, 50_000),
            Self::Xxl => (2_500_000, 25_000, 60_000),
            Self::TenM => (10_000_000, 50_000, 100_000),
        }
    }
}

/// Summary returned by [`seed_database`].
#[derive(Clone, Debug)]
pub struct SeedSummary {
    /// Number of categories inserted.
    pub categories: usize,
    /// Number of products inserted.
    pub products: usize,
    /// Number of users inserted.
    pub users: usize,
    /// Number of orders inserted.
    pub orders: usize,
    /// Number of order line items inserted.
    pub order_items: usize,
    /// Number of distinct behavioral event marks recorded in `EventStore`.
    pub event_marks: usize,
}

/// Categories in the demo store: `(id, slug, display_name)`.
pub const CATEGORIES: &[(i64, &str, &str)] = &[
    (1, "laptops", "Laptops & Ultrabooks"),
    (2, "audio", "Headphones & Audio"),
    (3, "monitors", "Monitors & Displays"),
    (4, "keyboards", "Mechanical Keyboards"),
    (5, "storage", "SSDs & Storage"),
    (6, "networking", "Routers & Networking"),
    (7, "cameras", "Cameras & Optics"),
    (8, "smart-home", "Smart Home & IoT"),
];

/// Brands available across the catalog.
pub const BRANDS: &[&str] = &[
    "NordTech", "Aether", "Kinetix", "Solis", "Vektor", "PrismLab", "Monolith", "Stratos",
    "Valkyrie", "Halcyon",
];

const ADJECTIVES: &[&str] = &[
    "Pro", "Air", "Ultra", "Studio", "Core", "Apex", "Nano", "Prime", "Stealth", "Pulse", "Max",
    "Lite",
];

const CITIES: &[&str] = &[
    "Prague",
    "Brno",
    "Berlin",
    "Vienna",
    "Zurich",
    "London",
    "Amsterdam",
    "Warsaw",
    "Munich",
    "Stockholm",
];

const FIRST_NAMES: &[&str] = &[
    "Elena", "Lukas", "Clara", "Martin", "Sofia", "Jakub", "Hannah", "Tomas", "Maja", "Oliver",
    "Tereza", "Daniel", "Nora", "Filip", "Emma", "Jan", "Lea", "David", "Amelie", "Marek", "Freya",
    "Adam", "Julia", "Ondrej", "Astrid", "Simon", "Klara", "Max", "Helena", "Viktor", "Laura",
    "Matej", "Nina", "Stefan", "Eva", "Jonas", "Zuzana", "Liam", "Mia", "Petr",
];

const LAST_NAMES: &[&str] = &[
    "Novak",
    "Richter",
    "Lindqvist",
    "Dvorak",
    "Weber",
    "Kowalski",
    "Fischer",
    "Svoboda",
    "Meyer",
    "Horak",
    "Bauer",
    "Nielsen",
    "Kral",
    "Berger",
    "De Vries",
    "Prochazka",
    "Hoffmann",
    "Svensson",
    "Benes",
    "Wagner",
    "Nowak",
    "Cerny",
    "Keller",
    "Bakker",
    "Fiala",
    "Schulz",
    "Holm",
    "Vesely",
    "Schneider",
    "Wisniewski",
    "Marek",
    "Hartmann",
    "Eriksen",
    "Pokorny",
    "Klein",
    "Jansen",
    "Kucera",
    "Vogel",
    "Hansen",
    "Ruzicka",
];

const ORDER_STATUSES: &[&str] = &["paid", "shipped", "delivered", "delivered", "cancelled"];

/// Fulfillment warehouses: `(id, code, name, city, country)`.
pub const WAREHOUSES: &[(i64, &str, &str, &str, &str)] = &[
    (1, "PRG-1", "Prague Central Hub", "Prague", "CZ"),
    (2, "BER-1", "Berlin North Depot", "Berlin", "DE"),
    (3, "VIE-1", "Vienna South Hub", "Vienna", "AT"),
];

/// Shipping carriers used by the logistics module.
pub const CARRIERS: &[&str] = &[
    "DHL Express",
    "UPS Standard",
    "DPD Parcel",
    "FedEx Priority",
];

const COUNTRIES: &[(&str, &str)] = &[
    ("Prague", "CZ"),
    ("Brno", "CZ"),
    ("Berlin", "DE"),
    ("Munich", "DE"),
    ("Vienna", "AT"),
    ("Zurich", "CH"),
    ("London", "GB"),
    ("Amsterdam", "NL"),
    ("Warsaw", "PL"),
    ("Stockholm", "SE"),
];

const REVIEW_TITLES: &[&str] = &[
    "Outstanding build quality and speed",
    "Great value for everyday workstation use",
    "Quiet thermals even under heavy load",
    "Solid hardware, minor setup quirks",
    "Exceeded expectations out of the box",
    "Fast shipping and crisp display",
    "Good overall but battery could be longer",
    "Reliable daily driver for engineering work",
];

const REVIEW_BODIES: &[&str] = &[
    "Used this across two sprints of local builds and heavy multitasking with zero hiccups.",
    "Packaging was spotless from the Prague hub and setup took under five minutes.",
    "Measured thermals and acoustics stay remarkably low compared to last year's model.",
    "Excellent ergonomics and crisp finish. Firmware update fixed the initial sleep issue.",
    "Exactly as specified in the technical sheet. Would order again for the rest of the team.",
    "Delivery arrived a day early and everything worked immediately with USB-C docking.",
];

/// Deterministic xorshift64* PRNG (zero dependencies, reproducible across runs).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn range(&mut self, n: usize) -> usize {
        (self.next_u64() as usize) % n
    }
}

/// Creates the demo e-shop tables (without secondary indexes) if not already present.
pub fn ensure_tables(db: &Database) -> Result<()> {
    let tables = [
        "CREATE TABLE IF NOT EXISTS categories (
            id BIGINT PRIMARY KEY,
            slug TEXT NOT NULL,
            name TEXT NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS products (
            id BIGINT PRIMARY KEY,
            sku TEXT NOT NULL,
            name TEXT NOT NULL,
            category_id BIGINT NOT NULL,
            brand TEXT NOT NULL,
            color TEXT NOT NULL,
            warranty_months BIGINT NOT NULL,
            price_cents BIGINT NOT NULL,
            stock BIGINT NOT NULL,
            in_stock BOOL NOT NULL,
            rating_tenths BIGINT NOT NULL,
            specs JSON NOT NULL,
            tags TEXT NOT NULL
        ) WITH (storage = 'column')",
        "CREATE TABLE IF NOT EXISTS users (
            id BIGINT PRIMARY KEY,
            email TEXT NOT NULL,
            name TEXT NOT NULL,
            city TEXT NOT NULL,
            signup_week BIGINT NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS orders (
            id BIGINT PRIMARY KEY,
            user_id BIGINT NOT NULL,
            status TEXT NOT NULL,
            total_cents BIGINT NOT NULL,
            week BIGINT NOT NULL,
            created_at_ms BIGINT NOT NULL
        ) WITH (storage = 'column')",
        "CREATE TABLE IF NOT EXISTS order_items (
            id BIGINT PRIMARY KEY,
            order_id BIGINT NOT NULL,
            product_id BIGINT NOT NULL,
            category_id BIGINT NOT NULL,
            qty BIGINT NOT NULL,
            unit_price_cents BIGINT NOT NULL,
            line_total_cents BIGINT NOT NULL
        ) WITH (storage = 'column')",
        "CREATE TABLE IF NOT EXISTS user_profiles (
            user_id BIGINT PRIMARY KEY,
            role TEXT NOT NULL,
            status TEXT NOT NULL,
            loyalty_tier TEXT NOT NULL,
            address TEXT NOT NULL,
            country TEXT NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS warehouses (
            id BIGINT PRIMARY KEY,
            code TEXT NOT NULL,
            name TEXT NOT NULL,
            city TEXT NOT NULL,
            country TEXT NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS inventory_movements (
            id BIGINT PRIMARY KEY,
            product_id BIGINT NOT NULL,
            warehouse_id BIGINT NOT NULL,
            delta_qty BIGINT NOT NULL,
            reason TEXT NOT NULL,
            ref_order_id BIGINT NOT NULL,
            created_at_ms BIGINT NOT NULL
        ) WITH (storage = 'column')",
        "CREATE TABLE IF NOT EXISTS shipments (
            id BIGINT PRIMARY KEY,
            order_id BIGINT NOT NULL,
            warehouse_id BIGINT NOT NULL,
            carrier TEXT NOT NULL,
            tracking_no TEXT NOT NULL,
            status TEXT NOT NULL,
            shipped_at_ms BIGINT NOT NULL,
            delivered_at_ms BIGINT NOT NULL,
            updated_at_ms BIGINT NOT NULL
        ) WITH (storage = 'column')",
        "CREATE TABLE IF NOT EXISTS order_events (
            id BIGINT PRIMARY KEY,
            order_id BIGINT NOT NULL,
            from_status TEXT NOT NULL,
            to_status TEXT NOT NULL,
            actor TEXT NOT NULL,
            note TEXT NOT NULL,
            created_at_ms BIGINT NOT NULL
        ) WITH (storage = 'column')",
        "CREATE TABLE IF NOT EXISTS reviews (
            id BIGINT PRIMARY KEY,
            product_id BIGINT NOT NULL,
            user_id BIGINT NOT NULL,
            rating BIGINT NOT NULL,
            title TEXT NOT NULL,
            body TEXT NOT NULL,
            verified_purchase BOOL NOT NULL,
            status TEXT NOT NULL,
            created_at_ms BIGINT NOT NULL
        ) WITH (storage = 'column')",
        "CREATE TABLE IF NOT EXISTS cart_items (
            id BIGINT PRIMARY KEY,
            user_id BIGINT NOT NULL,
            product_id BIGINT NOT NULL,
            qty BIGINT NOT NULL,
            updated_at_ms BIGINT NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS product_events (
            id BIGINT PRIMARY KEY,
            session_id TEXT NOT NULL,
            user_id BIGINT NOT NULL,
            event_type TEXT NOT NULL,
            page_path TEXT NOT NULL,
            category_id BIGINT NOT NULL,
            product_id BIGINT NOT NULL,
            order_id BIGINT NOT NULL,
            detail_json TEXT NOT NULL,
            created_at_ms BIGINT NOT NULL
        ) WITH (storage = 'column')",
    ];
    for ddl in tables {
        match db.execute(ddl) {
            Ok(_) => {}
            Err(rizzdb::Error::TableExists { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Creates all secondary indexes (bitmap + ordered) if not already present.
pub fn ensure_indexes(db: &Database) -> Result<()> {
    // The price in $20 bands up to $5,000 (250 bounds, of at most 255): a price range filter is
    // answered by the bands it covers, and only its edge bands' rows are read (ADR-0044).
    let price_bands: Vec<String> = (1..=250).map(|k| (k * 2_000).to_string()).collect();
    let facets = format!(
        "CREATE INDEX IF NOT EXISTS idx_products_facets ON products USING BITMAP (category_id, brand, color, warranty_months, in_stock, rating_tenths, price_cents BANDS ({}))",
        price_bands.join(", ")
    );
    let indexes = [
        // Shared scalar facets + price bands in one bitmap index scan at build time.
        facets.as_str(),
        // Dynamic JSON path bitmap index covers every category-specific text, bool, and numeric
        // spec path in `products.specs` without fixed attribute slots (ADR-0049).
        "CREATE INDEX IF NOT EXISTS idx_products_specs ON products USING BITMAP (specs)",
        // Trailing PK `id` makes ordered-index keys unique so `ORDER BY ..., id` LIMIT pushdown
        // never expands thousands of ties.
        "CREATE INDEX IF NOT EXISTS idx_products_price ON products USING ORDERED (price_cents, id)",
        "CREATE INDEX IF NOT EXISTS idx_products_cat_price ON products USING ORDERED (category_id, price_cents, id)",
        "CREATE INDEX IF NOT EXISTS idx_products_rating_ord ON products USING ORDERED (rating_tenths, id)",
        "CREATE INDEX IF NOT EXISTS idx_products_cat_rating ON products USING ORDERED (category_id, rating_tenths, id)",
        "CREATE INDEX IF NOT EXISTS idx_products_stock ON products USING ORDERED (stock, id)",
        "CREATE INDEX IF NOT EXISTS idx_products_stock_bands ON products USING BITMAP (stock BANDS (1, 11))",
        "CREATE INDEX IF NOT EXISTS idx_products_fts ON products USING FULLTEXT (sku, name, brand, color, tags, specs)",
        "CREATE INDEX IF NOT EXISTS idx_orders_user ON orders USING ORDERED (user_id)",
        "CREATE INDEX IF NOT EXISTS idx_orders_created_at ON orders USING ORDERED (created_at_ms, id)",
        "CREATE INDEX IF NOT EXISTS idx_orders_status ON orders USING BITMAP (status)",
        "CREATE INDEX IF NOT EXISTS idx_items_order ON order_items USING ORDERED (order_id)",
        "CREATE INDEX IF NOT EXISTS idx_items_product ON order_items USING ORDERED (product_id, id)",
        "CREATE INDEX IF NOT EXISTS idx_items_cat ON order_items USING BITMAP (category_id)",
        "CREATE INDEX IF NOT EXISTS idx_user_profiles_role ON user_profiles USING BITMAP (role, status, loyalty_tier)",
        "CREATE INDEX IF NOT EXISTS idx_inv_mov_product ON inventory_movements USING ORDERED (product_id, id)",
        "CREATE INDEX IF NOT EXISTS idx_inv_mov_wh ON inventory_movements USING ORDERED (warehouse_id, id)",
        "CREATE INDEX IF NOT EXISTS idx_shipments_order ON shipments USING ORDERED (order_id, id)",
        "CREATE INDEX IF NOT EXISTS idx_shipments_status ON shipments USING BITMAP (status, carrier, warehouse_id)",
        "CREATE INDEX IF NOT EXISTS idx_order_events_order ON order_events USING ORDERED (order_id, id)",
        "CREATE INDEX IF NOT EXISTS idx_reviews_product ON reviews USING ORDERED (product_id, id)",
        "CREATE INDEX IF NOT EXISTS idx_reviews_status ON reviews USING BITMAP (status, rating)",
        "CREATE INDEX IF NOT EXISTS idx_cart_items_user ON cart_items USING ORDERED (user_id, id)",
        "CREATE INDEX IF NOT EXISTS idx_prod_events_time ON product_events USING ORDERED (created_at_ms, id)",
        "CREATE INDEX IF NOT EXISTS idx_prod_events_user ON product_events USING ORDERED (user_id, id)",
        "CREATE INDEX IF NOT EXISTS idx_prod_events_type ON product_events USING BITMAP (event_type, category_id)",
        "CREATE INDEX IF NOT EXISTS idx_prod_events_session ON product_events USING ORDERED (session_id, id)",
    ];
    for ddl in indexes {
        match db.execute(ddl) {
            Ok(_) => {}
            Err(rizzdb::Error::TableExists { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Creates the demo e-shop schema (tables + secondary indexes) if not already present.
pub fn ensure_schema(db: &Database) -> Result<()> {
    ensure_tables(db)?;
    ensure_indexes(db)
}

/// The rows of a seeded database's tables, counted (a scan of each table).
pub fn count_rows(db: &Database) -> Result<SeedSummary> {
    let count_of = |sql: &str| -> Result<usize> {
        let c = db.query(sql)?.row(0).get_i64("c")?.unwrap_or(0);
        Ok(usize::try_from(c).unwrap_or(0))
    };
    let table = |tbl: &str| count_of(&format!("SELECT COUNT(*) AS c FROM {tbl}"));
    Ok(SeedSummary {
        categories: table("categories")?,
        products: table("products")?,
        users: table("users")?,
        orders: table("orders")?,
        order_items: table("order_items")?,
        event_marks: count_of("SELECT SUM(card) AS c FROM events")?,
    })
}

/// Populates the demo e-shop database and returns [`SeedSummary`].
///
/// Idempotent: if `categories` already has rows, skips seeding and returns `None` (the
/// tables are not counted: a scan of each would be most of a start's work; [`count_rows`]).
pub fn seed_database(
    db: &Database,
    events: &Arc<EventStore>,
    scale: Scale,
) -> Result<Option<SeedSummary>> {
    ensure_tables(db)?;

    let existing = db
        .query("SELECT COUNT(*) AS c FROM categories")?
        .row(0)
        .get_i64("c")?
        .unwrap_or(0);
    if existing > 0 {
        ensure_extended_seed(db)?;
        ensure_indexes(db)?;
        return Ok(None);
    }

    let (num_products, num_users, num_orders) = scale.counts();
    let mut rng = Rng::new(0x5249_5A5A_4442_0053);

    // 1. Categories
    db.bulk_load(
        "categories",
        CATEGORY_SCHEMAS.iter().map(|schema| {
            vec![
                Value::Int64(schema.id),
                Value::text(schema.slug),
                Value::text(schema.name),
            ]
        }),
    )?;

    // 2. Products with 11 semantic category-specific attributes in `specs` JSON.
    // Streamed directly into deep-level column runs via `Database::bulk_load` (no per-row WAL,
    // memtable, L0 flush, or post-load compaction rewrite).
    let brand_vals: Vec<Value> = BRANDS.iter().map(|b| Value::text(b)).collect();
    let color_vals: Vec<Value> = COLORS.iter().map(|c| Value::text(c.name)).collect();
    // Words that name a category ("laptop"), full-text indexed with each product since product
    // names do not contain them.
    let category_tag_vals: Vec<Value> = CATEGORY_SCHEMAS
        .iter()
        .map(|c| Value::text(&format!("{} {}", c.name, c.tags.join(" "))))
        .collect();
    let mut prod_meta: Vec<u32> = Vec::with_capacity(num_products);
    db.bulk_load(
        "products",
        (0..num_products).map(|i| {
            let id = (i + 1) as i64;
            // Realistic weighted category distribution (Laptops & Audio larger, Networking/Smart Home smaller).
            let cat_roll = rng.range(100);
            let cat_idx = match cat_roll {
                0..=18 => 0,  // Laptops (~19%)
                19..=35 => 1, // Audio (~17%)
                36..=48 => 2, // Monitors (~13%)
                49..=59 => 3, // Keyboards (~11%)
                60..=71 => 4, // Storage (~12%)
                72..=80 => 5, // Networking (~9%)
                81..=90 => 6, // Cameras (~10%)
                _ => 7,       // Smart Home (~9%)
            };
            let schema = &CATEGORY_SCHEMAS[cat_idx];
            let cat_id = schema.id;
            // Realistic weighted brand popularity (top brands have more SKUs than boutique ones).
            let brand_roll = rng.range(100);
            let brand_idx = match brand_roll {
                0..=16 => 0,  // NordTech (17%)
                17..=31 => 1, // Aether (15%)
                32..=44 => 2, // Kinetix (13%)
                45..=55 => 3, // Solis (11%)
                56..=65 => 4, // Vektor (10%)
                66..=74 => 5, // PrismLab (9%)
                75..=82 => 6, // Monolith (8%)
                83..=89 => 7, // Stratos (7%)
                90..=94 => 8, // Valkyrie (5%)
                _ => 9,       // Halcyon (5%)
            };
            let brand = BRANDS[brand_idx];
            let adj = ADJECTIVES[rng.range(ADJECTIVES.len())];
            let color_idx = rng.range(COLORS.len());
            let warranty = WARRANTIES[rng.range(WARRANTIES.len())];

            let s1 = schema.text_facets[0].values[rng.range(schema.text_facets[0].values.len())];
            let s2 = schema.text_facets[1].values[rng.range(schema.text_facets[1].values.len())];
            let s3 = schema.text_facets[2].values[rng.range(schema.text_facets[2].values.len())];
            let s4 = schema.text_facets[3].values[rng.range(schema.text_facets[3].values.len())];
            let s5 = schema.text_facets[4].values[rng.range(schema.text_facets[4].values.len())];
            let s6 = schema.text_facets[5].values[rng.range(schema.text_facets[5].values.len())];

            let n1 = schema.num_facets[0].values[rng.range(schema.num_facets[0].values.len())];
            let n2 = schema.num_facets[1].values[rng.range(schema.num_facets[1].values.len())];

            let b1 = (rng.range(100) as u8) < schema.bool_facets[0].true_prob_pct;
            let b2 = (rng.range(100) as u8) < schema.bool_facets[1].true_prob_pct;
            let b3 = (rng.range(100) as u8) < schema.bool_facets[2].true_prob_pct;

            let rev = (i / CATEGORY_SCHEMAS.len()) % 9 + 1;
            let name = match cat_id {
                1 => format!("{brand} {adj} Book {n1}\" {s1}"),
                2 => format!("{brand} {adj} {s1} {rev}00"),
                3 => format!("{brand} {adj} {n1}\" {s2} Monitor"),
                4 => format!("{brand} {adj} {s1} Mechanical"),
                5 => format!("{brand} {adj} {s3} {s1}"),
                6 => format!("{brand} {adj} {s1} {s2}"),
                7 => format!("{brand} {adj} {s3} Mk{rev}"),
                _ => format!("{brand} {adj} {s3} {rev}"),
            };
            let sku = format!("RZ-{cat_id:02}-{id:06}");

            let (p_min, p_max) = schema.price_range_cents;
            let span = ((p_max - p_min) / 1_000).max(1) as usize;
            let price_cents = p_min + (rng.range(span) as i64) * 1_000;
            let stock = if rng.range(10) == 0 {
                0
            } else {
                (rng.range(120) + 1) as i64
            };
            let in_stock = stock > 0;
            let rating_tenths = (30 + rng.range(21)) as i64; // 3.0 .. 5.0

            let fields = [
                (schema.text_facets[0].path, rizzdb::JsonScalarRef::Text(s1)),
                (schema.text_facets[1].path, rizzdb::JsonScalarRef::Text(s2)),
                (schema.text_facets[2].path, rizzdb::JsonScalarRef::Text(s3)),
                (schema.text_facets[3].path, rizzdb::JsonScalarRef::Text(s4)),
                (schema.text_facets[4].path, rizzdb::JsonScalarRef::Text(s5)),
                (schema.text_facets[5].path, rizzdb::JsonScalarRef::Text(s6)),
                (schema.num_facets[0].path, rizzdb::JsonScalarRef::Int64(n1)),
                (schema.num_facets[1].path, rizzdb::JsonScalarRef::Int64(n2)),
                (schema.bool_facets[0].path, rizzdb::JsonScalarRef::Bool(b1)),
                (schema.bool_facets[1].path, rizzdb::JsonScalarRef::Bool(b2)),
                (schema.bool_facets[2].path, rizzdb::JsonScalarRef::Bool(b3)),
            ];
            let specs_json = rizzdb::Json::from_flat_object(&fields)
                .expect("flat text/int/bool specs JSON is always valid");

            let packed = ((cat_id as u32) << 28) | ((price_cents as u32) & 0x0FFF_FFFF);
            prod_meta.push(packed);
            vec![
                Value::Int64(id),
                Value::text(&sku),
                Value::text(&name),
                Value::Int64(cat_id),
                brand_vals[brand_idx].clone(),
                color_vals[color_idx].clone(),
                Value::Int64(warranty),
                Value::Int64(price_cents),
                Value::Int64(stock),
                Value::Bool(in_stock),
                Value::Int64(rating_tenths),
                Value::Json(specs_json),
                category_tag_vals[cat_idx].clone(),
            ]
        }),
    )?;

    // 3. Users (distributed across 12 signup weeks: 0..12)
    let mut user_signup_week: Vec<i64> = Vec::with_capacity(num_users);
    db.bulk_load(
        "users",
        (0..num_users).map(|i| {
            let id = (i + 1) as i64;
            let week = (i % 12) as i64;
            let city = CITIES[rng.range(CITIES.len())];
            let email = format!("user{id}@demo.rizzdb.dev");
            let first = FIRST_NAMES[i % FIRST_NAMES.len()];
            let last = LAST_NAMES[(i / FIRST_NAMES.len() + i * 7) % LAST_NAMES.len()];
            let name = format!("{first} {last}");
            user_signup_week.push(week);
            vec![
                Value::Int64(id),
                Value::text(&email),
                Value::text(&name),
                Value::text(city),
                Value::Int64(week),
            ]
        }),
    )?;

    // 4. Orders + Order Items + matching customer journey events in `product_events`
    //    (distributed across the last 90 days with realistic recency growth).
    let now_ms = (crate::otel::now_unix_ns() / 1_000_000) as i64;
    const DAY_MS: i64 = 86_400_000;
    let mut next_item_id = 1i64;
    let mut next_prod_ev_id = 1i64;
    let mut order_items_total = 0usize;
    let mut event_marks_buf: Vec<(&'static str, i64, u64)> =
        Vec::with_capacity(num_users * 5 + num_orders * 2);
    let mut orders_rows: Vec<Vec<Value>> = Vec::with_capacity(num_orders);
    let mut items_rows: Vec<Vec<Value>> = Vec::with_capacity(num_orders * 3);
    let mut prod_ev_rows: Vec<Vec<Value>> = Vec::with_capacity(num_orders * 3);

    for i in 0..num_orders {
        let order_id = (i + 1) as i64;
        let user_idx = rng.range(num_users);
        let user_id = (user_idx + 1) as i64;
        let signup_w = user_signup_week[user_idx];
        let offset_w = (rng.range(8)) as i64;
        let week = signup_w + offset_w;
        // Distribute orders across the last 90 days with mild growth in the last 30 days
        // (~42% in last 30d, ~33% in days 30..60, ~25% in days 60..90) so 24h / 7d / 30d
        // period-over-period analytics have realistic, non-trivial comparisons.
        let bucket = rng.range(100);
        let age_days = if bucket < 42 {
            rng.range(30) as i64
        } else if bucket < 75 {
            30 + rng.range(30) as i64
        } else {
            60 + rng.range(30) as i64
        };
        let intra_day_ms = (rng.range(86_400) as i64) * 1_000;
        let created_at_ms = now_ms - age_days * DAY_MS - intra_day_ms;

        let status = if age_days == 0 && rng.range(100) < 55 {
            "paid"
        } else if age_days <= 2 && rng.range(100) < 40 {
            "shipped"
        } else {
            ORDER_STATUSES[rng.range(ORDER_STATUSES.len())]
        };
        let n_items = 1 + rng.range(4); // 1..=4 items
        let mut total_cents = 0i64;
        let mut first_prod_id = 0i64;
        let mut first_cat_id = 0i64;

        for item_idx in 0..n_items {
            let prod_idx = rng.range(num_products);
            let prod_id = (prod_idx + 1) as i64;
            let packed = prod_meta[prod_idx];
            let cat_id = i64::from(packed >> 28);
            let unit_price = i64::from(packed & 0x0FFF_FFFF);
            if item_idx == 0 {
                first_prod_id = prod_id;
                first_cat_id = cat_id;
            }
            let qty = (1 + rng.range(3)) as i64;
            let line_total = unit_price * qty;
            total_cents += line_total;
            items_rows.push(vec![
                Value::Int64(next_item_id),
                Value::Int64(order_id),
                Value::Int64(prod_id),
                Value::Int64(cat_id),
                Value::Int64(qty),
                Value::Int64(unit_price),
                Value::Int64(line_total),
            ]);
            next_item_id += 1;
            order_items_total += 1;
        }

        orders_rows.push(vec![
            Value::Int64(order_id),
            Value::Int64(user_id),
            Value::text(status),
            Value::Int64(total_cents),
            Value::Int64(week),
            Value::Int64(created_at_ms),
        ]);

        // Emit matching behavioral journey events so every customer with orders also has
        // a consistent storefront event timeline (product_view -> add_to_cart -> purchase).
        let ord_sess = format!("sess_ord_{order_id}");
        let pdp_path = format!("/p/{first_prod_id}");
        for (ev_type, path, ord_ref, detail, ts_val) in [
            (
                "product_view",
                pdp_path.as_str(),
                0i64,
                "{}".to_owned(),
                created_at_ms - 180_000,
            ),
            (
                "add_to_cart",
                pdp_path.as_str(),
                0i64,
                format!(r#"{{"items":{n_items}}}"#),
                created_at_ms - 60_000,
            ),
            (
                "purchase",
                "/api/checkout",
                order_id,
                format!(r#"{{"total_cents":{total_cents},"items":{n_items}}}"#),
                created_at_ms,
            ),
        ] {
            prod_ev_rows.push(vec![
                Value::Int64(next_prod_ev_id),
                Value::text(&ord_sess),
                Value::Int64(user_id),
                Value::text(ev_type),
                Value::text(path),
                Value::Int64(first_cat_id),
                Value::Int64(first_prod_id),
                Value::Int64(ord_ref),
                Value::text(&detail),
                Value::Int64(ts_val),
            ]);
            next_prod_ev_id += 1;
        }

        if status != "cancelled" {
            event_marks_buf.push(("purchase", week, user_id as u64));
        }
    }
    drop(prod_meta);
    db.bulk_load("orders", orders_rows)?;
    db.bulk_load("order_items", items_rows)?;
    db.bulk_load("product_events", prod_ev_rows)?;

    // 5. Behavioral funnel + cohort events in EventStore (signup, view, cart, purchase)
    for (idx, &sw) in user_signup_week.iter().enumerate() {
        let uid = (idx + 1) as u64;
        event_marks_buf.push(("signup", sw, uid));
        event_marks_buf.push(("view", sw, uid));
        if rng.range(100) < 62 {
            event_marks_buf.push(("cart", sw, uid));
        }
        for w in 1..8i64 {
            let ret_pct = 58usize.saturating_sub((w as usize) * 6);
            if rng.range(100) < ret_pct {
                event_marks_buf.push(("view", sw + w, uid));
                if rng.range(100) < 42 {
                    event_marks_buf.push(("cart", sw + w, uid));
                }
            }
        }
    }

    let mut total_marks = 0usize;
    for chunk in event_marks_buf.chunks(4_000) {
        total_marks += events.mark_batch(chunk)?;
    }
    events.flush()?;

    // 6. Extended operational tables (warehouses, user profiles, shipments, order events,
    //    inventory movements, and product reviews).
    ensure_extended_seed(db)?;

    // All primary tables above were streamed straight into deep 2 MiB row groups via
    // `Database::bulk_load`; compact `product_events` so the small session rows appended by
    // `ensure_product_events_seed` are folded into deep runs before secondary index builds.
    db.compact_table("product_events")?;

    // Build all secondary indexes AFTER bulk load, wait for all background index builds to attach,
    // then checkpoint to persist .idx + .jbm + .fts + .run files and reclaim WAL segments.
    ensure_indexes(db)?;
    let wait = std::time::Duration::from_secs(300);
    for tbl in [
        "products",
        "orders",
        "order_items",
        "user_profiles",
        "inventory_movements",
        "shipments",
        "order_events",
        "reviews",
        "cart_items",
        "product_events",
    ] {
        if !db.wait_indexes_ready(tbl, wait)? {
            return Err(rizzdb::Error::InvalidQuery {
                message: format!("timed out waiting for secondary indexes on `{tbl}`"),
            });
        }
    }
    db.checkpoint()?;

    Ok(Some(SeedSummary {
        categories: CATEGORY_SCHEMAS.len(),
        products: num_products,
        users: num_users,
        orders: num_orders,
        order_items: order_items_total,
        event_marks: total_marks,
    }))
}

/// Populates the operational administration tables (`warehouses`, `user_profiles`, `shipments`,
/// `order_events`, `inventory_movements`, `reviews`, `product_events`) idempotently.
pub fn ensure_extended_seed(db: &Database) -> Result<()> {
    ensure_tables(db)?;
    let existing = db
        .query("SELECT COUNT(*) AS c FROM warehouses")?
        .row(0)
        .get_i64("c")?
        .unwrap_or(0);
    if existing > 0 {
        ensure_product_events_seed(db)?;
        return Ok(());
    }

    let mut rng = Rng::new(0x5249_5A5A_4144_4D4E);
    let base_ts_ms: i64 = 1_760_000_000_000;

    // 1. Warehouses
    db.bulk_load(
        "warehouses",
        WAREHOUSES.iter().map(|&(id, code, name, city, country)| {
            vec![
                Value::Int64(id),
                Value::text(code),
                Value::text(name),
                Value::text(city),
                Value::text(country),
            ]
        }),
    )?;

    // 2. User profiles (roles, status, loyalty tier, shipping address)
    let users_rs = db.query("SELECT id, city FROM users ORDER BY id ASC")?;
    let mut users_meta: Vec<(i64, String)> = Vec::with_capacity(users_rs.len());
    for row in users_rs.iter() {
        users_meta.push((
            row.get_i64("id")?.unwrap_or(0),
            row.get_str("city")?.unwrap_or("Prague").to_owned(),
        ));
    }
    db.bulk_load(
        "user_profiles",
        users_meta.iter().map(|(uid, city)| {
            let role = match *uid {
                1..=3 => "admin",
                4..=10 => "staff",
                _ => "customer",
            };
            let status = if *uid > 10 && rng.range(100) < 3 {
                "suspended"
            } else {
                "active"
            };
            let tier = match rng.range(100) {
                0..=54 => "bronze",
                55..=81 => "silver",
                82..=94 => "gold",
                _ => "platinum",
            };
            let country = COUNTRIES
                .iter()
                .find(|(c, _)| *c == city.as_str())
                .map_or("CZ", |(_, co)| *co);
            let addr = format!("{} Tech Boulevard, {city}", 10 + (uid % 240));
            vec![
                Value::Int64(*uid),
                Value::text(role),
                Value::text(status),
                Value::text(tier),
                Value::text(&addr),
                Value::text(country),
            ]
        }),
    )?;

    // 3. Initial warehouse stock movements (capped at 10,000 SKUs so XL startup stays fast)
    let prod_rs = db.query("SELECT id, stock FROM products ORDER BY id ASC LIMIT 10000")?;
    let mut prod_stocks: Vec<(i64, i64)> = Vec::with_capacity(prod_rs.len());
    for row in prod_rs.iter() {
        prod_stocks.push((
            row.get_i64("id")?.unwrap_or(0),
            row.get_i64("stock")?.unwrap_or(0),
        ));
    }
    let mut next_mov_id = 1i64;
    db.bulk_load(
        "inventory_movements",
        prod_stocks.iter().map(|&(pid, stock)| {
            let mov_id = next_mov_id;
            next_mov_id += 1;
            let wh_id = (pid % WAREHOUSES.len() as i64) + 1;
            let qty = stock.max(10);
            let ts = base_ts_ms + (pid * 1_000);
            vec![
                Value::Int64(mov_id),
                Value::Int64(pid),
                Value::Int64(wh_id),
                Value::Int64(qty),
                Value::text("initial_restock"),
                Value::Int64(0),
                Value::Int64(ts),
            ]
        }),
    )?;

    // 4. Order lifecycle audit events + Shipments (for shipped/delivered orders)
    let orders_rs = db.query("SELECT id, status, week FROM orders ORDER BY id ASC")?;
    let mut orders_meta: Vec<(i64, String, i64)> = Vec::with_capacity(orders_rs.len());
    for row in orders_rs.iter() {
        orders_meta.push((
            row.get_i64("id")?.unwrap_or(0),
            row.get_str("status")?.unwrap_or("paid").to_owned(),
            row.get_i64("week")?.unwrap_or(0),
        ));
    }
    let mut next_ship_id = 1i64;
    let mut ev_rows: Vec<Vec<Value>> = Vec::with_capacity(orders_meta.len());
    let mut ship_rows: Vec<Vec<Value>> = Vec::with_capacity(orders_meta.len());
    for (next_ev_id, (oid, status, week)) in (1i64..).zip(orders_meta.iter()) {
        let ts = base_ts_ms + (*week * 604_800_000) + (*oid * 1_000);
        let note = match status.as_str() {
            "delivered" => "Delivered to recipient and signed",
            "shipped" => "Dispatched from fulfillment hub",
            "cancelled" => "Cancelled prior to dispatch; stock restored",
            _ => "Payment authorized at checkout",
        };
        let from_st = match status.as_str() {
            "delivered" => "shipped",
            "shipped" => "packed",
            "cancelled" => "paid",
            _ => "pending",
        };
        ev_rows.push(vec![
            Value::Int64(next_ev_id),
            Value::Int64(*oid),
            Value::text(from_st),
            Value::text(status),
            Value::text("system"),
            Value::text(note),
            Value::Int64(ts),
        ]);

        if status == "shipped" || status == "delivered" {
            let wh_id = (*oid % WAREHOUSES.len() as i64) + 1;
            let carrier = CARRIERS[rng.range(CARRIERS.len())];
            let prefix = match carrier {
                "DHL Express" => "DHL",
                "UPS Standard" => "UPS",
                "DPD Parcel" => "DPD",
                _ => "FDX",
            };
            let tracking = format!("RZ-{prefix}-{oid:07}");
            let ship_st = if status == "delivered" {
                "delivered"
            } else if rng.range(3) == 0 {
                "out_for_delivery"
            } else {
                "in_transit"
            };
            let shipped_ms = ts;
            let delivered_ms = if status == "delivered" {
                ts + 172_800_000
            } else {
                0
            };
            let updated_ms = if delivered_ms > 0 {
                delivered_ms
            } else {
                shipped_ms + 43_200_000
            };
            ship_rows.push(vec![
                Value::Int64(next_ship_id),
                Value::Int64(*oid),
                Value::Int64(wh_id),
                Value::text(carrier),
                Value::text(&tracking),
                Value::text(ship_st),
                Value::Int64(shipped_ms),
                Value::Int64(delivered_ms),
                Value::Int64(updated_ms),
            ]);
            next_ship_id += 1;
        }
    }
    db.bulk_load("order_events", ev_rows)?;
    db.bulk_load("shipments", ship_rows)?;

    // 5. Product reviews (realistic rating mix + moderation states)
    let num_products = prod_stocks.len().max(1);
    let num_users = users_meta.len().max(1);
    let num_reviews = if num_products <= 200 {
        num_products.min(60)
    } else {
        (num_products * 2).min(10_000)
    };
    let mut rev_id = 1i64;
    db.bulk_load(
        "reviews",
        (0..num_reviews).map(|i| {
            // Ensure first products always have reviews for demo browsing.
            let pid = if i < 400 {
                ((i % 200) % num_products + 1) as i64
            } else {
                (rng.range(num_products) + 1) as i64
            };
            let uid = (rng.range(num_users) + 1) as i64;
            let rating = match rng.range(100) {
                0..=5 => 2,
                6..=17 => 3,
                18..=54 => 4,
                _ => 5,
            };
            let title = REVIEW_TITLES[rng.range(REVIEW_TITLES.len())];
            let body = REVIEW_BODIES[rng.range(REVIEW_BODIES.len())];
            let verified = rng.range(100) < 78;
            let status = match rng.range(100) {
                0..=91 => "published",
                92..=96 => "pending",
                _ => "hidden",
            };
            let id = rev_id;
            rev_id += 1;
            let ts = base_ts_ms + (id * 60_000);
            vec![
                Value::Int64(id),
                Value::Int64(pid),
                Value::Int64(uid),
                Value::Int64(rating),
                Value::text(title),
                Value::text(body),
                Value::Bool(verified),
                Value::text(status),
                Value::Int64(ts),
            ]
        }),
    )?;

    ensure_product_events_seed(db)?;
    Ok(())
}

/// Seeds realistic end-to-end e-shop browsing and live sessions into `product_events` idempotently.
pub fn ensure_product_events_seed(db: &Database) -> Result<()> {
    ensure_tables(db)?;
    let existing = db
        .query("SELECT COUNT(*) AS c FROM product_events WHERE session_id = 'sess_seed_001'")?
        .row(0)
        .get_i64("c")?
        .unwrap_or(0);
    if existing > 0 {
        return Ok(());
    }

    let max_existing_id = db
        .query("SELECT MAX(id) AS m FROM product_events")?
        .row(0)
        .get_i64("m")?
        .unwrap_or(0);

    let mut rng = Rng::new(0x5249_5A5A_5052_4F44);
    let now_ms = (crate::otel::now_unix_ns() / 1_000_000) as i64;
    const SAMPLE_FILTERS: &[(&str, &str)] = &[
        ("brand", "NordTech"),
        ("brand", "Aether"),
        ("in_stock", "true"),
        ("price", "0-1500"),
        ("rating", "4.5+"),
        ("color", "Obsidian Black"),
    ];
    const SAMPLE_SORTS: &[&str] = &["price", "-price", "-rating", "id"];
    const SAMPLE_SEARCHES: &[&str] = &["OLED", "M4 Pro", "64 GB", "Wi-Fi 7", "NVMe", "Mechanical"];

    let num_products = usize::try_from(
        db.query("SELECT COUNT(*) AS c FROM products")?
            .row(0)
            .get_i64("c")?
            .unwrap_or(1),
    )
    .unwrap_or(1)
    .max(1);
    let num_users = usize::try_from(
        db.query("SELECT COUNT(*) AS c FROM users")?
            .row(0)
            .get_i64("c")?
            .unwrap_or(1),
    )
    .unwrap_or(1)
    .max(1);
    let num_orders = usize::try_from(
        db.query("SELECT COUNT(*) AS c FROM orders")?
            .row(0)
            .get_i64("c")?
            .unwrap_or(48),
    )
    .unwrap_or(48);
    let num_sessions = num_orders.clamp(36, 140);
    let live_start = num_sessions.saturating_sub(10);
    let day_start = num_sessions * 2 / 3;
    let pid_span = num_products.clamp(1, 200);
    let uid_span = num_users.clamp(1, 60);

    let mut next_id = max_existing_id + 1;
    let mut rows: Vec<Vec<Value>> = Vec::with_capacity(num_sessions * 5);
    for s_idx in 0..num_sessions {
        let sess = format!("sess_seed_{:03}", s_idx + 1);
        let uid = ((s_idx % uid_span) + 1) as i64;
        let cat = &CATEGORIES[rng.range(CATEGORIES.len())];
        let pid = (rng.range(pid_span) + 1) as i64;
        // Spread most sessions over the last 7 days, with the last 10 sessions inside the past
        // 3 minutes so "Online right now" and 24h / 7d / 30d funnels all reflect live activity.
        let mut ts = if s_idx >= live_start {
            now_ms - ((num_sessions - s_idx) as i64) * 15_000
        } else if s_idx >= day_start {
            now_ms - 600_000 - ((live_start - s_idx) as i64) * 2_200_000
        } else {
            now_ms - 86_400_000 - ((day_start - s_idx) as i64) * 5_400_000
        };

        let mut emit = |ev_type: &str,
                        path: &str,
                        cat_id: i64,
                        prod_id: i64,
                        ord_id: i64,
                        detail: &str,
                        ts_val: i64| {
            rows.push(vec![
                Value::Int64(next_id),
                Value::text(&sess),
                Value::Int64(uid),
                Value::text(ev_type),
                Value::text(path),
                Value::Int64(cat_id),
                Value::Int64(prod_id),
                Value::Int64(ord_id),
                Value::text(detail),
                Value::Int64(ts_val),
            ]);
            next_id += 1;
        };

        // 1. Page view (100% of sessions)
        emit("page_view", "/", 0, 0, 0, r#"{"view":"store"}"#, ts);
        ts += 2_000;

        // 2. Category select / filter / search / sort (~82%)
        if rng.range(100) < 82 {
            let cat_path = format!("/c/{}", cat.1);
            emit(
                "category_select",
                &cat_path,
                cat.0,
                0,
                0,
                &format!(r#"{{"category":"{}"}}"#, cat.2),
                ts,
            );
            ts += 3_000;

            let (fk, fv) = SAMPLE_FILTERS[rng.range(SAMPLE_FILTERS.len())];
            emit(
                "filter_apply",
                &cat_path,
                cat.0,
                0,
                0,
                &format!(r#"{{"filter":"{fk}","value":"{fv}"}}"#),
                ts,
            );
            ts += 2_500;

            if rng.range(100) < 48 {
                let sort = SAMPLE_SORTS[rng.range(SAMPLE_SORTS.len())];
                emit(
                    "sort_change",
                    &cat_path,
                    cat.0,
                    0,
                    0,
                    &format!(r#"{{"sort":"{sort}"}}"#),
                    ts,
                );
                ts += 1_500;
            }
            if rng.range(100) < 38 {
                let q = SAMPLE_SEARCHES[rng.range(SAMPLE_SEARCHES.len())];
                emit(
                    "search",
                    &cat_path,
                    cat.0,
                    0,
                    0,
                    &format!(r#"{{"query":"{q}"}}"#),
                    ts,
                );
                ts += 2_000;
            }
        }

        // 3. Product detail view (~68%)
        if rng.range(100) < 68 {
            let pdp_path = format!("/p/{pid}");
            emit("product_view", &pdp_path, cat.0, pid, 0, "{}", ts);
            ts += 5_000;

            // 4. Add to cart (~42% of sessions)
            if rng.range(100) < 62 {
                emit("add_to_cart", &pdp_path, cat.0, pid, 0, r#"{"qty":1}"#, ts);
                ts += 4_000;

                // 5. Purchase (~22% of sessions)
                if rng.range(100) < 55 {
                    let oid = (s_idx + 1) as i64;
                    emit(
                        "purchase",
                        "/api/checkout",
                        cat.0,
                        pid,
                        oid,
                        r#"{"item_count":1}"#,
                        ts,
                    );
                    ts += 8_000;

                    // 6. Order shipped (~80% of purchases)
                    if rng.range(100) < 80 {
                        emit(
                            "order_shipped",
                            "/admin/orders",
                            cat.0,
                            pid,
                            oid,
                            r#"{"carrier":"DHL Express"}"#,
                            ts,
                        );
                        ts += 12_000;

                        // 7. Order delivered (~75% of shipped)
                        if rng.range(100) < 75 {
                            emit(
                                "order_delivered",
                                "/admin/logistics",
                                cat.0,
                                pid,
                                oid,
                                r#"{"status":"delivered"}"#,
                                ts,
                            );
                        }
                    }
                }
            }
        }
    }
    db.insert_rows("product_events", rows)?;
    Ok(())
}

/// The demo's query memory limit (`DatabaseConfig::query_memory_limit`).
pub const QUERY_MEMORY_LIMIT: usize = 128 * 1024 * 1024;

/// Opens (or creates) the demo e-shop database and its async-buffered [`EventStore`] at `dir`
/// using up to 4 background maintenance workers matching host CPU parallelism.
pub fn open_or_create(dir: &std::path::Path) -> Result<(Database, Arc<EventStore>)> {
    let workers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .clamp(1, 4);
    open_or_create_with_workers(dir, workers)
}

/// Opens (or creates) the demo e-shop database and its async-buffered [`EventStore`] at `dir`
/// with an explicit background worker count (`workers`).
pub fn open_or_create_with_workers(
    dir: &std::path::Path,
    workers: usize,
) -> Result<(Database, Arc<EventStore>)> {
    let mut cfg = rizzdb::DatabaseConfig::embedded();
    cfg.workers = workers;
    // Cache caps safe in 512 MiB beside the query memory limit. The budget's half, a 64 MiB
    // block cache, holds the storefront's, the analytics page's and a playground preset's
    // chunks together (MS-0006 E3: at 32 or 48 MiB a preset after the other requests re-reads
    // most of its chunks, ~2x its warm time).
    cfg.memory_budget = Some(128 * 1024 * 1024);
    cfg.row_cache_bytes = Some(8 * 1024 * 1024);
    // What the running read queries (storefront, analytics, SQL playground) may hold together;
    // past it a query fails (503 "narrow it or retry") instead of the instance growing past Cloud
    // Run's 512 MiB.
    cfg.query_memory_limit = Some(QUERY_MEMORY_LIMIT);
    // The engine's read-ahead hints served by parallel reads on the deployed disk
    // (`readahead`; MS-0006 E2).
    let vfs = || -> Result<Arc<dyn rizzdb::vfs::Vfs>> {
        let inner = Arc::new(rizzdb::vfs::StdVfs::new(dir)?);
        Ok(Arc::new(crate::readahead::ReadAheadVfs::new(inner)))
    };
    let db = match Database::open_with_vfs(vfs()?, cfg.clone()) {
        Ok(d) => d,
        Err(_) => Database::create_with_vfs(vfs()?, cfg)?,
    };
    let events =
        Arc::new(EventStore::open(db.engine_arc(), "events")?.with_durability(Durability::Async));
    Ok((db, events))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_seed_small_and_reopen_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = {
            let (db, events) = open_or_create(dir.path()).expect("create");
            let s = seed_database(&db, &events, Scale::Small)
                .expect("seed")
                .expect("seeded");
            assert_eq!(s.categories, CATEGORIES.len());
            assert_eq!(s.products, 1_000);
            assert_eq!(s.users, 1_000);
            assert_eq!(s.orders, 3_000);
            assert!(s.order_items >= 3_000);
            assert!(s.event_marks > 2_000);
            drop(events);
            db.close().expect("close");
            s
        };

        // Reopen: the seed does nothing, and the tables hold what was seeded.
        let (db, events) = open_or_create(dir.path()).expect("reopen");
        assert!(
            seed_database(&db, &events, Scale::Small)
                .expect("re-seed")
                .is_none()
        );
        let second = count_rows(&db).expect("count");
        assert_eq!(second.categories, first.categories);
        assert_eq!(second.products, first.products);
        assert_eq!(second.users, first.users);
        assert_eq!(second.order_items, first.order_items);
        assert_eq!(second.orders, first.orders);
        assert_eq!(second.event_marks, first.event_marks);
        drop(events);
        db.close().expect("close 2");
    }
}
