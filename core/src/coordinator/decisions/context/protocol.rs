//! Repair only the envelope of an existing objection. Never synthesize a pass,
//! infer a verdict from missing evidence, or start another reviewer.
use super::*;
use std::collections::BTreeMap;

pub(super) fn parse(text: &str) -> serde_json::Result<Vec<(String, Compliance)>> {
    struct Entries;
    impl<'de> serde::de::Visitor<'de> for Entries {
        type Value = Vec<(String, Compliance)>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("decision compliance object")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut entries = Vec::new();
            while let Some(pair) = map.next_entry()? {
                entries.push(pair)
            }
            Ok(entries)
        }
    }
    let mut de = serde_json::Deserializer::from_str(text);
    let entries = serde::Deserializer::deserialize_map(&mut de, Entries)?;
    de.end()?;
    Ok(entries)
}

fn shortened(key: &str, id: &str) -> bool {
    if !matches!(id.len().checked_sub(key.len()), Some(1 | 2)) || uuid::Uuid::parse_str(id).is_err()
    {
        return false;
    }
    let mut rest = id.bytes();
    key.bytes().all(|c| rest.any(|x| x == c))
}

pub(in crate::coordinator::decisions) fn repair(
    bindings: &[Decision],
    checks: &mut BTreeMap<String, Compliance>,
    duplicate: bool,
    negative: bool,
) -> Option<Value> {
    let expected: Vec<_> = bindings.iter().map(|b| b.id.as_str()).collect();
    let unknown: Vec<_> = checks
        .keys()
        .filter(|id| !expected.contains(&id.as_str()))
        .cloned()
        .collect();
    if unknown.is_empty() && !duplicate {
        return None;
    }
    let mut repaired = None;
    if let [key] = unknown.as_slice() {
        if negative && !duplicate && checks[key].status == "fail" {
            let matches: Vec<_> = expected
                .iter()
                .copied()
                .filter(|id| shortened(key, id))
                .collect();
            if let [id] = matches.as_slice() {
                if !checks.contains_key(*id) {
                    let check = checks.remove(key).expect("unknown key from this map");
                    checks.insert(id.to_string(), check);
                    repaired = Some(*id);
                }
            }
        }
    }
    Some(json!({"expected":expected,"unknown":unknown,"duplicate":duplicate,"repaired":repaired}))
}

#[test]
fn truncated_id_must_match_exact_subsequence() {
    let id = "65ae9c8b-5b84-4f89-a38e-bcf37facfcad";
    assert!(shortened("65ae9c8b-5b84-4f89-a38e-bcf37facad", id));
    assert!(!shortened("65ae9c8b-5b84-4f89-a38e-bcf37facfca0", id));
    assert!(!shortened("65ae9c8b", id));
}
