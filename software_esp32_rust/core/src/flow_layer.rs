//! The flow layer of a valve (Rust 2.2.8, STM 2.2.8). The flow band of a floor-heating loop can be
//! a small part of the stroke, so the layer positions a valve with a measured curve itself with
//! service moves and asks the STM to keep that position (`skeep`); the STM's own target of such a
//! valve is the fallback position it drives to when the hold is lost. A target is a percentage of
//! the stroke of the valve, `strokeCounts`, or, Rust 2.2.10, a flow in l/min through the curve.
//!
//! Rust 2.2.16: no move of the layer goes to an end stop. Every move is a number of pulses from
//! where the valve is believed to stand, a position the layer counts on from move to move, and a
//! closed valve stands at its park position below the seat of the insert. With a camera on the
//! rotameter of the loop ([`crate::flow_reg`]) the layer regulates: each reading makes a step
//! towards the target. Only the rising part of the curve changes the flow, so the layer never
//! moves a valve outside it: below the seat it parks, above the top of the curve it stops.
//!
//! Hardware-free: the per-valve configuration with its NVS blobs and JSON forms, the curve mapping
//! both ways and the positioning state machine that hands requests to the session and reads the
//! valve model. Owned by [`crate::stm_session::StmSession`].

use crate::common::{elapsed_ms, parse_uint, VALVE_COUNT};
use crate::config::crc32;
use crate::event_log::{event_default_severity, make_event, Event, EventCode};
use crate::flow_reg::{park_counts, regulate, Reading, RegInput, RegParams, RegState};
use crate::json_writer::JsonWriter;
use crate::stm_codec::{
    stop_reason_name, MoveDir, MoveResult, StopReason, STM_FLAG_FS_LEASE, STM_FLAG_NEEDS_REF,
    STM_FLAG_SVC_HOLD, STM_FLAG_SVC_KEEP,
};
use crate::valve_model::{TargetSource, ValveModel, ValveState};

/// Valves (the arrays of the layer).
const N: usize = VALVE_COUNT as usize;

/// Points of a curve (Rust 2.2.15: up to 32, before up to 16).
pub const FLOW_POINTS_MIN: usize = 2;
pub const FLOW_POINTS_MAX: usize = 32;
/// Points of a curve in NVS `flow`, all a version before 2.2.15 reads: a longer curve keeps 16 of
/// its points there ([`v1_index`]) and every point in `flowpts`.
pub const FLOW_V1_POINTS: usize = 16;
/// Pulses of a position (the svmov range).
pub const FLOW_COUNTS_MAX: u16 = 10000;
/// qmax in ml/min: 0.01 .. 20 l/min.
pub const FLOW_QMAX_MIN_ML: u16 = 10;
pub const FLOW_QMAX_MAX_ML: u16 = 20000;
/// Dead band in ml/min: 0 .. 5 l/min.
pub const FLOW_DEADBAND_MAX_ML: u16 = 5000;
/// Seconds between two positionings: 0 .. 1 h.
pub const FLOW_INTERVAL_MAX_S: u16 = 3600;
/// Pulses added to the curve counts.
pub const FLOW_OFFSET_MAX: i16 = 10000;
/// Gain x 1000: 0.1 .. 10.
pub const FLOW_GAIN_MIN_MILLI: u16 = 100;
pub const FLOW_GAIN_MAX_MILLI: u16 = 10000;
/// Current bounds of the moves (the svmov range).
pub const FLOW_MA_MIN: u8 = 5;
pub const FLOW_MA_MAX: u8 = 60;
/// Pulses of the lift (R2 of 2.2.14, not applied since 2.2.16): 0 or [`LIFT_MIN`] .. 1000.
pub const FLOW_LIFT_MAX: u16 = 1000;
/// The least lift a configuration may hold.
pub const LIFT_MIN: u16 = 60;

/// The end stop the curve counts from.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RefSide {
    /// pulses above the closed end stop (the flow rises along the curve)
    #[default]
    Closed = 0,
    /// pulses below the open end stop (the flow falls along the curve)
    Open = 1,
}

impl RefSide {
    pub fn from_raw(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Closed),
            1 => Some(Self::Open),
            _ => None,
        }
    }
}

/// "closed", "open".
pub fn ref_side_name(s: RefSide) -> &'static str {
    match s {
        RefSide::Closed => "closed",
        RefSide::Open => "open",
    }
}

/// One point of the measured curve: pulses from the reference end stop and the flow there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlowPoint {
    pub counts: u16,
    /// l/min x 1000
    pub flow_ml: u16,
}

/// The flow configuration of one valve (API `GET/POST /api/valves/{n}/flow`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlowConfig {
    pub enabled: bool,
    /// l/min x 1000: the highest flow a target can ask for
    pub qmax_ml: u16,
    /// mA: the end-stop threshold of a closing move
    pub ref_ma: u8,
    /// mA: the threshold of an opening move
    pub open_ma: u8,
    /// the position the STM drives to when the hold is lost, its target while the layer runs: a
    /// % of the STM's own scale, not of `stroke_counts`
    pub fallback_pct: u8,
    /// s between two positionings of the valve
    pub min_interval_s: u16,
    /// ml/min: a smaller change of the target flow is not applied
    pub deadband_ml: u16,
    /// pulses added to the curve counts (the flowbench correction)
    pub offset: i16,
    /// x 1000: the curve counts are multiplied by it before the offset
    pub gain_milli: u16,
    /// the end stop a positioning started from before 2.2.16; kept in the configuration, not
    /// applied: no move goes to an end stop (the curve always counts from the closed one)
    pub ref_side: RefSide,
    /// the counted open stroke from the closed end stop in pulses, a constant of the curve: 100 %
    /// of a target
    pub stroke_counts: u16,
    /// the warm-up of the closed end stop of the versions before 2.2.16; kept, not applied
    pub pre_close: bool,
    /// the lift of R2 (Rust 2.2.14); kept, not applied since 2.2.16
    pub lift_counts: u16,
    /// the seat of the insert plus a margin, corrected pulses from the closed end stop (the scale
    /// of the target counts), below the stroke: a closed valve parks `parkCounts` below it, and a
    /// loop with water that shows no flow has its valve at or below it; 0: unknown
    pub floor_counts: u16,
    /// points in use (0 or [`FLOW_POINTS_MIN`]..[`FLOW_POINTS_MAX`])
    pub count: u8,
    pub points: [FlowPoint; FLOW_POINTS_MAX],
}

impl FlowConfig {
    /// Disabled, 2.7 l/min, 34 / 30 mA, fallback 15 %, 60 s, 0.05 l/min, no correction,
    /// closed reference without a warm-up, no lift and no floor, no points.
    pub const DEFAULT: Self = Self {
        enabled: false,
        qmax_ml: 2700,
        ref_ma: 34,
        open_ma: 30,
        fallback_pct: 15,
        min_interval_s: 60,
        deadband_ml: 50,
        offset: 0,
        gain_milli: 1000,
        ref_side: RefSide::Closed,
        stroke_counts: 0,
        pre_close: false,
        lift_counts: 0,
        floor_counts: 0,
        count: 0,
        points: [FlowPoint {
            counts: 0,
            flow_ml: 0,
        }; FLOW_POINTS_MAX],
    };

    /// The points in use.
    pub fn points(&self) -> &[FlowPoint] {
        let n = usize::from(self.count).min(FLOW_POINTS_MAX);
        self.points.get(..n).unwrap_or_default()
    }

    /// The members that change where a target lands: a change repositions the valve. The points
    /// in use only: the cells behind them are not stored beyond the 16 of NVS `flow`.
    fn curve_key(&self) -> (u16, i16, u16, [u16; 2], &[FlowPoint]) {
        (
            self.qmax_ml,
            self.offset,
            self.gain_milli,
            [self.stroke_counts, self.floor_counts],
            self.points(),
        )
    }
}

impl Default for FlowConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

// ---------------------------------------------------------------- validation

/// Why a flow configuration (or its JSON) is refused; [`flow_error_text`] is the API detail.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowError {
    Malformed = 0,
    UnknownKey = 1,
    Enabled = 2,
    Qmax = 3,
    RefMa = 4,
    OpenMa = 5,
    FallbackPct = 6,
    MinInterval = 7,
    Deadband = 8,
    Offset = 9,
    Gain = 10,
    /// the shape of `points`
    Points = 11,
    /// the number of points
    PointCount = 12,
    PointCounts = 13,
    PointFlow = 14,
    RefSide = 15,
    PreClose = 16,
    StrokeCounts = 17,
    /// `POST /api/valves/{n}/flow/target`
    Lpm = 18,
    LiftCounts = 19,
    FloorCounts = 20,
    /// a lift with the closed reference
    LiftRefSide = 21,
    /// a lift without a floor
    LiftFloor = 22,
    /// `POST /api/flow/reg`
    RegEnabled = 23,
    RegGain = 24,
    RegDeadband = 25,
    RegMinStep = 26,
    RegMaxStep = 27,
    RegPlay = 28,
    RegSettle = 29,
    RegStale = 30,
    RegPark = 31,
    RegTop = 32,
    /// `POST /api/valves/{n}/flow/camera`
    CameraTopic = 33,
}

/// The API detail of an error.
pub fn flow_error_text(e: FlowError) -> &'static str {
    match e {
        FlowError::Malformed => "malformed JSON",
        FlowError::UnknownKey => "unknown key",
        FlowError::Enabled => "enabled true|false",
        FlowError::Qmax => "qmax 0.01..20 l/min",
        FlowError::RefMa => "refmA 5..60",
        FlowError::OpenMa => "openmA 5..60",
        FlowError::FallbackPct => "fallbackPct 0..100",
        FlowError::MinInterval => "minIntervalS 0..3600",
        FlowError::Deadband => "deadbandLpm 0..5",
        FlowError::Offset => "offset -10000..10000",
        FlowError::Gain => "gain 0.1..10",
        FlowError::Points => "points [[counts,lpm],...]",
        FlowError::PointCount => "points 2..32 (enabled needs them)",
        FlowError::PointCounts => "points counts 0..10000, increasing",
        FlowError::PointFlow => "points lpm 0..65.535, non-decreasing",
        FlowError::RefSide => "refSide closed|open",
        FlowError::PreClose => "preClose true|false",
        FlowError::StrokeCounts => "strokeCounts 0..10000 (enabled or refSide open needs 1..)",
        FlowError::Lpm => "lpm 0 or 0.5..2.5 in steps of 0.1",
        FlowError::LiftCounts => "liftCounts 0 or 60..1000",
        FlowError::FloorCounts => "floorCounts 0..10000, below strokeCounts",
        FlowError::LiftRefSide => "liftCounts above 0 needs refSide open",
        FlowError::LiftFloor => "liftCounts above 0 needs floorCounts above 0",
        FlowError::RegEnabled => "enabled true|false",
        FlowError::RegGain => "gainPct 10..100",
        FlowError::RegDeadband => "deadbandLpm 0..1",
        FlowError::RegMinStep => "minStep 1..1000",
        FlowError::RegMaxStep => "maxStep minStep..1000",
        FlowError::RegPlay => "playCounts 0..1000",
        FlowError::RegSettle => "settleS 0..600",
        FlowError::RegStale => "staleS above settleS, at most 3600",
        FlowError::RegPark => "parkCounts 0..1000",
        FlowError::RegTop => "topCounts 0..1000",
        FlowError::CameraTopic => "topic at most 95 bytes, no wildcard, no escape",
    }
}

/// The rules of [`FlowConfig`]: qmax 0.01..20 l/min, both currents 5..60 mA, the fallback
/// 0..100 %, the interval 0..3600 s, the dead band 0..5 l/min, the offset -10000..10000, the
/// gain 0.1..10, the stroke 0..10000 (at least 1 when enabled or with the open reference: a % of
/// the stroke needs it), the lift 0 or 60..1000 (above 0 with the open reference and a floor
/// only), the floor 0..10000 and below a stroke, no points or 2..32 (an enabled layer needs them)
/// with counts strictly increasing (the first may be 0, every one at most 10000) and flows
/// non-decreasing.
pub fn validate_flow_config(c: &FlowConfig) -> Result<(), FlowError> {
    if !(FLOW_QMAX_MIN_ML..=FLOW_QMAX_MAX_ML).contains(&c.qmax_ml) {
        return Err(FlowError::Qmax);
    }
    if !(FLOW_MA_MIN..=FLOW_MA_MAX).contains(&c.ref_ma) {
        return Err(FlowError::RefMa);
    }
    if !(FLOW_MA_MIN..=FLOW_MA_MAX).contains(&c.open_ma) {
        return Err(FlowError::OpenMa);
    }
    if c.fallback_pct > 100 {
        return Err(FlowError::FallbackPct);
    }
    if c.min_interval_s > FLOW_INTERVAL_MAX_S {
        return Err(FlowError::MinInterval);
    }
    if c.deadband_ml > FLOW_DEADBAND_MAX_ML {
        return Err(FlowError::Deadband);
    }
    if !(-FLOW_OFFSET_MAX..=FLOW_OFFSET_MAX).contains(&c.offset) {
        return Err(FlowError::Offset);
    }
    if !(FLOW_GAIN_MIN_MILLI..=FLOW_GAIN_MAX_MILLI).contains(&c.gain_milli) {
        return Err(FlowError::Gain);
    }
    let needs_stroke = c.enabled || c.ref_side == RefSide::Open;
    if c.stroke_counts > FLOW_COUNTS_MAX || (needs_stroke && c.stroke_counts == 0) {
        return Err(FlowError::StrokeCounts);
    }
    if c.lift_counts != 0 && !(LIFT_MIN..=FLOW_LIFT_MAX).contains(&c.lift_counts) {
        return Err(FlowError::LiftCounts);
    }
    if c.floor_counts > FLOW_COUNTS_MAX
        || (c.stroke_counts > 0 && c.floor_counts >= c.stroke_counts)
    {
        return Err(FlowError::FloorCounts);
    }
    if c.lift_counts > 0 && c.ref_side != RefSide::Open {
        return Err(FlowError::LiftRefSide);
    }
    if c.lift_counts > 0 && c.floor_counts == 0 {
        return Err(FlowError::LiftFloor);
    }
    let n = usize::from(c.count);
    if n > FLOW_POINTS_MAX || (n != 0 && n < FLOW_POINTS_MIN) || (c.enabled && n == 0) {
        return Err(FlowError::PointCount);
    }
    let mut prev: Option<FlowPoint> = None;
    for &p in c.points() {
        if p.counts > FLOW_COUNTS_MAX {
            return Err(FlowError::PointCounts);
        }
        if let Some(q) = prev {
            if p.counts <= q.counts {
                return Err(FlowError::PointCounts);
            }
            if p.flow_ml < q.flow_ml {
                return Err(FlowError::PointFlow);
            }
        }
        prev = Some(p);
    }
    Ok(())
}

// ---------------------------------------------------------------- mapping

/// The curve counts of a flow: the first position where the piecewise-linear curve reaches
/// `flow_ml`; the first point's counts at or below its flow, the counts of the first point with
/// a flow above 0 for a flow above 0 below that point's flow (Rust 2.2.15: no position between a
/// point without flow and it), the last point's counts above the last flow (rounded to the
/// nearest pulse). 0 without points.
pub fn curve_counts(c: &FlowConfig, flow_ml: u32) -> u16 {
    let Some((&first, rest)) = c.points().split_first() else {
        return 0;
    };
    if flow_ml <= u32::from(first.flow_ml) {
        return first.counts;
    }
    let mut prev = first;
    for &p in rest {
        if flow_ml <= u32::from(p.flow_ml) {
            if prev.flow_ml == 0 {
                // 0 < flow <= p.flow: p is the first point with a flow
                return p.counts;
            }
            // prev.flow < flow <= p.flow: the flow rises on this segment
            let dq = u64::from(p.flow_ml.saturating_sub(prev.flow_ml)).max(1);
            let dc = u64::from(p.counts.saturating_sub(prev.counts));
            let q = u64::from(flow_ml).saturating_sub(u64::from(prev.flow_ml));
            let add = (q * dc * 2 + dq) / (2 * dq);
            return prev.counts.saturating_add(add.min(dc) as u16);
        }
        prev = p;
    }
    prev.counts
}

/// The flow of the curve at `counts` in ml/min: linear between the points, the first point's
/// flow below it, the last point's flow above it. 0 without points.
pub fn curve_flow(c: &FlowConfig, counts: u16) -> u32 {
    let Some((&first, rest)) = c.points().split_first() else {
        return 0;
    };
    if counts <= first.counts {
        return u32::from(first.flow_ml);
    }
    let mut prev = first;
    for &p in rest {
        if counts <= p.counts {
            // prev.counts < counts <= p.counts
            let dc = i64::from(p.counts.saturating_sub(prev.counts)).max(1);
            let dq = i64::from(p.flow_ml) - i64::from(prev.flow_ml);
            let x = i64::from(counts.saturating_sub(prev.counts));
            // rounded to the nearest, the sign of dq kept
            let add = (x * dq * 2 + dc * dq.signum()) / (2 * dc);
            return (i64::from(prev.flow_ml) + add).clamp(0, i64::from(u16::MAX)) as u32;
        }
        prev = p;
    }
    u32::from(prev.flow_ml)
}

/// round(gain x raw) + offset, 1..10000.
fn corrected_counts(c: &FlowConfig, raw: u16) -> u16 {
    let scaled = (i64::from(raw) * i64::from(c.gain_milli) + 500) / 1000;
    (scaled + i64::from(c.offset)).clamp(1, i64::from(FLOW_COUNTS_MAX)) as u16
}

/// The curve counts behind corrected pulses: (counts - offset) / gain, rounded, at least 0.
fn raw_counts(c: &FlowConfig, corrected: u16) -> u16 {
    let gain = i64::from(c.gain_milli.max(1));
    let v = (i64::from(corrected) - i64::from(c.offset)) * 1000;
    if v <= 0 {
        return 0;
    }
    ((v + gain / 2) / gain).min(i64::from(u16::MAX)) as u16
}

/// The position of a target of `pct` % of the stroke in pulses above the closed end stop: pct x
/// strokeCounts / 100, rounded; 0 is closed, 100 the open end stop. The curve and its correction
/// have no part in it.
pub fn target_counts(c: &FlowConfig, pct: u8) -> u16 {
    ((u32::from(pct) * u32::from(c.stroke_counts) + 50) / 100) as u16
}

/// `counts` in % of the stroke, rounded, at most 100; 0 without a stroke.
pub fn stroke_pct(c: &FlowConfig, counts: u16) -> u8 {
    let stroke = u32::from(c.stroke_counts);
    let scaled = u32::from(counts) * 100 + stroke / 2;
    scaled.checked_div(stroke).unwrap_or(0).min(100) as u8
}

/// The position of a flow on the curve: round(offset + gain x curve counts), 1..10000, the flow at
/// most qmax; 0 for no flow.
pub fn flow_counts(c: &FlowConfig, flow_ml: u32) -> u16 {
    if flow_ml == 0 {
        return 0;
    }
    corrected_counts(c, curve_counts(c, flow_ml.min(u32::from(c.qmax_ml))))
}

/// The flow the layer estimates at `counts` corrected pulses (ml/min); 0 at 0 (closed).
pub fn counts_flow(c: &FlowConfig, counts: u16) -> u32 {
    if counts == 0 {
        return 0;
    }
    curve_flow(c, raw_counts(c, counts))
}

/// The flows a command may ask for (Rust 2.2.16): 0, which closes the valve, and 0.5 to 2.5 l/min
/// in steps of 0.1. The camera reads a rotameter in steps of 0.05 l/min up to 2.7 l/min and takes
/// less than 0.1 l/min for none, so a target lies on a line of the scale, with room above it.
pub const FLOW_TARGET_MIN_ML: u16 = 500;
pub const FLOW_TARGET_MAX_ML: u16 = 2500;
pub const FLOW_TARGET_STEP_ML: u16 = 100;

/// `ml` ml/min is a flow a command may ask for.
pub fn flow_target_allowed(ml: u32) -> bool {
    let range = u32::from(FLOW_TARGET_MIN_ML)..=u32::from(FLOW_TARGET_MAX_ML);
    ml == 0 || (range.contains(&ml) && ml.is_multiple_of(u32::from(FLOW_TARGET_STEP_ML)))
}

/// What a flow asked for in l/min becomes on a valve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlowTarget {
    /// the target it is kept as, ml/min: at most qmax
    pub ml: u16,
    /// the desired target it means: its position in % of the stroke
    pub pct: u8,
    /// ml/min the curve gives at that position: the top of the curve when `clipped` from above
    pub flow_ml: u32,
    /// the flow lies above qmax or above the last point of the curve, or above 0 below the first
    /// flow above 0 of the curve (Rust 2.2.15)
    pub clipped: bool,
}

/// The target of `flow_ml` ml/min.
pub fn flow_target(c: &FlowConfig, flow_ml: u32) -> FlowTarget {
    let ml = flow_ml.min(u32::from(c.qmax_ml));
    let counts = flow_counts(c, ml);
    let top = c.points().last().map_or(0, |p| u32::from(p.flow_ml));
    // the least flow of the curve: the first above 0
    let least = c
        .points()
        .iter()
        .find(|p| p.flow_ml > 0)
        .map_or(0, |p| u32::from(p.flow_ml));
    FlowTarget {
        ml: ml as u16,
        pct: stroke_pct(c, counts),
        flow_ml: counts_flow(c, counts),
        clipped: flow_ml > ml || ml > top || (1..least).contains(&ml),
    }
}

// ---------------------------------------------------------------- NVS blob

/// One valve in the blob.
pub const FLOW_RECORD_SIZE: usize = 19 + 4 * FLOW_V1_POINTS;
/// NVS `vdmrev/flow`: "VDMF" (4), version 1 (1), count 12 (1), 12 records, CRC-32 (4). The blob
/// of Rust 2.2.8 .. 2.2.13 byte for byte: the lift and the floor (Rust 2.2.14) are in
/// `flowlift` ([`FLOW_LIFT_BLOB_SIZE`]), a curve of more than 16 points (Rust 2.2.15) in
/// `flowpts` ([`FLOW_POINTS_BLOB_MAX`]), which an older version ignores.
pub const FLOW_BLOB_SIZE: usize = 6 + N * FLOW_RECORD_SIZE + 4;

const FLOW_MAGIC: [u8; 4] = *b"VDMF";
const FLOW_VERSION: u8 = 1;
const RECORDS_AT: usize = 6;
const FLOW_CRC_AT: usize = RECORDS_AT + N * FLOW_RECORD_SIZE;
const _: () = assert!(FLOW_CRC_AT + 4 == FLOW_BLOB_SIZE);
const POINTS_AT: usize = 19;

/// The index in the curve of `n` points of the `k`-th of the 16 points of its record in NVS
/// `flow`: `k` up to 16 points (the cells behind them too, as before 2.2.15), else
/// round(k x (n - 1) / 15): the first point, the last and 14 evenly spaced by index between them.
fn v1_index(n: usize, k: usize) -> usize {
    if n <= FLOW_V1_POINTS {
        return k;
    }
    let span = FLOW_V1_POINTS - 1;
    (2 * k * (n - 1) + span) / (2 * span)
}

/// The 16 points of the record of `c` in NVS `flow` ([`v1_index`]).
fn v1_cells(c: &FlowConfig) -> [FlowPoint; FLOW_V1_POINTS] {
    let n = c.points().len();
    core::array::from_fn(|k| c.points.get(v1_index(n, k)).copied().unwrap_or_default())
}

/// Record: enabled (1), qmax (2), refmA (1), openmA (1), fallbackPct (1), minIntervalS (2),
/// deadband (2), offset (2), gain (2), refSide (1), preClose (1), strokeCounts (2), count (1),
/// 16 x {counts (2), flow (2)}; little endian. A curve of more than 16 points has 16 of them
/// there ([`v1_cells`]), as a version before 2.2.15 reads them.
fn encode_record(c: &FlowConfig, out: &mut [u8; FLOW_RECORD_SIZE]) {
    out[0] = u8::from(c.enabled);
    out[1..3].copy_from_slice(&c.qmax_ml.to_le_bytes());
    out[3] = c.ref_ma;
    out[4] = c.open_ma;
    out[5] = c.fallback_pct;
    out[6..8].copy_from_slice(&c.min_interval_s.to_le_bytes());
    out[8..10].copy_from_slice(&c.deadband_ml.to_le_bytes());
    out[10..12].copy_from_slice(&c.offset.to_le_bytes());
    out[12..14].copy_from_slice(&c.gain_milli.to_le_bytes());
    out[14] = c.ref_side as u8;
    out[15] = u8::from(c.pre_close);
    out[16..18].copy_from_slice(&c.stroke_counts.to_le_bytes());
    out[18] = c.count.min(FLOW_V1_POINTS as u8);
    let (cells, _) = out[POINTS_AT..].as_chunks_mut::<4>();
    for (cell, p) in cells.iter_mut().zip(&v1_cells(c)) {
        cell[..2].copy_from_slice(&p.counts.to_le_bytes());
        cell[2..].copy_from_slice(&p.flow_ml.to_le_bytes());
    }
}

fn flag(b: u8) -> Option<bool> {
    match b {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// A record, no lift and no floor.
fn decode_record(b: &[u8; FLOW_RECORD_SIZE]) -> Option<FlowConfig> {
    let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let mut c = FlowConfig {
        enabled: flag(b[0])?,
        qmax_ml: u16_at(1),
        ref_ma: b[3],
        open_ma: b[4],
        fallback_pct: b[5],
        min_interval_s: u16_at(6),
        deadband_ml: u16_at(8),
        offset: i16::from_le_bytes([b[10], b[11]]),
        gain_milli: u16_at(12),
        ref_side: RefSide::from_raw(b[14])?,
        pre_close: flag(b[15])?,
        stroke_counts: u16_at(16),
        lift_counts: 0,
        floor_counts: 0,
        count: b[18],
        points: [FlowPoint::default(); FLOW_POINTS_MAX],
    };
    let (cells, _) = b[POINTS_AT..].as_chunks::<4>();
    for (p, cell) in c.points.iter_mut().zip(cells) {
        p.counts = u16::from_le_bytes([cell[0], cell[1]]);
        p.flow_ml = u16::from_le_bytes([cell[2], cell[3]]);
    }
    // A record before 2.2.11 may be enabled without a stroke: not a bad blob, the valve stays off.
    c.enabled &= c.stroke_counts != 0;
    validate_flow_config(&c).ok().map(|()| c)
}

/// Writes the blob; returns [`FLOW_BLOB_SIZE`].
pub fn encode_flow_configs(c: &[FlowConfig; N], out: &mut [u8; FLOW_BLOB_SIZE]) -> usize {
    out[..4].copy_from_slice(&FLOW_MAGIC);
    out[4] = FLOW_VERSION;
    out[5] = VALVE_COUNT;
    let (records, _) = out[RECORDS_AT..FLOW_CRC_AT].as_chunks_mut::<FLOW_RECORD_SIZE>();
    for (r, cfg) in records.iter_mut().zip(c) {
        encode_record(cfg, r);
    }
    let sum = crc32(&out[..FLOW_CRC_AT], 0);
    out[FLOW_CRC_AT..].copy_from_slice(&sum.to_le_bytes());
    FLOW_BLOB_SIZE
}

/// false (out = defaults) for another length, a bad magic/version/count/CRC or a record that
/// fails [`validate_flow_config`]. Every lift and floor is 0 ([`decode_flow_lifts`] adds them).
pub fn decode_flow_configs(data: &[u8], out: &mut [FlowConfig; N]) -> bool {
    *out = [FlowConfig::DEFAULT; N];
    let Ok(b) = <&[u8; FLOW_BLOB_SIZE]>::try_from(data) else {
        return false;
    };
    let (body, crc) = b.split_at(FLOW_CRC_AT);
    if body[..4] != FLOW_MAGIC || body[4] != FLOW_VERSION || body[5] != VALVE_COUNT {
        return false;
    }
    if crc != crc32(body, 0).to_le_bytes().as_slice() {
        return false;
    }
    let mut decoded = [FlowConfig::DEFAULT; N];
    let (records, _) = body[RECORDS_AT..].as_chunks::<FLOW_RECORD_SIZE>();
    for (slot, r) in decoded.iter_mut().zip(records) {
        let Some(c) = decode_record(r) else {
            return false;
        };
        *slot = c;
    }
    *out = decoded;
    true
}

/// NVS `vdmrev/flowlift` (Rust 2.2.14): "VDML" (4), version 1 (1), count 12 (1), 12 x
/// {liftCounts (2), floorCounts (2)}, CRC-32 (4); little endian.
pub const FLOW_LIFT_BLOB_SIZE: usize = 6 + N * 4 + 4;

const FLOW_LIFT_MAGIC: [u8; 4] = *b"VDML";
const FLOW_LIFT_VERSION: u8 = 1;
const FLOW_LIFT_CRC_AT: usize = RECORDS_AT + N * 4;

/// Writes the lift and the floor of every valve.
pub fn encode_flow_lifts(c: &[FlowConfig; N], out: &mut [u8; FLOW_LIFT_BLOB_SIZE]) {
    out[..4].copy_from_slice(&FLOW_LIFT_MAGIC);
    out[4] = FLOW_LIFT_VERSION;
    out[5] = VALVE_COUNT;
    let (records, _) = out[RECORDS_AT..FLOW_LIFT_CRC_AT].as_chunks_mut::<4>();
    for (r, cfg) in records.iter_mut().zip(c) {
        r[..2].copy_from_slice(&cfg.lift_counts.to_le_bytes());
        r[2..].copy_from_slice(&cfg.floor_counts.to_le_bytes());
    }
    let sum = crc32(&out[..FLOW_LIFT_CRC_AT], 0);
    out[FLOW_LIFT_CRC_AT..].copy_from_slice(&sum.to_le_bytes());
}

/// The lift and the floor of every valve of `out`, the set [`decode_flow_configs`] gave, from
/// the blob of [`encode_flow_lifts`]: false (every lift and floor 0) for another length or a bad
/// magic/version/count/CRC. A valve whose configuration its pair would break (another reference
/// side or stroke, saved by a version before 2.2.14) gets 0 and 0.
pub fn decode_flow_lifts(data: &[u8], out: &mut [FlowConfig; N]) -> bool {
    for c in out.iter_mut() {
        c.lift_counts = 0;
        c.floor_counts = 0;
    }
    let Ok(b) = <&[u8; FLOW_LIFT_BLOB_SIZE]>::try_from(data) else {
        return false;
    };
    let (body, crc) = b.split_at(FLOW_LIFT_CRC_AT);
    if body[..4] != FLOW_LIFT_MAGIC || body[4] != FLOW_LIFT_VERSION || body[5] != VALVE_COUNT {
        return false;
    }
    if crc != crc32(body, 0).to_le_bytes().as_slice() {
        return false;
    }
    let (records, _) = body[RECORDS_AT..].as_chunks::<4>();
    for (c, r) in out.iter_mut().zip(records) {
        let with = FlowConfig {
            lift_counts: u16::from_le_bytes([r[0], r[1]]),
            floor_counts: u16::from_le_bytes([r[2], r[3]]),
            ..*c
        };
        if validate_flow_config(&with).is_ok() {
            *c = with;
        }
    }
    true
}

/// NVS `vdmrev/flowpts` (Rust 2.2.15), only while a curve has more than 16 points: "VDMP" (4),
/// version 2 (1), count 12 (1), 12 x the CRC-32 of the valve's record in `flow` as the same save
/// wrote it (4), 12 x the points of the valve (1; 0: its record in `flow` holds its curve, else
/// 17..32), the points of those valves one valve after the other, each {counts (2), flow (2)},
/// CRC-32 (4); little endian. A save writes it before `flow`, so a record of 16 points of a longer
/// curve is in `flow` only while `flowpts` holds that curve. The longest blob: every valve with 32
/// points.
pub const FLOW_POINTS_BLOB_MAX: usize = TABLES_AT + N * 4 * FLOW_POINTS_MAX + 4;

const FLOW_POINTS_MAGIC: [u8; 4] = *b"VDMP";
const FLOW_POINTS_VERSION: u8 = 2;
const COUNTS_AT: usize = RECORDS_AT + 4 * N;
const TABLES_AT: usize = COUNTS_AT + N;

/// The CRC-32 of the record of `c` in NVS `flow`: `flowpts` names with it the record of every
/// valve that the same save wrote.
fn record_crc(c: &FlowConfig) -> u32 {
    let mut record = [0; FLOW_RECORD_SIZE];
    encode_record(c, &mut record);
    crc32(&record, 0)
}

/// The valves of `c` with 16 points, one bit each (bit 0: valve 1).
fn sixteen_points(c: &[FlowConfig; N]) -> u16 {
    c.iter()
        .enumerate()
        .filter(|(_, c)| usize::from(c.count) == FLOW_V1_POINTS)
        .fold(0, |mask, (v, _)| mask | 1 << v)
}

/// Writes the records of `flow` the set gives and the curves of more than 16 points, and returns
/// the length of the blob; 0 (no blob: the key goes) when the record of every valve in `flow`
/// holds its curve.
pub fn encode_flow_points(c: &[FlowConfig; N], out: &mut [u8; FLOW_POINTS_BLOB_MAX]) -> usize {
    out[..4].copy_from_slice(&FLOW_POINTS_MAGIC);
    out[4] = FLOW_POINTS_VERSION;
    out[5] = VALVE_COUNT;
    let (records, rest) = out[RECORDS_AT..].split_at_mut(COUNTS_AT - RECORDS_AT);
    let (records, _) = records.as_chunks_mut::<4>();
    let (counts, rest) = rest.split_at_mut(N);
    let (cells, _) = rest.as_chunks_mut::<4>();
    let mut cells = cells.iter_mut();
    let mut total = 0;
    for ((record, n), cfg) in records.iter_mut().zip(counts.iter_mut()).zip(c) {
        record.copy_from_slice(&record_crc(cfg).to_le_bytes());
        let pts = cfg.points();
        *n = 0;
        if pts.len() > FLOW_V1_POINTS {
            *n = pts.len() as u8;
            total += pts.len();
            for (p, cell) in pts.iter().zip(cells.by_ref()) {
                cell[..2].copy_from_slice(&p.counts.to_le_bytes());
                cell[2..].copy_from_slice(&p.flow_ml.to_le_bytes());
            }
        }
    }
    if total == 0 {
        return 0;
    }
    let crc_at = TABLES_AT + 4 * total;
    let sum = crc32(&out[..crc_at], 0);
    out[crc_at..crc_at + 4].copy_from_slice(&sum.to_le_bytes());
    crc_at + 4
}

/// The curves of more than 16 points from the blob of [`encode_flow_points`] into `out`, the set
/// [`decode_flow_configs`] gave. A valve takes its curve only where the 16 points of its record
/// in `flow` are the ones [`v1_cells`] keeps of it and its configuration allows it; else (a save
/// wrote `flowpts` and not `flow`, or a version before 2.2.15 wrote another curve to `flow`) it
/// keeps the points of `flow`.
///
/// Returns whether the blob was good and the valves (one bit each) that keep 16 points of `flow`
/// the blob does not vouch for, which may be 16 of a longer curve: with no key (`None`) none, since
/// a save writes `flowpts` before `flow`; with a bad blob (unreadable, magic, version, count, CRC,
/// a number of points other than 0 and 17..32, a length that does not fit them) every valve with
/// 16 points; with a good one every valve with 16 points but those whose record the blob names
/// as holding the whole curve.
pub fn decode_flow_points(data: Option<&[u8]>, out: &mut [FlowConfig; N]) -> (bool, u16) {
    let Some(data) = data else {
        return (false, 0);
    };
    let bad = (false, sixteen_points(out));
    let Some((body, crc)) = data.split_last_chunk::<4>() else {
        return bad;
    };
    let (Some(head), Some(records), Some(counts)) = (
        body.get(..RECORDS_AT),
        body.get(RECORDS_AT..COUNTS_AT),
        body.get(COUNTS_AT..TABLES_AT),
    ) else {
        return bad;
    };
    if head[..4] != FLOW_POINTS_MAGIC
        || head[4] != FLOW_POINTS_VERSION
        || head[5] != VALVE_COUNT
        || counts
            .iter()
            .any(|&n| n != 0 && !(FLOW_V1_POINTS + 1..=FLOW_POINTS_MAX).contains(&usize::from(n)))
    {
        return bad;
    }
    let total: usize = counts.iter().map(|&n| usize::from(n)).sum();
    if body.len() != TABLES_AT + 4 * total || *crc != crc32(body, 0).to_le_bytes() {
        return bad;
    }
    let (records, _) = records.as_chunks::<4>();
    let (cells, _) = body[TABLES_AT..].as_chunks::<4>();
    let mut cells = cells.iter();
    let mut unvouched = 0;
    for (v, ((c, &n), record)) in out.iter_mut().zip(counts).zip(records).enumerate() {
        let named = u32::from_le_bytes(*record) == record_crc(c);
        let mut with = FlowConfig { count: n, ..*c };
        for (p, cell) in with
            .points
            .iter_mut()
            .zip(cells.by_ref().take(usize::from(n)))
        {
            p.counts = u16::from_le_bytes([cell[0], cell[1]]);
            p.flow_ml = u16::from_le_bytes([cell[2], cell[3]]);
        }
        let kept = usize::from(c.count) == FLOW_V1_POINTS
            && v1_cells(&with)[..] == c.points[..FLOW_V1_POINTS];
        if n != 0 && kept && validate_flow_config(&with).is_ok() {
            *c = with;
        }
        // the blob vouches for 16 points only as the whole curve of the record it names
        if usize::from(c.count) == FLOW_V1_POINTS && !(named && n == 0) {
            unvouched |= 1 << v;
        }
    }
    (true, unvouched)
}

/// After [`decode_flow_points`] of `flowpts`: a valve of `out` whose record in `flow` holds the 16
/// points [`v1_cells`] keeps of its curve in `held` (the blob of [`encode_flow_points`] of the set
/// in RAM: after a failed save the set before it) takes that curve. Returns `unvouched` without the
/// valves that took one.
pub fn keep_held_curves(held: &[u8], out: &mut [FlowConfig; N], unvouched: u16) -> u16 {
    decode_flow_points(Some(held), out);
    unvouched & sixteen_points(out)
}

// ---------------------------------------------------------------- JSON

/// `{"enabled":..,"qmax":2.700,"refmA":34,"openmA":30,"fallbackPct":15,"minIntervalS":60,
/// "deadbandLpm":0.050,"offset":0,"gain":1.000,"refSide":"closed","strokeCounts":0,
/// "preClose":false,"liftCounts":0,"floorCounts":0,"points":[[300,0.000],...]}` (the flows with
/// three decimals).
pub fn write_flow_config_json(jw: &mut JsonWriter<'_>, c: &FlowConfig) {
    jw.begin_object();
    jw.kv("enabled", c.enabled);
    jw.key("qmax");
    jw.fixed(i32::from(c.qmax_ml), 3);
    jw.kv("refmA", c.ref_ma);
    jw.kv("openmA", c.open_ma);
    jw.kv("fallbackPct", c.fallback_pct);
    jw.kv("minIntervalS", c.min_interval_s);
    jw.key("deadbandLpm");
    jw.fixed(i32::from(c.deadband_ml), 3);
    jw.kv("offset", c.offset);
    jw.key("gain");
    jw.fixed(i32::from(c.gain_milli), 3);
    jw.kv("refSide", ref_side_name(c.ref_side));
    jw.kv("strokeCounts", c.stroke_counts);
    jw.kv("preClose", c.pre_close);
    jw.kv("liftCounts", c.lift_counts);
    jw.kv("floorCounts", c.floor_counts);
    jw.key("points");
    jw.begin_array();
    for p in c.points() {
        jw.begin_array();
        jw.value(p.counts);
        jw.fixed(i32::from(p.flow_ml), 3);
        jw.end_array();
    }
    jw.end_array();
    jw.end_object();
}

/// What reads the value of a key of a JSON object ([`Cursor::members`]).
pub(crate) type Member<'c, 'a> = dyn FnMut(&mut Cursor<'a>, &'a [u8]) -> Result<(), FlowError> + 'c;

/// The text of a JSON document being read.
pub(crate) struct Cursor<'a> {
    s: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(s: &'a [u8]) -> Self {
        Self { s, pos: 0 }
    }

    /// A flat JSON object and nothing after it: `member` reads the value of each of its keys.
    pub(crate) fn members(&mut self, member: &mut Member<'_, 'a>) -> Result<(), FlowError> {
        self.ws();
        if !self.take(b'{') {
            return Err(FlowError::Malformed);
        }
        self.ws();
        if !self.take(b'}') {
            loop {
                self.ws();
                let key = self.string().ok_or(FlowError::Malformed)?;
                self.ws();
                if !self.take(b':') {
                    return Err(FlowError::Malformed);
                }
                member(self, key)?;
                self.ws();
                if self.take(b'}') {
                    break;
                }
                if !self.take(b',') {
                    return Err(FlowError::Malformed);
                }
            }
        }
        self.ws();
        if self.pos != self.s.len() {
            return Err(FlowError::Malformed);
        }
        Ok(())
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.pos).copied()
    }

    pub(crate) fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    /// The next byte is `c`: consumed.
    fn take(&mut self, c: u8) -> bool {
        if self.peek() == Some(c) {
            self.pos += 1;
            return true;
        }
        false
    }

    /// The next bytes are `word`: consumed.
    fn word(&mut self, word: &[u8]) -> bool {
        let rest = self.s.get(self.pos..).unwrap_or_default();
        if rest.starts_with(word) {
            self.pos += word.len();
            return true;
        }
        false
    }

    /// A JSON string (the quotes consumed, escapes kept as written): its bytes.
    pub(crate) fn string(&mut self) -> Option<&'a [u8]> {
        if !self.take(b'"') {
            return None;
        }
        let start = self.pos;
        loop {
            match self.peek()? {
                b'"' => {
                    let s = self.s.get(start..self.pos)?;
                    self.pos += 1;
                    return Some(s);
                }
                b'\\' => self.pos += 2,
                c if c < 0x20 => return None,
                _ => self.pos += 1,
            }
        }
    }

    /// A JSON number without an exponent: its value x 1000 (at most three decimals; more, an
    /// exponent or a value beyond 2000000 is a malformed number for the layer).
    pub(crate) fn milli(&mut self) -> Option<i32> {
        let neg = self.take(b'-');
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        let int = self.s.get(start..self.pos)?;
        if int.is_empty() || (int.len() > 1 && int[0] == b'0') {
            return None;
        }
        let mut v = i64::from(parse_uint(int, 2_000_000)?) * 1000;
        if self.take(b'.') {
            let start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            let frac = self.s.get(start..self.pos)?;
            if frac.is_empty() || frac.len() > 3 {
                return None;
            }
            let mut f = i64::from(parse_uint(frac, 999)?);
            for _ in frac.len()..3 {
                f *= 10;
            }
            v += f;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            return None;
        }
        i32::try_from(if neg { -v } else { v }).ok()
    }

    /// A JSON bool, else `err`.
    pub(crate) fn boolean(&mut self, err: FlowError) -> Result<bool, FlowError> {
        if self.word(b"true") {
            Ok(true)
        } else if self.word(b"false") {
            Ok(false)
        } else {
            Err(err)
        }
    }
}

/// An integer key: a whole number in `min..=max`, else `err`.
pub(crate) fn integer(v: i32, min: i64, max: i64, err: FlowError) -> Result<i64, FlowError> {
    if v % 1000 != 0 {
        return Err(err);
    }
    let n = i64::from(v / 1000);
    if !(min..=max).contains(&n) {
        return Err(err);
    }
    Ok(n)
}

/// `points`: `[[counts, lpm], ...]` into `c.points`/`c.count` (the shape only; the rules are
/// [`validate_flow_config`]'s).
fn read_points(cur: &mut Cursor<'_>, c: &mut FlowConfig) -> Result<(), FlowError> {
    if !cur.take(b'[') {
        return Err(FlowError::Points);
    }
    let mut n = 0usize;
    cur.ws();
    if cur.take(b']') {
        c.count = 0;
        return Ok(());
    }
    loop {
        cur.ws();
        if !cur.take(b'[') {
            return Err(FlowError::Points);
        }
        cur.ws();
        let counts = cur.milli().ok_or(FlowError::Points)?;
        let counts = integer(counts, 0, i64::from(u16::MAX), FlowError::PointCounts)?;
        cur.ws();
        if !cur.take(b',') {
            return Err(FlowError::Points);
        }
        cur.ws();
        let flow = cur.milli().ok_or(FlowError::Points)?;
        if !(0..=i32::from(u16::MAX)).contains(&flow) {
            return Err(FlowError::PointFlow);
        }
        cur.ws();
        if !cur.take(b']') {
            return Err(FlowError::Points);
        }
        let Some(p) = c.points.get_mut(n) else {
            return Err(FlowError::PointCount);
        };
        *p = FlowPoint {
            counts: counts as u16,
            flow_ml: flow as u16,
        };
        n += 1;
        cur.ws();
        if cur.take(b']') {
            break;
        }
        if !cur.take(b',') {
            return Err(FlowError::Points);
        }
    }
    c.count = n as u8;
    Ok(())
}

/// Applies one member to `c`.
fn apply_member(cur: &mut Cursor<'_>, key: &[u8], c: &mut FlowConfig) -> Result<(), FlowError> {
    cur.ws();
    match key {
        b"enabled" => c.enabled = cur.boolean(FlowError::Enabled)?,
        b"preClose" => c.pre_close = cur.boolean(FlowError::PreClose)?,
        b"refSide" => {
            let s = cur.string().ok_or(FlowError::RefSide)?;
            c.ref_side = match s {
                b"closed" => RefSide::Closed,
                b"open" => RefSide::Open,
                _ => return Err(FlowError::RefSide),
            };
        }
        b"points" => read_points(cur, c)?,
        _ => {
            let err = match key {
                b"qmax" => FlowError::Qmax,
                b"refmA" => FlowError::RefMa,
                b"openmA" => FlowError::OpenMa,
                b"fallbackPct" => FlowError::FallbackPct,
                b"minIntervalS" => FlowError::MinInterval,
                b"strokeCounts" => FlowError::StrokeCounts,
                b"liftCounts" => FlowError::LiftCounts,
                b"floorCounts" => FlowError::FloorCounts,
                b"deadbandLpm" => FlowError::Deadband,
                b"offset" => FlowError::Offset,
                b"gain" => FlowError::Gain,
                _ => return Err(FlowError::UnknownKey),
            };
            let v = cur.milli().ok_or(err)?;
            match key {
                b"qmax" => c.qmax_ml = u16::try_from(v).map_err(|_| err)?,
                b"refmA" => c.ref_ma = integer(v, 0, 255, err)? as u8,
                b"openmA" => c.open_ma = integer(v, 0, 255, err)? as u8,
                b"fallbackPct" => c.fallback_pct = integer(v, 0, 255, err)? as u8,
                b"minIntervalS" => c.min_interval_s = integer(v, 0, 65535, err)? as u16,
                b"strokeCounts" => c.stroke_counts = integer(v, 0, 65535, err)? as u16,
                b"liftCounts" => c.lift_counts = integer(v, 0, 65535, err)? as u16,
                b"floorCounts" => c.floor_counts = integer(v, 0, 65535, err)? as u16,
                b"deadbandLpm" => c.deadband_ml = u16::try_from(v).map_err(|_| err)?,
                b"offset" => c.offset = integer(v, -32768, 32767, err)? as i16,
                _ => c.gain_milli = u16::try_from(v).map_err(|_| err)?,
            }
        }
    }
    Ok(())
}

/// `POST /api/valves/{n}/flow`: applies the members of a flat JSON object to `c` (the members
/// not present keep their values; `points` replaces every point), then checks the result with
/// [`validate_flow_config`]. Numbers are plain decimals with at most three decimals (`qmax`,
/// `deadbandLpm`, `gain` and the flows), whole numbers elsewhere; `enabled` and `preClose` are
/// JSON bools, `refSide` is "closed" or "open". On an error `c` is left as it was.
pub fn patch_flow_config_json(c: &mut FlowConfig, json: &[u8]) -> Result<(), FlowError> {
    let mut patched = *c;
    Cursor::new(json).members(&mut |cur, key| apply_member(cur, key, &mut patched))?;
    validate_flow_config(&patched)?;
    *c = patched;
    Ok(())
}

/// `POST /api/valves/{n}/flow/target`: `{"lpm":2.5}`, a plain decimal from 0 with at most three
/// decimals; above qmax it is clipped ([`flow_target`]).
pub fn parse_flow_target_json(c: &FlowConfig, json: &[u8]) -> Result<FlowTarget, FlowError> {
    let mut cur = Cursor { s: json, pos: 0 };
    cur.ws();
    if !cur.take(b'{') {
        return Err(FlowError::Malformed);
    }
    cur.ws();
    let key = cur.string().ok_or(FlowError::Malformed)?;
    cur.ws();
    if !cur.take(b':') {
        return Err(FlowError::Malformed);
    }
    if key != b"lpm" {
        return Err(FlowError::UnknownKey);
    }
    cur.ws();
    let v = cur.milli().ok_or(FlowError::Lpm)?;
    cur.ws();
    if !cur.take(b'}') {
        return Err(FlowError::Malformed);
    }
    cur.ws();
    if cur.pos != json.len() {
        return Err(FlowError::Malformed);
    }
    u32::try_from(v)
        .ok()
        .filter(|&ml| flow_target_allowed(ml))
        .map(|ml| flow_target(c, ml))
        .ok_or(FlowError::Lpm)
}

// ---------------------------------------------------------------- state

/// The state of the layer on a valve (API `flow.state`).
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlowState {
    /// not enabled
    #[default]
    Off = 0,
    /// enabled, but the STM firmware is below 2.2.8
    Unsupported = 1,
    /// enabled, the position is not held: a positioning follows when the valve is free
    Unknown = 2,
    /// the moves of a positioning run
    Positioning = 3,
    /// the STM keeps the position
    Held = 4,
    /// the last positioning failed; tried again after 5 min or with the next target
    Failed = 5,
}

/// "off", "unsupported", "unknown", "positioning", "held", "failed".
pub fn flow_state_name(s: FlowState) -> &'static str {
    match s {
        FlowState::Off => "off",
        FlowState::Unsupported => "unsupported",
        FlowState::Unknown => "unknown",
        FlowState::Positioning => "positioning",
        FlowState::Held => "held",
        FlowState::Failed => "failed",
    }
}

/// What the snapshot shows of a valve's flow layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlowView {
    pub enabled: bool,
    /// `qmax` of an enabled valve, ml/min (else 0): the upper bound of the Home Assistant number
    pub qmax_ml: u16,
    pub state: FlowState,
    /// the layer believes to know where the valve stands: `counts` and `pct` are its values
    pub known: bool,
    /// the believed position: pulses above the closed end stop, counted on from every move
    pub counts: u16,
    /// pulses the current or last positioning goes to
    pub target_counts: u16,
    /// `counts` in % of the stroke: the position the valve reports
    pub pct: u8,
    /// ml/min of the desired target when it is a flow and the layer runs (the session adds it)
    pub target_ml: Option<u16>,
    /// what the camera reads on the rotameter of the loop; None without a reading, or with one
    /// older than `staleS`
    pub reading: Option<Reading>,
    /// a move of a positioning ended since the start: `last_ms` and `last_peak` are its
    pub last_valid: bool,
    /// duration of the last move of a positioning (ms)
    pub last_ms: u32,
    /// its largest filtered current (0.1 mA)
    pub last_peak: u16,
}

/// A desired target as the layer serves it: its %, and its ml/min when it is a flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Served {
    pub pct: u8,
    pub flow_ml: Option<u16>,
}

impl Served {
    /// The desired target of a valve; None without one.
    pub fn of(s: &ValveState) -> Option<Self> {
        s.desired_valid.then_some(Self::now(s))
    }

    /// What the model shows as the desired target of a valve.
    fn now(s: &ValveState) -> Self {
        Self {
            pct: s.desired,
            flow_ml: s.flow_target(),
        }
    }

    /// The target is closed: no flow, or 0 %.
    fn closed(self) -> bool {
        self.flow_ml.map_or(self.pct == 0, |ml| ml == 0)
    }
}

/// The step of a positioning (FlowPositionFailed arg1). 2..4 and 7 were the moves to an end stop
/// of the versions before 2.2.16.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// `stgtp fallbackPct`
    Fallback = 1,
    /// the move of the pulses between the believed position and the goal
    Final = 5,
    /// `skeep 1`
    Keep = 6,
}

/// A request of the layer; the session builds the line and reports the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowRequest {
    /// `stgtp valve pct`: the fallback target
    SetTarget { valve: u8, pct: u8 },
    /// `svmov valve dir counts maxmA`
    Move {
        valve: u8,
        dir: MoveDir,
        counts: u16,
        max_ma: u8,
    },
    /// `skeep valve on`
    Keep { valve: u8, on: bool },
}

impl FlowRequest {
    pub fn valve(&self) -> u8 {
        match *self {
            FlowRequest::SetTarget { valve, .. }
            | FlowRequest::Move { valve, .. }
            | FlowRequest::Keep { valve, .. } => valve,
        }
    }
}

/// The result of a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowOutcome {
    Ok,
    /// the STM's error code
    Rejected(u16),
    NoReply,
}

/// What the layer needs of the link each pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlowInputs {
    /// the STM answers (link Up or Degraded)
    pub link_up: bool,
    /// the lease is expired: the STM drives the failsafe positions
    pub lease_expired: bool,
}

/// A request of a positioning that was handed out: its result is awaited (since `since_ms`, at
/// most [`FLOW_REQ_TIMEOUT_MS`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sent {
    req: FlowRequest,
    since_ms: u32,
    /// move_seq of the valve when the request was handed out
    seq_at: u32,
}

/// What a running positioning waits for before its next request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Await {
    /// nothing: the next request goes out when the valve is free
    Nothing,
    /// the result of the request that was handed out
    Result(Sent),
    /// the STM accepted a move: its record (another move_seq than `seq_at`, the direction and
    /// the requested pulses of the move), since `since_ms` at most [`MOVE_TIMEOUT_MS`]
    Record {
        dir: MoveDir,
        counts: u16,
        seq_at: u32,
        since_ms: u32,
    },
    /// the next request waits until `until_ms` (`calib`: or until a calibration of the valve
    /// ended)
    Retry { until_ms: u32, calib: bool },
    /// the valve cannot be located since `since_ms` ([`locate`]): the STM is still to move it
    /// to its own target, or has no position of it; at most [`STM_SETTLE_MS`]
    Position { since_ms: u32 },
}

/// A running positioning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sequence {
    step: Step,
    awaiting: Await,
    busy_retries: u16,
    /// the curve changed while it ran: another positioning follows
    restart: bool,
    /// it did not start from a held position: event FlowPositioned at its end
    announce: bool,
    /// it goes to the position of the desired target ([`open_loop`]), worked out when the move
    /// goes out; else to `target_counts` as they are (a counts request, a step of the regulator)
    by_curve: bool,
}

/// What the layer does on a valve (Off and Unsupported are derived from the configuration).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// the position is not held: a positioning follows when the valve is free (also a disabled
    /// valve with nothing to release)
    Unknown,
    /// the moves of a positioning run
    Positioning(Sequence),
    /// the STM keeps the position since `at_ms`
    Held { at_ms: u32 },
    /// the last positioning failed at `at_ms`
    Failed { at_ms: u32 },
    /// the layer was disabled while the STM may keep the position: `skeep 0` goes out once
    /// the request of the positioning still in flight (handed out at `in_flight`) has its
    /// result
    Release { in_flight: Option<u32> },
    /// the layer was disabled: the result of `skeep 0` (handed out at `since_ms`) is awaited
    Releasing { since_ms: u32 },
}

/// A reading of the camera and what the layer made of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seen {
    r: Reading,
    /// when it came
    at_ms: u32,
    /// the regulator made its step from it
    used: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FlowValve {
    phase: Phase,
    calib_seen: bool,
    /// the goal of the positioning
    target_counts: u16,
    target_pct: u8,
    /// the desired target the positioning serves
    served: Option<Served>,
    /// the believed position of the valve (est_valid): pulses above the closed end stop, counted
    /// on from every move; no move to an end stop ever checks it
    est: u16,
    est_valid: bool,
    /// move_seq of the valve whose move `est` includes last
    est_seq: u32,
    /// the last move of a positioning (last_valid)
    last_valid: bool,
    last_ms: u32,
    last_peak: u16,
    last_start_ms: u32,
    started_once: bool,
    /// a counts request that waits for its positioning
    pending_raw: Option<u16>,
    /// the valve stands where a counts request put it: the regulator leaves it there until the
    /// next target
    manual: bool,
    /// positionings that failed in a row, from the last success or new target on
    failures: u8,
    /// the link was lost: `last_seen_ms` of the valve then, and nothing is done on the valve
    /// until it was polled again
    blind: Option<u32>,
    /// the fallback target was acknowledged then: what the model shows of the valve may predate
    /// it, and nothing is done on the valve until it was polled after that
    acked_ms: Option<u32>,
    /// the STM restarted: the flags the model shows of the valve are those of the STM before
    /// (the read-back of its target can come first), and nothing is done on the valve until it
    /// was polled again
    repoll: bool,
    reg: RegState,
}

impl FlowValve {
    /// A valve the layer knows nothing about.
    const FRESH: Self = Self {
        phase: Phase::Unknown,
        calib_seen: false,
        target_counts: 0,
        target_pct: 0,
        served: None,
        est: 0,
        est_valid: false,
        est_seq: 0,
        last_valid: false,
        last_ms: 0,
        last_peak: 0,
        last_start_ms: 0,
        started_once: false,
        pending_raw: None,
        manual: false,
        failures: 0,
        blind: None,
        acked_ms: None,
        repoll: false,
        reg: RegState {
            new_target: false,
            flips: 0,
            flowed: false,
        },
    };

    /// The wait before the retry of the last failed positioning.
    fn retry_ms(&self) -> u32 {
        let last = FAILED_RETRY_MS.len() - 1;
        FAILED_RETRY_MS[usize::from(self.failures).saturating_sub(1).min(last)]
    }

    /// Less than `min_interval_s` passed since the last positioning to a target.
    fn too_soon(&self, cfg: &FlowConfig, now_ms: u32) -> bool {
        let interval = u32::from(cfg.min_interval_s) * 1000;
        self.started_once && elapsed_ms(now_ms, self.last_start_ms) < interval
    }

    /// The state of the valve while the layer runs on it.
    fn state(&self) -> FlowState {
        match self.phase {
            Phase::Positioning(_) => FlowState::Positioning,
            Phase::Held { .. } => FlowState::Held,
            Phase::Failed { .. } => FlowState::Failed,
            Phase::Unknown | Phase::Release { .. } | Phase::Releasing { .. } => FlowState::Unknown,
        }
    }

    /// When the request of the valve whose result is awaited was handed out.
    fn sent_since(&self) -> Option<u32> {
        match self.phase {
            Phase::Positioning(Sequence {
                awaiting: Await::Result(sent),
                ..
            }) => Some(sent.since_ms),
            Phase::Release { in_flight } => in_flight,
            Phase::Releasing { since_ms } => Some(since_ms),
            Phase::Unknown | Phase::Positioning(_) | Phase::Held { .. } | Phase::Failed { .. } => {
                None
            }
        }
    }

    /// A request of the valve or a move the STM accepted is in flight.
    fn in_flight(&self) -> bool {
        self.sent_since().is_some()
            || matches!(
                self.phase,
                Phase::Positioning(Sequence {
                    awaiting: Await::Record { .. },
                    ..
                })
            )
    }
}

/// A move the STM accepted must have ended within this time.
pub const MOVE_TIMEOUT_MS: u32 = 120_000;
/// `svmov err 2` (busy): the move is sent again after ...
pub const BUSY_RETRY_MS: u32 = 3_000;
/// ... at most this often.
pub const BUSY_RETRIES_MAX: u16 = 100;
/// `svmov err 3` (calibration pending): the move is sent again when the calibration ended,
/// or after this time.
pub const CALIB_RETRY_MS: u32 = 60_000;
/// A failed positioning is tried again after these times, the last from then on, or with the next
/// target.
pub const FAILED_RETRY_MS: [u32; 4] = [300_000, 600_000, 1_200_000, 3_600_000];
/// A request whose result has not come within this time counts as not queued (far beyond a
/// queue wait with its attempts and the STM's start-up hold).
pub const FLOW_REQ_TIMEOUT_MS: u32 = 30_000;
/// A valve the STM is to move to its own target is waited for this long (the STM moves one valve
/// at a time, twelve of them after its start: a reference move and the move to the target each);
/// then it is taken where the STM says it stands. One the STM has no position of by then fails
/// its positioning.
pub const STM_SETTLE_MS: u32 = 600_000;

const STATUS_OPENING: u8 = 2;
const STATUS_CLOSING: u8 = 3;

/// The valve is free for a service move: its v3 data is known, it neither moves nor calibrates,
/// it is not at its lease failsafe and the STM answers.
fn can_move(s: &ValveState, inp: FlowInputs) -> bool {
    s.known
        && s.has_v3
        && !s.calibrating
        && s.status != STATUS_OPENING
        && s.status != STATUS_CLOSING
        && (s.stm_flags & STM_FLAG_FS_LEASE) == 0
        && !inp.lease_expired
        && inp.link_up
}

/// The STM holds the valve where the last service move left it.
fn holds(s: &ValveState) -> bool {
    (s.stm_flags & STM_FLAG_SVC_HOLD) != 0
}

/// The STM keeps that hold until the layer ends it.
fn keeps(s: &ValveState) -> bool {
    (s.stm_flags & STM_FLAG_SVC_KEEP) != 0
}

/// The STM has no position of the valve: before its next move of its own it runs to an end stop
/// (after its start, after a calibration that was stopped).
fn unreferenced(s: &ValveState) -> bool {
    (s.stm_flags & STM_FLAG_NEEDS_REF) != 0
}

/// The last move of the valve ended at the closed end stop.
fn shut(s: &ValveState) -> bool {
    s.last_move.dir == MoveDir::Close && s.last_move.stop == StopReason::EndStop
}

/// The direction of the last move of the valve: 1 opening, -1 closing, 0 without a move.
fn last_dir(s: &ValveState) -> i8 {
    match (s.last_move.stop, s.last_move.dir) {
        (StopReason::None, _) => 0,
        (_, MoveDir::Open) => 1,
        (_, MoveDir::Close) => -1,
    }
}

/// The desired target of the valve is closed: no flow, or 0 %.
fn closed(s: &ValveState) -> bool {
    Served::now(s).closed()
}

/// The believed position after a move: on by the pulses it counted, whatever stopped it; a
/// closing move that ended at the end stop stands at 0.
fn moved(est: u16, m: &MoveResult) -> u16 {
    let n = m.counted_counts.min(u32::from(FLOW_COUNTS_MAX)) as u16;
    match (m.dir, m.stop) {
        (MoveDir::Close, StopReason::EndStop) => 0,
        (MoveDir::Close, _) => est.saturating_sub(n),
        (MoveDir::Open, _) => est.saturating_add(n).min(FLOW_COUNTS_MAX),
    }
}

/// What a pass of the layer over a valve works with.
struct Pass<'a> {
    cfg: &'a FlowConfig,
    reg: &'a RegParams,
    s: &'a ValveState,
    valve: u8,
    inp: FlowInputs,
    now_ms: u32,
    /// a loop of the controller shows a flow: water runs through the manifold
    supply: bool,
    /// no loop shows one and this valve is the one that looks for it
    probe: bool,
    /// the target the valve was left at before the restart of the ESP ([`FlowLayer::left`])
    left: Option<Served>,
}

/// The layer over the 12 valves.
#[derive(Clone, Debug)]
pub struct FlowLayer {
    cfg: [FlowConfig; N],
    v: [FlowValve; N],
    /// the last reading of the camera of each loop, newer than `staleS`
    seen: [Option<Seen>; N],
    /// the desired target of each valve as it came back from storage at the start of the ESP,
    /// taken at the first pass (`looked`), before a command could replace it: the target the
    /// valve was left at, until the layer has a position of its own or a calibration moved the
    /// valve
    left: [Option<Served>; N],
    looked: bool,
    reg: RegParams,
    supported: bool,
    cursor: usize,
    dirty: bool,
}

impl Default for FlowLayer {
    fn default() -> Self {
        Self::new()
    }
}

static DEFAULT_CONFIG: FlowConfig = FlowConfig::DEFAULT;

impl FlowLayer {
    /// Every valve disabled, the regulator off, the STM not yet known to support the layer.
    pub fn new() -> Self {
        Self {
            cfg: [FlowConfig::DEFAULT; N],
            v: [FlowValve::FRESH; N],
            seen: [None; N],
            left: [None; N],
            looked: false,
            reg: RegParams::DEFAULT,
            supported: false,
            cursor: 0,
            dirty: false,
        }
    }

    /// The configuration of a valve (the default for one out of range).
    pub fn config(&self, valve: u8) -> &FlowConfig {
        self.cfg.get(usize::from(valve)).unwrap_or(&DEFAULT_CONFIG)
    }

    /// The configuration of every valve (storage, config changes). A valve that gets enabled
    /// starts unknown (the fallback target goes before its first positioning when the STM's
    /// target is another); one that gets
    /// disabled releases its keep; an enabled valve whose curve, correction, stroke, floor or
    /// qmax changed is positioned again, from where it stands.
    pub fn set_configs(&mut self, cfgs: &[FlowConfig; N]) {
        for ((cur, new), fv) in self.cfg.iter_mut().zip(cfgs).zip(self.v.iter_mut()) {
            if cur.enabled != new.enabled {
                if new.enabled {
                    *fv = FlowValve::FRESH;
                } else {
                    // The STM may keep a valve the layer ran on: `skeep 0` goes out, after the
                    // result of a request still in flight. (Only Unknown while the STM does
                    // not support the layer: a change of the support forgets every valve.)
                    let phase = match fv.phase {
                        Phase::Unknown => Phase::Unknown,
                        _ => Phase::Release {
                            in_flight: fv.sent_since(),
                        },
                    };
                    *fv = FlowValve {
                        phase,
                        ..FlowValve::FRESH
                    };
                }
                self.dirty = true;
            } else if new.enabled && cur.curve_key() != new.curve_key() {
                match &mut fv.phase {
                    Phase::Positioning(seq) => seq.restart = true,
                    phase => *phase = Phase::Unknown,
                }
                fv.failures = 0;
                self.dirty = true;
            }
            *cur = *new;
        }
    }

    /// The settings of the regulator (storage, `POST /api/flow/reg`).
    pub fn set_reg(&mut self, reg: &RegParams) {
        self.reg = *reg;
    }

    pub fn reg(&self) -> &RegParams {
        &self.reg
    }

    /// What the camera read on the loop of `valve`, as it came over MQTT just now.
    pub fn set_reading(&mut self, valve: u8, r: Reading, now_ms: u32) {
        if let Some(slot) = self.seen.get_mut(usize::from(valve)) {
            *slot = Some(Seen {
                r,
                at_ms: now_ms,
                used: false,
            });
            self.dirty = true;
        }
    }

    /// The STM firmware supports the layer (2.2.8 and up). While it does not, every enabled
    /// valve shows `unsupported` and nothing is sent; a change forgets the requests in flight.
    pub fn set_supported(&mut self, on: bool) {
        if self.supported == on {
            return;
        }
        self.supported = on;
        self.forget_stm();
    }

    pub fn supported(&self) -> bool {
        self.supported
    }

    /// Bit v: the layer delivers the target of valve v (enabled and supported).
    pub fn active_mask(&self) -> u16 {
        // Disjoint bits: `+` is the C++ `|`.
        (0u16..)
            .zip(&self.cfg)
            .filter(|(_, c)| c.enabled && self.supported)
            .fold(0, |m, (i, _)| m + (1 << i))
    }

    fn active(&self, i: usize) -> bool {
        self.supported && self.cfg.get(i).is_some_and(|c| c.enabled)
    }

    /// Every valve unknown; the last move kept, and where the valve is believed to stand: a
    /// restart of the STM moves no valve.
    fn forget_stm(&mut self) {
        for fv in &mut self.v {
            *fv = FlowValve {
                est: fv.est,
                est_valid: fv.est_valid,
                est_seq: fv.est_seq,
                last_valid: fv.last_valid,
                last_ms: fv.last_ms,
                last_peak: fv.last_peak,
                ..FlowValve::FRESH
            };
        }
        self.dirty = true;
    }

    /// A new STM session (reboot, reset, flash, re-sync): the keeps are gone with the STM's
    /// RAM, every enabled valve is unknown (a held one with the event FlowHoldLost); the
    /// read-back of the STM's target says whether the fallback target goes first.
    pub fn on_stm_rebooted(&mut self, log: &mut dyn FnMut(&Event)) {
        for (i, fv) in self.v.iter().enumerate() {
            if self.active(i) && matches!(fv.phase, Phase::Held { .. }) {
                log(&event(EventCode::FlowHoldLost, i as u8, 0, 0, b""));
            }
        }
        self.forget_stm();
        for fv in &mut self.v {
            fv.repoll = true;
        }
    }

    /// The valve moves for the layer: the planner polls it fast.
    pub fn busy(&self, valve: u8) -> bool {
        let i = usize::from(valve);
        self.active(i)
            && self
                .v
                .get(i)
                .is_some_and(|fv| matches!(fv.phase, Phase::Positioning(_)))
    }

    /// A positioning was handed out or completed, or a reading came: the snapshot is due.
    pub fn take_dirty(&mut self) -> bool {
        core::mem::take(&mut self.dirty)
    }

    /// `POST /api/valves/{n}/flow/counts`: positions the valve to `counts` pulses of its believed
    /// position (0: the closed end of the stroke), outside the dead band and the interval, with
    /// one move from where it stands; `desired` is the valve's desired target, which the layer
    /// then counts as served until it changes, and the regulator leaves the valve there until
    /// then. While a positioning runs, the request follows it. False when the layer does not run
    /// on the valve.
    pub fn position_counts(&mut self, valve: u8, counts: u16, desired: Option<Served>) -> bool {
        let i = usize::from(valve);
        if !self.active(i) {
            return false;
        }
        let Some(fv) = self.v.get_mut(i) else {
            return false;
        };
        fv.served = desired;
        fv.failures = 0;
        fv.pending_raw = Some(counts.min(FLOW_COUNTS_MAX));
        self.dirty = true;
        true
    }

    /// Whether a loop of the controller shows a flow and, without one, the valve that looks for
    /// it: the first with a target above 0 l/min whose loop reads 0.
    fn water(&self) -> (bool, Option<usize>) {
        let mut supply = false;
        let mut probe = None;
        for (i, (fv, rd)) in self.v.iter().zip(&self.seen).enumerate() {
            match rd.map(|rd| rd.r) {
                Some(Reading::Over | Reading::Flow(1..)) => supply = true,
                Some(Reading::Flow(0)) if probe.is_none() => {
                    let wants = fv.served.and_then(|t| t.flow_ml).is_some_and(|ml| ml > 0);
                    probe = wants.then_some(i);
                }
                _ => {}
            }
        }
        (supply, probe.filter(|_| !supply))
    }

    /// The next request of the layer, at most one in flight over all valves (the STM moves one
    /// valve at a time): the release of a disabled valve, the continuation of a running
    /// positioning, else the start of one. Every move is a number of pulses from where the valve
    /// is believed to stand ([`locate`]); none goes to an end stop.
    ///
    /// A positioning starts for a valve whose desired target is not the one it serves: with a
    /// reading of the camera that came at least `settleS` after the valve stopped, by the pulses
    /// the curve gives between the flow that was read and the target, else by the curve from the
    /// believed position ([`open_loop`]). A new target is applied only when the interval since
    /// the last one has passed and, as a flow, when it differs from the served one by the dead
    /// band; closing and the first positioning since the start are not delayed. A valve that
    /// stands at its target and that the STM still keeps (after a restart of the ESP) is held
    /// without a request.
    ///
    /// A held valve at its target is regulated: each reading of the camera makes one step
    /// ([`regulate`]). A valve in assembly, calibrating, moving, at its lease failsafe or
    /// without v3 data waits, and so does every valve after a loss of the link until it was
    /// polled again.
    pub fn next(
        &mut self,
        model: &ValveModel,
        inp: FlowInputs,
        now_ms: u32,
    ) -> Option<FlowRequest> {
        if !core::mem::replace(&mut self.looked, true) {
            // The first pass after the start of the ESP: no command came yet, so a target the
            // model shows as restored is the one its valve was left at.
            for (left, valve) in self.left.iter_mut().zip(0u8..) {
                let s = model.valve(valve);
                *left = Served::of(s).filter(|_| s.source == TargetSource::Restored);
            }
        }
        for fv in &mut self.v {
            // A request whose result never comes (another stgtp of the valve took its place
            // in the queue, the queue was cleared) must not stall every valve.
            if fv
                .sent_since()
                .is_some_and(|since| elapsed_ms(now_ms, since) >= FLOW_REQ_TIMEOUT_MS)
            {
                requeue(fv, now_ms);
            }
        }
        if !inp.link_up {
            // What the model shows of a valve may predate the loss.
            for (fv, valve) in self.v.iter_mut().zip(0u8..) {
                fv.blind = Some(model.valve(valve).last_seen_ms);
            }
            return None;
        }
        if self.v.iter().any(FlowValve::in_flight) {
            return None;
        }
        let (supply, probe) = self.water();
        let cursor = self.cursor;
        for i in (cursor..N).chain(0..cursor) {
            let valve = i as u8;
            if matches!(self.v[i].phase, Phase::Release { in_flight: None }) {
                self.v[i].phase = Phase::Releasing { since_ms: now_ms };
                self.dirty = true;
                return Some(FlowRequest::Keep { valve, on: false });
            }
            if !self.active(i) {
                continue;
            }
            let s = model.valve(valve);
            let (fv, seen) = (&mut self.v[i], &mut self.seen[i]);
            if core::mem::take(&mut fv.repoll) {
                fv.blind = Some(s.last_seen_ms);
            }
            if fv.blind == Some(s.last_seen_ms) {
                continue;
            }
            fv.blind = None;
            if fv
                .acked_ms
                .is_some_and(|at| !(1..0x8000_0000).contains(&elapsed_ms(s.last_seen_ms, at)))
            {
                continue;
            }
            fv.acked_ms = None;
            let pass = Pass {
                cfg: &self.cfg[i],
                reg: &self.reg,
                s,
                valve,
                inp,
                now_ms,
                supply,
                probe: probe == Some(i),
                left: self.left[i],
            };
            let before = *fv;
            let req = if matches!(fv.phase, Phase::Positioning(_)) {
                continue_sequence(fv, &pass)
            } else {
                start_if_due(fv, seen, &pass)
            };
            if *fv != before {
                self.dirty = true;
            }
            if fv.est_valid {
                self.left[i] = None;
            }
            if req.is_some() {
                self.cursor = (i + 1) % N;
                return req;
            }
        }
        None
    }

    /// The request of `valve` could not be queued: a release goes out again, a positioning
    /// tries again after [`BUSY_RETRY_MS`].
    pub fn on_dropped(&mut self, valve: u8, now_ms: u32) {
        if let Some(fv) = self.v.get_mut(usize::from(valve)) {
            requeue(fv, now_ms);
        }
    }

    /// The result of the request of `valve` that [`next`](Self::next) handed out.
    pub fn on_result(
        &mut self,
        valve: u8,
        outcome: FlowOutcome,
        now_ms: u32,
        log: &mut dyn FnMut(&Event),
    ) {
        let Some(fv) = self.v.get_mut(usize::from(valve)) else {
            return;
        };
        let (mut seq, sent) = match fv.phase {
            Phase::Positioning(
                seq @ Sequence {
                    awaiting: Await::Result(sent),
                    ..
                },
            ) => (seq, sent),
            // A disabled valve: its release goes out next, or it is done.
            Phase::Release { in_flight: Some(_) } => {
                fv.phase = Phase::Release { in_flight: None };
                self.dirty = true;
                return;
            }
            Phase::Releasing { .. } => {
                fv.phase = Phase::Unknown;
                self.dirty = true;
                return;
            }
            _ => return,
        };
        self.dirty = true;
        seq.awaiting = Await::Nothing;
        fv.phase = match (sent.req, outcome) {
            (FlowRequest::SetTarget { .. }, FlowOutcome::Ok) => {
                fv.acked_ms = Some(now_ms);
                seq.step = Step::Final;
                Phase::Positioning(seq)
            }
            (FlowRequest::Move { dir, counts, .. }, FlowOutcome::Ok) => {
                seq.awaiting = Await::Record {
                    dir,
                    counts,
                    seq_at: sent.seq_at,
                    since_ms: now_ms,
                };
                Phase::Positioning(seq)
            }
            (FlowRequest::Move { .. }, FlowOutcome::Rejected(2)) => {
                seq.busy_retries = seq.busy_retries.saturating_add(1);
                if seq.busy_retries > BUSY_RETRIES_MAX {
                    fail(fv, seq.step, valve, 2, b"busy", now_ms, log)
                } else {
                    seq.awaiting = wait(BUSY_RETRY_MS, false, now_ms);
                    Phase::Positioning(seq)
                }
            }
            (FlowRequest::Move { .. }, FlowOutcome::Rejected(3)) => {
                seq.awaiting = wait(CALIB_RETRY_MS, true, now_ms);
                Phase::Positioning(seq)
            }
            (FlowRequest::Keep { .. }, FlowOutcome::Ok) => held(fv, &seq, valve, now_ms, log),
            (_, FlowOutcome::Rejected(code)) => fail(
                fv,
                seq.step,
                valve,
                i32::from(code),
                b"rejected",
                now_ms,
                log,
            ),
            (_, FlowOutcome::NoReply) => fail(fv, seq.step, valve, -1, b"no reply", now_ms, log),
        };
    }

    /// Once per second: a reading older than `staleS` is dropped; the end of an accepted move
    /// (its record arrived: direction and requested pulses match, the valve no longer moves),
    /// its timeout, the end of a calibration a move waits for, and a held valve whose keep is
    /// gone (the STM flag, or another move of the valve) -> unknown, event FlowHoldLost.
    pub fn tick(&mut self, model: &ValveModel, now_ms: u32, log: &mut dyn FnMut(&Event)) {
        let stale_ms = u32::from(self.reg.stale_s) * 1000;
        for i in 0..N {
            if self.seen[i].is_some_and(|rd| elapsed_ms(now_ms, rd.at_ms) >= stale_ms) {
                self.seen[i] = None;
                self.dirty = true;
            }
            if !self.active(i) {
                continue;
            }
            let valve = i as u8;
            let s = model.valve(valve);
            let fv = &mut self.v[i];
            if s.calibrating {
                // its strokes move the valve: what the layer knew of its position is gone
                fv.calib_seen = true;
                fv.est_valid = false;
                self.left[i] = None;
            } else if fv.calib_seen {
                fv.calib_seen = false;
                if let Phase::Positioning(seq) = &mut fv.phase {
                    if let Await::Retry { calib: true, .. } = seq.awaiting {
                        seq.awaiting = Await::Nothing;
                    }
                }
            }
            match fv.phase {
                Phase::Positioning(
                    seq @ Sequence {
                        awaiting:
                            Await::Record {
                                dir,
                                counts,
                                seq_at,
                                since_ms,
                            },
                        ..
                    },
                ) => {
                    let moving = s.status == STATUS_OPENING || s.status == STATUS_CLOSING;
                    let record = s.move_seq != seq_at
                        && s.last_move.dir == dir
                        && s.last_move.requested_counts == u32::from(counts);
                    if record && !moving {
                        let cfg = (&self.cfg[i], &self.reg);
                        fv.phase = move_done(fv, seq, cfg, s, valve, now_ms, log);
                        self.dirty = true;
                    } else if elapsed_ms(now_ms, since_ms) >= MOVE_TIMEOUT_MS {
                        fv.phase = fail(fv, seq.step, valve, -2, b"timeout", now_ms, log);
                        self.dirty = true;
                    }
                }
                Phase::Positioning(
                    seq @ Sequence {
                        awaiting: Await::Position { since_ms },
                        ..
                    },
                ) => {
                    // (a valve that only waits for the STM to drive it to its own target is
                    // taken where it stands by then: continue_sequence)
                    if unreferenced(s) && elapsed_ms(now_ms, since_ms) >= STM_SETTLE_MS {
                        fv.phase = fail(fv, seq.step, valve, -3, b"no position", now_ms, log);
                        self.dirty = true;
                    }
                }
                Phase::Held { at_ms } => {
                    let since = elapsed_ms(s.last_seen_ms, at_ms);
                    let fresh = (1..0x8000_0000).contains(&since);
                    if (fresh && !keeps(s)) || s.move_seq != fv.est_seq {
                        fv.phase = Phase::Unknown;
                        log(&event(
                            EventCode::FlowHoldLost,
                            valve,
                            i32::from(s.stm_flags),
                            0,
                            b"",
                        ));
                        self.dirty = true;
                    }
                }
                _ => {}
            }
        }
    }

    /// What the snapshot shows of valve `valve`.
    pub fn view(&self, valve: u8) -> FlowView {
        let i = usize::from(valve);
        let (Some(cfg), Some(fv), Some(seen)) = (self.cfg.get(i), self.v.get(i), self.seen.get(i))
        else {
            return FlowView::default();
        };
        let state = if !cfg.enabled {
            FlowState::Off
        } else if !self.supported {
            FlowState::Unsupported
        } else {
            fv.state()
        };
        let running = state != FlowState::Off && state != FlowState::Unsupported;
        let known = running && fv.est_valid;
        FlowView {
            enabled: cfg.enabled,
            qmax_ml: if cfg.enabled { cfg.qmax_ml } else { 0 },
            state,
            known,
            counts: if known { fv.est } else { 0 },
            target_counts: fv.target_counts,
            pct: if known { stroke_pct(cfg, fv.est) } else { 0 },
            target_ml: None,
            reading: seen.map(|rd| rd.r),
            last_valid: running && fv.last_valid,
            last_ms: fv.last_ms,
            last_peak: fv.last_peak,
        }
    }
}

/// An event with the default severity of its code.
fn event(code: EventCode, valve: u8, a1: i32, a2: i32, text: &[u8]) -> Event {
    make_event(code, event_default_severity(code), valve, a1, a2, text)
}

/// The fallback target goes out when the STM's target is another one (a new STM session,
/// another client, an assembly, the first enable). It ends the hold of the valve, and the STM
/// then drives it there itself. It never goes to a valve the STM has no position of: a target
/// makes the STM run such a valve to an end stop first, and the layer asks for no such move.
fn fallback_due(cfg: &FlowConfig, s: &ValveState) -> bool {
    !unreferenced(s) && s.stm_target != cfg.fallback_pct
}

/// Brings the believed position of the valve up to date; false while it cannot be told.
/// - The layer knows it, and the STM holds or keeps the valve or has no position of it (the
///   STM moves no such valve): it stands; a move the layer did not make is counted on.
/// - Else the STM holds the valve at the closed end stop, where its last move ended: 0.
/// - Else the ESP restarted and the STM keeps the valve, or has no position of it (both
///   restarted): where the layer left it for the target that came back from storage
///   ([`left_counts`]).
/// - Else the STM has no position of the valve and the layer neither: none.
/// - Else the STM moves the valve itself. It is still to drive it to its own target: none
///   before it stands there, unless that took [`STM_SETTLE_MS`] (`waited`). Then the STM's own
///   position ([`stm_counts`]).
fn locate(fv: &mut FlowValve, p: &Pass<'_>, waited: bool) -> bool {
    let s = p.s;
    let left = p.left.filter(|_| keeps(s) || unreferenced(s));
    if fv.est_valid && (holds(s) || keeps(s) || unreferenced(s)) {
        if s.move_seq != fv.est_seq {
            fv.est = moved(fv.est, &s.last_move);
        }
    } else if holds(s) && shut(s) {
        fv.est = 0;
    } else if let Some(t) = left {
        fv.est = left_counts(p, t);
    } else if unreferenced(s) || (!waited && !holds(s) && s.drive != s.position) {
        return false;
    } else {
        fv.est = stm_counts(p.cfg, s);
    }
    fv.est_valid = true;
    fv.est_seq = s.move_seq;
    true
}

/// Where the STM's own position puts the valve: its % times the pulses the STM makes per %, a
/// hundredth of the opening stroke it learned in whole pulses, which is how the STM drove the
/// valve there. Without a learned stroke: that % of `strokeCounts`.
fn stm_counts(cfg: &FlowConfig, s: &ValveState) -> u16 {
    let pct = s.position.min(100);
    match s.open_count / 100 {
        0 => target_counts(cfg, pct),
        per_pct => (u32::from(pct) * per_pct).min(u32::from(FLOW_COUNTS_MAX)) as u16,
    }
}

/// The position of the target `t` by the curve, or by its % of the stroke; closed: the park
/// position.
fn counts_of(p: &Pass<'_>, t: Served) -> u16 {
    match t.flow_ml {
        _ if t.closed() => park_counts(p.cfg, p.reg),
        Some(ml) => flow_counts(p.cfg, u32::from(ml)),
        None => target_counts(p.cfg, t.pct),
    }
}

/// The position of the desired target of the valve.
fn desired_counts(p: &Pass<'_>) -> u16 {
    counts_of(p, Served::now(p.s))
}

/// Where [`open_loop`] left a valve for the target `t`: at the position of the target, and
/// `playCounts` below it when its last move closed.
fn left_counts(p: &Pass<'_>, t: Served) -> u16 {
    let goal = counts_of(p, t);
    if !t.closed() && last_dir(p.s) < 0 {
        goal.saturating_sub(p.reg.play)
    } else {
        goal
    }
}

/// Where the valve goes for its desired target without a reading. Closed: its park position, and
/// a valve at or below it stays. Else the position of the target ([`desired_counts`]) with the
/// play of the spindle: the curve was measured with opening moves, so a valve that goes down
/// stops `playCounts` below the position, and one that closed last stands as if that much higher.
fn open_loop(fv: &FlowValve, p: &Pass<'_>) -> u16 {
    let goal = desired_counts(p);
    if closed(p.s) {
        return fv.est.min(goal);
    }
    let play = p.reg.play;
    let stands = if last_dir(p.s) < 0 {
        fv.est.saturating_add(play)
    } else {
        fv.est
    };
    match goal.cmp(&stands) {
        core::cmp::Ordering::Greater => goal,
        core::cmp::Ordering::Less => goal.saturating_sub(play),
        core::cmp::Ordering::Equal => fv.est,
    }
}

/// The reading the regulator may act on for a valve that stands since `at_ms`: the regulator
/// runs, and the reading came at least `settleS` after that.
fn usable<'a>(seen: &'a mut Option<Seen>, reg: &RegParams, at_ms: u32) -> Option<&'a mut Seen> {
    let settle_ms = u32::from(reg.settle_s) * 1000;
    seen.as_mut()
        .filter(|rd| reg.enabled && (settle_ms..0x8000_0000).contains(&elapsed_ms(rd.at_ms, at_ms)))
}

/// The step of the regulator for `reading` at a target of `target_ml`, and the believed
/// position it starts from. A valve at its closed end stop closes no further; one believed to
/// stand lower than a closing step is long stands at least that high.
fn control(fv: &mut FlowValve, p: &Pass<'_>, target_ml: u16, reading: Reading) -> i32 {
    let out = regulate(
        &RegInput {
            cfg: p.cfg,
            params: p.reg,
            target_ml,
            reading,
            est: fv.est,
            last_dir: last_dir(p.s),
            supply: p.supply,
            probe: p.probe,
        },
        &mut fv.reg,
    );
    let step = if shut(p.s) { out.step.max(0) } else { out.step };
    let least = step.saturating_neg().clamp(0, i32::from(FLOW_COUNTS_MAX)) as u16;
    fv.est = out.est.max(least);
    step
}

/// The position `step` pulses from the believed one, inside the range of a position.
fn stepped(est: u16, step: i32) -> u16 {
    (i32::from(est) + step).clamp(0, i32::from(FLOW_COUNTS_MAX)) as u16
}

/// A new flow target less than the dead band from the one the valve serves.
fn in_dead_band(fv: &FlowValve, cfg: &FlowConfig, s: &ValveState) -> bool {
    let served = fv.served.and_then(|t| t.flow_ml);
    s.flow_target()
        .zip(served)
        .is_some_and(|(new, old)| new.abs_diff(old) < cfg.deadband_ml)
}

/// A valve that is not positioning: a counts request, a step of the regulator, or a positioning
/// when its desired target is due.
fn start_if_due(fv: &mut FlowValve, seen: &mut Option<Seen>, p: &Pass<'_>) -> Option<FlowRequest> {
    let (cfg, s) = (p.cfg, p.s);
    // (the STM's target is not known after a new STM session or an assembly: its read-back
    // says whether the fallback target is due)
    if !can_move(s, p.inp) || s.source == TargetSource::Assembly || !s.stm_target_known {
        return None;
    }
    if let Some(counts) = fv.pending_raw.take() {
        fv.manual = true;
        fv.target_pct = stroke_pct(cfg, counts);
        return go(fv, p, Some(counts), true);
    }
    if !s.desired_valid {
        return None;
    }
    let same = fv.served == Served::of(s);
    let held_at = match fv.phase {
        Phase::Held { at_ms } if same => return regulate_held(fv, seen, p, at_ms),
        Phase::Held { at_ms } => {
            if !closed(s) && (in_dead_band(fv, cfg, s) || fv.too_soon(cfg, p.now_ms)) {
                return None;
            }
            Some(at_ms)
        }
        Phase::Failed { at_ms } if same && elapsed_ms(p.now_ms, at_ms) < fv.retry_ms() => {
            return None;
        }
        _ => None,
    };
    if !same {
        fv.failures = 0;
    }
    fv.manual = false;
    fv.reg = RegState::default();
    fv.last_start_ms = p.now_ms;
    fv.started_once = true;
    fv.target_pct = s.desired;
    fv.served = Served::of(s);
    // a new target above 0 of a held valve whose loop shows a flow: by the reading
    let read = held_at
        .and_then(|at_ms| usable(seen, p.reg, at_ms))
        .filter(|rd| matches!(rd.r, Reading::Over | Reading::Flow(1..)));
    let goal = match (read, s.flow_target()) {
        (Some(rd), Some(ml @ 1..)) if locate(fv, p, false) => {
            rd.used = true;
            fv.reg.new_target = true;
            let step = control(fv, p, ml, rd.r);
            Some(stepped(fv.est, step))
        }
        _ => None,
    };
    go(fv, p, goal, held_at.is_none())
}

/// A held valve at its target: the step the regulator makes from a reading it has not used.
/// Targets in l/min and closed are regulated; a valve at a % of its stroke, or where a counts
/// request put it, is left alone.
fn regulate_held(
    fv: &mut FlowValve,
    seen: &mut Option<Seen>,
    p: &Pass<'_>,
    at_ms: u32,
) -> Option<FlowRequest> {
    let target_ml = match p.s.flow_target() {
        Some(ml) => ml,
        None if closed(p.s) => 0,
        None => return None,
    };
    let rd = usable(seen, p.reg, at_ms).filter(|rd| !rd.used)?;
    if fv.manual || !locate(fv, p, false) {
        return None;
    }
    rd.used = true;
    let step = control(fv, p, target_ml, rd.r);
    if step == 0 {
        return None;
    }
    go(fv, p, Some(stepped(fv.est, step)), false)
}

/// The valve goes to `goal`, or (None) to the position of its desired target, which is worked
/// out when the valve is located. It stands there and the STM keeps it, with no `stgtp` due:
/// held as it is, without a request. Else a positioning starts: the fallback target first when
/// it is due, then the move and the keep.
fn go(fv: &mut FlowValve, p: &Pass<'_>, goal: Option<u16>, announce: bool) -> Option<FlowRequest> {
    let fallback = fallback_due(p.cfg, p.s);
    if !fallback && keeps(p.s) && locate(fv, p, false) {
        let counts = goal.unwrap_or_else(|| open_loop(fv, p));
        if counts == fv.est {
            fv.target_counts = counts;
            fv.phase = Phase::Held { at_ms: p.now_ms };
            return None;
        }
    }
    if let Some(counts) = goal {
        fv.target_counts = counts;
    }
    fv.phase = Phase::Positioning(Sequence {
        step: if fallback {
            Step::Fallback
        } else {
            Step::Final
        },
        awaiting: Await::Nothing,
        busy_retries: 0,
        restart: false,
        announce,
        by_curve: goal.is_none(),
    });
    continue_sequence(fv, p)
}

/// The next request of a running positioning (its result is awaited from now on), None while
/// it waits. The move is the pulses from the believed position to the goal, worked out when it
/// goes out: the valve is located first ([`locate`]), which after the fallback target waits for
/// the STM to drive the valve there.
fn continue_sequence(fv: &mut FlowValve, p: &Pass<'_>) -> Option<FlowRequest> {
    let Phase::Positioning(mut seq) = fv.phase else {
        return None;
    };
    let (cfg, s, valve) = (p.cfg, p.s, p.valve);
    if let Await::Retry { until_ms, .. } = seq.awaiting {
        if elapsed_ms(p.now_ms, until_ms) >= 0x8000_0000 {
            return None;
        }
        seq.awaiting = Await::Nothing;
    }
    let req = if seq.step == Step::Fallback {
        FlowRequest::SetTarget {
            valve,
            pct: cfg.fallback_pct,
        }
    } else {
        if !can_move(s, p.inp) {
            return None;
        }
        let stands = fv.est_valid && holds(s) && s.move_seq == fv.est_seq;
        let since_ms = match seq.awaiting {
            Await::Position { since_ms } => since_ms,
            _ => p.now_ms,
        };
        if !locate(fv, p, elapsed_ms(p.now_ms, since_ms) >= STM_SETTLE_MS) {
            seq.awaiting = Await::Position { since_ms };
            fv.phase = Phase::Positioning(seq);
            return None;
        }
        if seq.by_curve && seq.step == Step::Final {
            fv.target_pct = s.desired;
            fv.served = Served::of(s);
            fv.target_counts = open_loop(fv, p);
        }
        let way = i32::from(fv.target_counts) - i32::from(fv.est);
        if way == 0 || (stands && seq.step == Step::Keep) {
            seq.step = Step::Keep;
            FlowRequest::Keep { valve, on: true }
        } else {
            seq.step = Step::Final;
            let (dir, max_ma) = if way > 0 {
                (MoveDir::Open, cfg.open_ma)
            } else {
                (MoveDir::Close, cfg.ref_ma)
            };
            FlowRequest::Move {
                valve,
                dir,
                counts: distinct(way.unsigned_abs() as u16, s),
                max_ma,
            }
        }
    };
    seq.awaiting = Await::Result(Sent {
        req,
        since_ms: p.now_ms,
        seq_at: s.move_seq,
    });
    fv.phase = Phase::Positioning(seq);
    Some(req)
}

/// One pulse more (less at the maximum) when the move would equal the STM's last move, so the
/// record of this move differs from the last one (the ESP sees a change).
fn distinct(n: u16, s: &ValveState) -> u16 {
    if s.last_move.requested_counts != u32::from(n) {
        return n;
    }
    if n == FLOW_COUNTS_MAX {
        n - 1
    } else {
        n + 1
    }
}

/// The record of the accepted move arrived: the believed position goes on by its pulses, then
/// the keep, another move, or the failure.
/// - The pulses were made: the keep.
/// - A closing move met the closed end stop first: the valve stands at 0 for certain. A goal by
///   the curve is worked out again from there ([`continue_sequence`]). A step of the regulator
///   opens from there to its goal above the park position, as the curve was measured: without
///   the play the closing move allowed for (a counts request names the position of the spindle
///   and has none). Below the park position nothing is gained by opening again, and it stays
///   (the regulator closes no further from there).
/// - An opening move to the open end of the stroke met its end stop: there it stands.
/// - Anything else (a stall, a current fault, a timeout): the positioning failed where the
///   pulses left the valve.
fn move_done(
    fv: &mut FlowValve,
    mut seq: Sequence,
    (cfg, reg): (&FlowConfig, &RegParams),
    s: &ValveState,
    valve: u8,
    now_ms: u32,
    log: &mut dyn FnMut(&Event),
) -> Phase {
    let m = &s.last_move;
    seq.awaiting = Await::Nothing;
    fv.est = moved(fv.est, m);
    fv.est_valid = true;
    fv.est_seq = s.move_seq;
    fv.last_valid = true;
    fv.last_ms = m.duration_ms;
    fv.last_peak = m.peak_current;
    let open_end = m.dir == MoveDir::Open && fv.target_counts >= cfg.stroke_counts;
    match m.stop {
        StopReason::Target => seq.step = Step::Keep,
        StopReason::EndStop if m.dir == MoveDir::Close => {
            if seq.by_curve {
                // worked out again from 0
            } else if fv.target_counts <= park_counts(cfg, reg) {
                fv.target_counts = 0;
            } else if !fv.manual {
                fv.target_counts = stepped(fv.target_counts, i32::from(reg.play));
            }
        }
        StopReason::EndStop if open_end => {
            fv.est = fv.target_counts;
            seq.step = Step::Keep;
        }
        stop => {
            return fail(
                fv,
                seq.step,
                valve,
                stop as i32,
                stop_reason_name(stop).as_bytes(),
                now_ms,
                log,
            )
        }
    }
    Phase::Positioning(seq)
}

/// The keep was acknowledged: the valve is held where it is believed to stand (unknown when the
/// curve changed meanwhile). Event FlowPositioned only for a positioning that did not start from
/// a held position: a target or a step of the regulator can come every minute, and the event
/// ring holds 32 entries.
fn held(
    fv: &mut FlowValve,
    seq: &Sequence,
    valve: u8,
    now_ms: u32,
    log: &mut dyn FnMut(&Event),
) -> Phase {
    fv.failures = 0;
    if seq.announce {
        log(&event(
            EventCode::FlowPositioned,
            valve,
            i32::from(fv.est),
            i32::from(fv.target_pct),
            b"",
        ));
    }
    if seq.restart {
        Phase::Unknown
    } else {
        Phase::Held { at_ms: now_ms }
    }
}

/// The positioning failed in `step`: event FlowPositionFailed (arg1 the step, arg2 `code`).
fn fail(
    fv: &mut FlowValve,
    step: Step,
    valve: u8,
    code: i32,
    text: &[u8],
    now_ms: u32,
    log: &mut dyn FnMut(&Event),
) -> Phase {
    fv.failures = fv.failures.saturating_add(1);
    log(&event(
        EventCode::FlowPositionFailed,
        valve,
        step as i32,
        code,
        text,
    ));
    Phase::Failed { at_ms: now_ms }
}

/// The request of the valve did not go out or its result does not come: a release goes out
/// again, a positioning tries again after [`BUSY_RETRY_MS`].
fn requeue(fv: &mut FlowValve, now_ms: u32) {
    fv.phase = match fv.phase {
        Phase::Positioning(
            seq @ Sequence {
                awaiting: Await::Result(_),
                ..
            },
        ) => Phase::Positioning(Sequence {
            awaiting: wait(BUSY_RETRY_MS, false, now_ms),
            ..seq
        }),
        Phase::Release { .. } | Phase::Releasing { .. } => Phase::Release { in_flight: None },
        phase => phase,
    };
}

/// The next request of the sequence waits `ms` (and, `calib`, until a calibration ended).
fn wait(ms: u32, calib: bool, now_ms: u32) -> Await {
    Await::Retry {
        until_ms: now_ms.wrapping_add(ms),
        calib,
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_state;
