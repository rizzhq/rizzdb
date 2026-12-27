//! Consolidated integration test binary for `rizzdb-demo-shop` over `pgwire` + HTTP parser fuzz
//! smoke (`http_request`).

mod http_fuzz;
mod otel_pgwire;
mod pgwire_admin_and_security;
