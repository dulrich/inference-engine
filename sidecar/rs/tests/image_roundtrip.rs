//! Image blocks re-serialize byte-identically (digest and session-key identity) for every
//! source shape: base64, url, and an unsupported source carrying an unknown extra field.

use codex_sidecar::request::{message_digests, ContentBlock, Message};
use serde_json::Value;

fn roundtrip(raw: &str) -> String {
    let v: Value = serde_json::from_str(raw).unwrap();
    serde_json::to_string(&ContentBlock::from_value(v).to_value()).unwrap()
}

#[test]
fn base64_block_round_trips() {
    let raw = r#"{"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgo="},"cache_control":{"type":"ephemeral"}}"#;
    assert_eq!(
        roundtrip(raw),
        r#"{"source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgo="},"cache_control":{"type":"ephemeral"},"type":"image"}"#
    );
}

#[test]
fn url_block_round_trips() {
    let raw = r#"{"source":{"url":"https://x.test/a.png","type":"url"},"type":"image"}"#;
    assert_eq!(
        roundtrip(raw),
        r#"{"source":{"url":"https://x.test/a.png","type":"url"},"type":"image"}"#
    );
}

#[test]
fn unsupported_block_round_trips_with_unknown_field() {
    let raw =
        r#"{"type":"image","zeta":[1,2],"source":{"type":"file","file_id":"f"},"alpha":null}"#;
    assert_eq!(
        roundtrip(raw),
        r#"{"zeta":[1,2],"source":{"type":"file","file_id":"f"},"alpha":null,"type":"image"}"#
    );
    let msg: Message =
        serde_json::from_str(&format!(r#"{{"role":"user","content":[{raw}]}}"#)).unwrap();
    assert_eq!(
        message_digests(&[msg]),
        vec!["9e0bd785d82859deeb21a26f1fe502a8fa924731e370541b17f0d26465f02cde".to_string()]
    );
}
