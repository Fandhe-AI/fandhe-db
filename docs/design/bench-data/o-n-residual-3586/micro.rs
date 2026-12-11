use std::collections::HashMap;
use std::hint::black_box;
use std::time::Instant;
fn main() {
    for &n in &[25_000u64, 100_000] {
        for &(name, div) in &[("identity", 1u64), ("mask1/10", 10)] {
            let ids: Vec<u64> = (0..n).filter(|i| i % div == 0).collect();
            let mut hm = u128::MAX;
            let mut ck = u128::MAX;
            for _ in 0..200 {
                let t = Instant::now();
                let mut c: HashMap<u64, usize> = HashMap::with_capacity(ids.len());
                for &i in &ids {
                    let e = c.entry(i).or_insert(0);
                    *e += 1;
                }
                black_box(&c);
                hm = hm.min(t.elapsed().as_nanos());
                let t = Instant::now();
                let ok = black_box(&ids).windows(2).all(|w| w[0] < w[1]);
                let mut f = 0;
                for q in 0..400u64 {
                    if ids.binary_search(&(q * 7)).is_ok() {
                        f += 1;
                    }
                }
                black_box((ok, f));
                ck = ck.min(t.elapsed().as_nanos());
            }
            println!(
                "N={n} {name} rows={} hashmap_min_us={:.1} sorted_check+400bsearch_min_us={:.1}",
                ids.len(),
                hm as f64 / 1e3,
                ck as f64 / 1e3
            );
        }
    }
}
