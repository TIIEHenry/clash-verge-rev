use super::{hash::*, merge::*, models::*};
use base64::Engine as _;
use serde_json::{Value, json};

fn android_v1_fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/cross-client-v1.json")).unwrap()
}

#[test]
fn android_v1_shared_vectors() {
    let fixture = android_v1_fixture();
    for vector in fixture["hashes"].as_array().unwrap() {
        let wire = parse_profile(&serde_json::to_vec(&vector["profile"]).unwrap()).unwrap();
        assert_eq!(
            files_fingerprint(&wire.value.files),
            vector["filesFingerprint"].as_str().unwrap()
        );
        assert_eq!(content_hash(&wire.value), vector["contentHash"].as_str().unwrap());
        assert_eq!(
            body_fingerprint(&wire.value),
            vector["bodyFingerprint"].as_str().unwrap()
        );
    }
    for vector in fixture["merges"].as_array().unwrap() {
        let result = merge_profiles(
            &serde_json::from_value::<Vec<Profile>>(vector["localProfiles"].clone()).unwrap(),
            &serde_json::from_value::<Vec<Profile>>(vector["remoteProfiles"].clone()).unwrap(),
            &serde_json::from_value::<Vec<Usage>>(vector["localUsage"].clone()).unwrap(),
            &serde_json::from_value::<Vec<Usage>>(vector["remoteUsage"].clone()).unwrap(),
            &serde_json::from_value::<Vec<Tombstone>>(vector["localTombstones"].clone()).unwrap(),
            &serde_json::from_value::<Vec<Tombstone>>(vector["remoteTombstones"].clone()).unwrap(),
            vector["now"].as_i64().unwrap(),
        )
        .unwrap();
        assert_eq!(
            result.profiles,
            serde_json::from_value::<Vec<Profile>>(vector["expectedProfiles"].clone()).unwrap(),
            "{}",
            vector["name"]
        );
        assert_eq!(
            result.usage,
            serde_json::from_value::<Vec<Usage>>(vector["expectedUsage"].clone()).unwrap(),
            "{}",
            vector["name"]
        );
        assert_eq!(
            result.tombstones,
            serde_json::from_value::<Vec<Tombstone>>(vector["expectedTombstones"].clone()).unwrap(),
            "{}",
            vector["name"]
        );
    }
    for vector in fixture["identityChanges"].as_array().unwrap() {
        let result = plan_identity_change(
            &serde_json::from_value(vector["previous"].clone()).unwrap(),
            &serde_json::from_value(vector["next"].clone()).unwrap(),
            vector["newUuid"].as_str().unwrap(),
            vector["writerId"].as_str().unwrap(),
            vector["now"].as_i64().unwrap(),
        )
        .unwrap();
        if vector["expectedProfile"].is_null() {
            assert!(result.is_none());
        } else {
            let result = result.unwrap();
            assert_eq!(
                result.profile,
                serde_json::from_value::<Profile>(vector["expectedProfile"].clone()).unwrap()
            );
            assert_eq!(
                result.tombstone,
                serde_json::from_value::<Tombstone>(vector["expectedTombstone"].clone()).unwrap()
            );
        }
    }
}

#[test]
fn android_v1_wire_requires_explicit_headers_and_typed_fields() {
    let fixture = android_v1_fixture();
    let wire = &fixture["wire"];
    let meta = parse_meta(&serde_json::to_vec(&wire["minimalMeta"]).unwrap()).unwrap();
    let profile = parse_profile(&serde_json::to_vec(&wire["minimalProfile"]).unwrap()).unwrap();
    assert!(meta.value.profile_usage.is_empty());
    assert!(profile.value.files.is_empty());
    for vector in wire["invalidMetas"].as_array().unwrap() {
        let error = parse_meta(&serde_json::to_vec(&vector["body"]).unwrap()).unwrap_err();
        assert_eq!(
            error.to_string(),
            vector["error"].as_str().unwrap(),
            "{}",
            vector["name"]
        );
    }
    for vector in wire["invalidProfiles"].as_array().unwrap() {
        let error = parse_profile(&serde_json::to_vec(&vector["body"]).unwrap()).unwrap_err();
        assert_eq!(
            error.to_string(),
            vector["error"].as_str().unwrap(),
            "{}",
            vector["name"]
        );
    }

    // Local state and merge models may omit the markers required on the wire.
    let local_meta: Meta = serde_json::from_value(json!({})).unwrap();
    let local_profile: Profile = serde_json::from_value(json!({"uuid":"a","name":"File","type":"File"})).unwrap();
    assert_eq!((local_meta.kind.as_str(), local_meta.version), (META_KIND, 1));
    assert_eq!((local_profile.kind.as_str(), local_profile.version), (PROFILE_KIND, 1));
}

#[test]
fn android_v1_wire_round_trip_keeps_assets_and_policy_fields() {
    let fixture = android_v1_fixture();
    let wire = &fixture["wire"];
    let mut profile = parse_profile(&serde_json::to_vec(&wire["profile"]).unwrap()).unwrap();
    assert_eq!(profile.value.updated_at, 9_007_199_254_740_993);
    let assets = decode_assets(&profile.value).unwrap();
    assert_eq!(
        assets["config.yaml"].as_slice(),
        b"proxies: []\nproxy-groups: []\nrules:\n  - MATCH,DIRECT\n"
    );
    assert_eq!(assets["providers/example.yaml"].as_slice(), b"payload: []\n");
    assert!(apply_support(&profile.value, false).is_ok());
    profile.value.name = "Edited subscription".into();
    let output = encode_against(&profile.value, &profile.raw).unwrap();
    let mut expected = wire["profile"].clone();
    expected["name"] = json!("Edited subscription");
    let reread = parse_profile(&output).unwrap();
    assert_eq!(reread.raw, expected);
    assert_eq!(reread.value, profile.value);

    let mut meta = parse_meta(&serde_json::to_vec(&wire["meta"]).unwrap()).unwrap();
    let strategy = &meta.value.android.apps_strategies[0];
    assert_eq!(
        meta.value.android.active_apps_strategy.as_deref(),
        Some(strategy.uuid.as_str())
    );
    assert_eq!(strategy.mode, "RejectSelected");
    meta.value.profile_usage[0].download = 42;
    let output = encode_against(&meta.value, &meta.raw).unwrap();
    let mut expected = wire["meta"].clone();
    expected["profileUsage"][0]["download"] = json!(42);
    let reread = parse_meta(&output).unwrap();
    assert_eq!(reread.raw, expected);
    assert_eq!(reread.value, meta.value);
}

#[test]
fn reexport_keeps_existing_base64_spelling_when_bytes_match() {
    let original = ProfileFile {
        path: "config.yaml".into(),
        content_base64: "e3\n0\r\n".into(),
    };
    assert_eq!(decode_file_content(&original.content_base64).unwrap(), b"{}");
    assert_eq!(
        ProfileFile::from_bytes("config.yaml".into(), b"{}", Some(&original)),
        original
    );
    assert_eq!(
        ProfileFile::from_bytes("config.yaml".into(), b"changed", Some(&original)).content_base64,
        "Y2hhbmdlZA=="
    );
}

#[test]
fn asset_escape_and_service_provider_seed_are_rejected() {
    let mut p = parse_profile(
        br#"{"kind":"clash-meta-profile","version":1,"uuid":"a","name":"File","type":"File","files":[{"path":"config.yaml","contentBase64":"YQ=="},{"path":"providers/cache.yaml","contentBase64":"Yg=="}]}"#,
    )
    .unwrap()
    .value;
    p.files[0].content_base64 = base64::prelude::BASE64_STANDARD.encode("proxy-providers:\n  cache:\n    type: http\n    url: https://example.test/provider\n    path: providers/cache.yaml\n");
    assert_eq!(
        apply_support(&p, true),
        Err(DeferredReason::ServiceProviderSeedUnavailable)
    );
    for path in [
        "../config.yaml",
        "providers/../../secret",
        "/config.yaml",
        "providers\\..\\secret",
        "C:/secret",
    ] {
        assert!(safe_asset_path(path).is_err());
    }
}

#[path = "tests_http.rs"]
mod http;
