//! Stamps the binary with its build time: workers update themselves to a newer build from the server.
fn main() {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    println!("cargo:rustc-env=HARNESSR_BUILD={secs}");
    for p in ["src", "templates", "static", "migrations", "Cargo.toml", "Cargo.lock"] {
        println!("cargo:rerun-if-changed={p}");
    }
}
