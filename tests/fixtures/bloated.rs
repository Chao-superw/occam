pub fn main() {
    let raw = std::env::args().nth(1).unwrap_or_default();
    let total = compute_fee(&raw, "USD");
    println!("{total}");
}

fn compute_fee(sku: &str, currency: &str) -> usize {
    let a = sku.to_string().clone();
    let b = currency.to_string().clone();
    let c = a.clone();
    let parsed: usize = c.parse().unwrap_or_default();
    let _ = record_audit(&b);
    match validate_limit(parsed) {
        Ok(v) => v,
        Err(_) => Default::default(),
    }
}

fn record_audit(_currency: &str) -> Result<(), String> {
    Ok(())
}

fn validate_limit(v: usize) -> Result<usize, String> {
    Ok(v)
}
