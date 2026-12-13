use serde_json::{Map, Value};
use serde_saphyr::{DuplicateKeyPolicy, MergeKeyPolicy};

pub const BASE_BYTES: usize = 256 * 1024;
pub const FRONTMATTER_BYTES: usize = 64 * 1024;

pub fn mapping(input: &str, max_bytes: usize) -> Result<Map<String, Value>, ()> {
    if input.len() > max_bytes {
        return Err(());
    }
    let options = serde_saphyr::options! {
        budget: serde_saphyr::budget! {
            max_events: 100_000,
            max_aliases: 64,
            max_anchors: 64,
            max_depth: 32,
            max_documents: 1,
            max_nodes: 50_000,
            max_total_scalar_bytes: max_bytes,
            max_total_comment_bytes: max_bytes,
            max_merge_keys: 0,
        },
        emit_comments: false,
        duplicate_keys: DuplicateKeyPolicy::Error,
        merge_keys: MergeKeyPolicy::Error,
        alias_limits: serde_saphyr::alias_limits! {
            max_total_replayed_events: 10_000,
            max_replay_stack_depth: 16,
            max_alias_expansions_per_anchor: 32,
        },
        strict_booleans: true,
    };
    match serde_saphyr::from_str_with_options::<Value>(input, options).map_err(|_| ())? {
        Value::Object(map) => Ok(map),
        _ => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_nested_yaml_12_mapping_and_rejects_unsafe_shapes() {
        let map = mapping(
            "page: 1-10\nDOI: 10.1234/example\nenabled: on\nauthor:\n  - family: Smith\n",
            BASE_BYTES,
        )
        .unwrap();
        assert_eq!(map["page"], "1-10");
        assert_eq!(map["DOI"], "10.1234/example");
        assert_eq!(map["enabled"], "on");
        assert_eq!(map["author"][0]["family"], "Smith");
        assert!(mapping("- not\n- a mapping\n", BASE_BYTES).is_err());
        assert!(mapping("key: one\nkey: two\n", BASE_BYTES).is_err());
        assert!(mapping("value: &a [*a]\n", BASE_BYTES).is_err());
    }
}
