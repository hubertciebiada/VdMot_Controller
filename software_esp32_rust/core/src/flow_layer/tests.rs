//! The flow layer (Rust 2.2.8): configuration rules, blob and JSON forms and the curve mapping
//! both ways. The positioning state machine: `tests_state.rs`.

use std::string::String;
use std::vec;
use std::vec::Vec;

use super::*;

/// An invented curve: 630 pulses without flow, 2.3 l/min at 1070, qmax 2.6; 37 % of the stroke is
/// 888 pulses.
pub(super) fn curve() -> FlowConfig {
    let mut c = FlowConfig {
        enabled: true,
        count: 5,
        qmax_ml: 2600,
        stroke_counts: 2400,
        ..FlowConfig::DEFAULT
    };
    c.points[0] = FlowPoint {
        counts: 630,
        flow_ml: 0,
    };
    c.points[1] = FlowPoint {
        counts: 760,
        flow_ml: 300,
    };
    c.points[2] = FlowPoint {
        counts: 888,
        flow_ml: 1000,
    };
    c.points[3] = FlowPoint {
        counts: 1070,
        flow_ml: 2300,
    };
    c.points[4] = FlowPoint {
        counts: 1180,
        flow_ml: 2600,
    };
    c
}

/// The same loop measured from the open end stop: 4641 pulses of stroke.
fn open_curve() -> FlowConfig {
    let mut c = curve();
    c.ref_side = RefSide::Open;
    c.stroke_counts = 4641;
    c
}

pub(super) fn configs(c: &FlowConfig, valves: &[u8]) -> [FlowConfig; 12] {
    let mut all = [FlowConfig::DEFAULT; 12];
    for &v in valves {
        all[usize::from(v)] = *c;
    }
    all
}

fn json(c: &FlowConfig) -> String {
    let mut buf = [0u8; 1024];
    let mut jw = JsonWriter::new(&mut buf);
    write_flow_config_json(&mut jw, c);
    assert!(jw.ok());
    String::from_utf8(jw.as_bytes().to_vec()).expect("ASCII")
}

fn patched(c: &FlowConfig, body: &str) -> Result<FlowConfig, FlowError> {
    let mut out = *c;
    patch_flow_config_json(&mut out, body.as_bytes()).map(|()| out)
}

// ================================================================ configuration

#[test]
fn defaults_disabled_2_7_lpm_34_30_ma_fallback_15_60_s_dead_band_0_05() {
    let c = FlowConfig::default();
    assert_eq!(c, FlowConfig::DEFAULT);
    assert!(!c.enabled);
    assert_eq!(c.qmax_ml, 2700);
    assert_eq!((c.ref_ma, c.open_ma, c.fallback_pct), (34, 30, 15));
    assert_eq!((c.min_interval_s, c.deadband_ml), (60, 50));
    assert_eq!((c.offset, c.gain_milli), (0, 1000));
    assert_eq!(c.ref_side, RefSide::Closed);
    assert_eq!(c.stroke_counts, 0);
    assert!(!c.pre_close);
    assert_eq!((c.lift_counts, c.floor_counts), (0, 0));
    assert_eq!(c.count, 0);
    assert!(c.points().is_empty());
    assert_eq!(validate_flow_config(&c), Ok(()));
    // The limits.
    assert_eq!(FLOW_POINTS_MIN, 2);
    assert_eq!((FLOW_POINTS_MAX, FLOW_V1_POINTS), (32, 16));
    assert_eq!(core::mem::size_of::<FlowConfig>(), 152);
    assert_eq!(FLOW_COUNTS_MAX, 10000);
    assert_eq!((FLOW_QMAX_MIN_ML, FLOW_QMAX_MAX_ML), (10, 20000));
    assert_eq!(FLOW_DEADBAND_MAX_ML, 5000);
    assert_eq!(FLOW_INTERVAL_MAX_S, 3600);
    assert_eq!(FLOW_OFFSET_MAX, 10000);
    assert_eq!((FLOW_GAIN_MIN_MILLI, FLOW_GAIN_MAX_MILLI), (100, 10000));
    assert_eq!((FLOW_MA_MIN, FLOW_MA_MAX), (5, 60));
    assert_eq!((FLOW_LIFT_MAX, LIFT_MIN), (1000, 60));
    assert_eq!(RefSide::from_raw(0), Some(RefSide::Closed));
    assert_eq!(RefSide::from_raw(1), Some(RefSide::Open));
    assert_eq!(RefSide::from_raw(2), None);
    assert_eq!(ref_side_name(RefSide::Closed), "closed");
    assert_eq!(ref_side_name(RefSide::Open), "open");
}

#[test]
fn validation_every_rule_with_its_error() {
    let c = curve();
    assert_eq!(validate_flow_config(&c), Ok(()));
    type Case = (fn(&mut FlowConfig), FlowError);
    let cases: Vec<Case> = vec![
        (|c| c.qmax_ml = 9, FlowError::Qmax),
        (|c| c.qmax_ml = 20001, FlowError::Qmax),
        (|c| c.ref_ma = 4, FlowError::RefMa),
        (|c| c.ref_ma = 61, FlowError::RefMa),
        (|c| c.open_ma = 4, FlowError::OpenMa),
        (|c| c.open_ma = 61, FlowError::OpenMa),
        (|c| c.fallback_pct = 101, FlowError::FallbackPct),
        (|c| c.min_interval_s = 3601, FlowError::MinInterval),
        (|c| c.deadband_ml = 5001, FlowError::Deadband),
        (|c| c.offset = 10001, FlowError::Offset),
        (|c| c.offset = -10001, FlowError::Offset),
        (|c| c.gain_milli = 99, FlowError::Gain),
        (|c| c.gain_milli = 10001, FlowError::Gain),
        (|c| c.count = 1, FlowError::PointCount),
        (|c| c.count = 33, FlowError::PointCount),
        (|c| c.count = 17, FlowError::PointCounts),
        (|c| c.count = 0, FlowError::PointCount),
        (|c| c.points[2].counts = 760, FlowError::PointCounts),
        (|c| c.points[2].counts = 700, FlowError::PointCounts),
        (|c| c.points[4].counts = 10001, FlowError::PointCounts),
        (|c| c.points[2].flow_ml = 249, FlowError::PointFlow),
        (|c| c.lift_counts = 1001, FlowError::LiftCounts),
        (|c| c.lift_counts = 59, FlowError::LiftCounts),
        (|c| c.lift_counts = 1, FlowError::LiftCounts),
        (|c| c.floor_counts = 10001, FlowError::FloorCounts),
        (|c| c.floor_counts = 2400, FlowError::FloorCounts),
        (|c| c.lift_counts = 60, FlowError::LiftRefSide),
    ];
    for (i, (change, err)) in cases.into_iter().enumerate() {
        let mut bad = curve();
        change(&mut bad);
        assert_eq!(validate_flow_config(&bad), Err(err), "case {i}");
    }
    // The boundaries hold.
    let mut ok = curve();
    ok.qmax_ml = 10;
    ok.ref_ma = 5;
    ok.open_ma = 60;
    ok.fallback_pct = 100;
    ok.min_interval_s = 3600;
    ok.deadband_ml = 5000;
    ok.offset = -10000;
    ok.gain_milli = 100;
    ok.points[4].counts = 10000;
    ok.points[2].flow_ml = 300; // equal flows are allowed
    ok.floor_counts = 2399; // below the stroke of 2400
    assert_eq!(validate_flow_config(&ok), Ok(()));
    ok.offset = 10000;
    ok.gain_milli = 10000;
    ok.qmax_ml = 20000;
    assert_eq!(validate_flow_config(&ok), Ok(()));
    // No points while disabled; 2 points, the first at 0, are fine.
    let mut none = curve();
    none.enabled = false;
    none.count = 0;
    assert_eq!(validate_flow_config(&none), Ok(()));
    let mut two = curve();
    two.count = 2;
    two.points[0].counts = 0;
    assert_eq!(validate_flow_config(&two), Ok(()));
    // 32 points.
    let mut full = curve();
    full.count = 32;
    for (i, p) in full.points.iter_mut().enumerate() {
        *p = FlowPoint {
            counts: 100 * (i as u16 + 1),
            flow_ml: 100 * i as u16,
        };
    }
    assert_eq!(validate_flow_config(&full), Ok(()));
    assert_eq!(full.points().len(), 32);
    // An open reference and an enabled layer need the stroke; it is bounded on both sides.
    let open = open_curve();
    assert_eq!(validate_flow_config(&open), Ok(()));
    let mut no_stroke = open;
    no_stroke.stroke_counts = 0;
    assert_eq!(
        validate_flow_config(&no_stroke),
        Err(FlowError::StrokeCounts)
    );
    no_stroke.enabled = false;
    assert_eq!(
        validate_flow_config(&no_stroke),
        Err(FlowError::StrokeCounts)
    );
    let mut closed = curve();
    closed.stroke_counts = 0;
    assert_eq!(validate_flow_config(&closed), Err(FlowError::StrokeCounts));
    closed.enabled = false;
    assert_eq!(validate_flow_config(&closed), Ok(()));
    closed.enabled = true;
    closed.stroke_counts = 1;
    assert_eq!(validate_flow_config(&closed), Ok(()));
    let mut long = curve();
    long.stroke_counts = 10001;
    assert_eq!(validate_flow_config(&long), Err(FlowError::StrokeCounts));
    long.stroke_counts = 10000;
    assert_eq!(validate_flow_config(&long), Ok(()));
    // Without a stroke the floor is bounded by the range alone.
    closed.enabled = false;
    closed.stroke_counts = 0;
    closed.floor_counts = 10000;
    assert_eq!(validate_flow_config(&closed), Ok(()));
    closed.floor_counts = 10001;
    assert_eq!(validate_flow_config(&closed), Err(FlowError::FloorCounts));
    // A lift: 60..1000 with the open reference and a floor below the stroke.
    let mut r2 = open_curve();
    r2.floor_counts = 4640;
    assert_eq!(validate_flow_config(&r2), Ok(()));
    for lift in [60, 1000] {
        r2.lift_counts = lift;
        assert_eq!(validate_flow_config(&r2), Ok(()));
    }
    r2.floor_counts = 4641;
    assert_eq!(validate_flow_config(&r2), Err(FlowError::FloorCounts));
    r2.floor_counts = 0;
    assert_eq!(validate_flow_config(&r2), Err(FlowError::LiftFloor));
    r2.floor_counts = 1;
    assert_eq!(validate_flow_config(&r2), Ok(()));
    r2.ref_side = RefSide::Closed;
    assert_eq!(validate_flow_config(&r2), Err(FlowError::LiftRefSide));
}

#[test]
fn error_texts_name_the_key_and_its_range() {
    let all = [
        (FlowError::Malformed, "malformed JSON"),
        (FlowError::UnknownKey, "unknown key"),
        (FlowError::Enabled, "enabled true|false"),
        (FlowError::Qmax, "qmax 0.01..20 l/min"),
        (FlowError::RefMa, "refmA 5..60"),
        (FlowError::OpenMa, "openmA 5..60"),
        (FlowError::FallbackPct, "fallbackPct 0..100"),
        (FlowError::MinInterval, "minIntervalS 0..3600"),
        (FlowError::Deadband, "deadbandLpm 0..5"),
        (FlowError::Offset, "offset -10000..10000"),
        (FlowError::Gain, "gain 0.1..10"),
        (FlowError::Points, "points [[counts,lpm],...]"),
        (FlowError::PointCount, "points 2..32 (enabled needs them)"),
        (FlowError::PointCounts, "points counts 0..10000, increasing"),
        (FlowError::PointFlow, "points lpm 0..65.535, non-decreasing"),
        (FlowError::RefSide, "refSide closed|open"),
        (FlowError::PreClose, "preClose true|false"),
        (
            FlowError::StrokeCounts,
            "strokeCounts 0..10000 (enabled or refSide open needs 1..)",
        ),
        (FlowError::Lpm, "lpm 0 or 0.5..2.5 in steps of 0.1"),
        (FlowError::LiftCounts, "liftCounts 0 or 60..1000"),
        (
            FlowError::FloorCounts,
            "floorCounts 0..10000, below strokeCounts",
        ),
        (
            FlowError::LiftRefSide,
            "liftCounts above 0 needs refSide open",
        ),
        (
            FlowError::LiftFloor,
            "liftCounts above 0 needs floorCounts above 0",
        ),
    ];
    for (i, (e, text)) in all.iter().enumerate() {
        assert_eq!(*e as usize, i);
        assert_eq!(flow_error_text(*e), *text);
    }
}

// ================================================================ mapping

#[test]
fn mapping_closed_reference_first_position_where_the_curve_reaches_the_flow() {
    let c = curve();
    // Below the first flow: the first counts; on the segments: linear; above: the last.
    assert_eq!(curve_counts(&c, 0), 630);
    assert_eq!(curve_counts(&c, 300), 760);
    // Rust 2.2.15: between the point without flow and the first with one, that point.
    assert_eq!(curve_counts(&c, 150), 760);
    assert_eq!(curve_counts(&c, 1), 760);
    assert_eq!(curve_counts(&c, 299), 760);
    assert_eq!(curve_counts(&c, 301), 760); // 760 + 1/700 x 128 = 760.18
    assert_eq!(curve_counts(&c, 304), 761); // 760.73
    assert_eq!(curve_counts(&c, 1000), 888);
    assert_eq!(curve_counts(&c, 1025), 892); // 888 + 25/1300 x 182 = 891.5 -> 892
    assert_eq!(curve_counts(&c, 2600), 1180);
    assert_eq!(curve_counts(&c, 5000), 1180);
    // A flat segment: its first position.
    let mut flat = c;
    flat.points[2].flow_ml = 300;
    assert_eq!(curve_counts(&flat, 300), 760);
    assert_eq!(curve_counts(&flat, 301), 888); // 888 + 1/2000 x 182 -> 888.09 -> 888
    assert_eq!(curve_counts(&FlowConfig::DEFAULT, 100), 0);
    // The flow targets: 0 is closed, otherwise the corrected counts.
    assert_eq!(flow_counts(&c, 0), 0);
    assert_eq!(flow_counts(&c, 27), 760); // below the first flow
    assert_eq!(flow_counts(&c, 999), 888); // 887.82
    assert_eq!(flow_counts(&c, 2600), 1180);
    let mut corrected = c;
    corrected.offset = -9;
    corrected.gain_milli = 1010;
    assert_eq!(flow_counts(&corrected, 999), 888); // 888 x 1.01 = 896.88 -> 897 - 9
    corrected.offset = -10000;
    assert_eq!(flow_counts(&corrected, 999), 1); // never below 1
    corrected.offset = 10000;
    assert_eq!(flow_counts(&corrected, 999), 10000); // never above 10000
                                                     // qmax is the limit, whatever the curve goes on to.
    let mut low = c;
    low.qmax_ml = 1000;
    assert_eq!(flow_counts(&low, 2500), 888);
    assert_eq!(flow_counts(&low, 1000), 888);
    assert_eq!(flow_counts(&low, 999), 888);
}

#[test]
fn a_target_is_a_percentage_of_the_stroke_and_the_curve_has_no_part_in_it() {
    let mut c = curve();
    c.stroke_counts = 4641;
    assert_eq!(target_counts(&c, 0), 0);
    assert_eq!(target_counts(&c, 1), 46);
    assert_eq!(target_counts(&c, 37), 1717); // 1717.17
    assert_eq!(target_counts(&c, 38), 1764); // 1763.58
    assert_eq!(target_counts(&c, 50), 2321); // 2320.5
    assert_eq!(target_counts(&c, 100), 4641);
    c.stroke_counts = 10000;
    assert_eq!(target_counts(&c, 100), 10000);
    assert_eq!(target_counts(&c, 7), 700);
    let mut corrected = curve();
    corrected.offset = -9;
    corrected.gain_milli = 1010;
    assert_eq!(target_counts(&corrected, 37), 888);
    corrected.count = 0;
    assert_eq!(target_counts(&corrected, 37), 888);
    assert_eq!(target_counts(&FlowConfig::DEFAULT, 37), 0);
}

#[test]
fn a_position_in_percent_of_the_stroke_is_rounded_and_ends_at_100() {
    let mut c = curve();
    c.stroke_counts = 4641;
    assert_eq!(stroke_pct(&c, 0), 0);
    assert_eq!(stroke_pct(&c, 23), 0); // 0.496
    assert_eq!(stroke_pct(&c, 24), 1); // 0.517
    assert_eq!(stroke_pct(&c, 1717), 37);
    assert_eq!(stroke_pct(&c, 4641), 100);
    assert_eq!(stroke_pct(&c, 10000), 100); // past the stroke
    assert_eq!(stroke_pct(&FlowConfig::DEFAULT, 500), 0);
    for stroke in [100u16, 2400, 4170, 4950, 10000] {
        c.stroke_counts = stroke;
        for pct in 0..=100u8 {
            let counts = target_counts(&c, pct);
            assert_eq!(stroke_pct(&c, counts), pct, "{stroke} {pct}");
        }
    }
}

#[test]
fn mapping_closed_reference_inverse_flow() {
    let c = curve();
    assert_eq!(curve_flow(&c, 0), 0);
    assert_eq!(curve_flow(&c, 630), 0);
    assert_eq!(curve_flow(&c, 695), 150);
    assert_eq!(curve_flow(&c, 760), 300);
    assert_eq!(curve_flow(&c, 992), 1743); // 1000 + 104/182 x 1300 = 1742.9
    assert_eq!(curve_flow(&c, 1180), 2600);
    assert_eq!(curve_flow(&c, 5000), 2600);
    assert_eq!(curve_flow(&FlowConfig::DEFAULT, 500), 0);
    assert_eq!(counts_flow(&c, 0), 0);
    assert_eq!(counts_flow(&c, 888), 1000);
    assert_eq!(counts_flow(&c, 1), 0);
    let mut corrected = c;
    corrected.offset = -9;
    corrected.gain_milli = 1010;
    assert_eq!(counts_flow(&corrected, 888), 1000); // (888 + 9) / 1.01 = 888.1 -> 888
    corrected.offset = 2000;
    assert_eq!(counts_flow(&corrected, 100), 0); // behind the offset: the curve's start
}

#[test]
fn mapping_the_reference_side_changes_nothing_the_curve_counts_from_the_closed_stop() {
    let (c, mut o) = (curve(), open_curve());
    o.stroke_counts = c.stroke_counts;
    for pct in 0..=100u8 {
        assert_eq!(target_counts(&o, pct), target_counts(&c, pct), "{pct}");
    }
    for counts in [0u16, 1, 630, 700, 888, 1180, 4641, 10000] {
        assert_eq!(counts_flow(&o, counts), counts_flow(&c, counts), "{counts}");
    }
    assert_eq!(target_counts(&o, 37), 888);
    assert_eq!(flow_counts(&o, 999), 888);
}

#[test]
fn mapping_the_flow_of_a_position_and_the_curve_counts_of_a_gain_round_to_the_nearest() {
    // One pulse into a segment of 3 pulses and 1 ml/min is a third of it: 0, and two pulses 1.
    let mut c = FlowConfig {
        count: 3,
        ..FlowConfig::DEFAULT
    };
    c.points[0] = FlowPoint {
        counts: 100,
        flow_ml: 0,
    };
    c.points[1] = FlowPoint {
        counts: 200,
        flow_ml: 500,
    };
    c.points[2] = FlowPoint {
        counts: 203,
        flow_ml: 501,
    };
    assert_eq!(curve_flow(&c, 201), 500);
    assert_eq!(curve_flow(&c, 202), 501);
    // A gain of 1.5: one corrected pulse is 0.67 of a curve pulse, which is 1.
    let mut g = FlowConfig {
        count: 2,
        gain_milli: 1500,
        ..FlowConfig::DEFAULT
    };
    g.points[0] = FlowPoint {
        counts: 0,
        flow_ml: 100,
    };
    g.points[1] = FlowPoint {
        counts: 10,
        flow_ml: 1100,
    };
    assert_eq!(counts_flow(&g, 1), 200);
}

// ================================================================ blob

/// The blob as Rust 2.2.8 .. 2.2.13 wrote it, built by hand.
fn blob_2_2_13(all: &[FlowConfig; 12]) -> Vec<u8> {
    let mut b = b"VDMF\x01\x0C".to_vec();
    for c in all {
        b.push(u8::from(c.enabled));
        b.extend(c.qmax_ml.to_le_bytes());
        b.extend([c.ref_ma, c.open_ma, c.fallback_pct]);
        b.extend(c.min_interval_s.to_le_bytes());
        b.extend(c.deadband_ml.to_le_bytes());
        b.extend(c.offset.to_le_bytes());
        b.extend(c.gain_milli.to_le_bytes());
        b.extend([c.ref_side as u8, u8::from(c.pre_close)]);
        b.extend(c.stroke_counts.to_le_bytes());
        b.push(c.count);
        for p in &c.points[..16] {
            b.extend(p.counts.to_le_bytes());
            b.extend(p.flow_ml.to_le_bytes());
        }
    }
    let crc = crc32(&b, 0);
    b.extend(crc.to_le_bytes());
    b
}

/// A set of every kind of record: curves on 0 and 11, an open reference with the warm-up and an
/// offset on 5; a lift and a floor on 5, a floor alone on 11.
fn blob_set() -> [FlowConfig; 12] {
    let mut all = configs(&curve(), &[0, 11]);
    all[5] = open_curve();
    all[5].pre_close = true;
    all[5].offset = -17;
    all[5].lift_counts = 100;
    all[5].floor_counts = 0x0302;
    all[11].floor_counts = 640;
    all
}

/// The set without its lifts and floors.
fn without_lifts(mut all: [FlowConfig; 12]) -> [FlowConfig; 12] {
    for c in &mut all {
        c.lift_counts = 0;
        c.floor_counts = 0;
    }
    all
}

/// The CRC of `b` (the last 4 bytes) made to fit the rest again.
fn fix_crc(b: &mut [u8]) {
    let crc_at = b.len() - 4;
    let crc = crc32(&b[..crc_at], 0);
    b[crc_at..].copy_from_slice(&crc.to_le_bytes());
}

#[test]
fn blob_is_the_blob_of_2_2_13_byte_for_byte_round_trip_and_rejections() {
    assert_eq!(FLOW_RECORD_SIZE, 83);
    assert_eq!(FLOW_BLOB_SIZE, 1006);
    let all = blob_set();
    let mut bytes = [0xEE; FLOW_BLOB_SIZE];
    assert_eq!(encode_flow_configs(&all, &mut bytes), FLOW_BLOB_SIZE);
    // What Rust 2.2.13 wrote and reads: the lifts and floors are not in it.
    assert_eq!(bytes.as_slice(), blob_2_2_13(&all).as_slice());
    assert_eq!(&bytes[..6], b"VDMF\x01\x0C");
    // valve 0: enabled, 2600 = 0x0A28, 34, 30, 15, 60 = 0x003C, 50, 0, 1000 = 0x03E8,
    // closed, no warm-up, 2400 = 0x0960, 5 points, the first 630 = 0x0276 at 0.
    assert_eq!(
        &bytes[6..29],
        &[
            1, 0x28, 0x0A, 34, 30, 15, 0x3C, 0x00, 50, 0, 0, 0, 0xE8, 0x03, 0, 0, 0x60, 0x09, 5,
            0x76, 0x02, 0, 0
        ]
    );
    let valve5 = 6 + 5 * FLOW_RECORD_SIZE;
    assert_eq!(bytes[valve5 + 14], 1); // open
    assert_eq!(bytes[valve5 + 15], 1); // preClose
    assert_eq!(&bytes[valve5 + 16..valve5 + 18], &4641u16.to_le_bytes()); // strokeCounts
    assert_eq!(&bytes[valve5 + 10..valve5 + 12], &(-17i16).to_le_bytes());
    // 2.2.14 reads it with no lift and no floor, as it reads the blob of 2.2.13.
    let mut back = blob_set();
    assert!(decode_flow_configs(&bytes, &mut back));
    assert_eq!(back, without_lifts(all));
    // Rejections: the length, each header byte alone (with a CRC that fits it), the CRC, a bad
    // record (enabled 2, refSide 2, preClose 2, refmA 4, count 1) on valve 0 and on valve 11.
    let rejected = |b: &[u8], what: &str| {
        let mut out = configs(&curve(), &[3]);
        assert!(!decode_flow_configs(b, &mut out), "{what}");
        assert_eq!(out, [FlowConfig::DEFAULT; 12], "{what}");
    };
    rejected(&bytes[..FLOW_BLOB_SIZE - 1], "short");
    let mut long = bytes.to_vec();
    long.push(0);
    rejected(&long, "long");
    for (at, value, what) in [(0, b'X', "magic"), (4, 2, "version"), (5, 11, "count")] {
        let mut bad = bytes;
        bad[at] = value;
        fix_crc(&mut bad);
        rejected(&bad, what);
    }
    let mut bad = bytes;
    bad[FLOW_BLOB_SIZE - 1] ^= 1;
    rejected(&bad, "crc");
    for (at, value) in [(0, 2u8), (14, 2), (15, 2), (3, 4), (18, 1), (18, 17)] {
        for valve in [0, 11] {
            let mut bad = bytes;
            bad[6 + valve * FLOW_RECORD_SIZE + at] = value;
            fix_crc(&mut bad);
            rejected(&bad, &std::format!("byte {at} of valve {valve}"));
        }
    }
    // Every valve at the defaults decodes to the defaults.
    let all = [FlowConfig::DEFAULT; 12];
    assert_eq!(encode_flow_configs(&all, &mut bytes), FLOW_BLOB_SIZE);
    let mut out = configs(&curve(), &[3]);
    assert!(decode_flow_configs(&bytes, &mut out));
    assert_eq!(out, all);
}

#[test]
fn a_blob_enabled_without_a_stroke_comes_back_disabled_with_the_rest_of_the_set() {
    let mut all = configs(&curve(), &[0, 1, 2]);
    all[1].stroke_counts = 0;
    all[2].count = 0;
    let mut bytes = [0; FLOW_BLOB_SIZE];
    encode_flow_configs(&all, &mut bytes);
    let mut out = [FlowConfig::DEFAULT; 12];
    // No points: that is no valid record, as ever.
    assert!(!decode_flow_configs(&bytes, &mut out));
    all[2].count = 5;
    encode_flow_configs(&all, &mut bytes);
    assert!(decode_flow_configs(&bytes, &mut out));
    assert_eq!(out[0], all[0]);
    assert_eq!(out[2], all[2]);
    assert!(!out[1].enabled);
    assert_eq!(out[1].points(), all[1].points());
}

/// The set as the `flow` blob gives it back, the lifts and floors of `lifts` added.
fn with_lifts(lifts: &[u8]) -> ([FlowConfig; 12], bool) {
    let mut bytes = [0; FLOW_BLOB_SIZE];
    encode_flow_configs(&blob_set(), &mut bytes);
    let mut out = [FlowConfig::DEFAULT; 12];
    assert!(decode_flow_configs(&bytes, &mut out));
    let ok = decode_flow_lifts(lifts, &mut out);
    (out, ok)
}

#[test]
fn the_lifts_and_floors_are_a_key_of_their_own_round_trip_and_rejections() {
    assert_eq!(FLOW_LIFT_BLOB_SIZE, 58);
    let all = blob_set();
    let mut bytes = [0xEE; FLOW_LIFT_BLOB_SIZE];
    encode_flow_lifts(&all, &mut bytes);
    assert_eq!(&bytes[..6], b"VDML\x01\x0C");
    // valve 0 none, valve 5: 100 and 0x0302, valve 11: none and 640 = 0x0280
    assert_eq!(&bytes[6..10], &[0, 0, 0, 0]);
    assert_eq!(&bytes[6 + 5 * 4..6 + 6 * 4], &[100, 0, 0x02, 0x03]);
    assert_eq!(&bytes[6 + 11 * 4..6 + 12 * 4], &[0, 0, 0x80, 0x02]);
    assert_eq!(
        &bytes[54..],
        &crc32(&bytes[..54], 0).to_le_bytes(),
        "the CRC of the rest"
    );
    assert_eq!(with_lifts(&bytes), (all, true));
    // Rejections: no key, the length, each header byte alone (with a CRC that fits it), the
    // CRC: every lift and floor 0, the rest of the set as the `flow` blob gave it.
    let rejected = |b: &[u8], what: &str| {
        assert_eq!(with_lifts(b), (without_lifts(all), false), "{what}");
    };
    rejected(&[], "no key");
    rejected(&bytes[..FLOW_LIFT_BLOB_SIZE - 1], "short");
    let mut long = bytes.to_vec();
    long.push(0);
    rejected(&long, "long");
    for (at, value, what) in [(0, b'X', "magic"), (4, 2, "version"), (5, 11, "count")] {
        let mut bad = bytes;
        bad[at] = value;
        fix_crc(&mut bad);
        rejected(&bad, what);
    }
    let mut bad = bytes;
    bad[FLOW_LIFT_BLOB_SIZE - 1] ^= 1;
    rejected(&bad, "crc");
    // A key read onto a set that has lifts already: they are replaced, not kept.
    let mut out = all;
    encode_flow_lifts(&without_lifts(all), &mut bytes);
    assert!(decode_flow_lifts(&bytes, &mut out));
    assert_eq!(out, without_lifts(all));
}

#[test]
fn a_pair_that_would_break_its_valve_is_left_out_the_others_are_read() {
    // Written by 2.2.14, read after an older version changed the `flow` blob (another stroke,
    // another reference side) or written with values no version allows.
    let mut pairs = blob_set();
    pairs[0].lift_counts = 60; // valve 0 has the closed reference
    pairs[0].floor_counts = 700;
    pairs[2].floor_counts = 1; // valve 2 has the defaults: a floor alone is fine
    pairs[11].lift_counts = 0;
    let mut bytes = [0; FLOW_LIFT_BLOB_SIZE];
    encode_flow_lifts(&pairs, &mut bytes);
    let (out, ok) = with_lifts(&bytes);
    assert!(ok);
    assert_eq!((out[0].lift_counts, out[0].floor_counts), (0, 0));
    assert_eq!((out[2].lift_counts, out[2].floor_counts), (0, 1));
    assert_eq!((out[5].lift_counts, out[5].floor_counts), (100, 0x0302));
    assert_eq!((out[11].lift_counts, out[11].floor_counts), (0, 640));
    // A lift below 60, a lift without a floor, a floor at the stroke: valve 5 only.
    for (lift, floor) in [(59, 770), (100, 0), (100, 4641), (1001, 770)] {
        let mut pairs = blob_set();
        pairs[5].lift_counts = lift;
        pairs[5].floor_counts = floor;
        encode_flow_lifts(&pairs, &mut bytes);
        let (out, ok) = with_lifts(&bytes);
        assert!(ok);
        assert_eq!(
            (out[5].lift_counts, out[5].floor_counts),
            (0, 0),
            "{lift} {floor}"
        );
        assert_eq!(out[11].floor_counts, 640);
        assert_eq!(out[5], without_lifts(blob_set())[5]);
    }
}

/// The indices [`v1_index`] keeps of a curve of `n` points.
fn kept(n: usize) -> Vec<usize> {
    (0..FLOW_V1_POINTS).map(|k| v1_index(n, k)).collect()
}

#[test]
fn flow_keeps_16_points_of_a_longer_curve_the_first_the_last_and_14_evenly_spaced() {
    // Up to 16 points: every cell as it is (the cells behind the points too).
    for n in 0..=16 {
        assert_eq!(kept(n), (0..16).collect::<Vec<_>>(), "{n}");
    }
    assert_eq!(
        kept(17),
        [0, 1, 2, 3, 4, 5, 6, 7, 9, 10, 11, 12, 13, 14, 15, 16]
    );
    assert_eq!(
        kept(24),
        [0, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18, 20, 21, 23]
    );
    assert_eq!(
        kept(32),
        [0, 2, 4, 6, 8, 10, 12, 14, 17, 19, 21, 23, 25, 27, 29, 31]
    );
    for n in 17..=32 {
        let k = kept(n);
        assert_eq!((k[0], k[15]), (0, n - 1), "{n}");
        assert!(k.windows(2).all(|w| w[0] < w[1]), "{n}");
    }
}

/// The set of [`blob_set`] with a curve of 24 points on valve 3 (0.5 .. 2.7 l/min in steps of
/// 0.1 after [0, 0]) and one of 32 on valve 7 (the open reference with a lift).
fn long_set() -> [FlowConfig; 12] {
    let mut all = blob_set();
    all[3] = step_curve(24);
    all[7] = step_curve(32);
    all[7].ref_side = RefSide::Open;
    all[7].stroke_counts = 4641;
    all[7].lift_counts = 100;
    all[7].floor_counts = 1000;
    all
}

/// The set as NVS gives it back: `flow`, `flowlift` and `flowpts` (`points`, `None` without the
/// key) decoded, with what [`decode_flow_points`] returned.
fn decoded(
    flow: &[u8],
    all: &[FlowConfig; 12],
    points: Option<&[u8]>,
) -> ([FlowConfig; 12], (bool, u16)) {
    let mut lifts = [0; FLOW_LIFT_BLOB_SIZE];
    encode_flow_lifts(all, &mut lifts);
    let mut out = [FlowConfig::DEFAULT; 12];
    assert!(decode_flow_configs(flow, &mut out));
    assert!(decode_flow_lifts(&lifts, &mut out));
    let found = decode_flow_points(points, &mut out);
    (out, found)
}

/// The `flow` blob of `all`.
fn flow_of(all: &[FlowConfig; 12]) -> [u8; FLOW_BLOB_SIZE] {
    let mut flow = [0; FLOW_BLOB_SIZE];
    encode_flow_configs(all, &mut flow);
    flow
}

/// The `flowpts` blob of `all` (empty without a curve of more than 16 points).
fn points_of(all: &[FlowConfig; 12]) -> Vec<u8> {
    let mut buf = [0; FLOW_POINTS_BLOB_MAX];
    let n = encode_flow_points(all, &mut buf);
    buf[..n].to_vec()
}

/// One bit for each of these valves.
fn valves(v: &[usize]) -> u16 {
    v.iter().fold(0, |mask, &v| mask | 1 << v)
}

/// `all` as its `flow` blob holds it: 16 points of a longer curve.
fn in_flow(all: &[FlowConfig; 12]) -> [FlowConfig; 12] {
    let mut out = *all;
    for c in &mut out {
        if c.points().len() > FLOW_V1_POINTS {
            let cells = v1_cells(c);
            c.points = [FlowPoint::default(); FLOW_POINTS_MAX];
            c.points[..FLOW_V1_POINTS].copy_from_slice(&cells);
            c.count = 16;
        }
    }
    out
}

#[test]
fn a_curve_of_more_than_16_points_flow_keeps_16_of_them_flowpts_all_of_them() {
    let all = long_set();
    let mut flow = [0; FLOW_BLOB_SIZE];
    encode_flow_configs(&all, &mut flow);
    // `flow` as a version before 2.2.15 reads it: 16 points of the longer curves, valid there.
    let mut old = [FlowConfig::DEFAULT; 12];
    assert!(decode_flow_configs(&flow, &mut old));
    let v3 = 6 + 3 * FLOW_RECORD_SIZE;
    assert_eq!(flow[v3 + 18], 16);
    assert_eq!(&flow[v3 + 19..v3 + 23], &[0, 0, 0, 0]); // [0, 0]
    assert_eq!(&flow[v3 + 23..v3 + 27], &[0x38, 0x04, 0x58, 0x02]); // point 2: [1080, 0.6]
    assert_eq!(old[3].count, 16);
    let picked: Vec<FlowPoint> = kept(24).iter().map(|&i| all[3].points[i]).collect();
    assert_eq!(old[3].points(), picked.as_slice());
    assert_eq!(old[7].points()[15], all[7].points[31]);
    assert_eq!(old, without_lifts(in_flow(&all)));
    for c in &old {
        assert_eq!(validate_flow_config(c), Ok(()));
    }
    // `flowpts`: the CRC of every record of `flow`, valve 3 with 24 points, valve 7 with 32, the
    // rest none.
    let mut points = [0xEE; FLOW_POINTS_BLOB_MAX];
    let n = encode_flow_points(&all, &mut points);
    assert_eq!((FLOW_POINTS_BLOB_MAX, n), (1606, 6 + 48 + 12 + 4 * 56 + 4));
    assert_eq!(&points[..6], b"VDMP\x02\x0C");
    for (v, record) in flow[6..6 + 12 * FLOW_RECORD_SIZE]
        .chunks(FLOW_RECORD_SIZE)
        .enumerate()
    {
        assert_eq!(
            &points[6 + 4 * v..10 + 4 * v],
            &crc32(record, 0).to_le_bytes(),
            "{v}"
        );
    }
    assert_eq!(&points[54..66], &[0, 0, 0, 24, 0, 0, 0, 32, 0, 0, 0, 0]);
    assert_eq!(&points[66..74], &[0, 0, 0, 0, 0x2E, 0x04, 0xF4, 0x01]); // [0,0], [1070,0.5]
    let v7 = 66 + 4 * 24;
    assert_eq!(&points[v7 + 4..v7 + 8], &[0x2E, 0x04, 0xF4, 0x01]);
    assert_eq!(&points[n - 8..n - 4], &[0x5A, 0x05, 0xAC, 0x0D]); // [1370, 3.5]
    assert_eq!(&points[n - 4..n], &crc32(&points[..n - 4], 0).to_le_bytes());
    // Read back: the whole set, lifts and all; nothing may be cut.
    assert_eq!(decoded(&flow, &all, Some(&points[..n])), (all, (true, 0)));
    // No longer curve: no blob.
    assert_eq!(encode_flow_points(&blob_set(), &mut points), 0);
    assert_eq!(encode_flow_points(&in_flow(&all), &mut points), 0);
}

#[test]
fn flowpts_rejections_leave_the_16_points_of_flow_which_may_be_cut() {
    let all = long_set();
    let flow = flow_of(&all);
    let good = points_of(&all);
    let n = good.len();
    let cut = valves(&[3, 7]);
    let rejected = |b: &[u8], what: &str| {
        assert_eq!(
            decoded(&flow, &all, Some(b)),
            (in_flow(&all), (false, cut)),
            "{what}"
        );
    };
    // No key: nothing may be cut, since a save writes `flowpts` before `flow`.
    assert_eq!(decoded(&flow, &all, None), (in_flow(&all), (false, 0)));
    rejected(&[], "unreadable");
    rejected(&good[..3], "no CRC");
    rejected(&good[..21], "no records");
    rejected(&good[..60], "no numbers of points");
    rejected(&good[..n - 1], "short");
    let mut long = good.clone();
    long.push(0);
    rejected(&long, "long");
    let mut fixed_long = long.clone();
    fix_crc(&mut fixed_long);
    rejected(&fixed_long, "long with its CRC");
    for (at, value, what) in [
        (0, b'X', "magic"),
        (4, 1, "version 1"),
        (4, 3, "version 3"),
        (5, 11, "count"),
    ] {
        let mut bad = good.clone();
        bad[at] = value;
        fix_crc(&mut bad);
        rejected(&bad, what);
    }
    let mut bad = good.clone();
    bad[n - 1] ^= 1;
    rejected(&bad, "crc");
    // A number of points of 33 or 1, the length right for the sum of them.
    for (counts, what) in [([(3, 33), (7, 23)], "33"), ([(0, 1), (3, 23)], "1")] {
        let mut bad = good.clone();
        for (valve, count) in counts {
            bad[54 + valve] = count;
        }
        fix_crc(&mut bad);
        rejected(&bad, what);
    }
    // 16 points of valve 3 (the last 8 of its 24 cut out) next to a good valve 7: refused whole,
    // valve 7 too.
    let mut bad = good.clone();
    bad[54 + 3] = 16;
    bad.drain(66 + 16 * 4..66 + 24 * 4);
    fix_crc(&mut bad);
    rejected(&bad, "16");
    // No curve at all, the records of `flow` named: nothing changes, and the 16 points of valves 3
    // and 7 are their whole curves.
    let mut none = good[..54].to_vec();
    none.extend([0; 12]);
    none.extend(crc32(&none, 0).to_le_bytes());
    assert_eq!(
        decoded(&flow, &all, Some(&none)),
        (in_flow(&all), (true, 0))
    );
    // The same naming other records: those 16 points may be cut.
    none[6..54].fill(0);
    fix_crc(&mut none);
    assert_eq!(
        decoded(&flow, &all, Some(&none)),
        (in_flow(&all), (true, cut))
    );
}

#[test]
fn a_curve_that_flow_no_longer_holds_or_the_rules_refuse_stays_as_flow_has_it() {
    let all = long_set();
    let points = points_of(&all);
    // A version before 2.2.15 saved another curve on valve 3: that one stays, valve 7 has its 32.
    let mut older = all;
    older[3] = curve();
    let (out, found) = decoded(&flow_of(&older), &all, Some(&points));
    assert_eq!(found, (true, 0));
    assert_eq!(out[3], curve());
    assert_eq!(out[7], all[7]);
    // One of 16 points: they may be 16 of a longer curve.
    older[3] = step_curve(16);
    let (out, found) = decoded(&flow_of(&older), &all, Some(&points));
    assert_eq!(found, (true, valves(&[3])));
    assert_eq!(out[3], step_curve(16));
    assert_eq!(out[7], all[7]);
    // The 16 points it keeps, but 15 of them in `flow`: those 15.
    let mut flow = flow_of(&all);
    flow[6 + 3 * FLOW_RECORD_SIZE + 18] = 15;
    fix_crc(&mut flow);
    let (out, found) = decoded(&flow, &all, Some(&points));
    assert_eq!(found, (true, 0));
    assert_eq!(out[3].points(), &in_flow(&all)[3].points()[..15]);
    assert_eq!(out[7], all[7]);
    // A curve whose points are not increasing where `flow` does not look: refused alone, and the
    // record the blob names keeps 16 of its points.
    let mut bad = all;
    bad[3].points[1].counts = 0;
    let (out, found) = decoded(&flow_of(&all), &all, Some(&points_of(&bad)));
    assert_eq!(found, (true, valves(&[3])));
    assert_eq!(out[3], in_flow(&all)[3]);
    assert_eq!(out[7], all[7]);
}

#[test]
fn flowpts_of_a_save_that_did_not_write_flow_the_curves_in_ram_come_back() {
    // The save wrote `flowpts` of the new set and stopped before `flow`.
    let old = long_set();
    let mut new = old;
    new[3] = step_curve(20);
    new[7] = step_curve(16);
    new[0].enabled = false;
    let (out, found) = decoded(&flow_of(&old), &old, Some(&points_of(&new)));
    // Valves 3 and 7 keep 16 points of their old curves, which may be cut; valve 0 keeps its 5.
    assert_eq!(found, (true, valves(&[3, 7])));
    assert_eq!(out, in_flow(&old));
    // RAM still holds the old set: its curves come back where `flow` holds 16 points of them.
    let mut back = out;
    assert_eq!(keep_held_curves(&points_of(&old), &mut back, found.1), 0);
    assert_eq!(back, old);
    // RAM with the new set: 16 points of valve 3 of another curve, none of valve 7.
    let mut back = out;
    assert_eq!(
        keep_held_curves(&points_of(&new), &mut back, found.1),
        valves(&[3, 7])
    );
    assert_eq!(back, out);
    // Valve 7 only, its bit alone in the mask: the bit of valve 3 is not set by it.
    let mut ram = old;
    ram[3] = new[3];
    let mut back = out;
    assert_eq!(
        keep_held_curves(&points_of(&ram), &mut back, valves(&[7])),
        0
    );
    assert_eq!(back[7], old[7]);
    assert_eq!(back[3], out[3]);
}

#[test]
fn a_curve_of_24_or_32_points_every_flow_of_a_point_is_that_point() {
    for n in [24, 32] {
        let mut c = step_curve(n);
        c.qmax_ml = 3500;
        assert_eq!(validate_flow_config(&c), Ok(()));
        for p in &c.points()[1..] {
            let ml = u32::from(p.flow_ml);
            assert_eq!(flow_counts(&c, ml), p.counts, "{n} {ml}");
            assert_eq!(
                flow_target(&c, ml),
                FlowTarget {
                    ml: p.flow_ml,
                    pct: stroke_pct(&c, p.counts),
                    flow_ml: ml,
                    clipped: false
                },
                "{n} {ml}"
            );
        }
    }
    // 0.5 .. 2.7 l/min in steps of 0.1: 1070 .. 1290 pulses in steps of 10.
    let c = step_curve(24);
    assert_eq!(
        c.points()[23],
        FlowPoint {
            counts: 1290,
            flow_ml: 2700
        }
    );
    for step in 5..=27u16 {
        assert_eq!(
            flow_counts(&c, u32::from(step) * 100),
            1020 + 10 * step,
            "{step}"
        );
    }
    // The JSON of 32 points and back.
    let mut c = step_curve(32);
    c.qmax_ml = 3500;
    let text = json(&c);
    assert!(text.ends_with(r#"[1360,3.400],[1370,3.500]]}"#));
    assert_eq!(patched(&FlowConfig::DEFAULT, &text), Ok(c));
}

// ================================================================ JSON

#[test]
fn json_document_and_patch_round_trip() {
    let c = curve();
    let text = json(&c);
    assert_eq!(
        text,
        concat!(
            r#"{"enabled":true,"qmax":2.600,"refmA":34,"openmA":30,"fallbackPct":15,"#,
            r#""minIntervalS":60,"deadbandLpm":0.050,"offset":0,"gain":1.000,"#,
            r#""refSide":"closed","strokeCounts":2400,"preClose":false,"#,
            r#""liftCounts":0,"floorCounts":0,"#,
            r#""points":[[630,0.000],[760,0.300],[888,1.000],[1070,2.300],[1180,2.600]]}"#
        )
    );
    assert_eq!(patched(&FlowConfig::DEFAULT, &text), Ok(c));
    let mut open = open_curve();
    open.pre_close = true;
    open.offset = -17;
    open.gain_milli = 995;
    open.deadband_ml = 5;
    open.lift_counts = 1000;
    open.floor_counts = 4640;
    let text = json(&open);
    assert!(text.contains(r#""refSide":"open","strokeCounts":4641,"preClose":true,"#));
    assert!(text.contains(r#""offset":-17,"gain":0.995,"#));
    assert!(text.contains(r#""deadbandLpm":0.005,"#));
    assert!(text.contains(r#","liftCounts":1000,"floorCounts":4640,"points":"#));
    assert_eq!(patched(&FlowConfig::DEFAULT, &text), Ok(open));
    assert_eq!(json(&FlowConfig::DEFAULT).len(), 228);
    assert!(json(&FlowConfig::DEFAULT).ends_with(r#""points":[]}"#));
}

#[test]
fn json_patch_keeps_absent_members_and_takes_every_number_form() {
    let c = curve();
    let p = patched(&c, r#"{"offset":12,"gain":1.5}"#).expect("ok");
    assert_eq!((p.offset, p.gain_milli), (12, 1500));
    let p = patched(&c, r#"{"fallbackPct":20}"#).expect("ok");
    assert_eq!((p.fallback_pct, p.gain_milli), (20, c.gain_milli));
    assert_eq!(p.points(), c.points());
    let p = patched(&c, " { \"enabled\" : false , \"qmax\" : 2 } ").expect("ok");
    assert!(!p.enabled);
    assert_eq!(p.qmax_ml, 2000);
    let p = patched(&c, r#"{"qmax":0.01,"deadbandLpm":0,"minIntervalS":0}"#).expect("ok");
    assert_eq!((p.qmax_ml, p.deadband_ml, p.min_interval_s), (10, 0, 0));
    let p = patched(&c, r#"{"points":[[0,0],[10000,65.535]]}"#).expect("ok");
    assert_eq!(p.count, 2);
    assert_eq!(p.points[1].flow_ml, 65535);
    let p = patched(&c, r#"{"points":[[1,0.1],[2,0.12],[3,0.123]]}"#).expect("ok");
    assert_eq!(
        p.points[..3].iter().map(|p| p.flow_ml).collect::<Vec<_>>(),
        [100, 120, 123]
    );
    let p = patched(
        &c,
        r#"{"refSide":"open","strokeCounts":4641,"preClose":true}"#,
    )
    .expect("ok");
    assert_eq!(p.ref_side, RefSide::Open);
    assert_eq!(p.stroke_counts, 4641);
    assert!(p.pre_close);
    assert_eq!(p.points(), c.points());
    let p = patched(&c, r#"{"enabled":false,"points":[]}"#).expect("ok");
    assert_eq!(p.count, 0);
    let o = open_curve();
    let p = patched(&o, r#"{"liftCounts":100,"floorCounts":700}"#).expect("ok");
    assert_eq!((p.lift_counts, p.floor_counts), (100, 700));
    assert_eq!((p.stroke_counts, p.points()), (o.stroke_counts, o.points()));
    let p = patched(&p, r#"{"liftCounts":0}"#).expect("ok");
    assert_eq!((p.lift_counts, p.floor_counts), (0, 700));
    let p = patched(&p, r#"{"liftCounts":1000,"floorCounts":4640}"#).expect("ok");
    assert_eq!((p.lift_counts, p.floor_counts), (1000, 4640));
    // R2 from the closed reference in one patch, and back: the lift goes with the side.
    let body = r#"{"refSide":"open","strokeCounts":4641,"liftCounts":60,"floorCounts":850}"#;
    let p = patched(&c, body).expect("ok");
    assert_eq!(
        (p.ref_side, p.lift_counts, p.floor_counts),
        (RefSide::Open, 60, 850)
    );
    let p = patched(&p, r#"{"refSide":"closed","liftCounts":0}"#).expect("ok");
    assert_eq!(
        (p.ref_side, p.lift_counts, p.floor_counts),
        (RefSide::Closed, 0, 850)
    );
    assert_eq!(patched(&c, "{}"), Ok(c));
    assert_eq!(
        patched(&c, r#"{"offset":-10000}"#).map(|p| p.offset),
        Ok(-10000)
    );
}

#[test]
fn json_patch_refusals_leave_the_config_alone() {
    let c = curve();
    let cases = [
        ("", FlowError::Malformed),
        ("[]", FlowError::Malformed),
        ("{", FlowError::Malformed),
        ("{\"offset\" 1}", FlowError::Malformed),
        ("{\"offset\":1,}", FlowError::Malformed),
        ("{\"offset\":1}x", FlowError::Malformed),
        ("{offset:1}", FlowError::Malformed),
        ("{\"off\nset\":1}", FlowError::Malformed),
        ("{\"offset\":1 \"gain\":1}", FlowError::Malformed),
        ("{\"other\":1}", FlowError::UnknownKey),
        ("{\"off\\u0073et\":1}", FlowError::UnknownKey),
        ("{\"enabled\":1}", FlowError::Enabled),
        ("{\"enabled\":\"true\"}", FlowError::Enabled),
        ("{\"preClose\":0}", FlowError::PreClose),
        ("{\"refSide\":\"up\"}", FlowError::RefSide),
        ("{\"refSide\":1}", FlowError::RefSide),
        ("{\"strokeCounts\":0}", FlowError::StrokeCounts),
        ("{\"strokeCounts\":10001}", FlowError::StrokeCounts),
        ("{\"strokeCounts\":1.5}", FlowError::StrokeCounts),
        ("{\"strokeCounts\":-1}", FlowError::StrokeCounts),
        ("{\"strokeCounts\":70000}", FlowError::StrokeCounts),
        ("{\"liftCounts\":1001}", FlowError::LiftCounts),
        ("{\"liftCounts\":1.5}", FlowError::LiftCounts),
        ("{\"liftCounts\":-1}", FlowError::LiftCounts),
        ("{\"liftCounts\":70000}", FlowError::LiftCounts),
        ("{\"liftCounts\":\"100\"}", FlowError::LiftCounts),
        ("{\"liftCounts\":59}", FlowError::LiftCounts),
        ("{\"liftCounts\":60}", FlowError::LiftRefSide),
        ("{\"floorCounts\":10001}", FlowError::FloorCounts),
        ("{\"floorCounts\":2400}", FlowError::FloorCounts),
        ("{\"floorCounts\":0.5}", FlowError::FloorCounts),
        ("{\"floorCounts\":-1}", FlowError::FloorCounts),
        ("{\"floorCounts\":70000}", FlowError::FloorCounts),
        ("{\"floorCounts\":true}", FlowError::FloorCounts),
        ("{\"qmax\":\"2.7\"}", FlowError::Qmax),
        ("{\"qmax\":2.7001}", FlowError::Qmax),
        ("{\"qmax\":1e3}", FlowError::Qmax),
        ("{\"qmax\":-2.7}", FlowError::Qmax),
        ("{\"qmax\":70}", FlowError::Qmax),
        ("{\"qmax\":2.}", FlowError::Qmax),
        ("{\"qmax\":.5}", FlowError::Qmax),
        ("{\"qmax\":00.5}", FlowError::Qmax),
        ("{\"qmax\":3000000}", FlowError::Qmax),
        ("{\"refmA\":34.5}", FlowError::RefMa),
        ("{\"refmA\":300}", FlowError::RefMa),
        ("{\"refmA\":4}", FlowError::RefMa),
        ("{\"openmA\":61}", FlowError::OpenMa),
        ("{\"openmA\":true}", FlowError::OpenMa),
        ("{\"fallbackPct\":101}", FlowError::FallbackPct),
        ("{\"fallbackPct\":-1}", FlowError::FallbackPct),
        ("{\"minIntervalS\":3601}", FlowError::MinInterval),
        ("{\"minIntervalS\":1.5}", FlowError::MinInterval),
        ("{\"minIntervalS\":70000}", FlowError::MinInterval),
        ("{\"deadbandLpm\":5.001}", FlowError::Deadband),
        ("{\"deadbandLpm\":-1}", FlowError::Deadband),
        ("{\"deadbandLpm\":70}", FlowError::Deadband),
        ("{\"offset\":1.5}", FlowError::Offset),
        ("{\"offset\":10001}", FlowError::Offset),
        ("{\"offset\":40000}", FlowError::Offset),
        ("{\"gain\":0.099}", FlowError::Gain),
        ("{\"gain\":10.001}", FlowError::Gain),
        ("{\"gain\":-1}", FlowError::Gain),
        ("{\"gain\":70}", FlowError::Gain),
        ("{\"points\":1}", FlowError::Points),
        ("{\"points\":[1]}", FlowError::Points),
        ("{\"points\":[[1]]}", FlowError::Points),
        ("{\"points\":[[1,2,3]]}", FlowError::Points),
        ("{\"points\":[[1,2],]}", FlowError::Points),
        ("{\"points\":[[1,2]", FlowError::Points),
        ("{\"points\":[[\"1\",2]]}", FlowError::Points),
        ("{\"points\":[[1,\"2\"]]}", FlowError::Points),
        ("{\"points\":[[1 2]]}", FlowError::Points),
        ("{\"points\":[[1,2]}", FlowError::Points),
        ("{\"points\":[[1.5,2]]}", FlowError::PointCounts),
        ("{\"points\":[[-1,2]]}", FlowError::PointCounts),
        ("{\"points\":[[70000,2]]}", FlowError::PointCounts),
        ("{\"points\":[[10001,2],[10002,3]]}", FlowError::PointCounts),
        ("{\"points\":[[5,2],[5,3]]}", FlowError::PointCounts),
        ("{\"points\":[[1,-2]]}", FlowError::PointFlow),
        ("{\"points\":[[1,70]]}", FlowError::PointFlow),
        ("{\"points\":[[1,2],[2,1]]}", FlowError::PointFlow),
        ("{\"points\":[[1,2]]}", FlowError::PointCount),
        ("{\"points\":[]}", FlowError::PointCount),
    ];
    for (body, err) in cases {
        assert_eq!(patched(&c, body), Err(err), "{body}");
    }
    // 33 points: one more than a curve holds, refused while it is read.
    let points: Vec<String> = (1..=33).map(|i| std::format!("[{i},0]")).collect();
    let body = std::format!("{{\"points\":[{}]}}", points.join(","));
    assert_eq!(patched(&c, &body), Err(FlowError::PointCount));
    // Without a stroke: no layer and no open reference.
    let d = FlowConfig::DEFAULT;
    for body in [r#"{"refSide":"open"}"#, r#"{"enabled":true}"#] {
        assert_eq!(patched(&d, body), Err(FlowError::StrokeCounts), "{body}");
    }
    // A lift needs a floor; the closed reference refuses a lift that is there.
    let o = open_curve();
    assert_eq!(
        patched(&o, r#"{"liftCounts":100}"#),
        Err(FlowError::LiftFloor)
    );
    let r2 = patched(&o, r#"{"liftCounts":100,"floorCounts":850}"#).expect("ok");
    for (body, err) in [
        (r#"{"refSide":"closed"}"#, FlowError::LiftRefSide),
        (r#"{"floorCounts":0}"#, FlowError::LiftFloor),
        (r#"{"strokeCounts":850}"#, FlowError::FloorCounts),
    ] {
        assert_eq!(patched(&r2, body), Err(err), "{body}");
    }
}

// ================================================================ l/min (2.2.10)

#[test]
fn flow_target_is_the_flow_the_position_on_the_curve_and_the_clip_at_qmax_and_the_top_of_the_curve()
{
    let c = curve();
    let t = |ml| flow_target(&c, ml);
    // 1.26 l/min: 924 pulses, 38.5 % of the stroke, the nearest pulse gives 1.257.
    assert_eq!(
        t(1260),
        FlowTarget {
            ml: 1260,
            pct: 39,
            flow_ml: 1257,
            clipped: false
        }
    );
    assert_eq!(
        t(0),
        FlowTarget {
            ml: 0,
            pct: 0,
            flow_ml: 0,
            clipped: false
        }
    );
    // Any flow above nothing below the first flow of the curve (Rust 2.2.15): the point of that
    // flow, clipped.
    let least = FlowTarget {
        ml: 1,
        pct: 32,
        flow_ml: 300,
        clipped: true,
    };
    assert_eq!(t(1), least);
    assert_eq!(t(299), FlowTarget { ml: 299, ..least });
    assert_eq!(
        t(300),
        FlowTarget {
            ml: 300,
            clipped: false,
            ..least
        }
    );
    // qmax itself, at the top of the curve.
    let top = FlowTarget {
        ml: 2600,
        pct: 49,
        flow_ml: 2600,
        clipped: false,
    };
    assert_eq!(t(2600), top);
    // Above qmax it is qmax, and clipped.
    let clipped = FlowTarget {
        clipped: true,
        ..top
    };
    assert_eq!(t(2601), clipped);
    assert_eq!(t(u32::MAX), clipped);
    // A curve that ends below qmax: the last point answers, one ml/min above it is clipped.
    let mut low = curve();
    low.count = 4;
    let t = |ml| flow_target(&low, ml);
    assert_eq!(
        t(2300),
        FlowTarget {
            ml: 2300,
            pct: 45,
            flow_ml: 2300,
            clipped: false
        }
    );
    assert_eq!(
        t(2301),
        FlowTarget {
            ml: 2301,
            pct: 45,
            flow_ml: 2300,
            clipped: true
        }
    );
    // A qmax below the top of the curve: never above it through l/min.
    let mut capped = curve();
    capped.qmax_ml = 1000;
    assert_eq!(
        flow_target(&capped, 2500),
        FlowTarget {
            ml: 1000,
            pct: 37,
            flow_ml: 1000,
            clipped: true
        }
    );
    // The pulses are read back through the correction.
    let mut c2 = curve();
    c2.offset = 40;
    assert_eq!(flow_target(&c2, 1000).flow_ml, 1000);
    // No curve: everything lies above it, nothing is reachable.
    assert_eq!(
        flow_target(&FlowConfig::DEFAULT, 1),
        FlowTarget {
            ml: 1,
            pct: 0,
            flow_ml: 0,
            clipped: true
        }
    );
}

/// A curve with a point every 0.1 l/min from 0.5 on: [0, 0], then 1070 pulses at 0.5 l/min and
/// 10 pulses more for each 0.1 l/min, `points` points in all.
fn step_curve(points: usize) -> FlowConfig {
    let mut c = FlowConfig {
        enabled: true,
        count: points as u8,
        stroke_counts: 2400,
        ..FlowConfig::DEFAULT
    };
    for (i, p) in c.points[1..points].iter_mut().enumerate() {
        *p = FlowPoint {
            counts: 1070 + 10 * i as u16,
            flow_ml: 500 + 100 * i as u16,
        };
    }
    c
}

#[test]
fn a_flow_below_the_first_flow_of_the_curve_is_that_point_clipped_0_still_closes() {
    let c = step_curve(16);
    assert_eq!(validate_flow_config(&c), Ok(()));
    let at_first = FlowTarget {
        ml: 300,
        pct: 45, // 1070 of 2400
        flow_ml: 500,
        clipped: true,
    };
    assert_eq!(flow_target(&c, 300), at_first);
    for ml in [1, 300, 499] {
        assert_eq!(flow_counts(&c, ml), 1070, "{ml}");
        assert_eq!(
            flow_target(&c, ml),
            FlowTarget {
                ml: ml as u16,
                ..at_first
            }
        );
    }
    assert_eq!(
        flow_target(&c, 500),
        FlowTarget {
            ml: 500,
            clipped: false,
            ..at_first
        }
    );
    // Every point's flow is exactly its point.
    for p in &c.points()[1..] {
        let t = flow_target(&c, u32::from(p.flow_ml));
        assert_eq!(flow_counts(&c, u32::from(p.flow_ml)), p.counts);
        assert_eq!((t.flow_ml, t.clipped), (u32::from(p.flow_ml), false));
    }
    // Between two points: linear, not clipped.
    assert_eq!(flow_counts(&c, 550), 1075);
    assert!(!flow_target(&c, 550).clipped);
    // 0 closes.
    assert_eq!(flow_counts(&c, 0), 0);
    assert_eq!(
        flow_target(&c, 0),
        FlowTarget {
            ml: 0,
            pct: 0,
            flow_ml: 0,
            clipped: false
        }
    );
    // The correction applies to that point as to any other.
    let mut corrected = c;
    corrected.offset = -9;
    corrected.gain_milli = 1010;
    // 1070 x 1.01 = 1080.7 -> 1081 - 9
    assert_eq!(flow_counts(&corrected, 300), 1072);
    // A curve whose first point has a flow: its counts, now clipped.
    let mut first = curve();
    first.points[0].flow_ml = 200;
    assert_eq!(flow_counts(&first, 100), 630);
    assert!(flow_target(&first, 100).clipped);
    assert!(!flow_target(&first, 200).clipped);
    // Several points without flow: the first with one.
    let mut flat = curve();
    flat.points[1].flow_ml = 0;
    assert_eq!(flow_counts(&flat, 1), 888);
    assert!(flow_target(&flat, 999).clipped);
    assert!(!flow_target(&flat, 1000).clipped);
    // No flow anywhere: above the top, as before.
    let mut none = curve();
    none.points.iter_mut().for_each(|p| p.flow_ml = 0);
    assert_eq!(flow_counts(&none, 100), 1180);
    assert!(flow_target(&none, 100).clipped);
}

#[test]
fn flow_target_json_one_member_0_or_a_step_of_the_scale_above_qmax_it_is_clipped() {
    let c = curve();
    let ok = |s: &str| parse_flow_target_json(&c, s.as_bytes());
    assert_eq!(ok(r#"{"lpm":1.3}"#).unwrap().ml, 1300);
    assert_eq!(ok(" {\t\"lpm\" :\n2.5 } \r\n").unwrap().ml, 2500);
    assert_eq!(ok(r#"{"lpm":0}"#).unwrap().ml, 0);
    assert_eq!(ok(r#"{"lpm":0.5}"#).unwrap().ml, 500);
    assert_eq!(ok(r#"{"lpm":0.500}"#).unwrap().ml, 500);
    // The qmax of the valve clips a flow of the scale.
    let mut low = curve();
    low.qmax_ml = 2000;
    let above = parse_flow_target_json(&low, br#"{"lpm":2.1}"#).unwrap();
    assert_eq!((above.ml, above.clipped), (2000, true));
    assert!(
        !parse_flow_target_json(&low, br#"{"lpm":2.0}"#)
            .unwrap()
            .clipped
    );
    // The flows a command may ask for: 0 and 0.5 to 2.5 l/min in steps of 0.1.
    for ml in 0..=3000u32 {
        let allowed = ml == 0 || ((500..=2500).contains(&ml) && ml % 100 == 0);
        assert_eq!(flow_target_allowed(ml), allowed, "{ml}");
    }
    assert!(!flow_target_allowed(u32::MAX));
    assert_eq!(
        (FLOW_TARGET_MIN_ML, FLOW_TARGET_MAX_ML, FLOW_TARGET_STEP_ML),
        (500, 2500, 100)
    );
    for (body, err) in [
        (r#"{"lpm":1.25}"#, FlowError::Lpm),
        (r#"{"lpm":0.4}"#, FlowError::Lpm),
        (r#"{"lpm":0.001}"#, FlowError::Lpm),
        (r#"{"lpm":0.499}"#, FlowError::Lpm),
        (r#"{"lpm":0.501}"#, FlowError::Lpm),
        (r#"{"lpm":2.501}"#, FlowError::Lpm),
        (r#"{"lpm":2.6}"#, FlowError::Lpm),
        (r#"{"lpm":70.5}"#, FlowError::Lpm), // past u16 in ml/min
        ("", FlowError::Malformed),
        ("[]", FlowError::Malformed),
        ("{", FlowError::Malformed),
        ("{}", FlowError::Malformed),
        (r#"{"lpm" 1}"#, FlowError::Malformed),
        (r#"{"lpm":1"#, FlowError::Malformed),
        (r#"{"lpm":1,"x":2}"#, FlowError::Malformed),
        (r#"{"lpm":1}x"#, FlowError::Malformed),
        (r#"{"flow":1}"#, FlowError::UnknownKey),
        (r#"{"lpm":"1"}"#, FlowError::Lpm),
        (r#"{"lpm":null}"#, FlowError::Lpm),
        (r#"{"lpm":1e0}"#, FlowError::Lpm),
        (r#"{"lpm":1.2345}"#, FlowError::Lpm),
        (r#"{"lpm":-0.001}"#, FlowError::Lpm),
    ] {
        assert_eq!(ok(body), Err(err), "{body}");
    }
}

#[test]
fn a_json_string_ends_at_its_quote_and_an_escape_hides_one_byte() {
    // an escaped quote right at the start of the text
    let mut cur = Cursor::new(b"\"\\\"x\" rest");
    assert_eq!(cur.string(), Some(&b"\\\"x"[..]));
    assert!(cur.take(b' '));
    // an escaped backslash before the closing quote: the string ends there, not at a later quote
    let mut cur = Cursor::new(b"  \"ab\\\\\" , \"tail\"");
    cur.ws();
    assert_eq!(cur.string(), Some(&b"ab\\\\"[..]));
    cur.ws();
    assert!(cur.take(b','));
    // no closing quote, a control character, no opening quote
    assert_eq!(Cursor::new(b"\"ab\\\"").string(), None);
    assert_eq!(Cursor::new(b"\"a\nb\"").string(), None);
    assert_eq!(Cursor::new(b"ab\"").string(), None);
}

#[test]
fn a_request_names_its_valve_whatever_it_asks_for() {
    let target = FlowRequest::SetTarget { valve: 3, pct: 40 };
    let moved = FlowRequest::Move {
        valve: 7,
        dir: MoveDir::Open,
        counts: 120,
        max_ma: 30,
    };
    let keep = FlowRequest::Keep {
        valve: 11,
        on: true,
    };
    assert_eq!((target.valve(), moved.valve(), keep.valve()), (3, 7, 11));
}

#[test]
fn the_layer_says_whether_the_stm_supports_it() {
    let mut f = FlowLayer::new();
    f.set_supported(true);
    assert!(f.supported());
    f.set_supported(false);
    assert!(!f.supported());
}
