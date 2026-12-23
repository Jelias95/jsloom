use serde::Deserialize;
use serde::de::{Deserializer, MapAccess, Visitor};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Lock {
    packages: BTreeMap<String, Package>,
}

#[derive(Deserialize)]
struct Package {
    version: Option<String>,
}

fn typed(text: &str) -> usize {
    let lock: Lock = serde_json::from_str(text).unwrap();
    lock.packages
        .iter()
        .filter_map(|(key, row)| row.version.as_ref().map(|v| key.len() * 31 + v.len()))
        .sum()
}

fn dom(text: &str) -> usize {
    let lock: Value = serde_json::from_str(text).unwrap();
    lock["packages"]
        .as_object()
        .unwrap()
        .iter()
        .filter_map(|(key, row)| row["version"].as_str().map(|v| key.len() * 31 + v.len()))
        .sum()
}

#[derive(Deserialize)]
struct Summary {
    #[serde(deserialize_with = "visit_packages")]
    packages: usize,
}

#[derive(Deserialize)]
struct Key<'a>(#[serde(borrow)] Cow<'a, str>);

#[derive(Deserialize)]
struct Row<'a> {
    #[serde(borrow)]
    version: Option<Key<'a>>,
}

struct Packages;

impl<'de> Visitor<'de> for Packages {
    type Value = usize;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a package map")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<usize, A::Error> {
        let mut total = 0;
        while let Some((Key(key), row)) = map.next_entry::<Key<'de>, Row<'de>>()? {
            if let Some(Key(version)) = row.version {
                total += key.len() * 31 + version.len();
            }
        }
        Ok(total)
    }
}

fn visit_packages<'de, D: Deserializer<'de>>(d: D) -> Result<usize, D::Error> {
    d.deserialize_map(Packages)
}

fn streaming(text: &str) -> usize {
    serde_json::from_str::<Summary>(text).unwrap().packages
}

fn main() {
    let scan = match std::env::args().nth(1).as_deref() {
        Some("streaming") => streaming,
        Some("typed") => typed,
        Some("dom") => dom,
        _ => panic!("expected typed, streaming or dom"),
    };
    let text = std::fs::read_to_string("package-lock.json").unwrap();
    let total: usize = (0..64).map(|_| scan(&text)).sum();
    println!("{total}");
}
