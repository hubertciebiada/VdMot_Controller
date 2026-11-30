//! The flow regulator of a valve (Rust 2.2.16). A camera on the manifold reads the rotameter of a
//! loop about once a minute and publishes the flow over MQTT; the regulator moves the valve by
//! relative steps until that reading is the target of the valve in l/min. It never asks for a move
//! to an end stop: every step is a number of pulses from where the valve stands, worked out from
//! the measured curve of the valve ([`crate::flow_layer`]), whose rising part is the only part of
//! the stroke where a move changes the flow. Hardware-free: the reading as the camera publishes
//! it, the settings with their NVS blob and JSON forms, and the step itself. The flow layer owns
//! the state of each valve and makes the moves.

use crate::common::VALVE_COUNT;
use crate::config::crc32;
use crate::flow_layer::{flow_counts, integer, Cursor, FlowConfig, FlowError, FLOW_COUNTS_MAX};
use crate::json_writer::JsonWriter;

/// Valves (the arrays of the topics).
const VALVES: usize = VALVE_COUNT as usize;

/// What the camera reads on the rotameter of a loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reading {
    /// the flow in ml/min (0: the float rests)
    Flow(u16),
    /// the float stands past the end of the scale: more than the scale shows
    Over,
    /// no number (a frame the camera could not read)
    Bad,
}

/// A JSON document being scanned for a few of its members.
struct Scan<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> Scan<'a> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    /// The next byte after blanks is `c`: consumed.
    fn take(&mut self, c: u8) -> bool {
        self.ws();
        let hit = self.peek() == Some(c);
        if hit {
            self.i += 1;
        }
        hit
    }

    /// A string at the cursor: its bytes, escapes as written.
    fn string(&mut self) -> Option<&'a [u8]> {
        if self.peek() != Some(b'"') {
            return None;
        }
        let start = self.i + 1;
        let mut end = start;
        loop {
            match *self.s.get(end)? {
                b'"' => break,
                b'\\' => end += 2,
                _ => end += 1,
            }
        }
        self.i = end + 1;
        self.s.get(start..end)
    }

    /// Any value at the cursor: skipped, up to the `,` or the closing bracket after it.
    fn skip(&mut self) -> Option<()> {
        let mut depth = 0u32;
        loop {
            match self.peek()? {
                b'"' => {
                    self.string()?;
                }
                b'[' | b'{' => {
                    depth += 1;
                    self.i += 1;
                }
                b']' | b'}' if depth == 0 => return Some(()),
                b']' | b'}' => {
                    depth -= 1;
                    self.i += 1;
                }
                b',' if depth == 0 => return Some(()),
                _ => self.i += 1,
            }
        }
    }

    /// A number from 0 at the cursor in thousandths, rounded to the nearest, at most 65535;
    /// `null` is `Some(None)`.
    fn milli(&mut self) -> Option<Option<u16>> {
        if self.s.get(self.i..)?.starts_with(b"null") {
            self.i += 4;
            return Some(None);
        }
        let mut v: u32 = 0;
        let mut digits = 0u32;
        // digits after the point that count: three, and the fourth rounds
        let mut frac: Option<u32> = None;
        loop {
            match self.peek() {
                Some(c @ b'0'..=b'9') => {
                    let d = u32::from(c - b'0');
                    match frac {
                        None => v = v.saturating_mul(10).saturating_add(d * 1000),
                        Some(0) => v = v.saturating_add(d * 100),
                        Some(1) => v = v.saturating_add(d * 10),
                        Some(2) => v = v.saturating_add(d),
                        Some(3) => v = v.saturating_add(u32::from(d >= 5)),
                        Some(_) => {}
                    }
                    frac = frac.map(|n| n.saturating_add(1));
                    digits += 1;
                }
                Some(b'.') if frac.is_none() && digits > 0 => frac = Some(0),
                _ => break,
            }
            self.i += 1;
        }
        (digits > 0).then_some(Some(v.min(u32::from(u16::MAX)) as u16))
    }
}

/// What the camera says of a loop, `{"lpm":1.25,"status":"ok",...}`: the members in any order,
/// every other member skipped. `status` `over` is a float past the scale, `bad` or a flow without
/// a number no reading, anything else the flow in l/min, rounded to ml/min and at most 65.535.
/// None: no JSON object, or one with neither member.
pub fn parse_reading(json: &[u8]) -> Option<Reading> {
    let mut sc = Scan { s: json, i: 0 };
    if !sc.take(b'{') {
        return None;
    }
    let mut lpm: Option<Option<u16>> = None;
    let mut status: Option<&[u8]> = None;
    if !sc.take(b'}') {
        loop {
            sc.ws();
            let key = sc.string()?;
            if !sc.take(b':') {
                return None;
            }
            sc.ws();
            match key {
                b"lpm" => lpm = Some(sc.milli()?),
                b"status" => status = Some(sc.string()?),
                _ => sc.skip()?,
            }
            if sc.take(b'}') {
                break;
            }
            if !sc.take(b',') {
                return None;
            }
        }
    }
    match (status, lpm) {
        (Some(b"over"), _) => Some(Reading::Over),
        (Some(b"bad"), _) => Some(Reading::Bad),
        (_, Some(Some(ml))) => Some(Reading::Flow(ml)),
        (None, None) => None,
        _ => Some(Reading::Bad),
    }
}

// ---------------------------------------------------------------- settings

/// The settings of the regulator, one set for the valves of the controller (API
/// `GET/POST /api/flow/reg`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegParams {
    /// the regulator runs; off: a target in l/min is one move by the curve
    pub enabled: bool,
    /// % of the pulses the curve gives between the reading and the target that one step makes
    pub gain_pct: u8,
    /// ml/min: a reading this close to the target needs no step
    pub deadband_ml: u16,
    /// pulses of the smallest step
    pub min_step: u16,
    /// pulses of the largest step (the first move to a new target is not bounded by it)
    pub max_step: u16,
    /// pulses added to a move that reverses the direction of the last one: the play of the
    /// spindle, also of a move by the curve without a reading
    pub play: u16,
    /// s after a move before a reading counts
    pub settle_s: u16,
    /// s after which a reading is too old to act on
    pub stale_s: u16,
    /// pulses below `floorCounts` where a closed valve stands
    pub park: u16,
    /// pulses above the top of the curve the regulator may open
    pub top: u16,
}

impl RegParams {
    /// Off, 60 %, 0.1 l/min, steps of 10..80 pulses, a play of 30, 45 s to settle, stale after
    /// 180 s, closed 75 pulses below the floor, at most 100 above the top of the curve.
    pub const DEFAULT: Self = Self {
        enabled: false,
        gain_pct: 60,
        deadband_ml: 100,
        min_step: 10,
        max_step: 80,
        play: 30,
        settle_s: 45,
        stale_s: 180,
        park: 75,
        top: 100,
    };
}

impl Default for RegParams {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Gain in %.
pub const REG_GAIN_MIN: u8 = 10;
pub const REG_GAIN_MAX: u8 = 100;
/// Dead band in ml/min.
pub const REG_DEADBAND_MAX_ML: u16 = 1000;
/// Pulses of a step, of the play, below the floor and above the top.
pub const REG_STEP_MAX: u16 = 1000;
/// Seconds to settle.
pub const REG_SETTLE_MAX_S: u16 = 600;
/// Seconds until a reading is stale: more than the time to settle.
pub const REG_STALE_MAX_S: u16 = 3600;

/// The rules of [`RegParams`]: the gain 10..100 %, the dead band 0..1 l/min, the smallest step
/// 1..1000 pulses and the largest from it to 1000, the play, the park and the top distance
/// 0..1000, the time to settle 0..600 s and the stale time above it, at most 3600 s.
pub fn validate_reg_params(p: &RegParams) -> Result<(), FlowError> {
    if !(REG_GAIN_MIN..=REG_GAIN_MAX).contains(&p.gain_pct) {
        return Err(FlowError::RegGain);
    }
    if p.deadband_ml > REG_DEADBAND_MAX_ML {
        return Err(FlowError::RegDeadband);
    }
    if !(1..=REG_STEP_MAX).contains(&p.min_step) {
        return Err(FlowError::RegMinStep);
    }
    if !(p.min_step..=REG_STEP_MAX).contains(&p.max_step) {
        return Err(FlowError::RegMaxStep);
    }
    if p.play > REG_STEP_MAX {
        return Err(FlowError::RegPlay);
    }
    if p.settle_s > REG_SETTLE_MAX_S {
        return Err(FlowError::RegSettle);
    }
    if p.stale_s <= p.settle_s || p.stale_s > REG_STALE_MAX_S {
        return Err(FlowError::RegStale);
    }
    if p.park > REG_STEP_MAX {
        return Err(FlowError::RegPark);
    }
    if p.top > REG_STEP_MAX {
        return Err(FlowError::RegTop);
    }
    Ok(())
}

/// The NVS blob of the settings (key `flowreg`): "VDMR", the version 1, `enabled`, the gain, a
/// zero byte, eight u16 little endian (dead band, smallest and largest step, play, settle, stale,
/// park, top), then the CRC-32 of what precedes it.
pub const REG_BLOB_SIZE: usize = 8 + 2 * 8 + 4;

const REG_MAGIC: [u8; 4] = *b"VDMR";
const REG_VERSION: u8 = 1;
const REG_CRC_AT: usize = REG_BLOB_SIZE - 4;

/// The u16 members of the blob, in its order.
fn words(p: &RegParams) -> [u16; 8] {
    [
        p.deadband_ml,
        p.min_step,
        p.max_step,
        p.play,
        p.settle_s,
        p.stale_s,
        p.park,
        p.top,
    ]
}

/// The settings as their NVS blob.
pub fn encode_reg_params(p: &RegParams, out: &mut [u8; REG_BLOB_SIZE]) {
    let (head, rest) = out.split_at_mut(8);
    head.copy_from_slice(&[
        REG_MAGIC[0],
        REG_MAGIC[1],
        REG_MAGIC[2],
        REG_MAGIC[3],
        REG_VERSION,
        u8::from(p.enabled),
        p.gain_pct,
        0,
    ]);
    for (cell, w) in rest.as_chunks_mut::<2>().0.iter_mut().zip(words(p)) {
        *cell = w.to_le_bytes();
    }
    let crc = crc32(out.get(..REG_CRC_AT).unwrap_or_default(), 0);
    if let Some(cell) = out.get_mut(REG_CRC_AT..) {
        cell.copy_from_slice(&crc.to_le_bytes());
    }
}

/// The settings of an NVS blob; None for another length, magic, version or CRC, a flag that is
/// no bool, or values outside [`validate_reg_params`].
pub fn decode_reg_params(data: &[u8]) -> Option<RegParams> {
    let b: &[u8; REG_BLOB_SIZE] = data.try_into().ok()?;
    let (body, crc) = b.split_at(REG_CRC_AT);
    if crc != crc32(body, 0).to_le_bytes() {
        return None;
    }
    let (head, rest) = body.split_at(8);
    let &[m0, m1, m2, m3, version, enabled, gain_pct, _] = head else {
        return None;
    };
    if [m0, m1, m2, m3] != REG_MAGIC || version != REG_VERSION || enabled > 1 {
        return None;
    }
    let mut w = [0u16; 8];
    for (v, cell) in w.iter_mut().zip(rest.as_chunks::<2>().0) {
        *v = u16::from_le_bytes(*cell);
    }
    let [deadband_ml, min_step, max_step, play, settle_s, stale_s, park, top] = w;
    let p = RegParams {
        enabled: enabled == 1,
        gain_pct,
        deadband_ml,
        min_step,
        max_step,
        play,
        settle_s,
        stale_s,
        park,
        top,
    };
    validate_reg_params(&p).ok().map(|()| p)
}

/// `"enabled":false,"gainPct":60,"deadbandLpm":0.100,"minStep":10,"maxStep":80,"playCounts":30,
/// "settleS":45,"staleS":180,"parkCounts":75,"topCounts":100`: the members of the settings,
/// inside an object the caller opened.
pub fn write_reg_params_members(jw: &mut JsonWriter<'_>, p: &RegParams) {
    jw.kv("enabled", p.enabled);
    jw.kv("gainPct", p.gain_pct);
    jw.key("deadbandLpm");
    jw.fixed(i32::from(p.deadband_ml), 3);
    jw.kv("minStep", p.min_step);
    jw.kv("maxStep", p.max_step);
    jw.kv("playCounts", p.play);
    jw.kv("settleS", p.settle_s);
    jw.kv("staleS", p.stale_s);
    jw.kv("parkCounts", p.park);
    jw.kv("topCounts", p.top);
}

/// Applies one member to `p`.
fn apply_member(cur: &mut Cursor<'_>, key: &[u8], p: &mut RegParams) -> Result<(), FlowError> {
    cur.ws();
    if key == b"enabled" {
        p.enabled = cur.boolean(FlowError::RegEnabled)?;
        return Ok(());
    }
    let err = match key {
        b"gainPct" => FlowError::RegGain,
        b"deadbandLpm" => FlowError::RegDeadband,
        b"minStep" => FlowError::RegMinStep,
        b"maxStep" => FlowError::RegMaxStep,
        b"playCounts" => FlowError::RegPlay,
        b"settleS" => FlowError::RegSettle,
        b"staleS" => FlowError::RegStale,
        b"parkCounts" => FlowError::RegPark,
        b"topCounts" => FlowError::RegTop,
        _ => return Err(FlowError::UnknownKey),
    };
    let v = cur.milli().ok_or(err)?;
    if key == b"deadbandLpm" {
        p.deadband_ml = u16::try_from(v).map_err(|_| err)?;
        return Ok(());
    }
    let n = integer(v, 0, i64::from(u16::MAX), err)? as u16;
    match key {
        b"gainPct" => p.gain_pct = u8::try_from(n).map_err(|_| err)?,
        b"minStep" => p.min_step = n,
        b"maxStep" => p.max_step = n,
        b"playCounts" => p.play = n,
        b"settleS" => p.settle_s = n,
        b"staleS" => p.stale_s = n,
        b"parkCounts" => p.park = n,
        _ => p.top = n,
    }
    Ok(())
}

/// `POST /api/flow/reg`: applies the members of a flat JSON object to `p` (the members not
/// present keep their values), then checks the result with [`validate_reg_params`].
/// `deadbandLpm` is a plain decimal with at most three decimals, `enabled` a JSON bool, the rest
/// whole numbers. On an error `p` is left as it was.
pub fn patch_reg_params_json(p: &mut RegParams, json: &[u8]) -> Result<(), FlowError> {
    let mut patched = *p;
    let mut cur = Cursor::new(json);
    cur.members(&mut |cur, key| apply_member(cur, key, &mut patched))?;
    validate_reg_params(&patched)?;
    *p = patched;
    Ok(())
}

// ---------------------------------------------------------------- camera topics

/// The longest topic of a camera reading.
pub const CAMERA_TOPIC_MAX: usize = 95;

/// A topic names one loop: no wildcard, and no JSON escape in the body that sets it.
fn plain_topic(topic: &[u8]) -> bool {
    topic.len() <= CAMERA_TOPIC_MAX && !topic.iter().any(|c| matches!(c, b'\\' | b'+' | b'#'))
}

/// `POST /api/valves/{n}/flow/camera`: `{"topic":"..."}`, the MQTT topic of the reading of the
/// loop of the valve as its bytes; empty: none. A topic is at most [`CAMERA_TOPIC_MAX`] bytes,
/// written without a JSON escape, and holds no wildcard, since one topic is one loop.
pub fn parse_camera_topic_json(json: &[u8]) -> Result<&[u8], FlowError> {
    let mut topic: Option<&[u8]> = None;
    let mut cur = Cursor::new(json);
    cur.members(&mut |cur, key| {
        if key != b"topic" {
            return Err(FlowError::UnknownKey);
        }
        cur.ws();
        topic = Some(cur.string().ok_or(FlowError::CameraTopic)?);
        Ok(())
    })?;
    topic
        .filter(|t| plain_topic(t))
        .ok_or(FlowError::CameraTopic)
}

/// The MQTT topics of the readings, one per valve (API `POST /api/valves/{n}/flow/camera`, NVS
/// `flowcam`); empty: no camera on the loop. The names in a topic are those of the rooms of the
/// house, so the topics live on the device only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraTopics {
    len: [u8; VALVES],
    bytes: [[u8; CAMERA_TOPIC_MAX]; VALVES],
}

impl Default for CameraTopics {
    fn default() -> Self {
        Self::NONE
    }
}

impl CameraTopics {
    /// No valve has a camera.
    pub const NONE: Self = Self {
        len: [0; VALVES],
        bytes: [[0; CAMERA_TOPIC_MAX]; VALVES],
    };

    /// The topic of `valve`; empty without one.
    pub fn get(&self, valve: u8) -> &[u8] {
        let i = usize::from(valve);
        match (self.bytes.get(i), self.len.get(i)) {
            (Some(b), Some(&n)) => b.get(..usize::from(n)).unwrap_or_default(),
            _ => &[],
        }
    }

    /// Sets the topic of `valve` (empty: none); false for a valve out of range or a topic that
    /// is too long or holds a wildcard.
    pub fn set(&mut self, valve: u8, topic: &[u8]) -> bool {
        let i = usize::from(valve);
        let (Some(b), Some(n)) = (self.bytes.get_mut(i), self.len.get_mut(i)) else {
            return false;
        };
        let Some((cell, rest)) = b
            .split_at_mut_checked(topic.len())
            .filter(|_| plain_topic(topic))
        else {
            return false;
        };
        cell.copy_from_slice(topic);
        // (two tables with the same topics are equal)
        rest.fill(0);
        *n = topic.len() as u8;
        true
    }

    /// The valves whose camera publishes on `topic`, one bit each (bit 0: the first valve); 0
    /// for an empty topic.
    pub fn valves_of(&self, topic: &[u8]) -> u16 {
        // Disjoint bits: `+` is `|`.
        (0u8..VALVE_COUNT)
            .filter(|&v| !topic.is_empty() && self.get(v) == topic)
            .fold(0, |m, v| m + (1 << v))
    }
}

/// NVS `flowcam`: "VDMC" (4), version 1 (1), count 12 (1), 12 x the length of the topic (1), the
/// topics one after the other, CRC-32 (4). The longest blob: every valve with a topic of 95
/// bytes.
pub const CAMERA_BLOB_MAX: usize = CAMERA_TOPICS_AT + VALVES * CAMERA_TOPIC_MAX + 4;

const CAMERA_MAGIC: [u8; 4] = *b"VDMC";
const CAMERA_VERSION: u8 = 1;
const CAMERA_LENS_AT: usize = 6;
const CAMERA_TOPICS_AT: usize = CAMERA_LENS_AT + VALVES;

/// Writes the blob of the topics; returns its length.
pub fn encode_camera_topics(t: &CameraTopics, out: &mut [u8; CAMERA_BLOB_MAX]) -> usize {
    let (head, rest) = out.split_at_mut(CAMERA_LENS_AT);
    head.copy_from_slice(&[
        CAMERA_MAGIC[0],
        CAMERA_MAGIC[1],
        CAMERA_MAGIC[2],
        CAMERA_MAGIC[3],
        CAMERA_VERSION,
        VALVE_COUNT,
    ]);
    let (lens, mut rest) = rest.split_at_mut(VALVES);
    let mut end = CAMERA_TOPICS_AT;
    for (v, n) in (0u8..).zip(lens.iter_mut()) {
        let topic = t.get(v);
        *n = topic.len() as u8;
        let (cell, after) = core::mem::take(&mut rest).split_at_mut(topic.len());
        cell.copy_from_slice(topic);
        rest = after;
        end += topic.len();
    }
    let crc = crc32(out.get(..end).unwrap_or_default(), 0);
    if let Some(cell) = out.get_mut(end..end + 4) {
        cell.copy_from_slice(&crc.to_le_bytes());
    }
    end + 4
}

/// The lengths and the bytes of the topics of a blob of [`encode_camera_topics`]; None for a
/// bad magic, version, count or CRC, a topic that [`CameraTopics::set`] refuses, or a length
/// that does not fit the topics.
fn camera_blob(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let (body, crc) = data.split_last_chunk::<4>()?;
    if *crc != crc32(body, 0).to_le_bytes() {
        return None;
    }
    let (head, rest) = body.split_at_checked(CAMERA_LENS_AT)?;
    let (magic, kind) = head.split_at_checked(4)?;
    if magic != CAMERA_MAGIC || kind != [CAMERA_VERSION, VALVE_COUNT] {
        return None;
    }
    let (lens, topics) = rest.split_at_checked(VALVES)?;
    let mut rest = topics;
    for &n in lens {
        let (topic, after) = rest.split_at_checked(usize::from(n))?;
        if !plain_topic(topic) {
            return None;
        }
        rest = after;
    }
    rest.is_empty().then_some((lens, topics))
}

/// The topics of a blob of [`encode_camera_topics`], written into `out` in place: the table is
/// 1.2 KB and is never a value on a stack. False, with `out` as it was, for a blob that
/// [`camera_blob`] refuses.
pub fn decode_camera_topics(data: &[u8], out: &mut CameraTopics) -> bool {
    let Some((lens, mut rest)) = camera_blob(data) else {
        return false;
    };
    for (v, &n) in (0u8..).zip(lens) {
        let (topic, after) = rest.split_at(usize::from(n));
        out.set(v, topic);
        rest = after;
    }
    true
}

// ---------------------------------------------------------------- the step

/// The position of a closed valve: `parkCounts` below `floorCounts`, the seat of the insert plus
/// its margin. Below the seat the spindle does not touch the pin, so nothing is gained by going
/// further, and the way back is short. Without a floor it is the closed end of the stroke.
pub fn park_counts(cfg: &FlowConfig, p: &RegParams) -> u16 {
    cfg.floor_counts.saturating_sub(p.park)
}

/// The highest position the regulator opens a valve to: `topCounts` above the top of the curve
/// (the position of `qmax`), where the flow no longer rises with the stroke.
pub fn top_counts(cfg: &FlowConfig, p: &RegParams) -> u16 {
    flow_counts(cfg, u32::from(cfg.qmax_ml))
        .saturating_add(p.top)
        .min(FLOW_COUNTS_MAX)
}

/// The position a valve cannot stand above while its loop shows no flow and water runs through
/// the manifold: `floorCounts`, without one the first point of the curve with a flow.
fn seat_counts(cfg: &FlowConfig) -> u16 {
    if cfg.floor_counts > 0 {
        cfg.floor_counts
    } else {
        flow_counts(cfg, 1)
    }
}

/// What the regulator keeps of a valve between its steps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RegState {
    /// the next step is the first to a new target: the whole way by the curve, not a part of it
    pub new_target: bool,
    /// steps in a row that reversed the direction of the move before them
    pub flips: u8,
    /// the loop showed a flow since a reading without one last moved the believed position
    pub flowed: bool,
}

/// What a step is worked out from.
#[derive(Clone, Copy, Debug)]
pub struct RegInput<'a> {
    pub cfg: &'a FlowConfig,
    pub params: &'a RegParams,
    /// ml/min; 0: closed
    pub target_ml: u16,
    pub reading: Reading,
    /// the believed position of the valve, corrected pulses above the closed end stop
    pub est: u16,
    /// the direction of the last move of the valve: 1 opening, -1 closing, 0 unknown
    pub last_dir: i8,
    /// water runs through the manifold: another loop of the controller shows a flow
    pub supply: bool,
    /// no loop shows a flow and this valve is the one that looks for it
    pub probe: bool,
}

/// A step of the regulator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegOutput {
    /// the believed position before the step (a reading can move it)
    pub est: u16,
    /// pulses from there: above 0 opening, below 0 closing, 0 no move
    pub step: i32,
}

/// `part`, or `min` towards the error `err` where `part` is shorter than that or points the other
/// way. `err` is past the dead band, so its sign is 1 or -1.
fn least_step(part: i32, err: i32, min: i32) -> i32 {
    let sign = err.signum();
    (part * sign).max(min) * sign
}

/// The step a reading asks for. The curve gives the pulses between the flow that was read and
/// the target, so the step does not depend on where the valve is believed to stand:
/// - no number (a frame the camera could not read): no step;
/// - a reading within the dead band of the target: no step;
/// - a flow on the scale: `gainPct` of those pulses, at least `minStep` and at most `maxStep`
///   in the direction of the error, half of it once two steps in a row reversed (hunting); the
///   first step to a new target is all of those pulses;
/// - past the scale: back to the position of the target from the top of the curve at once
///   (the believed position is at least the top then);
/// - no flow at a target with one: the valve opens by `maxStep` per reading, but only while
///   water runs through the manifold (`supply`) or the valve is the one that looks for it
///   (`probe`): without water every loop reads 0 wherever its valve stands;
/// - a target of 0: with a flow on the curve the valve goes to its park position at once, below
///   the first flow of the curve by `maxStep` per reading; no flow is closed, no step.
///
/// A step that reverses the last move of the valve is longer by `playCounts`. An opening step
/// ends at [`top_counts`]; a closing step has no bound, since too much flow is always put right.
/// With water in the manifold a loop without a flow has its valve at or below the seat: the
/// believed position is lowered to it, once per closing, so a loop that never shows a flow (shut
/// by hand) is not opened further each time.
pub fn regulate(i: &RegInput<'_>, st: &mut RegState) -> RegOutput {
    let p = i.params;
    if i.reading == Reading::Bad {
        return RegOutput {
            est: i.est,
            step: 0,
        };
    }
    let first = core::mem::take(&mut st.new_target);
    let at = |ml: u16| i32::from(flow_counts(i.cfg, u32::from(ml)));
    let (min, max) = (i32::from(p.min_step), i32::from(p.max_step));
    let park = i32::from(park_counts(i.cfg, p));
    let mut est = i32::from(i.est);
    let step = match (i.target_ml, i.reading) {
        (t, Reading::Flow(0)) => {
            if i.supply && core::mem::take(&mut st.flowed) {
                est = est.min(i32::from(seat_counts(i.cfg)));
            }
            if t > 0 && (i.supply || i.probe) {
                max
            } else {
                0
            }
        }
        (t, Reading::Flow(q)) => {
            st.flowed = true;
            let err = i32::from(t) - i32::from(q);
            // the least flow of the curve: below it no position is known
            let least = i
                .cfg
                .points()
                .iter()
                .find(|pt| pt.flow_ml > 0)
                .map_or(0, |pt| pt.flow_ml);
            if t == 0 && q < least {
                -max
            } else if t == 0 {
                (park - at(q)).min(-min)
            } else if err.abs() <= i32::from(p.deadband_ml) {
                0
            } else {
                let whole = at(t) - at(q);
                let part = if first {
                    whole
                } else {
                    let halved = if st.flips >= 2 { 2 } else { 1 };
                    (whole * i32::from(p.gain_pct) / 100 / halved).clamp(-max, max)
                };
                least_step(part, err, min)
            }
        }
        // past the scale (no number is the early return)
        (t, _) => {
            st.flowed = true;
            est = est.max(at(i.cfg.qmax_ml));
            let goal = if t == 0 { park } else { at(t) };
            (goal - est).min(-min)
        }
    };
    // an opening step ends at the top
    let room = (i32::from(top_counts(i.cfg, p)) - est).max(0);
    let step = step.min(room);
    let est = est.clamp(0, i32::from(FLOW_COUNTS_MAX)) as u16;
    if step == 0 {
        return RegOutput { est, step };
    }
    let dir = step.signum();
    let reversal = i32::from(i.last_dir) == -dir;
    st.flips = if reversal {
        st.flips.saturating_add(1)
    } else {
        0
    };
    let play = if reversal { i32::from(p.play) } else { 0 };
    RegOutput {
        est,
        step: step + dir * play,
    }
}

#[cfg(test)]
mod tests;
