//! Ranking quality on a question set: cargo run --release --example evaluate -- CONFIG questions.json [--misses]
//! questions.json: [{"q": "question", "ok": ["path part", ...], "t": "group"}]; group "plan" searches documents.
use dubsar::{config::Config, index, journal, myelin, search};
use rayon::prelude::*;
use std::collections::BTreeMap;

#[derive(serde::Deserialize)]
struct Question {
    q: String,
    ok: Vec<String>,
    t: String,
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let config = Config::load(args[0].as_ref())?;
    index::refresh(&config, &mut index::open(&config.database)?)?;
    let questions: Vec<Question> = serde_json::from_str(&std::fs::read_to_string(&args[1])?)?;
    let chunk = questions.len().div_ceil(6);
    let ranks: Vec<(usize, String, bool)> = questions
        .par_chunks(chunk)
        .flat_map_iter(|part| {
            let db = index::open(&config.database).expect("index");
            let journal = journal::open(&config).expect("journal");
            part.iter()
                .map(|x| {
                    let learned = myelin::recall(&journal, &db, &x.q).expect("recall");
                    let found =
                        search::ask(&config, &db, &x.q, x.t == "plan", 10, &learned).expect("ask");
                    let hits = found.hits;
                    let rank = hits.iter().position(|h| {
                        x.ok.iter()
                            .any(|ok| format!("{}:{}", h.path, h.line).contains(ok.as_str()))
                    });
                    (
                        rank.map_or(0, |r| r + 1),
                        hits.first().map_or(String::new(), |h| {
                            format!("{}:{} {}", h.path, h.line, h.name)
                        }),
                        !found.missing.is_empty(),
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (x, (rank, first, _)) in questions.iter().zip(&ranks) {
        groups.entry(&x.t).or_default().push(*rank);
        if *rank != 1 && args.iter().any(|a| a == "--misses") {
            println!("{rank:>2} {} | want {} | got {first}", x.q, x.ok[0]);
        }
    }
    let weak = |good: bool| {
        let of: Vec<bool> = ranks
            .iter()
            .filter(|r| (1..=3).contains(&r.0) == good)
            .map(|r| r.2)
            .collect();
        format!("{}/{}", of.iter().filter(|w| **w).count(), of.len())
    };
    println!(
        "called weak: {} of the right ones, {} of the wrong ones",
        weak(true),
        weak(false)
    );
    for (name, r) in groups {
        let within = |n: usize| {
            r.iter().filter(|x| (1..=n).contains(*x)).count() as f64 * 100.0 / r.len() as f64
        };
        let mrr = r
            .iter()
            .filter(|x| **x > 0)
            .map(|x| 1.0 / *x as f64)
            .sum::<f64>()
            / r.len() as f64;
        println!(
            "{name:<8}{:>4} questions  first {:>3.0}%  top3 {:>3.0}%  top10 {:>3.0}%  mrr {mrr:.3}",
            r.len(),
            within(1),
            within(3),
            within(10)
        );
    }
    Ok(())
}
