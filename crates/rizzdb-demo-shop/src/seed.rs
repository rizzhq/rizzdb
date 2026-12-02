//! Schema definition and deterministic realistic e-shop data generator.

use std::sync::Arc;

use rizzdb::events::EventStore;
use rizzdb::{Database, Durability, Result, Value};

use crate::facets::{CATEGORY_SCHEMAS, COLORS, WARRANTIES};

/// Preset dataset scale for the demo e-shop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scale {
    /// Fast smoke/test preset: 1k products, 1k users, 3k orders.
    Small,
    /// Cloud Run default preset: 10k products, 10k users, 40k orders (~100k order items).
    Medium,
    /// Stress preset: 50k products, 20k users, 100k orders (~250k order items).
    Large,
    /// 1M-product challenge preset: 1,000,000 products, 20k users, 50k orders (~125k order items).
    Xl,
}

impl Scale {
    /// Parses `"small"`, `"medium"`, `"large"`, or `"xl"` / `"1m"` (ASCII case-insensitive).
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "small" => Some(Self::Small),
            "medium" => Some(Self::Medium),
            "large" => Some(Self::Large),
            "xl" | "1m" => Some(Self::Xl),
            _ => None,
        }
    }

    /// `(products, users, orders)` counts for this scale.
    pub const fn counts(self) -> (usize, usize, usize) {
        match self {
            Self::Small => (1_000, 1_000, 3_000),
            Self::Medium => (10_000, 10_000, 40_000),
            Self::Large => (50_000, 20_000, 100_000),
            Self::Xl => (1_000_000, 20_000, 50_000),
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

const ORDER_STATUSES: &[&str] = &["paid", "shipped", "delivered", "delivered", "cancelled"];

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
        "CREATE TABLE categories (
            id INT PRIMARY KEY,
            slug TEXT NOT NULL,
            name TEXT NOT NULL
        )",
        "CREATE TABLE products (
            id INT PRIMARY KEY,
            sku TEXT NOT NULL,
            name TEXT NOT NULL,
            category_id INT NOT NULL,
            brand TEXT NOT NULL,
            color TEXT NOT NULL,
            warranty_months INT NOT NULL,
            price_cents INT NOT NULL,
            stock INT NOT NULL,
            in_stock BOOL NOT NULL,
            rating_tenths INT NOT NULL,
            attr_s1 TEXT NOT NULL,
            attr_s2 TEXT NOT NULL,
            attr_s3 TEXT NOT NULL,
            attr_s4 TEXT NOT NULL,
            attr_s5 TEXT NOT NULL,
            attr_s6 TEXT NOT NULL,
            attr_n1 INT NOT NULL,
            attr_n2 INT NOT NULL,
            attr_b1 BOOL NOT NULL,
            attr_b2 BOOL NOT NULL,
            attr_b3 BOOL NOT NULL
        ) WITH (storage = 'column')",
        "CREATE TABLE users (
            id INT PRIMARY KEY,
            email TEXT NOT NULL,
            name TEXT NOT NULL,
            city TEXT NOT NULL,
            signup_week INT NOT NULL
        )",
        "CREATE TABLE orders (
            id INT PRIMARY KEY,
            user_id INT NOT NULL,
            status TEXT NOT NULL,
            total_cents INT NOT NULL,
            week INT NOT NULL
        )",
        "CREATE TABLE order_items (
            id INT PRIMARY KEY,
            order_id INT NOT NULL,
            product_id INT NOT NULL,
            category_id INT NOT NULL,
            qty INT NOT NULL,
            unit_price_cents INT NOT NULL,
            line_total_cents INT NOT NULL
        )",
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
    let indexes = [
        "CREATE INDEX idx_products_cat ON products USING BITMAP (category_id)",
        "CREATE INDEX idx_products_brand ON products USING BITMAP (brand)",
        "CREATE INDEX idx_products_color ON products USING BITMAP (color)",
        "CREATE INDEX idx_products_warranty ON products USING BITMAP (warranty_months)",
        "CREATE INDEX idx_products_in_stock ON products USING BITMAP (in_stock)",
        "CREATE INDEX idx_products_rating ON products USING BITMAP (rating_tenths)",
        "CREATE INDEX idx_products_price ON products USING ORDERED (price_cents)",
        "CREATE INDEX idx_products_cat_price ON products USING ORDERED (category_id, price_cents)",
        "CREATE INDEX idx_products_rating_ord ON products USING ORDERED (rating_tenths)",
        "CREATE INDEX idx_products_cat_rating ON products USING ORDERED (category_id, rating_tenths)",
        "CREATE INDEX idx_products_s1 ON products USING BITMAP (attr_s1)",
        "CREATE INDEX idx_products_s2 ON products USING BITMAP (attr_s2)",
        "CREATE INDEX idx_products_s3 ON products USING BITMAP (attr_s3)",
        "CREATE INDEX idx_products_s4 ON products USING BITMAP (attr_s4)",
        "CREATE INDEX idx_products_s5 ON products USING BITMAP (attr_s5)",
        "CREATE INDEX idx_products_s6 ON products USING BITMAP (attr_s6)",
        "CREATE INDEX idx_products_n1 ON products USING ORDERED (attr_n1)",
        "CREATE INDEX idx_products_n2 ON products USING ORDERED (attr_n2)",
        "CREATE INDEX idx_products_b1 ON products USING BITMAP (attr_b1)",
        "CREATE INDEX idx_products_b2 ON products USING BITMAP (attr_b2)",
        "CREATE INDEX idx_products_b3 ON products USING BITMAP (attr_b3)",
        "CREATE FULLTEXT INDEX idx_products_fts ON products (name, brand, color, attr_s1, attr_s2, attr_s3, attr_s4, attr_s5, attr_s6)",
        "CREATE INDEX idx_orders_user ON orders USING ORDERED (user_id)",
        "CREATE INDEX idx_orders_status ON orders USING BITMAP (status)",
        "CREATE INDEX idx_items_order ON order_items USING ORDERED (order_id)",
        "CREATE INDEX idx_items_cat ON order_items USING BITMAP (category_id)",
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

/// Populates the demo e-shop database and returns [`SeedSummary`].
///
/// Idempotent: if `categories` already has rows, skips seeding and returns existing counts.
pub fn seed_database(db: &Database, events: &Arc<EventStore>, scale: Scale) -> Result<SeedSummary> {
    ensure_tables(db)?;

    let existing = db
        .query("SELECT COUNT(*) AS c FROM categories")?
        .row(0)
        .get_i64("c")?
        .unwrap_or(0);
    if existing > 0 {
        ensure_indexes(db)?;
        let count_of = |tbl: &str| -> Result<usize> {
            let c = db
                .query(&format!("SELECT COUNT(*) AS c FROM {tbl}"))?
                .row(0)
                .get_i64("c")?
                .unwrap_or(0);
            Ok(usize::try_from(c).unwrap_or(0))
        };
        let event_marks = db
            .query("SELECT SUM(card) AS c FROM events")?
            .row(0)
            .get_i64("c")?
            .unwrap_or(0);
        return Ok(SeedSummary {
            categories: existing as usize,
            products: count_of("products")?,
            users: count_of("users")?,
            orders: count_of("orders")?,
            order_items: count_of("order_items")?,
            event_marks: usize::try_from(event_marks).unwrap_or(0),
        });
    }

    let (num_products, num_users, num_orders) = scale.counts();
    let mut rng = Rng::new(0x5249_5A5A_4442_0053);
    let mut conn = db.connect();

    // 1. Categories
    let ins_cat = db.prepare("INSERT INTO categories VALUES ($1, $2, $3)")?;
    conn.begin()?;
    for schema in CATEGORY_SCHEMAS {
        conn.execute_prepared(
            &ins_cat,
            &[
                Value::Int64(schema.id),
                Value::text(schema.slug),
                Value::text(schema.name),
            ],
        )?;
    }
    conn.commit()?;

    // 2. Products with 17 realistic category-specific attributes each
    let ins_prod = db.prepare(
        "INSERT INTO products VALUES (
            $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12,
            $13, $14, $15, $16, $17, $18, $19, $20, $21, $22
        )",
    )?;
    let mut prod_meta: Vec<(i64, i64)> = Vec::with_capacity(num_products);
    const BATCH: usize = 500;
    for chunk_start in (0..num_products).step_by(BATCH) {
        let chunk_end = (chunk_start + BATCH).min(num_products);
        conn.begin()?;
        for i in chunk_start..chunk_end {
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
            let color = COLORS[rng.range(COLORS.len())].name;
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

            prod_meta.push((cat_id, price_cents));
            conn.execute_prepared(
                &ins_prod,
                &[
                    Value::Int64(id),
                    Value::text(&sku),
                    Value::text(&name),
                    Value::Int64(cat_id),
                    Value::text(brand),
                    Value::text(color),
                    Value::Int64(warranty),
                    Value::Int64(price_cents),
                    Value::Int64(stock),
                    Value::Bool(in_stock),
                    Value::Int64(rating_tenths),
                    Value::text(s1),
                    Value::text(s2),
                    Value::text(s3),
                    Value::text(s4),
                    Value::text(s5),
                    Value::text(s6),
                    Value::Int64(n1),
                    Value::Int64(n2),
                    Value::Bool(b1),
                    Value::Bool(b2),
                    Value::Bool(b3),
                ],
            )?;
        }
        conn.commit()?;
    }

    // 3. Users (distributed across 12 signup weeks: 0..12)
    let ins_user = db.prepare("INSERT INTO users VALUES ($1, $2, $3, $4, $5)")?;
    let mut user_signup_week: Vec<i64> = Vec::with_capacity(num_users);
    for chunk_start in (0..num_users).step_by(BATCH) {
        let chunk_end = (chunk_start + BATCH).min(num_users);
        conn.begin()?;
        for i in chunk_start..chunk_end {
            let id = (i + 1) as i64;
            let week = (i % 12) as i64;
            let city = CITIES[rng.range(CITIES.len())];
            let email = format!("user{id}@demo.rizzdb.dev");
            let name = format!("Customer #{id}");
            user_signup_week.push(week);
            conn.execute_prepared(
                &ins_user,
                &[
                    Value::Int64(id),
                    Value::text(&email),
                    Value::text(&name),
                    Value::text(city),
                    Value::Int64(week),
                ],
            )?;
        }
        conn.commit()?;
    }

    // 4. Orders + Order Items
    let ins_order = db.prepare("INSERT INTO orders VALUES ($1, $2, $3, $4, $5)")?;
    let ins_item = db.prepare("INSERT INTO order_items VALUES ($1, $2, $3, $4, $5, $6, $7)")?;
    let mut next_item_id = 1i64;
    let mut order_items_total = 0usize;
    let mut event_marks_buf: Vec<(&'static str, i64, u64)> =
        Vec::with_capacity(num_users * 5 + num_orders * 2);

    for chunk_start in (0..num_orders).step_by(BATCH) {
        let chunk_end = (chunk_start + BATCH).min(num_orders);
        conn.begin()?;
        for i in chunk_start..chunk_end {
            let order_id = (i + 1) as i64;
            let user_idx = rng.range(num_users);
            let user_id = (user_idx + 1) as i64;
            let signup_w = user_signup_week[user_idx];
            let offset_w = (rng.range(8)) as i64;
            let week = signup_w + offset_w;
            let status = ORDER_STATUSES[rng.range(ORDER_STATUSES.len())];
            let n_items = 1 + rng.range(4); // 1..=4 items
            let mut total_cents = 0i64;

            for _ in 0..n_items {
                let prod_idx = rng.range(num_products);
                let prod_id = (prod_idx + 1) as i64;
                let (cat_id, unit_price) = prod_meta[prod_idx];
                let qty = (1 + rng.range(3)) as i64;
                let line_total = unit_price * qty;
                total_cents += line_total;
                conn.execute_prepared(
                    &ins_item,
                    &[
                        Value::Int64(next_item_id),
                        Value::Int64(order_id),
                        Value::Int64(prod_id),
                        Value::Int64(cat_id),
                        Value::Int64(qty),
                        Value::Int64(unit_price),
                        Value::Int64(line_total),
                    ],
                )?;
                next_item_id += 1;
                order_items_total += 1;
            }

            conn.execute_prepared(
                &ins_order,
                &[
                    Value::Int64(order_id),
                    Value::Int64(user_id),
                    Value::text(status),
                    Value::Int64(total_cents),
                    Value::Int64(week),
                ],
            )?;
            if status != "cancelled" {
                event_marks_buf.push(("purchase", week, user_id as u64));
            }
        }
        conn.commit()?;
    }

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

    // Build all secondary indexes AFTER bulk load (far faster and lower WAL/memtable churn),
    // wait for all background index builds to attach, then checkpoint to persist .idx + .run
    // files and reclaim WAL segments.
    ensure_indexes(db)?;
    let wait = std::time::Duration::from_secs(300);
    let _ = db.wait_indexes_ready("products", wait)?;
    let _ = db.wait_indexes_ready("orders", wait)?;
    let _ = db.wait_indexes_ready("order_items", wait)?;
    db.checkpoint()?;

    Ok(SeedSummary {
        categories: CATEGORY_SCHEMAS.len(),
        products: num_products,
        users: num_users,
        orders: num_orders,
        order_items: order_items_total,
        event_marks: total_marks,
    })
}

/// Opens (or creates) the demo e-shop database and its async-buffered [`EventStore`] at `dir`.
pub fn open_or_create(dir: &std::path::Path) -> Result<(Database, Arc<EventStore>)> {
    let mut cfg = rizzdb::DatabaseConfig::embedded();
    // Strict 512 MiB-safe cache caps (leaves ample headroom for bitmap/FTS indexes + OS).
    cfg.memory_budget = Some(96 * 1024 * 1024);
    cfg.row_cache_bytes = Some(16 * 1024 * 1024);
    let db = match Database::open_with(dir, cfg.clone()) {
        Ok(d) => d,
        Err(_) => Database::create_with(dir, cfg)?,
    };
    let events = Arc::new(db.events("events")?.with_durability(Durability::Async));
    Ok((db, events))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_small_and_reopen_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = {
            let (db, events) = open_or_create(dir.path()).expect("create");
            let s = seed_database(&db, &events, Scale::Small).expect("seed");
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

        // Reopen and verify idempotent seed returns identical counts.
        let (db, events) = open_or_create(dir.path()).expect("reopen");
        let second = seed_database(&db, &events, Scale::Small).expect("re-seed");
        assert_eq!(second.products, first.products);
        assert_eq!(second.orders, first.orders);
        assert_eq!(second.event_marks, first.event_marks);
        drop(events);
        db.close().expect("close 2");
    }
}
