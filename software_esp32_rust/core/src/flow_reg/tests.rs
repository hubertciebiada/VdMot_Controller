//! The flow regulator (Rust 2.2.16): the reading as the camera publishes it, the settings with
//! their blob and JSON forms, the topics of the cameras and the step.

use std::string::String;
use std::vec::Vec;

use super::*;
use crate::flow_layer::FlowPoint;

// ================================================================ the reading

fn read(json: &str) -> Option<Reading> {
    parse_reading(json.as_bytes())
}

#[test]
fn a_reading_is_the_flow_in_ml_per_min_past_the_scale_or_no_number() {
    // As flow-monitor publishes it: the members in the order of their names.
    assert_eq!(
        read(concat!(
            r#"{"lpm":1.25,"n":1,"reasons":[],"spread":0.012,"status":"ok","#,
            r#""t":"2026-11-29T11:46:00Z"}"#
        )),
        Some(Reading::Flow(1250))
    );
    assert_eq!(
        read(concat!(
            r#"{"lpm":null,"n":0,"reasons":["over_scale"],"spread":null,"status":"over","#,
            r#""t":null}"#
        )),
        Some(Reading::Over)
    );
    assert_eq!(
        read(r#"{"lpm":null,"n":0,"reasons":["no_float"],"spread":null,"status":"bad","t":null}"#),
        Some(Reading::Bad)
    );
    // A suspect reading still has its number.
    assert_eq!(
        read(r#"{"lpm":0.0,"n":3,"reasons":["spread"],"spread":0.2,"status":"suspect","t":"x"}"#),
        Some(Reading::Flow(0))
    );
    // Any order, any member alone.
    assert_eq!(
        read(r#"{"status":"ok","lpm":2.7}"#),
        Some(Reading::Flow(2700))
    );
    assert_eq!(read(r#"{"lpm":2.7}"#), Some(Reading::Flow(2700)));
    assert_eq!(read(r#"{"status":"over"}"#), Some(Reading::Over));
    assert_eq!(read(r#"{"status":"bad"}"#), Some(Reading::Bad));
    // The status decides before the number: past the scale and bad have none that counts.
    assert_eq!(read(r#"{"lpm":2.7,"status":"over"}"#), Some(Reading::Over));
    assert_eq!(read(r#"{"lpm":2.7,"status":"bad"}"#), Some(Reading::Bad));
    // No number without such a status: no reading of the flow.
    assert_eq!(read(r#"{"lpm":null,"status":"ok"}"#), Some(Reading::Bad));
    assert_eq!(read(r#"{"lpm":null}"#), Some(Reading::Bad));
    assert_eq!(read(r#"{"status":"ok"}"#), Some(Reading::Bad));
    // The last of two members of a name counts.
    assert_eq!(read(r#"{"lpm":1,"lpm":2}"#), Some(Reading::Flow(2000)));
    assert_eq!(
        read(r#"{"status":"over","status":"ok","lpm":2}"#),
        Some(Reading::Flow(2000))
    );
}

#[test]
fn the_flow_is_rounded_to_ml_per_min_and_ends_at_65_535() {
    for (text, ml) in [
        ("0", 0),
        ("0.0", 0),
        ("1", 1000),
        ("1.", 1000),
        ("1.2", 1200),
        ("1.25", 1250),
        ("1.257", 1257),
        ("1.2494", 1249),
        ("1.2495", 1250),
        ("1.24949999", 1249),
        ("1.2345678", 1235),
        ("0.0004", 0),
        ("0.0005", 1),
        ("12.5", 12500),
        ("65.535", 65535),
        ("65.5354", 65535),
        ("65.5355", 65535),
        ("65.536", 65535),
        ("70", 65535),
        ("99999999999999999999", 65535),
        ("007.5", 7500),
    ] {
        let json = std::format!(r#"{{"lpm":{text},"status":"ok"}}"#);
        assert_eq!(read(&json), Some(Reading::Flow(ml)), "{text}");
    }
}

#[test]
fn the_other_members_of_a_reading_are_skipped_whatever_they_hold() {
    for json in [
        r#" { "lpm" : 0.5 , "status" : "ok" } "#,
        "\t{\n\"lpm\"\r:\n0.5\t}\r\n",
        r#"{"a":[1,2,{"b":"]"}],"lpm":0.5}"#,
        r#"{"a":{"b":{"c":[]}},"lpm":0.5}"#,
        r#"{"a":"},{","lpm":0.5}"#,
        r#"{"a":"x\"y","lpm":0.5}"#,
        r#"{"a":"x\\","lpm":0.5}"#,
        r#"{"a":true,"b":null,"c":-1.5e3,"lpm":0.5}"#,
        r#"{"lpm":0.5,"a":["x","y"]}"#,
        r#"{"lpm":0.5,"a":[[1],[2]]  }"#,
        r#"{"lpm":0.5}trailing"#,
        r#"{"a":"lpm","lpm":0.5}"#,
    ] {
        assert_eq!(read(json), Some(Reading::Flow(500)), "{json}");
    }
}

#[test]
fn what_is_no_reading_is_none() {
    for json in [
        "",
        " ",
        "[]",
        "null",
        "1.25",
        "{",
        "{}",
        r#"{"x":1}"#,
        r#"{"x":1,"y":"over"}"#,
        r#"{lpm:1}"#,
        r#"{"lpm"}"#,
        r#"{"lpm" 1}"#,
        r#"{"lpm":}"#,
        r#"{"lpm":-1}"#,
        r#"{"lpm":.5}"#,
        r#"{"lpm":"1.25"}"#,
        r#"{"lpm":true}"#,
        r#"{"lpm":1e3}"#,
        r#"{"lpm":1.2.3}"#,
        r#"{"lpm":nul}"#,
        r#"{"lpm":1"#,
        r#"{"lpm":1,"#,
        r#"{"lpm":1,}"#,
        r#"{"lpm":1 "status":"ok"}"#,
        r#"{"lpm":1;"status":"ok"}"#,
        r#"{"status":5}"#,
        r#"{"status":ok}"#,
        r#"{"status":"ok}"#,
        r#"{"status":"ok\"}"#,
        r#"{"lpm":1,"a":"x}"#,
        r#"{"lpm":1,"a":[1,2}"#,
        r#"{"lpm":1,"a":[1,2"#,
        r#"{"a":]"#,
        r#"{"lpm":1,"a":"x\"#,
    ] {
        assert_eq!(read(json), None, "{json}");
    }
    // A closing bracket where a value should be ends the object at once: what came before
    // counts (nothing checks the rest of a document the camera wrote).
    assert_eq!(read(r#"{"lpm":1,"a":}"#), Some(Reading::Flow(1000)));
}

// ================================================================ settings

#[test]
fn the_default_settings_are_off_and_valid() {
    let p = RegParams::default();
    assert_eq!(p, RegParams::DEFAULT);
    assert!(!p.enabled);
    assert_eq!((p.gain_pct, p.deadband_ml), (60, 100));
    assert_eq!((p.min_step, p.max_step, p.play), (10, 80, 30));
    assert_eq!((p.settle_s, p.stale_s), (45, 180));
    assert_eq!((p.park, p.top), (75, 100));
    assert_eq!(validate_reg_params(&p), Ok(()));
    assert_eq!((REG_GAIN_MIN, REG_GAIN_MAX), (10, 100));
    assert_eq!(REG_DEADBAND_MAX_ML, 1000);
    assert_eq!(REG_STEP_MAX, 1000);
    assert_eq!((REG_SETTLE_MAX_S, REG_STALE_MAX_S), (600, 3600));
}

#[test]
fn validation_every_rule_with_its_error() {
    let d = RegParams::DEFAULT;
    let ok = |p: RegParams| validate_reg_params(&p);
    for (p, res) in [
        (RegParams { gain_pct: 9, ..d }, Err(FlowError::RegGain)),
        (RegParams { gain_pct: 10, ..d }, Ok(())),
        (RegParams { gain_pct: 100, ..d }, Ok(())),
        (RegParams { gain_pct: 101, ..d }, Err(FlowError::RegGain)),
        (
            RegParams {
                deadband_ml: 0,
                ..d
            },
            Ok(()),
        ),
        (
            RegParams {
                deadband_ml: 1000,
                ..d
            },
            Ok(()),
        ),
        (
            RegParams {
                deadband_ml: 1001,
                ..d
            },
            Err(FlowError::RegDeadband),
        ),
        (RegParams { min_step: 0, ..d }, Err(FlowError::RegMinStep)),
        (RegParams { min_step: 1, ..d }, Ok(())),
        (RegParams { min_step: 80, ..d }, Ok(())),
        (RegParams { min_step: 81, ..d }, Err(FlowError::RegMaxStep)),
        (
            RegParams {
                min_step: 1000,
                max_step: 1000,
                ..d
            },
            Ok(()),
        ),
        (
            RegParams {
                min_step: 1001,
                max_step: 1001,
                ..d
            },
            Err(FlowError::RegMinStep),
        ),
        (RegParams { max_step: 9, ..d }, Err(FlowError::RegMaxStep)),
        (RegParams { max_step: 10, ..d }, Ok(())),
        (
            RegParams {
                max_step: 1001,
                ..d
            },
            Err(FlowError::RegMaxStep),
        ),
        (RegParams { play: 0, ..d }, Ok(())),
        (RegParams { play: 1000, ..d }, Ok(())),
        (RegParams { play: 1001, ..d }, Err(FlowError::RegPlay)),
        (RegParams { settle_s: 0, ..d }, Ok(())),
        (
            RegParams {
                settle_s: 600,
                stale_s: 601,
                ..d
            },
            Ok(()),
        ),
        (
            RegParams {
                settle_s: 601,
                stale_s: 700,
                ..d
            },
            Err(FlowError::RegSettle),
        ),
        (RegParams { stale_s: 45, ..d }, Err(FlowError::RegStale)),
        (RegParams { stale_s: 46, ..d }, Ok(())),
        (RegParams { stale_s: 3600, ..d }, Ok(())),
        (RegParams { stale_s: 3601, ..d }, Err(FlowError::RegStale)),
        (RegParams { park: 0, ..d }, Ok(())),
        (RegParams { park: 1000, ..d }, Ok(())),
        (RegParams { park: 1001, ..d }, Err(FlowError::RegPark)),
        (RegParams { top: 0, ..d }, Ok(())),
        (RegParams { top: 1000, ..d }, Ok(())),
        (RegParams { top: 1001, ..d }, Err(FlowError::RegTop)),
    ] {
        assert_eq!(ok(p), res, "{p:?}");
    }
}

/// Settings with every member another value.
fn odd() -> RegParams {
    RegParams {
        enabled: true,
        gain_pct: 35,
        deadband_ml: 0x0102,
        min_step: 0x0304 - 0x0300,
        max_step: 0x0105,
        play: 0x0206,
        settle_s: 0x0107,
        stale_s: 0x0208,
        park: 0x0309,
        top: 0x010A,
    }
}

fn fix_crc(b: &mut [u8]) {
    let at = b.len() - 4;
    let sum = crc32(&b[..at], 0);
    b[at..].copy_from_slice(&sum.to_le_bytes());
}

#[test]
fn the_blob_of_the_settings_round_trip_and_rejections() {
    assert_eq!(REG_BLOB_SIZE, 28);
    let mut b = [0xAAu8; REG_BLOB_SIZE];
    encode_reg_params(&odd(), &mut b);
    assert_eq!(
        b[..24],
        [
            b'V', b'D', b'M', b'R', 1, 1, 35, 0, // head
            0x02, 0x01, 0x04, 0x00, 0x05, 0x01, 0x06, 0x02, // dead band, steps, play
            0x07, 0x01, 0x08, 0x02, 0x09, 0x03, 0x0A, 0x01, // settle, stale, park, top
        ]
    );
    assert_eq!(b[24..], crc32(&b[..24], 0).to_le_bytes());
    assert_eq!(decode_reg_params(&b), Some(odd()));
    let mut d = [0u8; REG_BLOB_SIZE];
    encode_reg_params(&RegParams::DEFAULT, &mut d);
    assert_eq!(d[5], 0);
    assert_eq!(decode_reg_params(&d), Some(RegParams::DEFAULT));
    // The byte after the gain is not read.
    let mut pad = b;
    pad[7] = 9;
    fix_crc(&mut pad);
    assert_eq!(decode_reg_params(&pad), Some(odd()));
    // Another length.
    assert_eq!(decode_reg_params(&b[..27]), None);
    assert_eq!(decode_reg_params(&[b.as_slice(), &[0]].concat()), None);
    assert_eq!(decode_reg_params(&[]), None);
    // Any byte changed: the CRC.
    for i in 0..REG_BLOB_SIZE {
        let mut bad = b;
        bad[i] ^= 1;
        assert_eq!(decode_reg_params(&bad), None, "byte {i}");
    }
    // A good CRC over a bad magic, version or flag, or over values the rules refuse.
    for (i, v) in [
        (0, b'X'),
        (1, b'X'),
        (2, b'X'),
        (3, b'X'),
        (4, 2),
        (4, 0),
        (5, 2),
        (6, 9),
    ] {
        let mut bad = b;
        bad[i] = v;
        fix_crc(&mut bad);
        assert_eq!(decode_reg_params(&bad), None, "byte {i}");
    }
    let mut bad = b;
    bad[10] = 0; // the smallest step 0
    fix_crc(&mut bad);
    assert_eq!(decode_reg_params(&bad), None);
}

fn json_of(p: &RegParams) -> String {
    let mut buf = [0u8; 256];
    let mut jw = JsonWriter::new(&mut buf);
    jw.begin_object();
    write_reg_params_members(&mut jw, p);
    jw.end_object();
    assert!(jw.ok());
    String::from_utf8(jw.as_bytes().to_vec()).expect("ASCII")
}

fn patched(p: &RegParams, body: &str) -> Result<RegParams, FlowError> {
    let mut out = *p;
    let res = patch_reg_params_json(&mut out, body.as_bytes());
    if res.is_err() {
        assert_eq!(out, *p, "left as it was: {body}");
    }
    res.map(|()| out)
}

#[test]
fn json_of_the_settings_and_the_patch_round_trip() {
    assert_eq!(
        json_of(&RegParams::DEFAULT),
        concat!(
            r#"{"enabled":false,"gainPct":60,"deadbandLpm":0.100,"minStep":10,"maxStep":80,"#,
            r#""playCounts":30,"settleS":45,"staleS":180,"parkCounts":75,"topCounts":100}"#
        )
    );
    assert_eq!(
        json_of(&odd()),
        concat!(
            r#"{"enabled":true,"gainPct":35,"deadbandLpm":0.258,"minStep":4,"maxStep":261,"#,
            r#""playCounts":518,"settleS":263,"staleS":520,"parkCounts":777,"topCounts":266}"#
        )
    );
    // What it writes it reads.
    let d = RegParams::DEFAULT;
    assert_eq!(patched(&d, &json_of(&odd())), Ok(odd()));
    assert_eq!(patched(&odd(), &json_of(&d)), Ok(d));
    // Members that are absent keep their values; each member alone.
    assert_eq!(patched(&odd(), "{}"), Ok(odd()));
    assert_eq!(patched(&odd(), " { } "), Ok(odd()));
    for (body, want) in [
        (r#"{"enabled":true}"#, RegParams { enabled: true, ..d }),
        (r#"{"gainPct":100}"#, RegParams { gain_pct: 100, ..d }),
        (r#"{"gainPct":10.000}"#, RegParams { gain_pct: 10, ..d }),
        (
            r#"{"deadbandLpm":0}"#,
            RegParams {
                deadband_ml: 0,
                ..d
            },
        ),
        (
            r#"{"deadbandLpm":0.05}"#,
            RegParams {
                deadband_ml: 50,
                ..d
            },
        ),
        (
            r#"{"deadbandLpm":1}"#,
            RegParams {
                deadband_ml: 1000,
                ..d
            },
        ),
        (r#"{"minStep":1}"#, RegParams { min_step: 1, ..d }),
        (
            r#"{"maxStep":1000}"#,
            RegParams {
                max_step: 1000,
                ..d
            },
        ),
        (r#"{"playCounts":0}"#, RegParams { play: 0, ..d }),
        (r#"{"settleS":0}"#, RegParams { settle_s: 0, ..d }),
        (r#"{"staleS":3600}"#, RegParams { stale_s: 3600, ..d }),
        (r#"{"parkCounts":1000}"#, RegParams { park: 1000, ..d }),
        (r#"{"topCounts":0}"#, RegParams { top: 0, ..d }),
        (
            " {\t\"minStep\" :\n5 ,\r\"maxStep\": 6 } \n",
            RegParams {
                min_step: 5,
                max_step: 6,
                ..d
            },
        ),
    ] {
        assert_eq!(patched(&d, body), Ok(want), "{body}");
    }
    // The rules apply to the result, not to each member: the two steps in either order.
    assert_eq!(
        patched(&d, r#"{"maxStep":5,"minStep":5}"#).map(|p| (p.min_step, p.max_step)),
        Ok((5, 5))
    );
}

#[test]
fn json_patch_refusals_leave_the_settings_alone() {
    let d = RegParams::DEFAULT;
    for (body, err) in [
        ("", FlowError::Malformed),
        ("[]", FlowError::Malformed),
        ("{", FlowError::Malformed),
        (r#"{"gainPct"}"#, FlowError::Malformed),
        (r#"{"gainPct":50"#, FlowError::Malformed),
        (r#"{"gainPct":50,}"#, FlowError::Malformed),
        (r#"{"gainPct":50}x"#, FlowError::Malformed),
        (r#"{"gain":50}"#, FlowError::UnknownKey),
        (r#"{"gainpct":50}"#, FlowError::UnknownKey),
        (r#"{"topic":"x"}"#, FlowError::UnknownKey),
        (r#"{"enabled":1}"#, FlowError::RegEnabled),
        (r#"{"enabled":"true"}"#, FlowError::RegEnabled),
        (r#"{"gainPct":"50"}"#, FlowError::RegGain),
        (r#"{"gainPct":50.5}"#, FlowError::RegGain),
        (r#"{"gainPct":9}"#, FlowError::RegGain),
        (r#"{"gainPct":256}"#, FlowError::RegGain),
        (r#"{"gainPct":65546}"#, FlowError::RegGain),
        (r#"{"gainPct":-50}"#, FlowError::RegGain),
        (r#"{"deadbandLpm":true}"#, FlowError::RegDeadband),
        (r#"{"deadbandLpm":-0.001}"#, FlowError::RegDeadband),
        (r#"{"deadbandLpm":1.001}"#, FlowError::RegDeadband),
        (r#"{"deadbandLpm":65.536}"#, FlowError::RegDeadband),
        (r#"{"deadbandLpm":0.0001}"#, FlowError::RegDeadband),
        (r#"{"minStep":0}"#, FlowError::RegMinStep),
        (r#"{"minStep":1.5}"#, FlowError::RegMinStep),
        (r#"{"minStep":65536}"#, FlowError::RegMinStep),
        (r#"{"minStep":-1}"#, FlowError::RegMinStep),
        (r#"{"maxStep":9}"#, FlowError::RegMaxStep),
        (r#"{"maxStep":1001}"#, FlowError::RegMaxStep),
        (r#"{"maxStep":null}"#, FlowError::RegMaxStep),
        (r#"{"playCounts":1001}"#, FlowError::RegPlay),
        (r#"{"playCounts":0.5}"#, FlowError::RegPlay),
        (r#"{"settleS":601}"#, FlowError::RegSettle),
        (r#"{"settleS":180}"#, FlowError::RegStale),
        (r#"{"staleS":45}"#, FlowError::RegStale),
        (r#"{"staleS":3601}"#, FlowError::RegStale),
        (r#"{"staleS":"x"}"#, FlowError::RegStale),
        (r#"{"parkCounts":1001}"#, FlowError::RegPark),
        (r#"{"parkCounts":1e2}"#, FlowError::RegPark),
        (r#"{"topCounts":1001}"#, FlowError::RegTop),
        (r#"{"topCounts":[]}"#, FlowError::RegTop),
        // a good member before a bad one changes nothing
        (r#"{"enabled":true,"gainPct":5}"#, FlowError::RegGain),
    ] {
        assert_eq!(patched(&d, body), Err(err), "{body}");
    }
}

// ================================================================ camera topics

#[test]
fn a_camera_topic_is_one_plain_topic_of_at_most_95_bytes() {
    fn ok(body: &str) -> Result<&[u8], FlowError> {
        parse_camera_topic_json(body.as_bytes())
    }
    assert_eq!(CAMERA_TOPIC_MAX, 95);
    assert_eq!(
        ok(r#"{"topic":"fm/rotameters/3/flow"}"#),
        Ok(&b"fm/rotameters/3/flow"[..])
    );
    assert_eq!(ok(" {\n\"topic\" :\t\"a b\" } "), Ok(&b"a b"[..]));
    assert_eq!(ok(r#"{"topic":""}"#), Ok(&b""[..]));
    let long = "t".repeat(95);
    let body = std::format!(r#"{{"topic":"{long}"}}"#);
    assert_eq!(ok(&body), Ok(long.as_bytes()));
    let body = std::format!(r#"{{"topic":"{long}t"}}"#);
    assert_eq!(ok(&body), Err(FlowError::CameraTopic));
    for (body, err) in [
        ("", FlowError::Malformed),
        ("{", FlowError::Malformed),
        (r#"{"topic":"a"}x"#, FlowError::Malformed),
        (r#"{"topic":"a",}"#, FlowError::Malformed),
        ("{}", FlowError::CameraTopic),
        (r#"{"topic":5}"#, FlowError::CameraTopic),
        (r#"{"topic":null}"#, FlowError::CameraTopic),
        (r#"{"topic":"a/+/flow"}"#, FlowError::CameraTopic),
        (r#"{"topic":"a/#"}"#, FlowError::CameraTopic),
        (r#"{"topic":"a\\b"}"#, FlowError::CameraTopic),
        (r#"{"topic":"a\"b"}"#, FlowError::CameraTopic),
        (r#"{"Topic":"a"}"#, FlowError::UnknownKey),
        (r#"{"topic":"a","x":1}"#, FlowError::UnknownKey),
    ] {
        assert_eq!(ok(body), Err(err), "{body}");
    }
    // The last of two counts.
    assert_eq!(ok(r#"{"topic":"a","topic":"b"}"#), Ok(&b"b"[..]));
}

#[test]
fn the_topics_of_the_cameras_one_per_valve() {
    let mut t = CameraTopics::default();
    assert_eq!(t, CameraTopics::NONE);
    for v in 0..13 {
        assert_eq!(t.get(v), b"");
    }
    assert_eq!(t.valves_of(b""), 0);
    assert_eq!(t.valves_of(b"fm/rotameters/1/flow"), 0);
    assert!(t.set(0, b"fm/rotameters/1/flow"));
    assert!(t.set(11, b"fm/rotameters/7/flow"));
    assert!(t.set(5, b"fm/rotameters/1/flow"));
    assert_eq!(t.get(0), b"fm/rotameters/1/flow");
    assert_eq!(t.get(11), b"fm/rotameters/7/flow");
    assert_eq!(t.get(1), b"");
    // One topic, two valves: both.
    assert_eq!(t.valves_of(b"fm/rotameters/1/flow"), 0x021);
    assert_eq!(t.valves_of(b"fm/rotameters/7/flow"), 0x800);
    assert_eq!(t.valves_of(b"fm/rotameters/7/flo"), 0);
    assert_eq!(t.valves_of(b"fm/rotameters/7/flow/x"), 0);
    // Valves without a topic are none of an empty one.
    assert_eq!(t.valves_of(b""), 0);
    // A shorter topic replaces a longer one whole; an empty one removes it.
    assert!(t.set(0, b"a"));
    assert_eq!(t.get(0), b"a");
    assert_eq!(t.valves_of(b"fm/rotameters/1/flow"), 0x020);
    assert!(t.set(5, b""));
    assert_eq!(t.get(5), b"");
    assert_eq!(t.valves_of(b"fm/rotameters/1/flow"), 0);
    // Refused: no such valve, too long, a wildcard. The topic stays.
    let before = t.clone();
    assert!(!t.set(12, b"a"));
    assert!(!t.set(0, &[b'x'; 96]));
    assert!(!t.set(0, b"a/+"));
    assert!(!t.set(0, b"#"));
    assert!(!t.set(0, b"a\\b"));
    assert_eq!(t, before);
    assert!(t.set(0, &[b'x'; 95]));
    assert_eq!(t.get(0), [b'x'; 95]);
}

/// The topics of a blob, decoded over a table that holds other topics: a good blob replaces
/// every one of them, a bad one leaves the table as it was (None).
fn decoded(data: &[u8]) -> Option<CameraTopics> {
    let mut before = CameraTopics::NONE;
    for v in 0..12 {
        assert!(before.set(v, b"old/topic"));
    }
    let mut t = before.clone();
    if decode_camera_topics(data, &mut t) {
        Some(t)
    } else {
        assert_eq!(t, before);
        None
    }
}

#[test]
fn the_blob_of_the_topics_round_trip_and_rejections() {
    assert_eq!(CAMERA_BLOB_MAX, 6 + 12 + 12 * 95 + 4);
    let mut out = [0xAAu8; CAMERA_BLOB_MAX];
    // No topic: the head, twelve lengths of 0, the CRC.
    let n = encode_camera_topics(&CameraTopics::NONE, &mut out);
    assert_eq!(n, 22);
    assert_eq!(out[..6], [b'V', b'D', b'M', b'C', 1, 12]);
    assert_eq!(out[6..18], [0; 12]);
    assert_eq!(out[18..22], crc32(&out[..18], 0).to_le_bytes());
    assert_eq!(decoded(&out[..n]), Some(CameraTopics::NONE));
    let mut t = CameraTopics::NONE;
    assert!(t.set(1, b"ab"));
    assert!(t.set(11, b"xyz"));
    let n = encode_camera_topics(&t, &mut out);
    assert_eq!(n, 27);
    assert_eq!(out[6..18], [0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]);
    assert_eq!(&out[18..23], b"abxyz");
    assert_eq!(out[23..27], crc32(&out[..23], 0).to_le_bytes());
    assert_eq!(decoded(&out[..n]), Some(t.clone()));
    // Every valve with the longest topic.
    let mut full = CameraTopics::NONE;
    for v in 0..12u8 {
        assert!(full.set(v, &[b'a' + v; 95]));
    }
    let mut big = [0u8; CAMERA_BLOB_MAX];
    assert_eq!(encode_camera_topics(&full, &mut big), CAMERA_BLOB_MAX);
    assert_eq!(decoded(&big), Some(full));
    // Rejections: too short for a CRC, a changed byte, a good CRC over a bad head.
    let blob: Vec<u8> = out[..n].to_vec();
    for len in 0..n {
        assert_eq!(decoded(&blob[..len]), None, "length {len}");
    }
    for i in 0..n {
        let mut bad = blob.clone();
        bad[i] ^= 1;
        assert_eq!(decoded(&bad), None, "byte {i}");
    }
    for (i, v) in [(0, b'X'), (3, b'X'), (4, 2), (5, 11)] {
        let mut bad = blob.clone();
        bad[i] = v;
        fix_crc(&mut bad);
        assert_eq!(decoded(&bad), None, "byte {i}");
    }
    // Lengths that do not fit the topics: one byte too many, one too few, one over the limit.
    let mut bad = blob.clone();
    bad[17] = 4;
    fix_crc(&mut bad);
    assert_eq!(decoded(&bad), None);
    let mut bad = blob.clone();
    bad[17] = 2;
    fix_crc(&mut bad);
    assert_eq!(decoded(&bad), None);
    let mut long = blob[..6].to_vec();
    long.extend_from_slice(&[96, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    long.extend_from_slice(&[b'x'; 96]);
    long.extend_from_slice(&[0; 4]);
    fix_crc(&mut long);
    assert_eq!(decoded(&long), None);
    // A topic the rules refuse.
    let mut bad = blob.clone();
    bad[18] = b'#';
    fix_crc(&mut bad);
    assert_eq!(decoded(&bad), None);
    // A head cut before the lengths, with a good CRC.
    let mut cut = blob[..10].to_vec();
    cut.extend_from_slice(&[0; 4]);
    fix_crc(&mut cut);
    assert_eq!(decoded(&cut), None);
    let mut cut = blob[..3].to_vec();
    cut.extend_from_slice(&[0; 4]);
    fix_crc(&mut cut);
    assert_eq!(decoded(&cut), None);
}

// ================================================================ the step

/// The curve of the flow layer's tests: no flow up to 630 pulses, 0.3 l/min at 760, 1.0 at 888,
/// 2.3 at 1070, 2.6 (qmax) at 1180; the floor at 655.
fn curve() -> FlowConfig {
    let mut c = FlowConfig {
        enabled: true,
        count: 5,
        qmax_ml: 2600,
        stroke_counts: 2400,
        floor_counts: 655,
        ..FlowConfig::DEFAULT
    };
    for (p, (counts, flow_ml)) in c.points.iter_mut().zip([
        (630, 0),
        (760, 300),
        (888, 1000),
        (1070, 2300),
        (1180, 2600),
    ]) {
        *p = FlowPoint { counts, flow_ml };
    }
    c
}

#[test]
fn the_park_position_and_the_top_of_a_valve() {
    let c = curve();
    let d = RegParams::DEFAULT;
    assert_eq!(park_counts(&c, &d), 580);
    assert_eq!(park_counts(&c, &RegParams { park: 0, ..d }), 655);
    assert_eq!(park_counts(&c, &RegParams { park: 655, ..d }), 0);
    assert_eq!(park_counts(&c, &RegParams { park: 656, ..d }), 0);
    let no_floor = FlowConfig {
        floor_counts: 0,
        ..c
    };
    assert_eq!(park_counts(&no_floor, &d), 0);
    assert_eq!(top_counts(&c, &d), 1280);
    assert_eq!(top_counts(&c, &RegParams { top: 0, ..d }), 1180);
    // qmax below the top of the curve: its position counts.
    let capped = FlowConfig { qmax_ml: 1000, ..c };
    assert_eq!(top_counts(&capped, &d), 988);
    // The end of the range.
    let mut high = c;
    high.points[4].counts = 9950;
    assert_eq!(top_counts(&high, &d), 10000);
    assert_eq!(top_counts(&high, &RegParams { top: 50, ..d }), 10000);
    assert_eq!(top_counts(&high, &RegParams { top: 49, ..d }), 9999);
}

/// A step at a target of `target_ml` from `reading`, the valve believed at `est` after an
/// opening move.
fn step(target_ml: u16, reading: Reading, est: u16, st: &mut RegState) -> RegOutput {
    regulate(
        &RegInput {
            cfg: &curve(),
            params: &RegParams::DEFAULT,
            target_ml,
            reading,
            est,
            last_dir: 1,
            supply: false,
            probe: false,
        },
        st,
    )
}

#[test]
fn a_frame_without_a_number_changes_nothing_not_even_the_state() {
    let before = RegState {
        new_target: true,
        flips: 3,
        flowed: true,
    };
    let mut st = before;
    assert_eq!(
        step(1000, Reading::Bad, 888, &mut st),
        RegOutput { est: 888, step: 0 }
    );
    assert_eq!(st, before);
    // An est outside the range is not touched either.
    assert_eq!(step(1000, Reading::Bad, 60000, &mut st).est, 60000);
}

#[test]
fn the_first_step_to_a_new_target_is_the_whole_way_and_is_used_up_by_any_reading() {
    let mut st = RegState {
        new_target: true,
        ..RegState::default()
    };
    // 0.7 l/min is at 833: 195 pulses to the 1028 of 2.0, past the largest step.
    assert_eq!(
        step(2000, Reading::Flow(700), 888, &mut st),
        RegOutput {
            est: 888,
            step: 195
        }
    );
    assert_eq!(
        st,
        RegState {
            new_target: false,
            flips: 0,
            flowed: true
        }
    );
    // The same reading again: a part, the largest step.
    assert_eq!(step(2000, Reading::Flow(700), 888, &mut st).step, 80);
    // The first step down: the whole way and the play.
    let mut st = RegState {
        new_target: true,
        ..RegState::default()
    };
    assert_eq!(step(300, Reading::Flow(2300), 1070, &mut st).step, -340);
    assert_eq!(st.flips, 1);
    // A reading in the dead band uses the first step up as well.
    let mut st = RegState {
        new_target: true,
        ..RegState::default()
    };
    assert_eq!(step(1000, Reading::Flow(1050), 888, &mut st).step, 0);
    assert!(!st.new_target);
    // And so does one without a flow, which makes no step here: no water, not the one that
    // looks for it.
    let mut st = RegState {
        new_target: true,
        ..RegState::default()
    };
    assert_eq!(step(1000, Reading::Flow(0), 888, &mut st).step, 0);
    assert_eq!(st, RegState::default());
    // A first step shorter than the smallest: the smallest.
    let mut st = RegState {
        new_target: true,
        ..RegState::default()
    };
    assert_eq!(step(1150, Reading::Flow(1000), 888, &mut st).step, 21);
    let mut st = RegState {
        new_target: true,
        ..RegState::default()
    };
    // (both flows above the top of the curve at 2.6 l/min: no pulses between them)
    let mut flat = curve();
    flat.qmax_ml = 5000;
    let out = regulate(
        &RegInput {
            cfg: &flat,
            params: &RegParams::DEFAULT,
            target_ml: 3000,
            reading: Reading::Flow(2700),
            est: 1180,
            last_dir: 1,
            supply: false,
            probe: false,
        },
        &mut st,
    );
    assert_eq!(out.step, 10);
}

#[test]
fn an_opening_step_ends_at_the_top_a_closing_step_has_no_bound() {
    let mut st = RegState::default();
    // The top is 1280: 30 pulses of room, none, and none for a valve believed above it.
    assert_eq!(step(2600, Reading::Flow(301), 1250, &mut st).step, 30);
    assert_eq!(
        step(2600, Reading::Flow(301), 1280, &mut st),
        RegOutput { est: 1280, step: 0 }
    );
    assert_eq!(step(2600, Reading::Flow(301), 1500, &mut st).step, 0);
    // Down from there: as far as the reading says, with the play.
    assert_eq!(step(300, Reading::Flow(2600), 1500, &mut st).step, -110);
    assert_eq!(step(300, Reading::Flow(2600), 0, &mut st).step, -110);
    // The believed position leaves the range of a position only through the caller.
    assert_eq!(step(1000, Reading::Flow(1050), 60000, &mut st).est, 10000);
}

#[test]
fn a_reversal_counts_from_the_last_move_and_none_without_one() {
    let at = |last_dir: i8, ml: u16, st: &mut RegState| {
        regulate(
            &RegInput {
                cfg: &curve(),
                params: &RegParams::DEFAULT,
                target_ml: 1000,
                reading: Reading::Flow(ml),
                est: 888,
                last_dir,
                supply: false,
                probe: false,
            },
            st,
        )
        .step
    };
    let mut st = RegState::default();
    // Up after an opening move, down after a closing one: no play.
    assert_eq!(at(1, 700, &mut st), 33);
    assert_eq!(at(-1, 1300, &mut st), -25);
    assert_eq!(st.flips, 0);
    // Without a move on record neither direction is a reversal.
    assert_eq!(at(0, 700, &mut st), 33);
    assert_eq!(at(0, 1300, &mut st), -25);
    assert_eq!(st.flips, 0);
    // Reversals count up and stop at the end of their type.
    assert_eq!(at(-1, 700, &mut st), 63);
    assert_eq!(st.flips, 1);
    st.flips = u8::MAX;
    assert_eq!(at(1, 1300, &mut st), -42);
    assert_eq!(st.flips, u8::MAX);
    // A step that does not reverse ends the count; a reading without a step leaves it.
    st.flips = 7;
    assert_eq!(at(1, 1050, &mut st), 0);
    assert_eq!(st.flips, 7);
    assert_eq!(at(1, 700, &mut st), 16);
    assert_eq!(st.flips, 0);
}

#[test]
fn a_loop_without_flow_at_a_target_with_one() {
    let at = |supply: bool, probe: bool, est: u16, st: &mut RegState| {
        regulate(
            &RegInput {
                cfg: &curve(),
                params: &RegParams::DEFAULT,
                target_ml: 1000,
                reading: Reading::Flow(0),
                est,
                last_dir: -1,
                supply,
                probe,
            },
            st,
        )
    };
    let mut st = RegState::default();
    // No water and not the valve that looks for it: nothing.
    assert_eq!(
        at(false, false, 888, &mut st),
        RegOutput { est: 888, step: 0 }
    );
    // The valve that looks: the largest step, and the play as it closed last.
    assert_eq!(
        at(false, true, 888, &mut st),
        RegOutput {
            est: 888,
            step: 110
        }
    );
    // Water: the same; the valve is put at the floor (655) only after the loop flowed.
    assert_eq!(at(true, false, 888, &mut st).est, 888);
    st.flowed = true;
    assert_eq!(
        at(true, false, 888, &mut st),
        RegOutput {
            est: 655,
            step: 110
        }
    );
    assert!(!st.flowed);
    // Without water the flag stays for when there is some.
    st.flowed = true;
    assert_eq!(at(false, true, 888, &mut st).est, 888);
    assert!(st.flowed);
    // A closed target: the valve is put at the floor as well, and stays.
    let mut st = RegState {
        flowed: true,
        ..RegState::default()
    };
    let out = regulate(
        &RegInput {
            cfg: &curve(),
            params: &RegParams::DEFAULT,
            target_ml: 0,
            reading: Reading::Flow(0),
            est: 888,
            last_dir: 1,
            supply: true,
            probe: true,
        },
        &mut st,
    );
    assert_eq!(out, RegOutput { est: 655, step: 0 });
}
