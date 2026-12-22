//! Random aggregation pipelines against a **running** MongoDB with extensions loaded.
//!
//! Environment:
//! - **`MONGODB_URI`** — default `mongodb://127.0.0.1:27017` (use `mongodb://mongo:27017` from the fuzz Compose service).
//! - **`ITERATIONS`** — default `5000`.
//! - **`SEED`** — optional `u64` for reproducibility.
//! - **`PER_ITER_TIMEOUT_MS`** — server-side `maxTimeMS` for the aggregate cursor (default `8000`).
//! - **`FUZZ_DATABASE`** — database for the collection namespace (default `mongo_extension_fuzz`).
//!
//! This is **not** LLVM libFuzzer; it is a bounded random driver to stress server + extension parse/exec paths.
//! Every generated SDK pipeline has a complete expected BSON sequence.

use std::env;
use std::process::ExitCode;
use std::time::Duration;

use bson::{doc, Bson, Document};
use futures::stream::TryStreamExt;
use mongodb::Client;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use tokio::time::timeout;

const DEFAULT_DB: &str = "mongo_extension_fuzz";

fn random_ascii(rng: &mut StdRng, max_len: usize) -> String {
    let len = rng.gen_range(0..=max_len.max(1));
    (0..len)
        .map(|_| rng.gen_range(b'a'..=b'z') as char)
        .collect()
}

fn random_bson_leaf(rng: &mut StdRng) -> Bson {
    match rng.gen_range(0u8..10) {
        0 => Bson::Null,
        1 => Bson::Boolean(rng.gen()),
        2 => Bson::Int32(rng.gen()),
        3 => Bson::Int64(rng.gen()),
        4 => Bson::Double(rng.gen::<f64>()),
        5 => Bson::String(random_ascii(rng, 48)),
        6 => Bson::RegularExpression(bson::Regex {
            pattern: random_ascii(rng, 8),
            options: "i".into(),
        }),
        7 => Bson::DateTime(bson::DateTime::from_millis(
            rng.gen_range(0..2_000_000_000_000i64),
        )),
        8 => Bson::Timestamp(bson::Timestamp {
            time: rng.gen(),
            increment: rng.gen(),
        }),
        _ => Bson::ObjectId(bson::oid::ObjectId::from_bytes(rng.gen())),
    }
}

fn random_bson_value(rng: &mut StdRng, depth: u8) -> Bson {
    if depth == 0 {
        return random_bson_leaf(rng);
    }
    match rng.gen_range(0u8..10) {
        0..=5 => {
            let n = rng.gen_range(0..=10usize);
            let mut d = Document::new();
            for i in 0..n {
                d.insert(format!("k{i}"), random_bson_value(rng, depth - 1));
            }
            Bson::Document(d)
        }
        6..=8 => {
            let n = rng.gen_range(0..=8usize);
            let mut v = Vec::new();
            for _ in 0..n {
                v.push(random_bson_value(rng, depth - 1));
            }
            Bson::Array(v)
        }
        _ => random_bson_leaf(rng),
    }
}

#[derive(Debug)]
struct Case {
    stages: Vec<Document>,
    expected: Vec<Document>,
    batch: u32,
}
fn build_case(rng: &mut StdRng) -> Case {
    let rows = rng.gen_range(0..=8i64);
    let bytes = rng.gen_range(0..=32i64);
    let mut stages = vec![doc! {"$sdkPerfSource":{"rows":rows,"payload_bytes":bytes}}];
    let mut expected: Vec<_> = (0..rows)
        .map(|id| doc! {"_id":id,"payload":"x".repeat(bytes as usize)})
        .collect();
    if rng.gen_bool(0.5) {
        stages.push(doc! {"$sdkPass":{}});
    }
    if rng.gen_bool(0.5) {
        let limit = rng.gen_range(1..=10i32);
        stages.push(doc! {"$sdkReverse":{"limit":limit}});
        expected.truncate(limit as usize);
        expected.reverse();
    }
    let probe = random_bson_value(rng, 2);
    stages.push(doc! {"$rustSdkE2e":{"probe":probe.clone()}});
    if expected.is_empty() {
        expected.push(doc! {});
    }
    for row in &mut expected {
        row.insert("rustSdkE2eExtensionParam", "sdk_manifest_probe");
        row.insert("probe", probe.clone());
    }
    if rng.gen_bool(0.4) {
        let n = rng.gen_range(1..=5i32);
        stages.push(doc! {"$limit":n});
        expected.truncate(n as usize);
    }
    Case {
        stages,
        expected,
        batch: rng.gen_range(1..=4),
    }
}

async fn verify(coll: &mongodb::Collection<Document>, case: &Case, ms: u64) -> Result<(), String> {
    let mut cursor = coll
        .aggregate(case.stages.clone())
        .batch_size(case.batch)
        .max_time(Duration::from_millis(ms))
        .await
        .map_err(|e| e.to_string())?;
    for (index, expected) in case.expected.iter().enumerate() {
        let actual = cursor.try_next().await.map_err(|e| e.to_string())?;
        if actual.as_ref() != Some(expected) {
            return Err(format!(
                "row {index}: expected {expected:?}, got {actual:?}"
            ));
        }
    }
    if cursor
        .try_next()
        .await
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Err("extra output after expected EOF".into());
    }
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let uri = env::var("MONGODB_URI").unwrap_or_else(|_| "mongodb://127.0.0.1:27017".into());
    let iterations: u64 = env::var("ITERATIONS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5_000);
    let seed: u64 = env::var("SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1)
        });
    let per_ms: u64 = env::var("PER_ITER_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8_000);

    eprintln!(
        "mongo_extension_fuzz iterations={iterations} seed={seed} stages=SDK max_time_ms={per_ms}"
    );

    let client = match Client::with_uri_str(&uri).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("connect failed: {e}");
            return ExitCode::from(1);
        }
    };

    let db = client.database(&env::var("FUZZ_DATABASE").unwrap_or_else(|_| DEFAULT_DB.to_string()));

    if iterations == 0 || per_ms == 0 {
        eprintln!("iterations and timeout must be positive");
        return ExitCode::FAILURE;
    }
    let name = format!("sdk_fuzz_{}", bson::oid::ObjectId::new());
    if let Err(e) = db.create_collection(&name).await {
        eprintln!("cannot create SDK fixture: {e}");
        return ExitCode::FAILURE;
    }
    let coll = db.collection::<Document>(&name);
    let mut rng = StdRng::seed_from_u64(seed);
    let wall_timeout = Duration::from_millis(per_ms.saturating_add(2500));
    for index in 0..iterations {
        let case = build_case(&mut rng);
        let failure = match timeout(wall_timeout, verify(&coll, &case, per_ms)).await {
            Ok(Ok(())) => continue,
            Ok(Err(reason)) => reason,
            Err(_) => "timeout".into(),
        };
        eprintln!("seed={seed} iteration={index} {failure} {case:?}");
        let _ = coll.drop().await;
        return ExitCode::FAILURE;
    }
    if let Err(e) = coll.drop().await {
        eprintln!("cannot remove SDK fixture: {e}");
        return ExitCode::FAILURE;
    }
    if let Err(e) = db.run_command(doc! {"ping":1}).await {
        eprintln!("final ping failed: {e}");
        return ExitCode::FAILURE;
    }
    eprintln!("verified {iterations} SDK pipelines");
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reproduces_bson_and_batch_from_seed() {
        let mut a = StdRng::seed_from_u64(5);
        let mut b = a.clone();
        for _ in 0..100 {
            let x = build_case(&mut a);
            let y = build_case(&mut b);
            assert_eq!(x.batch, y.batch);
            assert_eq!(x.stages, y.stages);
            assert_eq!(x.expected, y.expected);
        }
    }
    #[test]
    fn empty_source_yields_exactly_one_synthetic_row() {
        let mut rng = StdRng::seed_from_u64(42);
        let case = (0..200)
            .map(|_| build_case(&mut rng))
            .find(|c| {
                c.stages[0]
                    .get_document("$sdkPerfSource")
                    .unwrap()
                    .get_i64("rows")
                    == Ok(0)
            })
            .unwrap();
        assert_eq!(case.expected.len(), 1);
        assert!(!case.expected[0].contains_key("_id"));
        assert!(case.expected[0].contains_key("probe"));
    }
    #[test]
    fn reverse_is_bounded_before_limit() {
        let mut rng = StdRng::seed_from_u64(42);
        for _ in 0..100 {
            let c = build_case(&mut rng);
            let rows = c.stages[0]
                .get_document("$sdkPerfSource")
                .unwrap()
                .get_i64("rows")
                .unwrap();
            if rows == 0 {
                continue;
            }
            let limit = c
                .stages
                .iter()
                .find_map(|s| s.get_document("$sdkReverse").ok())
                .map(|s| s.get_i32("limit").unwrap());
            let first = limit.map_or(0, |n| rows.min(i64::from(n)) - 1);
            assert_eq!(c.expected[0].get_i64("_id"), Ok(first));
        }
    }
}
