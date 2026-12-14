use serde_json::Value;
use srs_core::{
    ReceiveRadio, Reception, frequency_matches, match_radio, mids_channel_frequency_hz,
};
use srs_protocol::voice::{Frequency, Modulation};

#[test]
fn independent_upstream_matcher_cases() {
    let cases: Value = serde_json::from_str(include_str!(
        "../../srs-protocol/tests/fixtures/radio-matching.json"
    ))
    .unwrap();
    for case in cases.as_array().unwrap() {
        let u = |v: &Value| v.as_u64().unwrap();
        let radios: Vec<_> = case["radios"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| ReceiveRadio {
                frequency_hz: r["hz"].as_f64().unwrap(),
                guard_hz: r["guard"].as_f64().unwrap(),
                modulation: Modulation(u(&r["modulation"]) as u8),
                encryption_key: r["key"].as_u64().map(|n| n as u8),
                retransmit: false,
                intercom_unit_id: u(&r["intercom"]) as u32,
                model: String::new(),
                simul: false,
                rx_only: false,
            })
            .collect();
        let incoming = Frequency {
            hz: case["hz"].as_f64().unwrap(),
            modulation: Modulation(u(&case["modulation"]) as u8),
            encryption: u(&case["key"]) as u8,
        };
        let blocked = case["blocked"]
            .as_array()
            .unwrap()
            .iter()
            .fold(0, |b, slot| b | (1 << u(slot)));
        let actual = match_radio(
            &radios,
            u(&case["local"]) as u32,
            incoming,
            u(&case["sender"]) as u32,
            case["strict"].as_bool().unwrap(),
            blocked,
        );
        let expected = &case["expected"];
        let mut expected = (!expected.is_null()).then(|| Reception {
            radio: u(&expected["radio"]) as usize,
            secondary: expected["secondary"].as_bool().unwrap(),
            decryptable: expected["decryptable"].as_bool().unwrap(),
            encrypted: u(&case["key"]) != 0,
            los_loss: 0.0,
            power_strength: 0.0,
            no_audio_effects: false,
            frequency_hz: case["hz"].as_f64().unwrap(),
            modulation: Modulation(u(&case["modulation"]) as u8),
        });
        if case["name"] == "guard-fallback-inherited-key" {
            assert!(
                expected.as_ref().unwrap().decryptable,
                "reference bug changed; review correction"
            );
            expected.as_mut().unwrap().decryptable = false;
        }
        assert_eq!(actual, expected, "case {}", case["name"]);
    }
}
#[test]
fn invalid_frequencies_never_match() {
    for invalid in [f64::NAN, f64::INFINITY, -1.0] {
        assert!(!frequency_matches(invalid, invalid));
    }
}

#[test]
fn gis_helpers_match_upstream_radio_calculator() {
    use srs_core::{distance_m, friis_max_range_m, position_valid, signal_strength};
    assert!(position_valid([51.5, -0.12, 100.0]));
    assert!(!position_valid([0.0, -0.12, 0.0]));
    assert!(!position_valid([51.5, 0.0, 0.0]));
    assert!(!position_valid([91.0, 1.0, 0.0]));
    assert!(!position_valid([f64::NAN, 1.0, 0.0]));
    // Same meridian shortcut: altitude-only distance.
    assert_eq!(distance_m([10.0, 20.0, 100.0], [10.0, 20.0, 350.0]), 250.0);
    // One degree of latitude ≈ 111.2 km (both axes differ slightly so
    // the equal-coordinate altitude shortcut does not trigger).
    let equator = distance_m([0.0, 0.0, 0.0], [1.0, 0.001, 0.0]);
    assert!((111_000.0..111_400.0).contains(&equator), "{equator}");
    // Friis max range at 251 MHz ≈ 378 km (upstream magic constant).
    let max = friis_max_range_m(251e6);
    assert!((370_000.0..386_000.0).contains(&max), "{max}");
    assert_eq!(friis_max_range_m(0.0), 0.0);
    let strength = signal_strength([51.0, 0.0, 0.0], [52.0, 1.0, 0.0], 251e6);
    assert!(strength > 0.0 && strength < 1.0, "{strength}");
    assert_eq!(
        signal_strength([0.0, 0.0, 0.0], [1.0, 0.001, 0.0], 251e6),
        equator / max
    );
}

#[test]
fn mids_channel_frequency_matches_link16_plan() {
    // Upstream RadioCalculator.Link16 at d01f540c: 1030.0 MHz base,
    // 0.1 MHz steps, channel clamped 0..=127.
    assert_eq!(mids_channel_frequency_hz(0), 1030.0e6);
    assert_eq!(mids_channel_frequency_hz(1), 1030.1e6);
    assert_eq!(mids_channel_frequency_hz(51), 1035.1e6);
    assert_eq!(mids_channel_frequency_hz(-3), 1030.0e6, "clamped low");
    assert_eq!(
        mids_channel_frequency_hz(999),
        1030.0e6 + 127.0 * 0.1e6,
        "clamped high"
    );
}
