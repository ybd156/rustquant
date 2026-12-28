use qdata::ext::*;
use qdata::Store;

fn main() {
    let root = std::env::var("RUSTQUANT_DATA_ROOT")
        .unwrap_or_else(|_| "D:/Documents/量化学习/行情/quant_data_v2".to_string());
    let s = Store::new(root);
    let t0 = std::time::Instant::now();
    let fin = read_fin_quarterly(&s).unwrap();
    println!("fin {} rows in {:?}", fin.len(), t0.elapsed());
    for r in fin.iter().take(3) {
        println!("  {:?}", r);
    }
    let capy = cap_years(&s);
    println!("cap years {:?}", capy);
    let t0 = std::time::Instant::now();
    let cap = read_cap_year(&s, 2024).unwrap();
    println!("cap 2024 {} rows in {:?}", cap.len(), t0.elapsed());
    for r in cap.iter().take(3) {
        println!("  {:?}", r);
    }
    println!("chip years {:?}", chip_years(&s));
    let t0 = std::time::Instant::now();
    let chip = read_chip_year(&s, 2024).unwrap();
    println!("chip 2024 {} rows in {:?}", chip.len(), t0.elapsed());
    for r in chip.iter().take(3) {
        println!("  {:?}", r);
    }
    let t0 = std::time::Instant::now();
    let cb = read_cb_daily(&s).unwrap();
    println!("cb {} rows in {:?}", cb.len(), t0.elapsed());
    for r in cb.iter().take(3) {
        println!("  {:?}", r);
    }
}
