//! The e-shop workload (Phase 18 spec): a deterministic catalog, carts, orders and order lines,
//! and a mix of checkout, cart, price/stock, facet, order-history and analytics operations run
//! by closed-loop or paced clients. Operations the P1 API cannot express are emulated in the
//! client; [`EMULATIONS`] names them for the report.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, IndexId, Json, Row, TableDefInput, TableId, Value,
};
use rizzdb_query::{Order, Query, col, lit, sum};
use rizzdb_txn::Engine;

use crate::experiments::percentile;

/// Operations the P1 API cannot express directly, and how the workload emulates them (Phase 18
/// spec, "Operations and mix"; exit criterion 7).
///
/// Phase 22: checkout and price_stock need none (order lines keyed `(order_id, line)`, stock and
/// price changes through `Txn::update_columns`). Phase 23: history needs none (a query through
/// the ordered index `orders_customer_created (customer, created)`). Phase 24 (item 10): facet
/// needs none (one `rizzdb_query::facets` call on the bitmap path; [`facet_emulated`] keeps the
/// emulation for the post-equals-emulation test). Phase 24b item 10 (the post shape): one
/// facet index `products_facets` over brand, category, color, size, material, `price` banded
/// at [`PRICE_BOUNDS`] and `stock` banded at `[1]`; the derived `price_band` and `stock_band`
/// columns are gone, so price and stock changes patch one slot each.
pub const EMULATIONS: &[(&str, &str)] = &[(
    "analytics",
    "no expressions in aggregates: SUM over a stored amount = qty * price column",
)];

/// Milliseconds per day of the synthetic clock.
const DAY_MS: i64 = 86_400_000;
/// The synthetic "now" at load time: day 20 000 (2024-10-04), so initial orders span the 30
/// days before it.
const BASE_MS: i64 = 20_000 * DAY_MS;
/// Checkout retries after a conflict.
const RETRIES: usize = 5;

/// Product column ids (positions in [`product_def`]).
mod p {
    pub const ID: usize = 0;
    pub const BRAND: usize = 1;
    pub const CATEGORY: usize = 2;
    pub const COLOR: usize = 3;
    pub const SIZE: usize = 4;
    pub const MATERIAL: usize = 5;
    pub const PRICE: usize = 6;
    /// Phase 24b item 10: 7 (8 before `price_band` was dropped; spec decision 11).
    pub const STOCK: usize = 7;
}

/// Phase 24b item 10: the price bands' bounds in cents (10 bands, 0..10), the `price`
/// position's bounds as `Decimal(14, 2)` values (10.00, 20.00, …, 500.00).
pub const PRICE_BOUNDS: [i64; 9] = [
    1_000, 2_000, 3_000, 5_000, 7_500, 10_000, 15_000, 25_000, 50_000,
];
/// Phase 24b item 10: the `stock` position's bound (band 0 out of stock, 1 in stock).
pub const STOCK_BOUNDS: [i64; 1] = [1];
/// The positions of `products_facets`, in order: brand, category, color, size, material,
/// price (banded), stock (banded).
pub mod position {
    /// `brand`.
    pub const BRAND: u8 = 0;
    /// `category`.
    pub const CATEGORY: u8 = 1;
    /// `color`.
    pub const COLOR: u8 = 2;
    /// `price`, banded at [`super::PRICE_BOUNDS`].
    pub const PRICE: u8 = 5;
    /// `stock`, banded at [`super::STOCK_BOUNDS`].
    pub const STOCK: u8 = 6;
}

/// Phase 24b item 0 (spec decision 12): the share of products loaded out of stock (stock 0),
/// drawn per product from the load's seed by a generator of its own, so the other columns
/// keep Phase 24's draws.
const OUT_OF_STOCK: f64 = 0.1;
/// Salt of the out-of-stock draws' generator (`seed ^ OUT_OF_STOCK_SALT`).
const OUT_OF_STOCK_SALT: u64 = 0x0057_0c4b;
/// Salt of each client's in-stock selection generator (`(seed ^ IN_STOCK_SALT) + client`),
/// so the clients' main generators keep Phase 24's operation sequence (review of item 0).
const IN_STOCK_SALT: u64 = 0x0001_5700_c4b5;

/// Distinct colors, sizes, materials and price bands of the catalog (`0..n` each).
const COLORS: i64 = 20;
const SIZES: i64 = 12;
const MATERIALS: i64 = 30;
const PRICE_BANDS: i64 = 10;

/// The operations of the mix.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Op {
    /// Cart to order: stock decrements, order and lines inserted, cart emptied.
    Checkout,
    /// Read-modify-write of one cart.
    Cart,
    /// One product's price or stock changes.
    PriceStock,
    /// Category (and brand) filter, sidebar selections of colors, price bands and a size, and
    /// disjunctive counts per color, size, material, price band (Phase 24 facet v2); Phase 24b
    /// adds the in-stock selection (`stock_band = 1`) in half the queries.
    Facet,
    /// Unfiltered counts of one facet index.
    FacetGlobal,
    /// A customer's last 20 orders.
    History,
    /// Revenue per category over the last 7 days.
    Analytics,
}

impl Op {
    /// All operations, in report order.
    pub const ALL: [Op; 7] = [
        Op::Checkout,
        Op::Cart,
        Op::PriceStock,
        Op::Facet,
        Op::FacetGlobal,
        Op::History,
        Op::Analytics,
    ];

    /// Report name.
    pub fn name(self) -> &'static str {
        match self {
            Op::Checkout => "checkout",
            Op::Cart => "cart",
            Op::PriceStock => "price_stock",
            Op::Facet => "facet",
            Op::FacetGlobal => "facet_global",
            Op::History => "history",
            Op::Analytics => "analytics",
        }
    }
}

/// The default mix in per cent (Phase 18 spec; `facet_global` takes 5 of the facet share).
/// Analytics is not in the client mix: one dedicated thread runs it back to back.
const MIX: [(Op, u32); 6] = [
    (Op::Checkout, 10),
    (Op::Cart, 25),
    (Op::PriceStock, 5),
    (Op::Facet, 35),
    (Op::FacetGlobal, 5),
    (Op::History, 20),
];

/// Workload options.
#[derive(Clone, Debug)]
pub struct EshopOpts {
    /// Products; the other sizes follow (Phase 18 spec, "E-shop data set").
    pub products: i64,
    /// Measured seconds.
    pub seconds: f64,
    /// Warm-up seconds before measuring.
    pub warmup: f64,
    /// Client threads.
    pub clients: usize,
    /// Open-loop total operations per second; `None` is closed-loop (saturated).
    pub rate: Option<f64>,
    /// Data and workload seed.
    pub seed: u64,
    /// Whether the dedicated analytics thread runs.
    pub analytics: bool,
    /// Phase 25 (item A0, decision 16; `--analytics-rate R`): the analytics thread starts its
    /// queries at `R` per second from a fixed start, its latency counted from the scheduled
    /// start; a query whose slot passed while the previous one still ran is **skipped**, not
    /// bursted (the next one starts at the next slot after now). `None`: the thread loops.
    pub analytics_rate: Option<f64>,
    /// Test mode: each client runs exactly this many operations, cycling through every
    /// operation of the mix (no warm-up, no time limit), and analytics runs once.
    pub ops: Option<usize>,
}

impl Default for EshopOpts {
    fn default() -> Self {
        Self {
            products: 200_000,
            seconds: 120.0,
            warmup: 10.0,
            clients: 8,
            rate: None,
            seed: 18,
            analytics: true,
            analytics_rate: None,
            ops: None,
        }
    }
}

/// The created tables and indexes, and what the generator knows about the data.
pub struct Eshop {
    /// `products`.
    pub products: TableId,
    /// `customers`.
    pub customers: TableId,
    /// `carts`.
    pub carts: TableId,
    /// `orders`.
    pub orders: TableId,
    /// `order_lines` (column-primary).
    pub lines: TableId,
    /// Phase 24b item 10: the facet index `products_facets` (positions brand, category,
    /// color, size, material, price banded, stock banded; [`position`]).
    pub facet: IndexId,
    /// Phase 23: the ordered index `orders_customer_created (customer, created)`.
    pub orders_by_customer: IndexId,
    /// Products per brand and per category (fixed after load).
    pub brand_count: Vec<usize>,
    /// Products per category.
    pub category_count: Vec<usize>,
    /// Initial stock per product (0 for about 10 % of them, Phase 24b).
    pub initial_stock: Vec<i64>,
    /// Stock added by committed restocks, per product.
    pub restocked: Vec<AtomicI64>,
    /// Next order id.
    pub next_order: AtomicI64,
    /// Customers.
    pub n_customers: i64,
    /// Carts.
    pub n_carts: i64,
    brand_zipf: Zipf,
    category_zipf: Zipf,
    product_zipf: Zipf,
    customer_zipf: Zipf,
}

/// A Zipf-like sampler over `0..n` with exponent `s` (inverse CDF by binary search).
pub(crate) struct Zipf {
    cdf: Vec<f64>,
}

impl Zipf {
    pub(crate) fn new(n: usize, s: f64) -> Self {
        let mut acc = 0.0;
        let mut cdf = Vec::with_capacity(n);
        for i in 0..n {
            #[allow(clippy::cast_precision_loss)]
            let w = 1.0 / ((i + 1) as f64).powf(s);
            acc += w;
            cdf.push(acc);
        }
        for c in &mut cdf {
            *c /= acc;
        }
        Self { cdf }
    }

    fn sample(&self, rng: &mut impl Rng) -> usize {
        let u: f64 = rng.random();
        self.cdf.partition_point(|&c| c < u).min(self.cdf.len() - 1)
    }
}

fn column(name: &str, data_type: DataType) -> ColumnDef {
    ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    }
}

/// Phase 22: prices and amounts, in units of cents.
fn money_type() -> DataType {
    DataType::decimal(14, 2).expect("a valid decimal type")
}

/// A price or amount of `cents` units.
fn money(cents: i64) -> Value {
    Value::decimal(cents, 2).expect("cents fit Decimal(14, 2)")
}

/// The synthetic clock's `ms` as a `Timestamp`.
fn at(ms: i64) -> Value {
    Value::timestamp_micros(ms * 1_000).expect("a timestamp in range")
}

/// Day number `day` as a `Date`.
fn date(day: i64) -> Value {
    Value::date_days(i32::try_from(day).expect("day fits i32")).expect("a date in range")
}

/// The integer units of an `Int64`, a decimal (cents), a `Date` (days) or a `Timestamp`
/// (microseconds).
fn units(v: &Value) -> i64 {
    match v {
        Value::Int64(v) => *v,
        Value::Decimal(d) => d.units(),
        Value::Date(d) => i64::from(d.days()),
        Value::Timestamp(t) => t.micros(),
        other => panic!("expected an integer-valued column, got {other:?}"),
    }
}

fn product_def() -> TableDefInput {
    let mut columns = vec![
        column("id", DataType::Int64),
        column("brand", DataType::Int64),
        column("category", DataType::Int64),
        column("color", DataType::Int64),
        column("size", DataType::Int64),
        column("material", DataType::Int64),
        column("price", money_type()),
        column("stock", DataType::Int64),
        column("rating", DataType::Int64),
    ];
    for a in 1..=8 {
        columns.push(column(&format!("a{a}"), DataType::Int64));
    }
    columns.push(column("name", DataType::Text));
    columns.push(column("attrs", DataType::Json));
    TableDefInput {
        name: "products".to_owned(),
        columns,
        primary_key: vec![ColumnId::ZERO],
    }
}

fn simple_def(name: &str, columns: &[(&str, DataType)]) -> TableDefInput {
    TableDefInput {
        name: name.to_owned(),
        columns: columns.iter().map(|(n, t)| column(n, *t)).collect(),
        primary_key: vec![ColumnId::ZERO],
    }
}

/// Names of the column-primary tables to pass in `EngineConfig::column_primary_tables`.
pub const COLUMN_TABLES: &[&str] = &["order_lines"];

/// Price band of a price (10 bands, 0..10): the client's own band, for the emulation (the
/// engine bands `price` at the same bounds).
pub fn price_band(price_cents: i64) -> i64 {
    #[allow(clippy::cast_possible_wrap)]
    let band = PRICE_BOUNDS.partition_point(|&b| b <= price_cents) as i64;
    band
}

/// Phase 24b item 0: the in-stock band of a stock (the band of `stock` under the bound 1).
pub fn stock_band(stock: i64) -> i64 {
    i64::from(stock >= STOCK_BOUNDS[0])
}

/// Phase 24b item 10: a stock change, one slot (no derived `stock_band`).
fn stock_patch(stock: i64) -> Vec<(ColumnId, Value)> {
    vec![(cid(p::STOCK), Value::Int64(stock))]
}

/// Phase 24b item 10: a price change, one slot (no derived `price_band`).
fn price_patch(cents: i64) -> Vec<(ColumnId, Value)> {
    vec![(cid(p::PRICE), money(cents))]
}

/// Phase 24b item 10: the positions of `products_facets`.
///
/// # Panics
///
/// Never (the bounds are valid).
fn facet_positions() -> Vec<rizzdb_core::BitmapColumn> {
    let mut positions: Vec<rizzdb_core::BitmapColumn> =
        [p::BRAND, p::CATEGORY, p::COLOR, p::SIZE, p::MATERIAL]
            .map(|c| rizzdb_core::BitmapColumn::plain(cid(c)))
            .to_vec();
    positions.push(rizzdb_core::BitmapColumn {
        column: cid(p::PRICE),
        bands: Some(
            rizzdb_core::Bands::new(money_type(), PRICE_BOUNDS.map(money).to_vec())
                .expect("price bounds"),
        ),
    });
    positions.push(rizzdb_core::BitmapColumn {
        column: cid(p::STOCK),
        bands: Some(
            rizzdb_core::Bands::new(DataType::Int64, STOCK_BOUNDS.map(Value::Int64).to_vec())
                .expect("stock bounds"),
        ),
    });
    positions
}

/// A product row and its stock. Out of stock (Phase 24b): stock 0, the stock draw still made
/// so the later columns keep their draws.
fn product_row(
    id: i64,
    brand: i64,
    category: i64,
    out_of_stock: bool,
    rng: &mut impl Rng,
) -> (Row, i64) {
    let price = rng.random_range(300..80_000);
    let drawn = rng.random_range(50..500);
    let stock = if out_of_stock { 0 } else { drawn };
    let mut values = vec![
        Value::Int64(id),
        Value::Int64(brand),
        Value::Int64(category),
        Value::Int64(rng.random_range(0..COLORS)),
        Value::Int64(rng.random_range(0..SIZES)),
        Value::Int64(rng.random_range(0..MATERIALS)),
        money(price),
        Value::Int64(stock),
        Value::Int64(rng.random_range(0..50)),
    ];
    for a in 1..=8_i64 {
        values.push(Value::Int64(rng.random_range(0..(2 + a * 12))));
    }
    values.push(Value::text(&format!("product {id} of brand {brand}")));
    let attrs = format!(
        r#"{{"description":"{}","weight_g":{},"tags":["t{}","t{}","t{}"],"dims":{{"w":{},"h":{},"d":{}}}}}"#,
        "lorem ipsum dolor sit amet ".repeat(8),
        rng.random_range(10..5_000),
        rng.random_range(0..100),
        rng.random_range(0..100),
        rng.random_range(0..100),
        rng.random_range(1..100),
        rng.random_range(1..100),
        rng.random_range(1..100),
    );
    values.push(Value::Json(Json::parse(&attrs).expect("json")));
    (Row::new(values), stock)
}

fn cart_items(rng: &mut impl Rng, products: &Zipf) -> Value {
    let n = rng.random_range(1..=5);
    let items: Vec<String> = (0..n)
        .map(|_| format!(r#"[{},{}]"#, products.sample(rng), rng.random_range(1..=3)))
        .collect();
    Value::Json(Json::parse(&format!("[{}]", items.join(","))).expect("json"))
}

fn parse_cart(v: &Value) -> Vec<(i64, i64)> {
    let Value::Json(j) = v else {
        return Vec::new();
    };
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str(j.as_str()) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|it| {
            let a = it.as_array()?;
            Some((a.first()?.as_i64()?, a.get(1)?.as_i64()?))
        })
        .collect()
}

fn order_row(id: i64, customer: i64, created: i64, total: i64) -> Row {
    Row::new(vec![
        Value::Int64(id),
        Value::Int64(customer),
        at(created),
        Value::Int64(0),
        money(total),
    ])
}

/// One order line `(order, line)`: `(product, category, qty, price)`.
fn line_row(order: i64, line: i64, item: (i64, i64, i64, i64), created: i64) -> Row {
    let (product, category, qty, price) = item;
    Row::new(vec![
        Value::Int64(order),
        Value::Int64(line),
        Value::Int64(product),
        Value::Int64(category),
        Value::Int64(qty),
        money(price),
        money(qty * price),
        date(created / DAY_MS),
    ])
}

/// The cart row of `cart` with `items`, updated at `ms`.
fn cart_row(cart: i64, items: Value, ms: i64) -> Row {
    Row::new(vec![Value::Int64(cart), items, at(ms)])
}

#[allow(clippy::cast_possible_truncation)]
fn cid(c: usize) -> ColumnId {
    ColumnId::new(c as u16)
}

fn int(row: &Row, c: usize) -> i64 {
    match row.values().get(c) {
        Some(Value::Int64(v)) => *v,
        other => panic!("column {c}: expected Int64, got {other:?}"),
    }
}

fn load<I: Iterator<Item = Row>>(engine: &Engine, t: TableId, rows: I) {
    let mut tx = engine.begin();
    let mut n = 0;
    for row in rows {
        tx.insert(t, row).expect("insert");
        n += 1;
        if n == 1_000 {
            tx.commit().expect("load commit");
            tx = engine.begin();
            n = 0;
        }
    }
    tx.commit().expect("load commit");
}

/// The `order_lines` definition (shared with `eshop-analytics`), keyed `(order_id, line)`.
pub fn lines_def() -> TableDefInput {
    TableDefInput {
        primary_key: vec![ColumnId::ZERO, ColumnId::new(1)],
        ..simple_def(
            "order_lines",
            &[
                ("order_id", DataType::Int64),
                ("line", DataType::Int64),
                ("product", DataType::Int64),
                ("category", DataType::Int64),
                ("qty", DataType::Int64),
                ("price", money_type()),
                ("amount", money_type()),
                ("day", DataType::Date),
            ],
        )
    }
}

/// Creates and loads the data set (`order_lines` must be in the engine's
/// `column_primary_tables`, see [`COLUMN_TABLES`]).
///
/// # Panics
///
/// On engine errors.
#[allow(clippy::too_many_lines)]
pub fn setup(engine: &Engine, products: i64, seed: u64) -> Eshop {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let n_customers = (products / 2).max(1);
    let n_carts = (products / 10).max(1);
    let n_orders = products;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let product_zipf = Zipf::new(products as usize, 1.1);
    let brand_zipf = Zipf::new(200, 1.1);
    let category_zipf = Zipf::new(500, 1.1);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let customer_zipf = Zipf::new(n_customers as usize, 0.8);

    let (t_products, _) = engine.create_table(product_def()).expect("products");
    let (t_customers, _) = engine
        .create_table(simple_def(
            "customers",
            &[
                ("id", DataType::Int64),
                ("country", DataType::Int64),
                ("name", DataType::Text),
                ("email", DataType::Text),
            ],
        ))
        .expect("customers");
    let (t_carts, _) = engine
        .create_table(simple_def(
            "carts",
            &[
                ("id", DataType::Int64),
                ("items", DataType::Json),
                ("updated", DataType::Timestamp),
            ],
        ))
        .expect("carts");
    let (t_orders, _) = engine
        .create_table(simple_def(
            "orders",
            &[
                ("id", DataType::Int64),
                ("customer", DataType::Int64),
                ("created", DataType::Timestamp),
                ("status", DataType::Int64),
                ("total", money_type()),
            ],
        ))
        .expect("orders");
    let (t_lines, _) = engine.create_table(lines_def()).expect("order_lines");

    let mut brand_count = vec![0; 200];
    let mut category_count = vec![0; 500];
    let mut initial_stock = Vec::new();
    let mut categories = Vec::new();
    let mut prices = Vec::new();
    let mut product_rows = Vec::new();
    let mut out_of_stock = ChaCha8Rng::seed_from_u64(seed ^ OUT_OF_STOCK_SALT);
    for id in 0..products {
        let brand = brand_zipf.sample(&mut rng);
        let category = category_zipf.sample(&mut rng);
        brand_count[brand] += 1;
        category_count[category] += 1;
        #[allow(clippy::cast_possible_wrap)]
        let (row, stock) = product_row(
            id,
            brand as i64,
            category as i64,
            out_of_stock.random_bool(OUT_OF_STOCK),
            &mut rng,
        );
        prices.push(units(&row.values()[p::PRICE]));
        initial_stock.push(stock);
        #[allow(clippy::cast_possible_wrap)]
        categories.push(category as i64);
        product_rows.push(row);
    }
    load(engine, t_products, product_rows.into_iter());
    load(
        engine,
        t_customers,
        (0..n_customers).map(|id| {
            Row::new(vec![
                Value::Int64(id),
                Value::Int64(id % 30),
                Value::text(&format!("customer {id}")),
                Value::text(&format!("c{id}@example.com")),
            ])
        }),
    );
    let carts: Vec<Row> = (0..n_carts)
        .map(|id| cart_row(id, cart_items(&mut rng, &product_zipf), BASE_MS))
        .collect();
    load(engine, t_carts, carts.into_iter());
    // Initial orders over the 30 days before BASE_MS, three lines each. Their lines do not
    // touch stock: they predate the initial stock.
    let mut orders = Vec::new();
    let mut lines = Vec::new();
    for id in 0..n_orders {
        #[allow(clippy::cast_possible_wrap)]
        let customer = customer_zipf.sample(&mut rng) as i64;
        let created = BASE_MS - rng.random_range(0..30 * DAY_MS);
        let mut total = 0;
        for line in 0..3 {
            #[allow(clippy::cast_possible_wrap)]
            let product = product_zipf.sample(&mut rng) as i64;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let (category, price) = (categories[product as usize], prices[product as usize]);
            let qty = rng.random_range(1..=3);
            total += qty * price;
            lines.push(line_row(id, line, (product, category, qty, price), created));
        }
        orders.push(order_row(id, customer, created, total));
    }
    load(engine, t_orders, orders.into_iter());
    load(engine, t_lines, lines.into_iter());

    // Phase 24b item 10: one index, built by one table scan.
    let (facet, _) = engine
        .create_bitmap_index("products_facets", t_products, &facet_positions())
        .expect("facet index");
    // Phase 23 (exit 8): the ordered index in place of the bitmap `orders_customer`, built by
    // backfill after the load.
    let (orders_by_customer, _) = engine
        .create_ordered_index(
            "orders_customer_created",
            t_orders,
            vec![ColumnId::new(1), ColumnId::new(2)],
            false,
        )
        .expect("orders index");
    engine
        .wait_index_ready(orders_by_customer, Duration::from_secs(600))
        .expect("orders index built");
    let ts = engine.visible_ts();
    // The workload starts on attached indexes (no re-attach wait in the first lookups).
    assert!(
        engine.wait_for_index(facet, ts, Duration::from_secs(600)),
        "index {facet:?} attached"
    );
    Eshop {
        products: t_products,
        customers: t_customers,
        carts: t_carts,
        orders: t_orders,
        lines: t_lines,
        facet,
        orders_by_customer,
        brand_count,
        category_count,
        restocked: (0..products).map(|_| AtomicI64::new(0)).collect(),
        initial_stock,
        next_order: AtomicI64::new(n_orders),
        n_customers,
        n_carts,
        brand_zipf,
        category_zipf,
        product_zipf,
        customer_zipf,
    }
}

/// The outcome of one operation.
enum Outcome {
    Done,
    /// Committed after this many conflict retries.
    Retried(usize),
    /// Gave up after [`RETRIES`] conflicts.
    Aborted,
    /// Nothing to do (an empty cart, no stock).
    Skipped,
}

fn is_conflict(e: &Error) -> bool {
    matches!(e, Error::WriteConflict { .. })
}

/// Checkout of cart `cart`: one transaction (Phase 18 spec, "Operations and mix").
fn checkout(engine: &Engine, s: &Eshop, cart: i64, now_ms: i64) -> Outcome {
    for attempt in 0..=RETRIES {
        let mut tx = engine.begin();
        let Some((cart_id, current)) = tx.get_by_pk(s.carts, &[Value::Int64(cart)]).expect("cart")
        else {
            return Outcome::Skipped;
        };
        let items = parse_cart(&current.values()[1]);
        let mut sold = Vec::new();
        for (product, qty) in items {
            let (pid, row) = tx
                .get_by_pk(s.products, &[Value::Int64(product)])
                .expect("product")
                .expect("product exists");
            let stock = int(&row, p::STOCK);
            if stock < qty {
                continue;
            }
            // Phase 22: a patch of the stock slot (36 bytes logged, not the whole row); Phase
            // 24b item 10: that slot only again (the `stock` position bands it).
            tx.update_columns(s.products, pid, &stock_patch(stock - qty))
                .expect("stock update");
            sold.push((
                product,
                int(&row, p::CATEGORY),
                qty,
                units(&row.values()[p::PRICE]),
            ));
        }
        if sold.is_empty() {
            return Outcome::Skipped;
        }
        let order = s.next_order.fetch_add(1, Ordering::Relaxed);
        let total = sold.iter().map(|&(_, _, q, pr)| q * pr).sum();
        tx.insert(s.orders, order_row(order, cart, now_ms, total))
            .expect("order");
        for (line, item) in sold.iter().enumerate() {
            #[allow(clippy::cast_possible_wrap)]
            tx.insert(s.lines, line_row(order, line as i64, *item, now_ms))
                .expect("line");
        }
        tx.update(
            s.carts,
            cart_id,
            cart_row(cart, Value::Json(Json::parse("[]").expect("json")), now_ms),
        )
        .expect("cart");
        match tx.commit() {
            Ok(_) if attempt == 0 => return Outcome::Done,
            Ok(_) => return Outcome::Retried(attempt),
            Err(e) if is_conflict(&e) => {}
            Err(e) => panic!("checkout: {e}"),
        }
    }
    Outcome::Aborted
}

/// Read-modify-write of one cart, retried like checkout.
fn update_cart(engine: &Engine, s: &Eshop, cart: i64, now_ms: i64, rng: &mut impl Rng) -> Outcome {
    for attempt in 0..=RETRIES {
        let mut tx = engine.begin();
        let Some((id, _)) = tx.get_by_pk(s.carts, &[Value::Int64(cart)]).expect("cart") else {
            return Outcome::Skipped;
        };
        let row = cart_row(cart, cart_items(rng, &s.product_zipf), now_ms);
        tx.update(s.carts, id, row).expect("cart");
        match tx.commit() {
            Ok(_) if attempt == 0 => return Outcome::Done,
            Ok(_) => return Outcome::Retried(attempt),
            Err(e) if is_conflict(&e) => {}
            Err(e) => panic!("cart: {e}"),
        }
    }
    Outcome::Aborted
}

/// A price change (half the time) or a restock of one product, and whether it was a restock.
fn price_stock(engine: &Engine, s: &Eshop, rng: &mut impl Rng) -> (Outcome, bool) {
    #[allow(clippy::cast_possible_wrap)]
    let product = s.product_zipf.sample(rng) as i64;
    let restock = rng.random_bool(0.5);
    let add = rng.random_range(10..100);
    let price = rng.random_range(300..80_000);
    for attempt in 0..=RETRIES {
        let mut tx = engine.begin();
        let (id, row) = tx
            .get_by_pk(s.products, &[Value::Int64(product)])
            .expect("product")
            .expect("product exists");
        // Phase 22: a patch of the changed slots.
        // Phase 24b item 10: one slot each (the positions band `price` and `stock`).
        let changes = if restock {
            stock_patch(int(&row, p::STOCK) + add)
        } else {
            price_patch(price)
        };
        tx.update_columns(s.products, id, &changes)
            .expect("product");
        match tx.commit() {
            Ok(_) => {
                if restock {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    s.restocked[product as usize].fetch_add(add, Ordering::Relaxed);
                }
                let outcome = if attempt == 0 {
                    Outcome::Done
                } else {
                    Outcome::Retried(attempt)
                };
                return (outcome, restock);
            }
            Err(e) if is_conflict(&e) => {}
            Err(e) => panic!("price_stock: {e}"),
        }
    }
    (Outcome::Aborted, restock)
}

/// Phase 24 (item 0a, "E-shop facet v2"): one facet query. Category and brand are filters
/// (applied to every count); colors, price bands and a size are sidebar selections (OR within
/// one, AND across), each excluded from its own column's counts (disjunctive facets). An empty
/// selection selects every row. The rates are a benchmark choice, not derived from data (spec
/// decision 16).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FacetDraw {
    /// The category filter.
    pub category: i64,
    /// The brand filter, in half the queries.
    pub brand: Option<i64>,
    /// One or two distinct colors in 30 % of the queries.
    pub colors: Vec<i64>,
    /// Two or three adjacent price bands in 20 %.
    pub price_bands: Vec<i64>,
    /// One size in 15 %.
    pub sizes: Vec<i64>,
    /// Phase 24b item 0 (exit 5): the in-stock selection `stock_band = 1` in 50 %, drawn from
    /// a generator of its own (so the Phase 24 draws and operation sequence are kept).
    pub in_stock: bool,
}

/// The answer to a [`FacetDraw`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FacetResult {
    /// Rows under both filters and every selection.
    pub matched: usize,
    /// Counts per color, size, material and price band, each under the filters and every
    /// selection but its own column's: `(value, rows)` in value order, no zeros.
    pub counts: [Vec<(i64, usize)>; 4],
    /// Rows the read fetched (`facet rows fetched/op`): the emulation's index-scan rows; item
    /// 10's engine call's `FacetCounts::rows_fetched` (`|R − W|`, the committed rows read for
    /// rechecks).
    pub rows_fetched: usize,
}

/// Draws one facet query (the order of the draws is fixed: pre and post run the same shape).
/// Phase 24b item 0: the in-stock selection comes from `in_stock`, a generator of its own,
/// so `rng` makes Phase 24's draws.
#[allow(clippy::cast_possible_wrap)]
pub fn draw_facet(s: &Eshop, rng: &mut impl Rng, in_stock: &mut impl Rng) -> FacetDraw {
    let category = s.category_zipf.sample(rng) as i64;
    let brand = rng
        .random_bool(0.5)
        .then(|| s.brand_zipf.sample(rng) as i64);
    let colors = if rng.random_bool(0.3) {
        let first = rng.random_range(0..COLORS);
        if rng.random_bool(0.5) {
            // A second, distinct color.
            let second = (first + rng.random_range(1..COLORS)) % COLORS;
            vec![first, second]
        } else {
            vec![first]
        }
    } else {
        Vec::new()
    };
    let price_bands = if rng.random_bool(0.2) {
        let n = rng.random_range(2..=3);
        let from = rng.random_range(0..=PRICE_BANDS - n);
        (from..from + n).collect()
    } else {
        Vec::new()
    };
    let sizes = if rng.random_bool(0.15) {
        vec![rng.random_range(0..SIZES)]
    } else {
        Vec::new()
    };
    let in_stock = in_stock.random_bool(0.5);
    FacetDraw {
        category,
        brand,
        colors,
        price_bands,
        sizes,
        in_stock,
    }
}

/// Item 10 (exit 4): the facet query as one engine call, `rizzdb_query::facets` on the bitmap
/// path: filters on category (and brand), selections on color, price band and size (Phase 24b
/// item 0: and the in-stock selection), counts of color, size, material and price band. Phase
/// 24b item 10: the price bands and the in-stock selection are bands of `price` and `stock`
/// (`select_bands`, `count_bands`), all on `products_facets`.
///
/// # Panics
///
/// On engine errors, or if the path is not `FacetPath::Bitmap` (as history asserts its path,
/// Phase 23 review of items 12–13, M1).
pub fn facet_of(engine: &Engine, s: &Eshop, q: &FacetDraw) -> FacetResult {
    use rizzdb_query::{col, lit};
    let tx = engine.begin_read_only();
    debug_assert_eq!(tx.table("products").ok(), Some(s.products));
    let mut query =
        rizzdb_query::FacetQuery::table("products").filter(col("category").eq(lit(q.category)));
    if let Some(b) = q.brand {
        query = query.filter(col("brand").eq(lit(b)));
    }
    for (column, values) in [("color", &q.colors), ("size", &q.sizes)] {
        if !values.is_empty() {
            query = query.select(column, values.iter().map(|v| Value::Int64(*v)).collect());
        }
    }
    if !q.price_bands.is_empty() {
        let bands = q
            .price_bands
            .iter()
            .map(|b| u8::try_from(*b).expect("a price band"))
            .collect();
        query = query.select_bands("price", bands);
    }
    if q.in_stock {
        query = query.select_bands("stock", vec![1]);
    }
    for column in ["color", "size", "material"] {
        query = query.count(column);
    }
    query = query.count_bands("price");
    let (counts, path) = rizzdb_query::facets(&tx, &query).expect("facet counts");
    assert_eq!(path, rizzdb_query::FacetPath::Bitmap, "the facet path");
    let mut columns = counts.columns.into_iter().map(|c| {
        c.into_iter()
            .map(|(v, n)| match v {
                Value::Int64(v) => (v, n),
                other => panic!("facet value {other:?}"),
            })
            .collect()
    });
    FacetResult {
        matched: counts.matched,
        counts: std::array::from_fn(|_| columns.next().expect("four counted columns")),
        rows_fetched: counts.rows_fetched,
    }
}

/// Item 0a: the facet query emulated in the client (the pre runs' `EMULATIONS` entry): one
/// index scan on the more selective of category and brand fetching brand, category, color,
/// size, material, price band and (Phase 24b) stock band; the other filter, the selections
/// and the disjunctive counts over the fetched rows. Item 10 keeps it for the
/// post-equals-emulation test. Phase 24b item 10: the scan is a one-condition bitmap scan of
/// `products_facets`' brand or category position, fetching `price` and `stock`, and the
/// client computes their bands itself ([`price_band`], [`stock_band`]).
///
/// # Panics
///
/// On engine errors.
pub fn facet_emulated(engine: &Engine, s: &Eshop, q: &FacetDraw) -> FacetResult {
    let tx = engine.begin_read_only();
    // The more selective filter goes to the index; the other is applied to fetched rows.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (at, value, other) = match q.brand {
        Some(b) if s.brand_count[b as usize] < s.category_count[q.category as usize] => {
            (position::BRAND, b, Some((p::CATEGORY, q.category)))
        }
        Some(b) => (position::CATEGORY, q.category, Some((p::BRAND, b))),
        None => (position::CATEGORY, q.category, None),
    };
    // The best path: a scan returning only the needed columns (not whole rows).
    let cols = [
        p::BRAND,
        p::CATEGORY,
        p::COLOR,
        p::SIZE,
        p::MATERIAL,
        p::PRICE,
        p::STOCK,
    ]
    .map(cid);
    let scan = rizzdb_txn::BitmapScan {
        table: s.products,
        conds: vec![rizzdb_txn::FacetSelect::new(
            s.facet,
            at,
            vec![Value::Int64(value)],
        )],
    };
    let batch = tx.bitmap_scan(&scan, &cols).expect("facet scan");
    // Columns 0–4 as stored; 5 and 6 as the client's bands of `price` and `stock`.
    let get = |k: usize, i: usize| match (k, batch.columns[k].get(i)) {
        (5, v) => price_band(units(&v)),
        (6, Value::Int64(v)) => stock_band(v),
        (_, Value::Int64(v)) => v,
        (_, other) => panic!("facet column {k}: {other:?}"),
    };
    let selected = |sel: &[i64], v: i64| sel.is_empty() || sel.contains(&v);
    // Per counted column (color, size, material, price band), counts by value.
    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
    let mut counts: [Vec<usize>; 4] =
        [COLORS, SIZES, MATERIALS, PRICE_BANDS].map(|n| vec![0; n as usize]);
    let mut matched = 0;
    for i in 0..batch.row_ids.len() {
        // Positions in `cols`: brand 0, category 1, then the four counted columns.
        if other.is_some_and(|(c, v)| get(usize::from(c == p::CATEGORY), i) != v) {
            continue;
        }
        // The in-stock selection is on no counted column: it holds for every count.
        if q.in_stock && get(6, i) != 1 {
            continue;
        }
        let (color, size, material, band) = (get(2, i), get(3, i), get(4, i), get(5, i));
        let (c_ok, s_ok, b_ok) = (
            selected(&q.colors, color),
            selected(&q.sizes, size),
            selected(&q.price_bands, band),
        );
        // Each column's counts leave out its own selection (material has none).
        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
        {
            if s_ok && b_ok {
                counts[0][color as usize] += 1;
            }
            if c_ok && b_ok {
                counts[1][size as usize] += 1;
            }
            if c_ok && s_ok && b_ok {
                counts[2][material as usize] += 1;
                matched += 1;
            }
            if c_ok && s_ok {
                counts[3][band as usize] += 1;
            }
        }
    }
    #[allow(clippy::cast_possible_wrap)]
    let counts = counts.map(|c| {
        c.into_iter()
            .enumerate()
            .filter(|(_, n)| *n > 0)
            .map(|(v, n)| (v as i64, n))
            .collect()
    });
    FacetResult {
        matched,
        counts,
        rows_fetched: batch.row_ids.len(),
    }
}

/// The facet operation: one drawn query. Returns the rows its read fetched and the indexes
/// its request names, the roots it captures (Phase 24b item 10, the post shape: one,
/// `products_facets`; the pre shape named five to seven).
fn facet(engine: &Engine, s: &Eshop, rng: &mut impl Rng, in_stock: &mut impl Rng) -> (usize, u64) {
    let q = draw_facet(s, rng, in_stock);
    let result = facet_of(engine, s, &q);
    let fetched = result.rows_fetched;
    std::hint::black_box(result);
    (fetched, 1)
}

/// Unfiltered counts of the color facet: item 10, one `facet_counts_filtered` with no filter
/// or selection (exit 4).
fn facet_global(engine: &Engine, s: &Eshop) {
    let tx = engine.begin_read_only();
    let request = rizzdb_txn::FacetRequest {
        rows: None,
        rows_not: None,
        table: s.products,
        filters: Vec::new(),
        selections: Vec::new(),
        counts: vec![rizzdb_txn::IndexColumn::new(s.facet, position::COLOR)],
    };
    std::hint::black_box(tx.facet_counts_filtered(&request).expect("facet counts"));
}

/// A customer's last 20 orders. Returns the rows the read fetched (Phase 23 item 0: the
/// emulation fetched every order of the customer).
fn history(engine: &Engine, s: &Eshop, rng: &mut impl Rng) -> usize {
    #[allow(clippy::cast_possible_wrap)]
    let customer = s.customer_zipf.sample(rng) as i64;
    let (rows, fetched) = history_of(engine, customer);
    std::hint::black_box(&rows);
    fetched
}

/// Phase 23 (exit 8): the history query of `customer` (`customer = c ORDER BY created DESC
/// LIMIT 20`), answered through `orders_customer_created` with the limit pushed down: its
/// rows and the rows the read fetched (`Trace::rows_fetched`: 20 plus ties at the cut).
///
/// # Panics
///
/// On engine errors, and if the query is not answered through the index without a fallback.
pub fn history_of(engine: &Engine, customer: i64) -> (Vec<Vec<Value>>, usize) {
    let tx = engine.begin_read_only();
    let q = Query::table("orders")
        .filter(col("customer").eq(lit(customer)))
        .order_by("created", Order::Desc)
        .limit(20);
    let (result, trace) = rizzdb_query::execute_traced(&tx, &q).expect("history");
    // Review of items 12–13 (M1): `rows_fetched` counts only ordered-index reads, so a history
    // answered any other way would pass the rows-fetched gate trivially: the bench fails.
    assert!(
        trace.path == rizzdb_query::AccessPath::Index && !trace.fallback,
        "history of customer {customer} not answered through orders_customer_created: {trace:?}"
    );
    (result.to_rows(), trace.rows_fetched)
}

/// Revenue per category over the days from `from_day` (Phase 18 spec, analytics Q3).
///
/// # Panics
///
/// On engine errors.
pub fn revenue_since(engine: &Engine, from_day: i64) -> Vec<(i64, i64)> {
    let tx = engine.begin_read_only();
    let q = Query::table("order_lines")
        .filter(col("day").ge(lit(date(from_day))))
        .group_by(["category"])
        .agg(sum("amount"));
    let result = rizzdb_query::execute(&tx, &q).expect("analytics");
    unit_rows(&result)
}

/// The rows of an analytics result as `(category, sum in cents)`, sorted (`-1` for an
/// ungrouped sum): Phase 22 compares the decimal sums by their units.
fn unit_rows(result: &rizzdb_query::ResultSet) -> Vec<(i64, i64)> {
    let mut out: Vec<(i64, i64)> = result
        .to_rows()
        .into_iter()
        .map(|r| match r.as_slice() {
            [s] => (-1, units(s)),
            [Value::Int64(c), s] => (*c, units(s)),
            other => panic!("analytics row {other:?}"),
        })
        .collect();
    out.sort_unstable();
    out
}

/// Per-operation results.
#[derive(Clone, Debug, Default)]
pub struct OpStats {
    /// Completed operations (committed, read, or skipped).
    pub count: u64,
    /// Latency p50 / p99 / p99.9 / max, retries included. Paced runs count from the
    /// operation's scheduled start (queueing included).
    pub latency: [Duration; 4],
    /// Phase 23 item 0: service time p50 / p99 / p99.9 / max, from the operation's execution
    /// start (equal to `latency` in a closed loop).
    pub service: [Duration; 4],
    /// Commits that needed at least one retry.
    pub retried: u64,
    /// Total conflict retries.
    pub retries: u64,
    /// Gave up after the retry limit.
    pub aborted: u64,
    /// Nothing to do (empty cart, no stock).
    pub skipped: u64,
}

/// The workload's report.
#[derive(Clone, Debug, Default)]
pub struct EshopReport {
    /// Measured seconds.
    pub seconds: f64,
    /// Load time.
    pub load: Duration,
    /// Operations per second over the measured window, all operations.
    pub ops_per_s: f64,
    /// Per operation, in [`Op::ALL`] order.
    pub ops: Vec<(Op, OpStats)>,
    /// Committed write transactions per second.
    pub commits_per_s: f64,
    /// Bytes the process wrote to storage per committed write transaction (Linux
    /// `/proc/self/io` `write_bytes`; 0 elsewhere or on `SimVfs`).
    pub bytes_written_per_commit: f64,
    /// Largest dirty-set length seen per facet index during the window (sampled each
    /// second): rows a write marked for re-check (P2 exit criterion 3's baseline). Phase 24b
    /// item 10: per position of `products_facets` (the pre shape's per index, in the same
    /// order; this and the other per-facet arrays).
    pub facet_dirty_max: [u64; 7],
    /// WAL frame bytes appended per committed write transaction over the measured window
    /// (`Engine::wal_appended_bytes`; Phase 22 exit 5).
    pub wal_bytes_per_commit: f64,
    /// Rows that entered each facet index's dirty set during the measured window
    /// (`Engine::index_dirty_inserts`; Phase 22 exit 6).
    pub facet_dirty_inserts: [u64; 7],
    /// Index memory at the end (`Engine::representation_bytes`).
    pub representation_bytes: String,
    /// Phase 23 item 0: rows the history reads fetched over the measured window, mean and
    /// max per operation.
    pub history_rows_fetched: (f64, u64),
    /// Phase 24 item 0a (exit 4): rows the facet reads fetched, mean and max per operation.
    pub facet_rows_fetched: (f64, u64),
    /// Phase 24 item 2 (exit 1, ADR-0031): mutations each facet index's writer skipped during
    /// the measured window because they kept its value (`Engine::index_unchanged_skips`).
    pub facet_unchanged_skips: [u64; 7],
    /// Phase 24b (review of items 9–10, M2): per position, prune installs over the measured
    /// window (`Engine::index_prunes_by_position`), so the dirty-insert lines can be read
    /// against the prune cadence (a row enters D again only after a prune took it out).
    pub facet_prune_installs: [u64; 7],
    /// Per position, rows the window's prune installs took out of D.
    pub facet_rows_cleaned: [u64; 7],
    /// Phase 24 item 0a ("Measurement"): the commit section's bitmap-index work over the
    /// measured window per committed write transaction: index applies, `PMap` nodes copied
    /// and containers copied (`IndexStats::apply_commits`, `apply_nodes`, `apply_containers`).
    pub index_apply_per_commit: [f64; 3],
    /// Phase 24b item 0 (exit 5): committed price changes (`price_stock` without a restock)
    /// over the measured window, the denominator of the price-band dirty inserts per change.
    pub price_changes: u64,
    /// Phase 24b item 0: committed stock-changing transactions (checkouts and restocks) over
    /// the measured window, the denominator of the stock-band dirty inserts per commit.
    pub stock_commits: u64,
    /// Phase 24b item 0 (exit 5): index roots the facet reads captured over the measured
    /// window (`IndexStats::facet_root_captures`).
    pub facet_root_captures: u64,
    /// Phase 24b item 0: `facet_root_captures` per facet operation, after taking one capture
    /// per `facet_global` operation (which counts one index).
    pub facet_roots_per_op: f64,
    /// Review of item 0: the roots the recorded facet and `facet_global` operations' requests
    /// name (one per named index; `facet_global` names one). Equal to `facet_root_captures`
    /// in `--ops` mode, where the window is the whole run.
    pub facet_roots_expected: u64,
    /// Phase 24b item 0 (exit 5): products in stock (`stock_band = 1`, counted through the
    /// stock-band index) over all products, after the run.
    pub in_stock_fraction: f64,
    /// Phase 25 (item A0): the analytics thread's rate (`None`: unpaced).
    pub analytics_rate: Option<f64>,
    /// Phase 25 (item A0, finding R2-L10): analytics slots skipped in the measured window
    /// because the previous query still ran; a slot counts when its scheduled start lies in
    /// the window (Phase 30a item 23).
    pub analytics_skipped: u64,
    /// Phase 25 (item A0, exit 4): the scan counters of the measured analytics queries, summed
    /// from per-query captures (`rizzdb_txn::capture_scan_stats`), so `check_stock` and other
    /// threads' scans are excluded.
    pub analytics_scan: rizzdb_txn::ScanStats,
    /// Phase 25 (item A0, exit 4): `order_lines`' group-size histogram after the run
    /// (`Engine::lsm_group_histogram`; empty if it is not an LSM table).
    pub lines_histogram: Vec<u64>,
    /// Phase 30b item 10: the run's seed (`EshopOpts::seed`; the three runs of a launch take
    /// 1, 2 and 3).
    pub seed: u64,
    /// Phase 30b item 10: the measuring window's maintenance counts and version counts.
    pub window: WindowCounts,
}

/// Phase 30b items 10 and 13 (spec "Harness and protocol", "Steady state"): what maintenance
/// did in a measuring window, read from the engine's statistics at the window's ends (in
/// `--ops` mode the window is the whole run).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowCounts {
    /// Flushes installed (`LsmStats::flushes`).
    pub flushes: u64,
    /// Compactions installed (`LsmStats::compactions`).
    pub compactions: u64,
    /// Checkpoints run by the checkpoint task or by stalled helpers
    /// (`LsmStats::task_checkpoints + help_checkpoints`; an explicit `Engine::checkpoint` call
    /// is not counted, and the measured run makes none).
    pub checkpoints: u64,
    /// Versions held by the e-shop's tables (`Engine::version_count`) at the window's start
    /// and end.
    pub versions: [u64; 2],
    /// Item 13: GC passes (`RetentionStats::gc_passes`: the GC task's; the run calls no
    /// `gc()`).
    pub gc_passes: u64,
    /// Item 13: WAL bytes retained (`Engine::wal_retained_bytes`) at the window's start and
    /// end.
    pub wal_retained: [u64; 2],
}

impl WindowCounts {
    /// Whether the window counts for a criterion: it holds a checkpoint and a compaction.
    pub fn steady(&self) -> bool {
        self.checkpoints > 0 && self.compactions > 0
    }

    /// `steady`, or `not steady` with what the window lacks.
    pub fn verdict(&self) -> String {
        let missing: Vec<&str> = [
            (self.checkpoints == 0, "no checkpoint"),
            (self.compactions == 0, "no compaction"),
        ]
        .iter()
        .filter_map(|&(lacks, what)| lacks.then_some(what))
        .collect();
        if missing.is_empty() {
            "steady".to_owned()
        } else {
            format!("not steady ({})", missing.join(", "))
        }
    }

    /// The report's line.
    pub fn line(&self) -> String {
        format!(
            "measuring window: {}; flushes {}, compactions {}, checkpoints {}, gc passes {}, versions at start {}, at end {}, wal bytes retained at start {}, at end {}",
            self.verdict(),
            self.flushes,
            self.compactions,
            self.checkpoints,
            self.gc_passes,
            self.versions[0],
            self.versions[1],
            self.wal_retained[0],
            self.wal_retained[1],
        )
    }
}

/// The run's cumulative counters, sampled at the measured window's ends.
#[derive(Clone, Copy, Default)]
struct Counters {
    commits: u64,
    bytes: u64,
    wal: u64,
    dirty_inserts: [u64; 7],
    skips: [u64; 7],
    /// Per position: prune installs, rows cleaned.
    prunes: [[u64; 2]; 7],
    apply: [u64; 3],
    /// Price changes, stock-changing commits.
    changes: [u64; 2],
    captures: u64,
    /// Phase 30b items 10 and 13: flushes, compactions, checkpoints ([`WindowCounts`]),
    /// versions, GC passes, WAL bytes retained.
    maintenance: [u64; 6],
}

/// Phase 30b items 10 and 13: the engine-wide counts behind [`WindowCounts`] and the versions
/// held by the e-shop's tables: `[flushes, compactions, checkpoints, versions, gc passes, wal
/// bytes retained]`.
fn maintenance_counts(engine: &Engine, s: &Eshop) -> [u64; 6] {
    let versions = [s.products, s.customers, s.carts, s.orders, s.lines]
        .iter()
        .map(|t| engine.version_count(*t) as u64)
        .sum();
    let [flushes, compactions, checkpoints] = lsm_maintenance(&engine.lsm_stats());
    [
        flushes,
        compactions,
        checkpoints,
        versions,
        engine.retention().gc_passes,
        engine.wal_retained_bytes(),
    ]
}

/// [`WindowCounts`]' engine-wide counters from the LSM statistics: `[flushes, compactions,
/// checkpoints]`, a checkpoint being the checkpoint task's or a stalled helper's.
fn lsm_maintenance(st: &rizzdb_txn::LsmStats) -> [u64; 3] {
    [
        st.flushes,
        st.compactions,
        st.task_checkpoints + st.help_checkpoints,
    ]
}

fn write_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/io")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("write_bytes: ")?.trim().parse().ok())
        })
        .unwrap_or(0)
}

#[derive(Default)]
struct Samples {
    lat: HashMap<Op, Vec<Duration>>,
    service: HashMap<Op, Vec<Duration>>,
    stats: HashMap<Op, OpStats>,
    /// Rows fetched per operation kind (history, facet): sum, max.
    rows_fetched: HashMap<Op, (u64, u64)>,
    /// Phase 24b item 0: indexes the recorded facet operations' requests name.
    facet_indexes: u64,
    /// Phase 25 (item A0): analytics slots skipped, and the recorded queries' scan counters.
    analytics_skipped: u64,
    analytics_scan: rizzdb_txn::ScanStats,
}

impl Samples {
    fn record(&mut self, op: Op, d: Duration, service: Duration, outcome: &Outcome) {
        self.lat.entry(op).or_default().push(d);
        self.service.entry(op).or_default().push(service);
        let st = self.stats.entry(op).or_default();
        st.count += 1;
        match outcome {
            Outcome::Done => {}
            Outcome::Retried(n) => {
                st.retried += 1;
                st.retries += *n as u64;
            }
            Outcome::Aborted => {
                st.aborted += 1;
                st.retries += RETRIES as u64;
            }
            Outcome::Skipped => st.skipped += 1,
        }
    }

    fn add_fetched(&mut self, op: Op, sum: u64, max: u64) {
        let e = self.rows_fetched.entry(op).or_default();
        e.0 += sum;
        e.1 = e.1.max(max);
    }

    fn merge(&mut self, other: Samples) {
        self.facet_indexes += other.facet_indexes;
        self.analytics_skipped += other.analytics_skipped;
        self.analytics_scan.add(&other.analytics_scan);
        for (op, mut v) in other.lat {
            self.lat.entry(op).or_default().append(&mut v);
        }
        for (op, mut v) in other.service {
            self.service.entry(op).or_default().append(&mut v);
        }
        for (op, (sum, max)) in other.rows_fetched {
            self.add_fetched(op, sum, max);
        }
        for (op, st) in other.stats {
            let mine = self.stats.entry(op).or_default();
            mine.count += st.count;
            mine.retried += st.retried;
            mine.retries += st.retries;
            mine.aborted += st.aborted;
            mine.skipped += st.skipped;
        }
    }
}

fn pick(rng: &mut impl Rng) -> Op {
    let mut x = rng.random_range(0..100);
    for (op, share) in MIX {
        if x < share {
            return op;
        }
        x -= share;
    }
    Op::History
}

/// The paced analytics thread's slot arithmetic (Phase 25 item A0; a pure function since
/// Phase 30a item 23): slot `k` starts at `k × interval` after the first. When the query of
/// `slot` ends `elapsed` after the first slot's start, the next query runs at the first slot
/// that starts after `elapsed` (`due`; skip, not burst) and never before `slot + 1`. Returns
/// that slot and the number of slots skipped on the way. Saturates at slot `u32::MAX`.
fn next_slot(slot: u32, elapsed: Duration, interval: Duration) -> (u32, u32) {
    let due =
        u32::try_from((elapsed.as_nanos() / interval.as_nanos().max(1)) + 1).unwrap_or(u32::MAX);
    let next = due.max(slot.saturating_add(1));
    (next, (next - slot).saturating_sub(1))
}

/// The scheduled start of paced slot `slot` (Phase 25 item A0): `first + slot × interval`. The
/// analytics thread sleeps until it and records a query's latency from it (open loop), not
/// from the query's own start nor from the first slot's.
fn slot_start(first: Instant, interval: Duration, slot: u32) -> Instant {
    first + interval * slot
}

/// How many of `slots` start inside `window` (Phase 30a item 23, batch D review finding 5):
/// slot `k` starts `k × interval` after the first slot (`next_slot`'s arithmetic, an interval
/// of at least 1 ns), and `window` is the measuring window as offsets from the first slot's
/// start, `[t0, end)`. A skipped slot counts in the window its scheduled start lies in, not in
/// the one the query that skipped it ends in.
fn slots_in_window(
    slots: std::ops::Range<u32>,
    interval: Duration,
    window: std::ops::Range<Duration>,
) -> u64 {
    let i = interval.as_nanos().max(1);
    // The first slot starting at or after a bound: k × i ≥ t ⇔ k ≥ ⌈t / i⌉.
    let first_at = |t: Duration| t.as_nanos().div_ceil(i);
    let lo = first_at(window.start).max(u128::from(slots.start));
    let hi = first_at(window.end).min(u128::from(slots.end));
    u64::try_from(hi.saturating_sub(lo)).unwrap_or(u64::MAX)
}

/// Runs the mix (Phase 18 spec, "Driver").
///
/// # Panics
///
/// On engine errors other than conflicts.
#[allow(clippy::too_many_lines)]
pub fn run(engine: &Engine, s: &Eshop, opts: &EshopOpts) -> EshopReport {
    let measuring = AtomicBool::new(false);
    // The measuring window's start and end, set as `measuring` goes true and false: the paced
    // analytics thread counts a skipped slot by its scheduled start (Phase 30a item 23).
    let window_at = [std::sync::OnceLock::new(), std::sync::OnceLock::new()];
    let stop = AtomicBool::new(false);
    let commits = AtomicU64::new(0);
    let start = Instant::now();
    let now_ms = |start: Instant| {
        #[allow(clippy::cast_possible_truncation)]
        let elapsed = start.elapsed().as_millis() as i64;
        BASE_MS + elapsed
    };
    let interval = opts
        .rate
        .map(|r| Duration::from_secs_f64(opts.clients as f64 / r));
    let mut all = Samples::default();
    let mut window = Duration::ZERO;
    let mut dirty = [0_u64; 7];
    // Phase 24b item 10: per position of the one facet index.
    let by_position = |v: Option<Vec<u64>>| -> [u64; 7] {
        let v = v.unwrap_or_default();
        std::array::from_fn(|k| v.get(k).copied().unwrap_or(0))
    };
    let facet_inserts = || by_position(engine.index_dirty_inserts_by_position(s.facet));
    let facet_skips = || by_position(engine.index_unchanged_skips_by_position(s.facet));
    let facet_prunes = || -> [[u64; 2]; 7] {
        let v = engine.index_prunes_by_position(s.facet).unwrap_or_default();
        std::array::from_fn(|k| v.get(k).copied().unwrap_or_default())
    };
    // Phase 24b item 0: price changes and stock-changing commits, and the facet reads' root
    // captures, sampled at the window's ends as `commits`.
    let price_changes = AtomicU64::new(0);
    let stock_commits = AtomicU64::new(0);
    let roots = || {
        engine
            .index_stats()
            .facet_root_captures
            .load(Ordering::Relaxed) as u64
    };
    let apply_work = || {
        let st = engine.index_stats();
        [&st.apply_commits, &st.apply_nodes, &st.apply_containers]
            .map(|c| c.load(Ordering::Relaxed) as u64)
    };
    let snap = || Counters {
        commits: commits.load(Ordering::Relaxed),
        bytes: write_bytes(),
        wal: engine.wal_appended_bytes(),
        dirty_inserts: facet_inserts(),
        skips: facet_skips(),
        prunes: facet_prunes(),
        apply: apply_work(),
        changes: [&price_changes, &stock_commits].map(|c| c.load(Ordering::Relaxed)),
        captures: roots(),
        maintenance: maintenance_counts(engine, s),
    };
    // The counters at the window's ends. Phase 24b review of item 0: in `--ops` mode the
    // window is the whole run, from before the clients start to after they are joined.
    let mut ends = [Counters::default(); 2];
    let start_mark = Instant::now();
    if opts.ops.is_some() {
        ends[0] = snap();
    }
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for c in 0..opts.clients {
            let (measuring, stop, commits) = (&measuring, &stop, &commits);
            let (price_changes, stock_commits) = (&price_changes, &stock_commits);
            handles.push(scope.spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(opts.seed ^ (0x5eed + c as u64));
                let mut in_stock =
                    ChaCha8Rng::seed_from_u64((opts.seed ^ IN_STOCK_SALT).wrapping_add(c as u64));
                let mut samples = Samples::default();
                let mut next =
                    interval.map(|i| Instant::now() + i.mul_f64(c as f64 / opts.clients as f64));
                let mut done = 0;
                while !stop.load(Ordering::Relaxed) && opts.ops.is_none_or(|n| done < n) {
                    // Open loop: the operation's latency counts from its scheduled start.
                    let t0 = match (next, interval) {
                        (Some(at), Some(i)) => {
                            let now = Instant::now();
                            if at > now {
                                std::thread::sleep(at - now);
                            }
                            next = Some(at + i);
                            at
                        }
                        _ => Instant::now(),
                    };
                    let op = if opts.ops.is_some() {
                        MIX[done % MIX.len()].0
                    } else {
                        pick(&mut rng)
                    };
                    done += 1;
                    let started = Instant::now();
                    let mut fetched = None;
                    let mut involved = 0;
                    let now = now_ms(start);
                    let outcome = match op {
                        Op::Checkout => {
                            let o = checkout(engine, s, rng.random_range(0..s.n_carts), now);
                            if matches!(o, Outcome::Done | Outcome::Retried(_)) {
                                commits.fetch_add(1, Ordering::Relaxed);
                                // A committed checkout sold at least one line.
                                stock_commits.fetch_add(1, Ordering::Relaxed);
                            }
                            o
                        }
                        Op::Cart => {
                            let o = update_cart(
                                engine,
                                s,
                                rng.random_range(0..s.n_carts),
                                now,
                                &mut rng,
                            );
                            if matches!(o, Outcome::Done | Outcome::Retried(_)) {
                                commits.fetch_add(1, Ordering::Relaxed);
                            }
                            o
                        }
                        Op::PriceStock => {
                            let (o, restock) = price_stock(engine, s, &mut rng);
                            if matches!(o, Outcome::Done | Outcome::Retried(_)) {
                                commits.fetch_add(1, Ordering::Relaxed);
                                if restock {
                                    stock_commits
                                } else {
                                    price_changes
                                }
                                .fetch_add(1, Ordering::Relaxed);
                            }
                            o
                        }
                        Op::Facet => {
                            let (rows, indexes) = facet(engine, s, &mut rng, &mut in_stock);
                            fetched = Some(rows as u64);
                            involved = indexes;
                            Outcome::Done
                        }
                        Op::FacetGlobal => {
                            facet_global(engine, s);
                            Outcome::Done
                        }
                        Op::History => {
                            fetched = Some(history(engine, s, &mut rng) as u64);
                            Outcome::Done
                        }
                        Op::Analytics => unreachable!("analytics runs on its own thread"),
                    };
                    if measuring.load(Ordering::Relaxed) || opts.ops.is_some() {
                        samples.record(op, t0.elapsed(), started.elapsed(), &outcome);
                        if let Some(n) = fetched {
                            samples.add_fetched(op, n, n);
                        }
                        samples.facet_indexes += involved;
                    }
                }
                samples
            }));
        }
        if opts.analytics {
            let (measuring, stop, window_at) = (&measuring, &stop, &window_at);
            handles.push(scope.spawn(move || {
                let mut samples = Samples::default();
                // Phase 25 (item A0): slot k starts at `first + k × interval`.
                let paced = opts
                    .analytics_rate
                    .filter(|r| *r > 0.0 && opts.ops.is_none())
                    .map(|r| (Instant::now(), Duration::from_secs_f64(1.0 / r)));
                let mut slot: u32 = 0;
                loop {
                    let scheduled = match paced {
                        Some((first, interval)) => {
                            let at = slot_start(first, interval, slot);
                            let now = Instant::now();
                            if at > now {
                                std::thread::sleep(at - now);
                            }
                            at
                        }
                        None => Instant::now(),
                    };
                    let started = Instant::now();
                    let today = now_ms(start) / DAY_MS;
                    let ((), scan) = rizzdb_txn::capture_scan_stats(|| {
                        std::hint::black_box(revenue_since(engine, today - 6));
                    });
                    let recorded = measuring.load(Ordering::Relaxed) || opts.ops.is_some();
                    if recorded {
                        samples.record(
                            Op::Analytics,
                            scheduled.elapsed(),
                            started.elapsed(),
                            &Outcome::Done,
                        );
                        samples.analytics_scan.add(&scan);
                    }
                    if let Some((first, interval)) = paced {
                        let (next, _) = next_slot(slot, first.elapsed(), interval);
                        // The skipped slots that start in the window, also when this query
                        // began before it or ended after it (batch D review, finding 5).
                        let at = |t: Option<&Instant>| {
                            t.map_or(Duration::MAX, |t| t.saturating_duration_since(first))
                        };
                        let window = at(window_at[0].get())..at(window_at[1].get());
                        samples.analytics_skipped +=
                            slots_in_window(slot.saturating_add(1)..next, interval, window);
                        slot = next;
                    }
                    if opts.ops.is_some() || stop.load(Ordering::Relaxed) {
                        break;
                    }
                }
                samples
            }));
        }
        if opts.ops.is_none() {
            std::thread::sleep(Duration::from_secs_f64(opts.warmup));
        }
        if opts.ops.is_none() {
            ends[0] = snap();
        }
        let t0 = Instant::now();
        let _ = window_at[0].set(t0);
        measuring.store(true, Ordering::Relaxed);
        if opts.ops.is_none() {
            let end = t0 + Duration::from_secs_f64(opts.seconds);
            while Instant::now() < end {
                let lens = by_position(engine.index_dirty_lens_by_position(s.facet));
                for (k, n) in lens.iter().enumerate() {
                    dirty[k] = dirty[k].max(*n);
                }
                std::thread::sleep(
                    Duration::from_secs(1).min(end.saturating_duration_since(Instant::now())),
                );
            }
        }
        let end = Instant::now();
        let _ = window_at[1].set(end);
        measuring.store(false, Ordering::Relaxed);
        window = end - t0;
        if opts.ops.is_none() {
            ends[1] = snap();
            stop.store(true, Ordering::Relaxed);
        }
        for h in handles {
            all.merge(h.join().expect("client"));
        }
    });
    if opts.ops.is_some() {
        ends[1] = snap();
        window = start_mark.elapsed();
    }
    let [e0, e1] = ends;
    let commits_measured = e1.commits - e0.commits;
    let secs = window.as_secs_f64();
    let mut report = EshopReport {
        seconds: secs,
        facet_dirty_max: dirty,
        facet_dirty_inserts: std::array::from_fn(|k| {
            e1.dirty_inserts[k].saturating_sub(e0.dirty_inserts[k])
        }),
        facet_unchanged_skips: std::array::from_fn(|k| e1.skips[k].saturating_sub(e0.skips[k])),
        facet_prune_installs: std::array::from_fn(|k| {
            e1.prunes[k][0].saturating_sub(e0.prunes[k][0])
        }),
        facet_rows_cleaned: std::array::from_fn(|k| {
            e1.prunes[k][1].saturating_sub(e0.prunes[k][1])
        }),
        representation_bytes: format!("{:?}", engine.representation_bytes()),
        price_changes: e1.changes[0] - e0.changes[0],
        stock_commits: e1.changes[1] - e0.changes[1],
        facet_root_captures: e1.captures - e0.captures,
        in_stock_fraction: in_stock_fraction(engine, s),
        analytics_rate: opts.analytics_rate,
        analytics_skipped: all.analytics_skipped,
        analytics_scan: all.analytics_scan,
        lines_histogram: engine.lsm_group_histogram(s.lines).unwrap_or_default(),
        seed: opts.seed,
        window: WindowCounts {
            flushes: e1.maintenance[0].saturating_sub(e0.maintenance[0]),
            compactions: e1.maintenance[1].saturating_sub(e0.maintenance[1]),
            checkpoints: e1.maintenance[2].saturating_sub(e0.maintenance[2]),
            versions: [e0.maintenance[3], e1.maintenance[3]],
            gc_passes: e1.maintenance[4].saturating_sub(e0.maintenance[4]),
            wal_retained: [e0.maintenance[5], e1.maintenance[5]],
        },
        ..EshopReport::default()
    };
    let mut total = 0;
    for op in Op::ALL {
        let Some(mut st) = all.stats.remove(&op) else {
            continue;
        };
        let quantiles = |lat: &[Duration]| {
            [
                percentile(lat, 50.0),
                percentile(lat, 99.0),
                percentile(lat, 99.9),
                lat.iter().max().copied().unwrap_or_default(),
            ]
        };
        st.latency = quantiles(&all.lat.remove(&op).unwrap_or_default());
        st.service = quantiles(&all.service.remove(&op).unwrap_or_default());
        if let Some(&(sum, max)) = all.rows_fetched.get(&op).filter(|_| st.count > 0) {
            #[allow(clippy::cast_precision_loss)]
            let line = (sum as f64 / st.count as f64, max);
            match op {
                Op::History => report.history_rows_fetched = line,
                Op::Facet => report.facet_rows_fetched = line,
                _ => {}
            }
        }
        total += st.count;
        report.ops.push((op, st));
    }
    #[allow(clippy::cast_precision_loss)]
    {
        report.ops_per_s = total as f64 / secs;
        report.commits_per_s = commits_measured as f64 / secs;
        report.bytes_written_per_commit = if commits_measured == 0 {
            0.0
        } else {
            e1.bytes.saturating_sub(e0.bytes) as f64 / commits_measured as f64
        };
        report.wal_bytes_per_commit = if commits_measured == 0 {
            0.0
        } else {
            e1.wal.saturating_sub(e0.wal) as f64 / commits_measured as f64
        };
        report.index_apply_per_commit = std::array::from_fn(|k| {
            e1.apply[k].saturating_sub(e0.apply[k]) as f64 / commits_measured.max(1) as f64
        });
        let count = |op: Op| {
            report
                .ops
                .iter()
                .find(|(o, _)| *o == op)
                .map_or(0, |(_, st)| st.count)
        };
        report.facet_roots_expected = all.facet_indexes + count(Op::FacetGlobal);
        // `facet_global` counts one index: its capture is taken off before dividing.
        report.facet_roots_per_op = report
            .facet_root_captures
            .saturating_sub(count(Op::FacetGlobal)) as f64
            / count(Op::Facet).max(1) as f64;
    }
    report
}

/// What [`facet_plan_measure`] measured (Phase 25a item A2; spec exit 6, decision log row
/// 27(a)): per operation, medians over the rounds, ns.
#[derive(Clone, Debug, Default)]
pub struct FacetPlanReport {
    /// Operations per round and rounds.
    pub ops: usize,
    /// Rounds (each times every case once, interleaved).
    pub rounds: usize,
    /// `facet_counts_filtered` in `facet_global`'s shape: over the seven-position index, over
    /// a one-position index of the same column.
    pub whole: [f64; 2],
    /// `facet_plan` alone (`Txn::facet_plan_only`), the same two requests.
    pub plan: [f64; 2],
    /// `D`: whole, seven minus one.
    pub d: f64,
    /// `P`: `facet_plan`, seven minus one.
    pub p: f64,
    /// The rule (fixed in the spec): `D > 0`, `P ≥ 1 µs` and `P ≥ D / 2`.
    pub fires: bool,
}

/// Phase 25a item A2 (local only; `rizzdb-experiment facet-plan --ops N`): times
/// `facet_counts_filtered` in `facet_global`'s shape (one counted position, no filter) over
/// the seven-position `products_facets` index and over a one-position index of the same
/// column (`products_color`, created here), and `facet_plan` alone for both, `ops` operations
/// per case and round, `rounds` rounds interleaved; applies the spec's rule.
///
/// # Panics
///
/// On engine errors.
pub fn facet_plan_measure(
    engine: &Engine,
    s: &Eshop,
    ops: usize,
    rounds: usize,
) -> FacetPlanReport {
    let (one, _) = engine
        .create_index("products_color", s.products, ColumnId::new(p::COLOR as u16))
        .expect("one-position index");
    assert!(
        engine.wait_for_index(one, engine.visible_ts(), Duration::from_secs(600)),
        "index attached"
    );
    let request = |at: rizzdb_txn::IndexColumn| rizzdb_txn::FacetRequest {
        rows: None,
        rows_not: None,
        table: s.products,
        filters: Vec::new(),
        selections: Vec::new(),
        counts: vec![at],
    };
    let requests = [
        request(rizzdb_txn::IndexColumn::new(s.facet, position::COLOR)),
        request(rizzdb_txn::IndexColumn::new(one, 0)),
    ];
    let tx = engine.begin_read_only();
    // Both answer the same counts.
    let a = tx.facet_counts_filtered(&requests[0]).expect("seven");
    let b = tx.facet_counts_filtered(&requests[1]).expect("one");
    assert_eq!(a.columns, b.columns, "the same counts from both indexes");
    let time = |f: &dyn Fn()| {
        let t0 = Instant::now();
        for _ in 0..ops {
            f();
        }
        #[allow(clippy::cast_precision_loss)]
        let per = t0.elapsed().as_nanos() as f64 / ops as f64;
        per
    };
    let mut samples = [[Vec::new(), Vec::new()], [Vec::new(), Vec::new()]];
    for _ in 0..rounds {
        for (k, r) in requests.iter().enumerate() {
            samples[0][k].push(time(&|| {
                std::hint::black_box(tx.facet_counts_filtered(r).expect("counts"));
            }));
            samples[1][k].push(time(&|| {
                tx.facet_plan_only(r).expect("plan");
            }));
        }
    }
    let median = |mut v: Vec<f64>| {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    };
    let [[w7, w1], [p7, p1]] = samples.map(|kind| kind.map(median));
    let (d, pd) = (w7 - w1, p7 - p1);
    FacetPlanReport {
        ops,
        rounds,
        whole: [w7, w1],
        plan: [p7, p1],
        d,
        p: pd,
        fires: d > 0.0 && pd >= 1_000.0 && pd >= d / 2.0,
    }
}

/// Phase 24b item 0: the share of products in stock, through the stock position's band
/// counts (item 10).
fn in_stock_fraction(engine: &Engine, s: &Eshop) -> f64 {
    let tx = engine.begin_read_only();
    let counts = tx
        .facet_counts_filtered(&rizzdb_txn::FacetRequest {
            rows: None,
            rows_not: None,
            table: s.products,
            filters: Vec::new(),
            selections: Vec::new(),
            counts: vec![rizzdb_txn::IndexColumn::new(s.facet, position::STOCK)],
        })
        .expect("stock-band counts")
        .columns
        .remove(0);
    let of = |band: i64| {
        counts
            .iter()
            .find(|(v, _)| *v == Value::Int64(band))
            .map_or(0, |(_, n)| *n)
    };
    #[allow(clippy::cast_precision_loss)]
    let fraction = of(1) as f64 / (of(0) + of(1)).max(1) as f64;
    fraction
}

/// Checks that no stock update was lost: for every product, the initial stock plus committed
/// restocks minus the quantities in order lines written by the workload equals its stock now,
/// and no stock is negative (Phase 24b item 10: no derived `stock_band` to check; the stock
/// position bands `stock` itself). Returns the number of products checked.
///
/// # Panics
///
/// On a mismatch or engine errors.
pub fn check_stock(engine: &Engine, s: &Eshop, first_workload_order: i64) -> usize {
    let tx = engine.begin_read_only();
    let mut sold = vec![0_i64; s.initial_stock.len()];
    for (_, line) in tx.scan(s.lines).expect("lines") {
        if int(&line, 0) >= first_workload_order {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                sold[int(&line, 2) as usize] += int(&line, 4);
            }
        }
    }
    let mut checked = 0;
    for (_, row) in tx.scan(s.products).expect("products") {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let id = int(&row, p::ID) as usize;
        let expected = s.initial_stock[id] + s.restocked[id].load(Ordering::Relaxed) - sold[id];
        let stock = int(&row, p::STOCK);
        assert_eq!(stock, expected, "product {id}: lost stock update");
        assert!(stock >= 0, "product {id}: stock {stock}");
        checked += 1;
    }
    checked
}

/// Formats a report for the run log.
pub fn render(report: &EshopReport, load: Duration) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "eshop: load {:.1} s, {:.1} s measured, {:.0} ops/s, {:.0} commits/s, {:.0} bytes written/commit",
        load.as_secs_f64(),
        report.seconds,
        report.ops_per_s,
        report.commits_per_s,
        report.bytes_written_per_commit
    );
    // Phase 30b item 10: the seed and the window's maintenance, after the headline.
    let _ = writeln!(out, "seed: {}", report.seed);
    let _ = writeln!(out, "{}", report.window.line());
    let _ = writeln!(
        out,
        "facet dirty max (brand, category, color, size, material, price_band, stock_band): {:?}",
        report.facet_dirty_max
    );
    let _ = writeln!(out, "wal bytes/commit: {:.0}", report.wal_bytes_per_commit);
    let _ = writeln!(
        out,
        "facet dirty inserts (brand, category, color, size, material, price_band, stock_band): {:?}",
        report.facet_dirty_inserts
    );
    let _ = writeln!(
        out,
        "facet unchanged skips (brand, category, color, size, material, price_band, stock_band): {:?}",
        report.facet_unchanged_skips
    );
    // Phase 24b item 0 (exit 5): the derived columns' dirty inserts per change of their
    // source (post: the banded positions'), with the absolute counts.
    #[allow(clippy::cast_precision_loss)]
    let per = |n: u64, d: u64| n as f64 / d.max(1) as f64;
    // Phase 24b (review of items 9–10, M2): per position, the share of the writer's
    // comparisons that changed the code (dirty inserts over inserts plus unchanged skips),
    // and the prune installs and rows they cleaned, for reading the dirty inserts against
    // the prune cadence. Reported, not gated.
    let ratio: [f64; 7] = std::array::from_fn(|k| {
        per(
            report.facet_dirty_inserts[k],
            report.facet_dirty_inserts[k] + report.facet_unchanged_skips[k],
        )
    });
    let _ = writeln!(
        out,
        "facet change ratio per position (dirty inserts / (dirty inserts + unchanged skips); brand, category, color, size, material, price_band, stock_band): [{}]",
        ratio
            .iter()
            .map(|r| format!("{r:.4}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let _ = writeln!(
        out,
        "facet prune installs per position (brand, category, color, size, material, price_band, stock_band): {:?}, rows cleaned: {:?}",
        report.facet_prune_installs, report.facet_rows_cleaned
    );
    let _ = writeln!(
        out,
        "facet positions json: {}",
        serde_json::json!({
            "positions": ["brand", "category", "color", "size", "material", "price", "stock"],
            "dirty_inserts": report.facet_dirty_inserts,
            "unchanged_skips": report.facet_unchanged_skips,
            "change_ratio": ratio,
            "prune_installs": report.facet_prune_installs,
            "rows_cleaned": report.facet_rows_cleaned,
            "price_changes": report.price_changes,
            "stock_commits": report.stock_commits,
        })
    );
    let _ = writeln!(
        out,
        "facet dirty inserts per op: price_band {:.4} per price change ({} of {}), stock_band {:.4} per stock-changing commit ({} of {})",
        per(report.facet_dirty_inserts[5], report.price_changes),
        report.facet_dirty_inserts[5],
        report.price_changes,
        per(report.facet_dirty_inserts[6], report.stock_commits),
        report.facet_dirty_inserts[6],
        report.stock_commits
    );
    let facet_ops = report
        .ops
        .iter()
        .find(|(o, _)| *o == Op::Facet)
        .map_or(0, |(_, st)| st.count);
    let _ = writeln!(
        out,
        "facet roots captured/op: {:.3} ({} captures in the window, one per facet_global op taken off, over {facet_ops} facet ops)",
        report.facet_roots_per_op, report.facet_root_captures
    );
    let _ = writeln!(
        out,
        "facet NotCovered fallbacks: 0 of {facet_ops} (the facet asserts FacetPath::Bitmap; a fallback aborts the run)"
    );
    let _ = writeln!(
        out,
        "in-stock fraction (stock_band = 1 over products, after the run): {:.4}",
        report.in_stock_fraction
    );
    let _ = writeln!(
        out,
        "index apply/commit (applies, nodes, containers): {:.2}, {:.2}, {:.2}",
        report.index_apply_per_commit[0],
        report.index_apply_per_commit[1],
        report.index_apply_per_commit[2]
    );
    let _ = writeln!(out, "representations: {}", report.representation_bytes);
    // Phase 25 (item A0, exit 4): the analytics thread's pacing and its queries' scan counters
    // (per-query captures), per query next to the absolute counts; `order_lines`' groups.
    let analytics = report
        .ops
        .iter()
        .find(|(o, _)| *o == Op::Analytics)
        .map_or(0, |(_, st)| st.count);
    let _ = writeln!(
        out,
        "analytics: {}, {analytics} queries measured, analytics skipped {}",
        report
            .analytics_rate
            .map_or("unpaced".to_owned(), |r| format!("paced at {r}/s")),
        report.analytics_skipped
    );
    out.push_str(&analytics_scan_lines(
        "analytics",
        &report.analytics_scan,
        analytics,
    ));
    let _ = writeln!(
        out,
        "order_lines group-size histogram (entries 2^k..2^(k+1), k = 0..): {:?}",
        report.lines_histogram
    );
    let _ = writeln!(
        out,
        "{:<13} {:>9} {:>10} {:>10} {:>10} {:>10} {:>8} {:>8} {:>8} {:>8}",
        "op", "count", "p50", "p99", "p99.9", "max", "retried", "retries", "aborted", "skipped"
    );
    for (op, st) in &report.ops {
        let _ = writeln!(
            out,
            "{:<13} {:>9} {:>10.3?} {:>10.3?} {:>10.3?} {:>10.3?} {:>8} {:>8} {:>8} {:>8}",
            op.name(),
            st.count,
            st.latency[0],
            st.latency[1],
            st.latency[2],
            st.latency[3],
            st.retried,
            st.retries,
            st.aborted,
            st.skipped
        );
    }
    let _ = writeln!(
        out,
        "history rows fetched/op: mean {:.1}, max {}",
        report.history_rows_fetched.0, report.history_rows_fetched.1
    );
    let _ = writeln!(
        out,
        "facet rows fetched/op: mean {:.1}, max {}",
        report.facet_rows_fetched.0, report.facet_rows_fetched.1
    );
    let _ = writeln!(
        out,
        "service time (from execution start; paced latency above counts from the scheduled start):"
    );
    let _ = writeln!(
        out,
        "{:<13} {:>9} {:>10} {:>10} {:>10} {:>10}",
        "op", "count", "p50", "p99", "p99.9", "max"
    );
    for (op, st) in &report.ops {
        let _ = writeln!(
            out,
            "{:<13} {:>9} {:>10.3?} {:>10.3?} {:>10.3?} {:>10.3?}",
            op.name(),
            st.count,
            st.service[0],
            st.service[1],
            st.service[2],
            st.service[3]
        );
    }
    let _ = writeln!(out, "emulations:");
    for (op, how) in EMULATIONS {
        let _ = writeln!(out, "  {op}: {how}");
    }
    out
}

/// Phase 25 (item A0; exits 3 and 4): the scan counters of `queries` queries of one kind, in
/// all and per query, then the ratios the gates read: `(rows_bulk + rows_skipped) /
/// rows_examined` and values decoded per row examined.
pub fn analytics_scan_lines(name: &str, s: &rizzdb_txn::ScanStats, queries: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let per = |v: u64, d: u64| v as f64 / d.max(1) as f64;
    let per_query = rizzdb_txn::ScanStats::NAMES
        .iter()
        .zip(s.values())
        .map(|(n, v)| format!("{n} {:.1}", per(v, queries)))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{name} scan counters (sum over {queries}): {}
{name} scan counters per query: {per_query}
{name} (rows_bulk + rows_skipped) / rows_examined: {:.4}, values decoded per row examined: {:.4}, rows emitted per row examined: {:.4}
",
        s.line(),
        per(s.rows_bulk + s.rows_skipped, s.rows_examined),
        per(s.values_decoded, s.rows_examined),
        per(s.rows_emitted, s.rows_examined),
    )
}

/// Builds an engine configuration for the e-shop (`order_lines` column-primary).
pub fn config(base: rizzdb_txn::EngineConfig) -> rizzdb_txn::EngineConfig {
    rizzdb_txn::EngineConfig {
        column_primary_tables: COLUMN_TABLES.iter().map(|s| (*s).to_owned()).collect(),
        lsm: crate::workload::bench_lsm(),
        ..base
    }
}

/// The analytics comparison's queries (Phase 18 spec, "Analytics comparison"): Q1 total, Q2 per
/// category, Q3 per category from day `from_day`. Results as `(category or -1, sum)` sorted.
///
/// # Panics
///
/// On engine errors.
pub fn analytics_queries(engine: &Engine, from_day: i64) -> [Vec<(i64, i64)>; 3] {
    let tx = engine.begin_read_only();
    analytics_query_defs(from_day)
        .map(|q| unit_rows(&rizzdb_query::execute(&tx, &q).expect("analytics")))
}

/// The analytics comparison's queries Q1–Q3 (Phase 24 exit 7: their `explain` is a golden).
pub fn analytics_query_defs(from_day: i64) -> [Query; 3] {
    [
        Query::table("order_lines").agg(sum("amount")),
        Query::table("order_lines")
            .group_by(["category"])
            .agg(sum("amount")),
        Query::table("order_lines")
            .filter(col("day").ge(lit(date(from_day))))
            .group_by(["category"])
            .agg(sum("amount")),
    ]
}

/// One generated analytics line: `(id, order, product, category, qty, price, amount, day)`.
pub(crate) fn analytics_line(i: i64, rng: &mut impl Rng, category: &Zipf) -> [i64; 8] {
    let qty = rng.random_range(1..=3);
    let price = rng.random_range(300..80_000);
    #[allow(clippy::cast_possible_wrap)]
    let cat = category.sample(rng) as i64;
    [
        i,
        i / 3,
        rng.random_range(0..200_000),
        cat,
        qty,
        price,
        qty * price,
        BASE_MS / DAY_MS - rng.random_range(0..365),
    ]
}

/// Converts a generated analytics line into a `order_lines` [`Row`].
pub(crate) fn analytics_row(l: [i64; 8]) -> Row {
    Row::new(vec![
        Value::Int64(l[1]),
        Value::Int64(l[0] - 3 * l[1]),
        Value::Int64(l[2]),
        Value::Int64(l[3]),
        Value::Int64(l[4]),
        money(l[5]),
        money(l[6]),
        date(l[7]),
    ])
}

/// Q3's day literal in `eshop-analytics` (the last seven days of the data).
pub fn analytics_from_day() -> i64 {
    BASE_MS / DAY_MS - 6
}

/// The analytics comparison's report.
#[derive(Debug, Default)]
pub struct AnalyticsReport {
    /// Lines loaded.
    pub lines: i64,
    /// Load (inserts and commits) and compaction time.
    pub load: Duration,
    /// Flush and full compaction.
    pub compact: Duration,
    /// Q1–Q3 cold (first run after a reopen, page cache dropped if allowed).
    pub cold: [Duration; 3],
    /// Q1–Q3 warm (best of the first 3 warm runs, as before Phase 25a).
    pub warm: [Duration; 3],
    /// Phase 25a item A10 (A10's protocol, R4-L8): Q1–Q3's median of [`WARM_RUNS`] warm runs.
    pub warm_median: [Duration; 3],
    /// Whether the page cache was dropped before each cold run (Phase 30b item 9: before
    /// each; before, once before Q1's).
    pub caches_dropped: bool,
    /// Q3's day literal (also passed to DuckDB).
    pub from_day: i64,
    /// Q1's total and a checksum of Q2 and Q3 (sum of category * sum), for the DuckDB
    /// cross-check.
    pub checks: [i128; 3],
    /// Phase 25 (item A0, exit 3): Q1–Q3's scan counters, captured per query
    /// (`rizzdb_txn::capture_scan_stats`) on the last warm run.
    pub scan: [rizzdb_txn::ScanStats; 3],
    /// Phase 25 (item A0): the group-size histogram of `order_lines` after the compaction.
    pub histogram: Vec<u64>,
    /// Peak resident set of the process at the end, KiB (Linux `VmHWM`; 0 elsewhere).
    pub peak_rss_kib: u64,
    /// Phase 25 (item A0, exit 3; review M1): bytes of `order_lines`' row-tree run files after
    /// the compaction (`LsmStatus::row_run_bytes`), and every tree's (`run_bytes`).
    pub run_bytes: [u64; 2],
    /// Phase 30b item 9: the block reads the engine had served when each cold query started
    /// (`prior_reads`); 0 when the engine was opened for that query.
    pub cold_prior_reads: [u64; 3],
    /// Phase 30b item 9: Q1–Q3's full results (of the cold passes; with `--only-query`, of
    /// the selected query's first pass), written as CSV by [`write_results`].
    pub results: QueryResults,
}

/// Q1–Q3's full results as `(category or -1, sum in cents)`, sorted (`unit_rows`). Its
/// `Debug` prints the row counts only (the report is printed with `{:#?}`).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct QueryResults(pub [Vec<(i64, i64)>; 3]);

impl std::fmt::Debug for QueryResults {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "rows {:?}", self.0.each_ref().map(Vec::len))
    }
}

impl AnalyticsReport {
    /// Phase 25 (item A0, exit 3): run-file bytes per line, the row tree's and every tree's.
    #[allow(clippy::cast_precision_loss)]
    pub fn bytes_per_row(&self) -> [f64; 2] {
        self.run_bytes
            .map(|b| b as f64 / u64::try_from(self.lines).unwrap_or(0).max(1) as f64)
    }

    /// Phase 25 (item A0, exit 3): the report's counter lines, per query: the capture, values
    /// decoded per row, and Q3's selected fraction (rows emitted over rows examined).
    pub fn counter_lines(&self) -> String {
        let mut out = String::new();
        for (q, s) in self.scan.iter().enumerate() {
            out.push_str(&analytics_scan_lines(&format!("Q{}", q + 1), s, 1));
        }
        #[allow(clippy::cast_precision_loss)]
        let f = self.scan[2].rows_emitted as f64 / self.scan[2].rows_examined.max(1) as f64;
        let ms = |d: &[Duration; 3]| {
            d.map(|x| format!("{:.3}", x.as_secs_f64() * 1e3))
                .join(", ")
        };
        out.push_str(&format!(
            "Q1-Q3 warm median of {WARM_RUNS} (ms): {}\nQ1-Q3 warm best of 3 (ms): {}\nQ1-Q3 cold (ms): {}\n",
            ms(&self.warm_median),
            ms(&self.warm),
            ms(&self.cold)
        ));
        out.push_str(&format!(
            "Q3 selected fraction: {f:.4}\norder_lines group-size histogram (entries 2^k..2^(k+1), k = 0..): {:?}\npeak rss: {} MiB\nbytes per row on disk: {:.2} (row tree, {} bytes), {:.2} (every tree, {} bytes)\n",
            self.histogram,
            self.peak_rss_kib >> 10,
            self.bytes_per_row()[0],
            self.run_bytes[0],
            self.bytes_per_row()[1],
            self.run_bytes[1]
        ));
        out
    }
}

/// The process's peak resident set in KiB (`VmHWM` of `/proc/self/status`; 0 elsewhere).
pub fn peak_rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| {
                l.strip_prefix("VmHWM:")?
                    .trim()
                    .trim_end_matches("kB")
                    .trim()
                    .parse()
                    .ok()
            })
        })
        .unwrap_or(0)
}

fn checksum(rows: &[(i64, i64)]) -> i128 {
    rows.iter()
        .map(|&(c, s)| i128::from(c + 2) * i128::from(s))
        .sum()
}

fn drop_caches() -> bool {
    // Best effort (root only); the runner runs as root on the measurement VM.
    std::process::Command::new("sync").status().is_ok()
        && std::fs::write("/proc/sys/vm/drop_caches", "3").is_ok()
}

/// Warm runs per query of [`analytics`] (A10's protocol: the median of 5).
pub const WARM_RUNS: usize = 5;

/// `eshop-analytics` (Phase 18 spec): loads `lines` order lines into a column-primary table in
/// `dir` (a real directory), writes them to `csv` if given, compacts, reopens and times Q1–Q3
/// cold and warm.
///
/// # Panics
///
/// On engine or file errors.
pub fn analytics(
    dir: &std::path::Path,
    lines: i64,
    csv: Option<&std::path::Path>,
    seed: u64,
) -> AnalyticsReport {
    use std::io::Write as _;
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let category = Zipf::new(500, 1.1);
    let mut report = AnalyticsReport {
        lines,
        from_day: analytics_from_day(),
        ..AnalyticsReport::default()
    };
    // Phase 25a item 11 (p25-analytics-50m-1): the load runs with background maintenance (the
    // storage and checkpoint tasks flush, compact and checkpoint, so the WAL is truncated, as
    // a server would) and GC (it publishes the conflict horizon, so commits prune the
    // recent-change table; without it the 50 M line load grew ~175 B of RSS per line). Phase
    // 30b item 13: the default configuration's GC task runs the passes. The query phase
    // reopens without an executor and runs no GC.
    {
        let vfs = std::sync::Arc::new(rizzdb_log::StdVfs::new(dir).expect("directory"));
        let cfg = config(rizzdb_txn::EngineConfig::default());
        let engine = Engine::create(vfs, cfg).expect("create (empty directory)");
        let (t, _) = engine.create_table(lines_def()).expect("order_lines");
        let mut out = csv.map(|p| {
            let mut w = std::io::BufWriter::new(std::fs::File::create(p).expect("csv"));
            writeln!(w, "id,order_id,product,category,qty,price_cents,amount,day").expect("csv");
            w
        });
        let t0 = Instant::now();
        let mut tx = engine.begin();
        for i in 0..lines {
            let l = analytics_line(i, &mut rng, &category);
            if let Some(w) = out.as_mut() {
                writeln!(
                    w,
                    "{},{},{},{},{},{},{},{}",
                    l[0], l[1], l[2], l[3], l[4], l[5], l[6], l[7]
                )
                .expect("csv");
            }
            // Phase 22: keyed `(order_id, line)` (three lines per order), the CSV's `id`
            // dropped, money as decimals of the CSV's cents, the day as a `Date`.
            let row = Row::new(vec![
                Value::Int64(l[1]),
                Value::Int64(l[0] - 3 * l[1]),
                Value::Int64(l[2]),
                Value::Int64(l[3]),
                Value::Int64(l[4]),
                money(l[5]),
                money(l[6]),
                date(l[7]),
            ]);
            tx.insert(t, row).expect("insert");
            if (i + 1) % 10_000 == 0 {
                tx.commit().expect("load commit");
                tx = engine.begin();
            }
        }
        tx.commit().expect("load commit");
        report.load = t0.elapsed();
        if let Some(w) = out.as_mut() {
            w.flush().expect("csv");
        }
        // Flush, then let the background tasks finish their compactions before the full
        // compaction (as `rewrite_settled` of the experiments).
        let t1 = Instant::now();
        engine.checkpoint_flushing().expect("flush");
        engine.gc();
        engine
            .settle(crate::experiments::SETTLE)
            .expect("the engine settles");
        engine.lsm_compact_all(t).expect("compact");
        engine.checkpoint().expect("checkpoint");
        report.compact = t1.elapsed();
        report.histogram = engine.lsm_group_histogram(t).unwrap_or_default();
        let status = engine.lsm_status(t).unwrap_or_default();
        report.run_bytes = [status.row_run_bytes, status.run_bytes];
        // Quiesced: the close stops the tasks and joins the engine's pool; no thread of the
        // load is left running while the queries are timed.
        engine.close().expect("close");
    }
    timed_queries(dir, &mut report, None);
    report
}

/// Phase 25a item A10 (A10's protocol): [`analytics`]'s query phase over the database an
/// earlier `analytics` run left in `dir` (no load, no compaction; the load fields stay zero),
/// so the protocol can be repeated on new code without reloading.
///
/// Phase 27 item 27a/1 (`--only-query`): with `only = Some(q)` (0-based) only query `q` runs:
/// one untimed pass (its result, the cross-check), its [`WARM_RUNS`] warm passes and its
/// captured pass, and no cold pass and no page-cache drop, so a profile of the process samples
/// that query's warm work alone. The other queries' fields stay zero.
///
/// # Panics
///
/// On engine errors, or if `only` is not a query index (0–2).
pub fn analytics_reuse(dir: &std::path::Path, lines: i64, only: Option<usize>) -> AnalyticsReport {
    assert!(only.is_none_or(|q| q < 3), "only Q1-Q3: {only:?}");
    let mut report = AnalyticsReport {
        lines,
        from_day: analytics_from_day(),
        ..AnalyticsReport::default()
    };
    timed_queries(dir, &mut report, only);
    report
}

/// Reopens `dir`, times Q1–Q3 cold and warm, captures their counters; with `only`, query
/// `only` alone and warm only ([`analytics_reuse`]).
fn timed_queries(dir: &std::path::Path, report: &mut AnalyticsReport, only: Option<usize>) {
    let open = || {
        let vfs = std::sync::Arc::new(rizzdb_log::StdVfs::new(dir).expect("directory"));
        Engine::open(
            vfs,
            config(rizzdb_txn::EngineConfig {
                maintenance: rizzdb_txn::Maintenance::Manual,
                ..rizzdb_txn::EngineConfig::default()
            }),
        )
        .expect("reopen")
    };
    let from_day = report.from_day;
    let timed = |engine: &Engine, q: usize| {
        let t0 = Instant::now();
        let r = single_query(engine, q, from_day);
        (t0.elapsed(), r)
    };
    let selected = |q: usize| only.is_none_or(|o| o == q);
    // Phase 30b item 9: each cold query runs on an engine opened for it after the page cache
    // was dropped (before, Q2 and Q3 followed Q1 on its open); the runner's DuckDB side
    // matches: one fresh CLI process per query after a drop. Its result is the query's
    // result in the report.
    if only.is_none() {
        let mut dropped = true;
        for q in 0..3 {
            dropped &= drop_caches();
            let engine = open();
            report.cold_prior_reads[q] = prior_reads(&engine);
            let (d, r) = timed(&engine, q);
            report.cold[q] = d;
            report.results.0[q] = r;
        }
        report.caches_dropped = dropped;
    }
    // The warm runs on one more open, after one untimed pass of each selected query (as
    // before, every query ran once on the open before its warm runs). With `only`, that pass
    // gives the query's result (no cache drop, nothing reported as cold).
    let engine = open();
    for q in (0..3).filter(|q| selected(*q)) {
        let (_, r) = timed(&engine, q);
        if only.is_some() {
            report.results.0[q] = r;
        }
    }
    for q in (0..3).filter(|q| selected(*q)) {
        let mut runs: Vec<Duration> = (0..WARM_RUNS).map(|_| timed(&engine, q).0).collect();
        report.warm[q] = runs[..3].iter().copied().min().expect("runs");
        runs.sort_unstable();
        report.warm_median[q] = runs[WARM_RUNS / 2];
        // Phase 25 (item A0): one more warm run, captured (untimed).
        report.scan[q] = rizzdb_txn::capture_scan_stats(|| timed(&engine, q)).1;
    }
    report.peak_rss_kib = peak_rss_kib();
    let results = &report.results.0;
    report.checks = [
        results[0].first().map_or(0, |&(_, s)| i128::from(s)),
        checksum(&results[1]),
        checksum(&results[2]),
    ];
}

/// The block reads `engine` has served since open: column blocks read and block-cache lookups
/// (Phase 30b item 9: 0 on an engine no query ran on).
fn prior_reads(engine: &Engine) -> u64 {
    let cache = engine.lsm_cache_stats();
    engine.lsm_stats().column_blocks_read + cache.hits + cache.misses
}

pub(crate) fn single_query(engine: &Engine, q: usize, from_day: i64) -> Vec<(i64, i64)> {
    let tx = engine.begin_read_only();
    let query = match q {
        0 => Query::table("order_lines").agg(sum("amount")),
        1 => Query::table("order_lines")
            .group_by(["category"])
            .agg(sum("amount")),
        _ => Query::table("order_lines")
            .filter(col("day").ge(lit(date(from_day))))
            .group_by(["category"])
            .agg(sum("amount")),
    };
    unit_rows(&rizzdb_query::execute(&tx, &query).expect("analytics"))
}

/// Phase 30b item 9: query `q`'s (0-based) full result as CSV, as DuckDB's `COPY … (HEADER)`
/// of [`duckdb_results_sql`] writes it: Q1 one column `sum`; Q2 and Q3 `category,sum`; sums
/// in cents; one row per line, in the result's (sorted) order.
pub fn result_csv(q: usize, rows: &[(i64, i64)]) -> String {
    use std::fmt::Write as _;
    let mut out = String::from(if q == 0 { "sum\n" } else { "category,sum\n" });
    for (category, sum) in rows {
        let _ = if q == 0 {
            writeln!(out, "{sum}")
        } else {
            writeln!(out, "{category},{sum}")
        };
    }
    out
}

/// Phase 30b item 9: writes each query's full result that `report` holds to
/// `dir/q{1,2,3}.rizzdb.csv` ([`result_csv`]); with `only`, query `only`'s alone. Returns the
/// paths written.
///
/// # Panics
///
/// On file errors.
pub fn write_results(
    dir: &std::path::Path,
    report: &AnalyticsReport,
    only: Option<usize>,
) -> Vec<std::path::PathBuf> {
    std::fs::create_dir_all(dir).expect("results directory");
    (0..3)
        .filter(|q| only.is_none_or(|o| o == *q))
        .map(|q| {
            let path = dir.join(format!("q{}.rizzdb.csv", q + 1));
            std::fs::write(&path, result_csv(q, &report.results.0[q])).expect("results csv");
            path
        })
        .collect()
}

/// Phase 30b item 9: DuckDB SQL writing Q1–Q3's full results to `dir/q{1,2,3}.duckdb.csv` in
/// [`result_csv`]'s shape (run once after the load, outside the timed passes). The queries
/// have no `ORDER BY`: `scripts/bench/compare-results.py` compares them sorted.
pub fn duckdb_results_sql(dir: &str, from_day: i64) -> String {
    let queries = [
        "SELECT SUM(amount) AS sum FROM order_lines".to_owned(),
        "SELECT category, SUM(amount) AS sum FROM order_lines GROUP BY category".to_owned(),
        format!(
            "SELECT category, SUM(amount) AS sum FROM order_lines WHERE day >= {from_day} GROUP BY category"
        ),
    ];
    queries
        .iter()
        .enumerate()
        .map(|(q, sql)| {
            format!(
                "COPY ({sql}) TO '{dir}/q{}.duckdb.csv' (HEADER, DELIMITER ',');\n",
                q + 1
            )
        })
        .collect()
}

/// The DuckDB side of the comparison, for the runner: SQL reading `csv` with explicit types
/// and the same three queries, in the same order, with the same day literal.
pub fn duckdb_sql(csv: &str, from_day: i64) -> String {
    format!(
        "CREATE TABLE order_lines AS SELECT * FROM read_csv('{csv}', header = true, columns = \
         {{'id': 'BIGINT', 'order_id': 'BIGINT', 'product': 'BIGINT', 'category': 'BIGINT', \
         'qty': 'BIGINT', 'price_cents': 'BIGINT', 'amount': 'BIGINT', 'day': 'BIGINT'}});\n\
         CHECKPOINT;\n"
    ) + &duckdb_queries(from_day)
}

/// The three queries in DuckDB SQL, each also printing the cross-check value.
pub fn duckdb_queries(from_day: i64) -> String {
    format!(
        "SELECT SUM(amount) AS q1 FROM order_lines;\n\
         SELECT SUM((category + 2) * s) AS q2 FROM (SELECT category, SUM(amount) AS s FROM order_lines GROUP BY category);\n\
         SELECT SUM((category + 2) * s) AS q3 FROM (SELECT category, SUM(amount) AS s FROM order_lines WHERE day >= {from_day} GROUP BY category);\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_core::{CatalogVersion, RowId, Timestamp, TxnId};
    use rizzdb_log::codec::encode_record;
    use rizzdb_log::{CommitRecord, MutationOp, Record, RowMutation};

    /// The encoded bytes of one mutation (a commit of it minus an empty commit).
    fn mutation_len(op: MutationOp) -> usize {
        let commit = |mutations| {
            encode_record(&Record::Commit(CommitRecord {
                commit_ts: Timestamp::new(9),
                txn_id: TxnId::new(1),
                catalog_version: CatalogVersion::new(1),
                mutations,
            }))
            .len()
        };
        let m = RowMutation {
            table: TableId::new(0),
            row_id: RowId::new(7),
            op,
        };
        commit(vec![m]) - commit(vec![])
    }

    /// Phase 30a item 23: the pacing's slot arithmetic on synthetic durations (what
    /// `eshop_paced_analytics_skips_above_its_capacity` measured through the host's wake-up
    /// latency). A query that ends inside its own slot runs the next slot; one that overran
    /// skips every slot that started before it ended, so the next query's slot starts after the
    /// previous query ended and at most one interval later (skip, not burst); a slot never
    /// repeats, and the last one saturates. What a query's latency counts from is
    /// `slot_start`'s test; that it then equals the service time plus the host's wake-up is
    /// not tested.
    #[test]
    fn the_paced_analytics_slots_skip_instead_of_bursting() {
        let ms = Duration::from_millis;
        let interval = ms(100);
        assert_eq!(next_slot(0, ms(30), interval), (1, 0), "inside its slot");
        assert_eq!(next_slot(0, ms(100), interval), (2, 1), "slot 1 starts now");
        assert_eq!(
            next_slot(0, ms(350), interval),
            (4, 3),
            "overran three slots"
        );
        assert_eq!(next_slot(7, ms(720), interval), (8, 0));
        assert_eq!(
            next_slot(5, ms(450), interval),
            (6, 0),
            "never back to a slot"
        );
        assert_eq!(next_slot(0, ms(1), Duration::ZERO), (1_000_001, 1_000_000));
        // Batch D review, finding 9: the last slot saturates instead of overflowing.
        assert_eq!(next_slot(u32::MAX, ms(30), interval), (u32::MAX, 0));
        assert_eq!(
            next_slot(u32::MAX - 1, Duration::MAX, interval),
            (u32::MAX, 0)
        );
        let interval = Duration::from_micros(50);
        for slot in 0..40_u32 {
            let start = interval * slot;
            for step in 0..80_u32 {
                let elapsed = start + interval * step / 7;
                let (next, skipped) = next_slot(slot, elapsed, interval);
                assert_eq!(skipped, next - slot - 1);
                assert!(next > slot);
                let at = interval * next;
                assert!(at > elapsed, "slot {next} at {at:?} ≤ the end {elapsed:?}");
                assert!(
                    next == slot + 1 || at - elapsed <= interval,
                    "slot {next} at {at:?} skips one too many after {elapsed:?}"
                );
            }
        }
    }

    /// Phase 30b item 10: a window without a checkpoint or without a compaction is "not
    /// steady", and the line says which is missing; flushes and GC count for nothing here.
    #[test]
    fn a_window_without_a_checkpoint_or_a_compaction_is_not_steady() {
        let w = |compactions, checkpoints| WindowCounts {
            flushes: 9,
            compactions,
            checkpoints,
            versions: [10, 12],
            gc_passes: 3,
            wal_retained: [4_096, 8_192],
        };
        assert!(w(1, 1).steady());
        assert_eq!(w(3, 2).verdict(), "steady");
        assert!(!w(1, 0).steady() && !w(0, 1).steady() && !w(0, 0).steady());
        assert_eq!(w(1, 0).verdict(), "not steady (no checkpoint)");
        assert_eq!(w(0, 4).verdict(), "not steady (no compaction)");
        assert_eq!(
            w(0, 0).verdict(),
            "not steady (no checkpoint, no compaction)"
        );
        assert_eq!(
            w(2, 0).line(),
            "measuring window: not steady (no checkpoint); flushes 9, compactions 2, checkpoints 0, gc passes 3, versions at start 10, at end 12, wal bytes retained at start 4096, at end 8192"
        );
        let report = EshopReport {
            seed: 3,
            window: w(1, 1),
            ..EshopReport::default()
        };
        let text = render(&report, Duration::ZERO);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[1], "seed: 3", "{text}");
        assert!(
            lines[2].starts_with("measuring window: steady; flushes 9"),
            "{text}"
        );
    }

    /// Phase 30b review of items 9–12, row 11 (mutant r5): the window's checkpoints are the
    /// checkpoint task's and the stalled helpers' together; flushes and compactions are their
    /// own counters.
    #[test]
    fn the_window_counts_helper_checkpoints_with_the_task_s() {
        let st = rizzdb_txn::LsmStats {
            flushes: 7,
            compactions: 5,
            task_checkpoints: 2,
            help_checkpoints: 3,
            ..rizzdb_txn::LsmStats::default()
        };
        assert_eq!(lsm_maintenance(&st), [7, 5, 5]);
    }

    /// Phase 30b review of items 9–12, row 11 (mutant r4): the exported results are the
    /// queries P2's timed DuckDB passes run (`duckdb_queries`' inner group-bys, `amount`
    /// summed), each to its own file in the comparison's shape.
    #[test]
    fn the_duckdb_results_sql_exports_the_compared_queries() {
        let sql = duckdb_results_sql("/r", 19_994);
        assert_eq!(
            sql,
            "COPY (SELECT SUM(amount) AS sum FROM order_lines) TO '/r/q1.duckdb.csv' (HEADER, DELIMITER ',');\n\
             COPY (SELECT category, SUM(amount) AS sum FROM order_lines GROUP BY category) TO '/r/q2.duckdb.csv' (HEADER, DELIMITER ',');\n\
             COPY (SELECT category, SUM(amount) AS sum FROM order_lines WHERE day >= 19994 GROUP BY category) TO '/r/q3.duckdb.csv' (HEADER, DELIMITER ',');\n"
        );
        let timed = duckdb_queries(19_994);
        let q1 = timed.lines().next().expect("q1");
        assert!(
            q1.starts_with("SELECT SUM(amount) AS q1 FROM order_lines;"),
            "{q1}"
        );
        for (line, q) in sql.lines().zip(1..).skip(1) {
            let inner = line
                .strip_prefix("COPY (")
                .and_then(|l| l.split(") TO '").next())
                .expect("COPY (…) TO");
            let as_timed = inner.replace("AS sum", "AS s");
            assert!(
                timed.contains(&format!("({as_timed})")),
                "q{q}: {inner}\n{timed}"
            );
        }
    }

    /// Phase 30a item 23 (batch D review, finding 5): a skipped slot counts in the window its
    /// scheduled start lies in, `[t0, end)`. A query that began before the window and skipped
    /// slots on both sides of `t0` counts only those from `t0` on; one that ends after the
    /// window counts those before `end`.
    #[test]
    fn a_skipped_slot_counts_by_its_scheduled_start() {
        let ms = Duration::from_millis;
        let interval = ms(10);
        let window = ms(500)..ms(2_500);
        assert_eq!(
            slots_in_window(40..80, interval, window.clone()),
            30,
            "straddles t0"
        );
        assert_eq!(
            slots_in_window(230..270, interval, window.clone()),
            20,
            "straddles end"
        );
        assert_eq!(
            slots_in_window(100..140, interval, window.clone()),
            40,
            "inside"
        );
        assert_eq!(
            slots_in_window(10..50, interval, window.clone()),
            0,
            "before"
        );
        assert_eq!(
            slots_in_window(250..300, interval, window.clone()),
            0,
            "from end on"
        );
        assert_eq!(
            slots_in_window(50..51, interval, window.clone()),
            1,
            "at t0"
        );
        assert_eq!(
            slots_in_window(249..250, interval, window),
            1,
            "just before end"
        );
        assert_eq!(
            slots_in_window(7..7, interval, ms(0)..ms(100)),
            0,
            "nothing skipped"
        );
        assert_eq!(
            slots_in_window(40..80, interval, ms(500)..Duration::MAX),
            30,
            "the window has not ended"
        );
        assert_eq!(
            slots_in_window(40..80, interval, Duration::MAX..Duration::MAX),
            0,
            "the window has not started"
        );
        assert_eq!(
            slots_in_window(0..u32::MAX, Duration::ZERO, ms(1)..ms(2)),
            1_000_000,
            "an interval of 1 ns, as `next_slot`'s"
        );
        // Against a direct count on synthetic offsets.
        let interval = Duration::from_micros(70);
        let window = ms(3)..ms(9);
        for from in (0..200_u32).step_by(7) {
            for to in (from..220).step_by(11) {
                let direct = (from..to)
                    .filter(|k| window.contains(&(interval * *k)))
                    .count();
                assert_eq!(
                    slots_in_window(from..to, interval, window.clone()),
                    u64::try_from(direct).unwrap(),
                    "{from}..{to}"
                );
            }
        }
    }

    /// Phase 30a batch D review, finding 4: a paced query's latency counts from its slot's
    /// scheduled start, `first + slot × interval` (the time the thread sleeps until), not from
    /// the first slot's.
    #[test]
    fn a_paced_query_s_latency_counts_from_its_slot_s_start() {
        let first = Instant::now();
        let interval = Duration::from_millis(100);
        assert_eq!(slot_start(first, interval, 0), first);
        assert_eq!(
            slot_start(first, interval, 7) - first,
            Duration::from_millis(700)
        );
        let (next, _) = next_slot(7, Duration::from_millis(1_234), interval);
        assert_eq!(
            slot_start(first, interval, next) - first,
            Duration::from_millis(1_300),
            "the slot after an overrun starts at its own time"
        );
    }

    /// Phase 22 exit 5 (deterministic size): the stock decrement of a product row is a patch
    /// of one `Int64` slot, a mutation of at most 40 bytes (36: table 4, row id 8, tag 1,
    /// `base_ts` 8, count 4, slot 2, value 9), against the `Put` of the same row. Phase 24b
    /// item 10 (exit 5, the patch-size test): the post shape's stock and price patches are one
    /// slot each (`stock_patch`, `price_patch`, the patches the workload commits), 11 bytes
    /// below the pre shape's two-slot patches with `stock_band` and `price_band`.
    #[test]
    fn the_stock_and_price_patches_are_one_slot() {
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        let (row, stock) = product_row(5, 2, 3, false, &mut rng);
        assert_eq!(p::STOCK, 7, "stock moved down with price_band dropped");
        let patch = |slots: Vec<(ColumnId, Value)>| {
            mutation_len(MutationOp::Patch {
                base_ts: Timestamp::new(4),
                slots,
            })
        };
        let stock_patch = super::stock_patch(stock - 1);
        let price_patch = super::price_patch(12_345);
        assert_eq!((stock_patch.len(), price_patch.len()), (1, 1));
        let band = |c: u16, v: i64| (ColumnId::new(c), Value::Int64(v));
        let (stock_len, price_len) = (patch(stock_patch.clone()), patch(price_patch.clone()));
        // The pre shape's patches: the same slot plus its derived band (slots 20 and 7 there).
        let mut pre_stock = stock_patch;
        pre_stock.push(band(20, stock_band(stock - 1)));
        let mut pre_price = price_patch;
        pre_price.push(band(7, price_band(12_345)));
        let put = mutation_len(MutationOp::Put(row));
        assert_eq!(stock_len, 36);
        // Review of items 9–10 (L5): a `Decimal(14, 2)` value is one byte longer than an
        // `Int64` here (37).
        assert_eq!(price_len, 37);
        assert_eq!(patch(pre_stock), stock_len + 11);
        assert_eq!(patch(pre_price), price_len + 11);
        eprintln!(
            "stock patch {stock_len} bytes, price patch {price_len} bytes (pre: +11 each), put {put} bytes"
        );
        assert!(put > 400, "the put of the product row is {put} bytes");
    }
}
