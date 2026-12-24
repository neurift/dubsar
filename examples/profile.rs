//! Where the time of a question goes: cargo run --release --example profile -- CONFIG "question"
use dubsar::{config::Config, index, search};
use std::time::Instant;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("config");
    let question = args.next().expect("question");
    for _ in 0..5 {
        let t = Instant::now();
        let config = Config::load(path.as_ref())?;
        let a = t.elapsed();
        let mut db = index::open(&config.database)?;
        let b = t.elapsed();
        index::refresh(&config, &mut db)?;
        let c = t.elapsed();
        search::ask(&config, &db, &question, false, 5, &Default::default())?;
        let d = t.elapsed();
        search::ask(&config, &db, &question, true, 3, &Default::default())?;
        let e = t.elapsed();
        println!(
            "config {:.1?}  open {:.1?}  refresh {:.1?}  code {:.1?}  docs {:.1?}  total {e:.1?}",
            a,
            b - a,
            c - b,
            d - c,
            e - d
        );
    }
    Ok(())
}
