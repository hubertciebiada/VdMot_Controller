//! The flow layer (Rust 2.2.16): the positioning state machine against a valve model fed with
//! gvlvy data. No move goes to an end stop: every one is a number of pulses from where the valve
//! is believed to stand, and the readings of a camera regulate a held valve.

use std::vec::Vec;

use super::tests::{configs, curve};
use super::*;
use crate::flow_reg::REG_STEP_MAX;
use crate::stm_codec::{ValveEx, STM_FLAG_SVC_HOLD};
use crate::valve_model::TargetSource;

/// The STM keeps the valve where the last service move left it.
const KEPT: u16 = STM_FLAG_SVC_HOLD + STM_FLAG_SVC_KEEP;

/// The curve of `curve()` as a loop is set up: a new target at once (no interval, no dead band),
/// the seat of the insert at 630 pulses and the floor 25 above it, so a closed valve parks at 580.
fn loop_cfg() -> FlowConfig {
    FlowConfig {
        min_interval_s: 0,
        deadband_ml: 0,
        floor_counts: 655,
        ..curve()
    }
}

/// The regulator on, the rest as it comes.
fn reg_on() -> RegParams {
    RegParams {
        enabled: true,
        ..RegParams::DEFAULT
    }
}

/// A desired target in %.
fn served(pct: u8) -> Option<Served> {
    Some(Served { pct, flow_ml: None })
}

/// gvlvy data of an idle, calibrated valve with the STM target `target` and the flags. The STM
/// stands at 20 % of the stroke it learned (2400 pulses to open, as `strokeCounts` of the curve)
/// and drives nowhere else.
fn ex(valve: u8, target: u8, flags: u16) -> ValveEx {
    ValveEx {
        valve,
        status: 1,
        position: 20,
        target,
        mean_current: 20,
        open_count: 2400,
        close_count: 2500,
        v3: true,
        flags,
        fs_pct: 50,
        drive: 20,
        ..ValveEx::default()
    }
}

/// A move record.
fn record(dir: MoveDir, req: u16, cnt: u16, stop: StopReason) -> MoveResult {
    MoveResult {
        dir,
        requested_counts: u32::from(req),
        counted_counts: u32::from(cnt),
        stop,
        peak_current: 123,
        duration_ms: u32::from(cnt) * 7,
    }
}

/// The STM as the layer sees it: a model with the active valves, fed with gvlvy replies that
/// a scripted move record follows.
struct Stm {
    m: ValveModel,
    now: u32,
    ex: [ValveEx; 12],
    events: Vec<Event>,
}

impl Stm {
    fn new(active: u16) -> Self {
        let mut m = ValveModel::default();
        m.set_active_mask(active);
        m.set_flow_mask(active);
        let mut ex_all = [ValveEx::default(); 12];
        for (v, e) in (0u8..).zip(ex_all.iter_mut()) {
            *e = ex(v, 15, 0);
        }
        let mut stm = Stm {
            m,
            now: 1000,
            ex: ex_all,
            events: Vec::new(),
        };
        for v in 0..12u8 {
            if (active >> v) & 1 != 0 {
                stm.poll(v);
            }
        }
        stm
    }

    /// A gvlvy reply of valve `v` with its current data.
    fn poll(&mut self, v: u8) {
        self.now += 2;
        let e = self.ex[usize::from(v)];
        self.m.apply_valve_ex(&e, self.now);
    }

    fn target(&mut self, v: u8, pct: u8) {
        assert!(self
            .m
            .set_desired_target(v, pct, TargetSource::Web, self.now));
    }

    /// A target in l/min of a valve of `cfg`, as the session sets it.
    fn flow(&mut self, cfg: &FlowConfig, v: u8, ml: u16) {
        let t = flow_target(cfg, u32::from(ml));
        assert!(self
            .m
            .set_desired_flow(v, t.pct, t.ml, TargetSource::Web, self.now));
    }

    /// The target of `v` in % as it comes back from storage at the start of the ESP.
    fn restored(&mut self, v: u8, pct: u8) {
        assert!(self.m.restore_desired(v, pct, TargetSource::Restored));
    }

    /// The target of `v` in l/min as it comes back from storage at the start of the ESP.
    fn restored_flow(&mut self, cfg: &FlowConfig, v: u8, ml: u16) {
        let t = flow_target(cfg, u32::from(ml));
        assert!(self.m.restore_flow(v, t.pct, t.ml, TargetSource::Restored));
    }

    /// The STM ends a move of `v`: the record, then the gvlvy reply the ESP polls.
    fn moved(&mut self, v: u8, dir: MoveDir, req: u16, cnt: u16, stop: StopReason) {
        let e = &mut self.ex[usize::from(v)];
        e.last_move = record(dir, req, cnt, stop);
        e.flags |= STM_FLAG_SVC_HOLD;
        self.poll(v);
    }

    fn flags(&mut self, v: u8, flags: u16) {
        self.ex[usize::from(v)].flags = flags;
        self.poll(v);
    }

    /// The STM stands at `pct` % of its stroke, where it drives to.
    fn stands(&mut self, v: u8, pct: u8) {
        let e = &mut self.ex[usize::from(v)];
        e.position = pct;
        e.drive = pct;
        self.poll(v);
    }

    /// The fallback target of `v` that is out is acknowledged: the hold is gone, the STM drives
    /// the valve to those 15 % (360 pulses), and the ESP polls it there.
    fn fell(&mut self, f: &mut FlowLayer, v: u8) {
        self.result(f, v, FlowOutcome::Ok);
        let e = &mut self.ex[usize::from(v)];
        e.target = 15;
        e.flags = 0;
        self.stands(v, 15);
    }

    /// The move of `v` that is out was accepted and ends at `stop` after `cnt` pulses.
    fn ends(
        &mut self,
        f: &mut FlowLayer,
        v: u8,
        dir: MoveDir,
        req: u16,
        cnt: u16,
        stop: StopReason,
    ) {
        self.result(f, v, FlowOutcome::Ok);
        self.tick(f);
        self.moved(v, dir, req, cnt, stop);
        self.tick(f);
    }

    /// The move of `v` that is out makes its pulses and the keep follows: the valve is held.
    fn done(&mut self, f: &mut FlowLayer, v: u8, dir: MoveDir, counts: u16) {
        self.ends(f, v, dir, counts, counts, StopReason::Target);
        self.kept(f, v);
    }

    /// The keep of `v` goes out and is acknowledged.
    fn kept(&mut self, f: &mut FlowLayer, v: u8) {
        assert_eq!(self.next(f), keep(v, true));
        self.result(f, v, FlowOutcome::Ok);
        self.flags(v, KEPT);
        assert_eq!(f.view(v).state, FlowState::Held);
    }

    /// A reading of the camera of `v` a minute later: after the valve settled.
    fn read(&mut self, f: &mut FlowLayer, v: u8, r: Reading) {
        self.now += 60_000;
        f.set_reading(v, r, self.now);
    }

    fn next(&mut self, f: &mut FlowLayer) -> Option<FlowRequest> {
        self.now += 2;
        f.next(&self.m, inputs(true, false), self.now)
    }

    fn result(&mut self, f: &mut FlowLayer, v: u8, outcome: FlowOutcome) {
        self.now += 2;
        let events = &mut self.events;
        f.on_result(v, outcome, self.now, &mut |e| events.push(e.clone()));
    }

    fn tick(&mut self, f: &mut FlowLayer) {
        self.now += 1000;
        let events = &mut self.events;
        f.tick(&self.m, self.now, &mut |e| events.push(e.clone()));
    }

    /// A new STM session for the layer (the model follows in the test).
    fn rebooted(&mut self, f: &mut FlowLayer) {
        let events = &mut self.events;
        f.on_stm_rebooted(&mut |e| events.push(e.clone()));
    }

    fn codes(&self) -> Vec<EventCode> {
        self.events.iter().map(|e| e.code).collect()
    }
}

fn inputs(link_up: bool, lease_expired: bool) -> FlowInputs {
    FlowInputs {
        link_up,
        lease_expired,
    }
}

/// A layer with `cfg` on the valves, supported.
fn layer(cfg: &FlowConfig, valves: &[u8]) -> FlowLayer {
    let mut f = FlowLayer::new();
    f.set_configs(&configs(cfg, valves));
    f.set_supported(true);
    f
}

fn mv(valve: u8, dir: MoveDir, counts: u16, max_ma: u8) -> Option<FlowRequest> {
    Some(FlowRequest::Move {
        valve,
        dir,
        counts,
        max_ma,
    })
}

fn keep(valve: u8, on: bool) -> Option<FlowRequest> {
    Some(FlowRequest::Keep { valve, on })
}

fn set_target(valve: u8, pct: u8) -> Option<FlowRequest> {
    Some(FlowRequest::SetTarget { valve, pct })
}

/// The first move of a valve the STM reports at 20 % of the stroke (480 pulses) to 37 % (888).
const FIRST: Option<FlowRequest> = Some(FlowRequest::Move {
    valve: 0,
    dir: MoveDir::Open,
    counts: 408,
    max_ma: 30,
});

/// The valves of `valves` after a restart of the ESP: the STM keeps each where an opening move
/// left it, the desired target of `ml` ml/min is back from NVS. The layer holds them where the
/// curve puts that target, without a request.
fn adopted_all(c: &FlowConfig, valves: &[u8], ml: u16) -> (Stm, FlowLayer) {
    let mut f = layer(c, valves);
    let mut stm = Stm::new(valves.iter().fold(0, |m, v| m + (1 << v)));
    for &v in valves {
        stm.ex[usize::from(v)].last_move = record(MoveDir::Open, 100, 100, StopReason::Target);
        stm.flags(v, KEPT);
        stm.restored_flow(c, v, ml);
    }
    assert_eq!(stm.next(&mut f), None);
    for &v in valves {
        assert_eq!(f.view(v).state, FlowState::Held);
    }
    (stm, f)
}

/// Valve 0 adopted at `ml` ml/min.
fn adopted(c: &FlowConfig, ml: u16) -> (Stm, FlowLayer) {
    adopted_all(c, &[0], ml)
}

/// Valve 0 held at 1.0 l/min (888 pulses) with the regulator on, and since when.
fn regulated() -> (Stm, FlowLayer, u32) {
    let (stm, mut f) = adopted(&loop_cfg(), 1000);
    f.set_reg(&reg_on());
    let since = stm.now;
    (stm, f, since)
}

// ================================================================ views

#[test]
fn new_layer_everything_off_nothing_sent_the_view_is_empty() {
    let mut f = FlowLayer::default();
    assert!(!f.supported());
    assert_eq!(f.active_mask(), 0);
    assert_eq!(*f.reg(), RegParams::DEFAULT);
    let mut stm = Stm::new(0x0FFF);
    for v in 0..12 {
        stm.target(v, 50);
        assert_eq!(f.view(v), FlowView::default());
        assert!(!f.busy(v));
    }
    assert_eq!(stm.next(&mut f), None);
    stm.tick(&mut f);
    assert!(stm.events.is_empty());
    assert!(!f.take_dirty());
    assert_eq!(f.view(12), FlowView::default());
    assert_eq!(*f.config(12), FlowConfig::DEFAULT);
    assert!(!f.position_counts(0, 100, None));
    assert!(!f.position_counts(12, 100, None));
}

#[test]
fn the_view_shows_qmax_of_an_enabled_valve_only() {
    let c = curve();
    let mut f = layer(&c, &[0]);
    assert_eq!(f.view(0).qmax_ml, 2600);
    assert_eq!(f.view(1).qmax_ml, 0);
    assert!(f.view(0).enabled);
    assert_eq!(*f.config(0), c);
    assert_eq!(f.active_mask(), 0x001);
    f.set_supported(false);
    assert_eq!(f.active_mask(), 0);
}

#[test]
fn unsupported_stm_the_enabled_valve_shows_unsupported_and_nothing_is_sent() {
    let c = curve();
    let mut f = FlowLayer::new();
    f.set_configs(&configs(&c, &[0]));
    assert!(f.take_dirty());
    let mut stm = Stm::new(0x001);
    stm.target(0, 37);
    assert_eq!(f.view(0).state, FlowState::Unsupported);
    assert_eq!(f.view(1).state, FlowState::Off);
    assert_eq!(stm.next(&mut f), None);
    assert!(!f.busy(0));
    assert!(!f.position_counts(0, 700, served(37)));
    f.set_supported(true);
    assert!(f.take_dirty());
    assert_eq!(f.view(0).state, FlowState::Unknown);
    assert_eq!(stm.next(&mut f), FIRST);
    assert!(f.busy(0));
    // The support goes: the request in flight is forgotten, nothing more is sent.
    f.set_supported(false);
    assert_eq!(f.view(0).state, FlowState::Unsupported);
    stm.result(&mut f, 0, FlowOutcome::Ok);
    assert_eq!(stm.next(&mut f), None);
    f.set_supported(false);
    assert!(f.take_dirty());
    f.set_supported(false);
    assert!(!f.take_dirty());
}

#[test]
fn a_reading_shows_for_any_valve_until_it_is_180_s_old() {
    let mut f = FlowLayer::new();
    let mut stm = Stm::new(0x001);
    f.set_reading(3, Reading::Flow(1250), stm.now);
    f.set_reading(4, Reading::Over, stm.now + 1000);
    f.set_reading(12, Reading::Bad, stm.now); // no such valve
    assert!(f.take_dirty());
    assert_eq!(f.view(3).reading, Some(Reading::Flow(1250)));
    assert_eq!(f.view(4).reading, Some(Reading::Over));
    assert_eq!(f.view(5).reading, None);
    let at = stm.now;
    stm.now = at + 178_999;
    stm.tick(&mut f); // 179.999 s
    assert_eq!(f.view(3).reading, Some(Reading::Flow(1250)));
    assert!(!f.take_dirty());
    stm.now = at + 179_000;
    stm.tick(&mut f); // 180 s
    assert_eq!(f.view(3).reading, None);
    assert_eq!(f.view(4).reading, Some(Reading::Over));
    assert!(f.take_dirty());
    // the time of the settings counts
    f.set_reg(&RegParams {
        stale_s: 60,
        ..RegParams::DEFAULT
    });
    stm.now = at + 1000 + 59_000;
    f.set_reading(3, Reading::Flow(0), stm.now);
    stm.tick(&mut f);
    assert_eq!(f.view(4).reading, None);
    assert_eq!(f.view(3).reading, Some(Reading::Flow(0)));
}

// ================================================================ where the valve stands

#[test]
fn the_first_positioning_is_one_move_from_the_position_of_the_stm_and_the_keep() {
    let c = curve();
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    assert_eq!(stm.next(&mut f), None); // no desired target
    stm.target(0, 37);
    // The STM holds nothing and reports 20 % of its stroke: 480 pulses. 37 % is 888: one move
    // of the difference, no end stop.
    assert_eq!(stm.next(&mut f), FIRST);
    assert_eq!(stm.next(&mut f), None); // one request at a time
    let v = f.view(0);
    assert_eq!(v.state, FlowState::Positioning);
    assert_eq!(
        (v.known, v.counts, v.target_counts, v.pct),
        (true, 480, 888, 20)
    );
    assert!(f.take_dirty());
    assert!(!f.take_dirty());
    stm.result(&mut f, 0, FlowOutcome::Ok);
    assert!(f.take_dirty());
    stm.tick(&mut f);
    assert_eq!(stm.next(&mut f), None); // the record is awaited
    assert!(f.busy(0));
    // A record of another move does not end it; the valve still opening neither.
    stm.moved(0, MoveDir::Open, 400, 400, StopReason::Target);
    stm.tick(&mut f);
    assert_eq!(stm.next(&mut f), None);
    stm.moved(0, MoveDir::Close, 408, 408, StopReason::Target);
    stm.tick(&mut f);
    assert_eq!(stm.next(&mut f), None);
    stm.ex[0].status = 2;
    stm.moved(0, MoveDir::Open, 408, 408, StopReason::Target);
    stm.tick(&mut f);
    assert_eq!(stm.next(&mut f), None);
    assert!(!f.view(0).last_valid);
    stm.ex[0].status = 3;
    stm.poll(0);
    stm.tick(&mut f);
    assert!(!f.view(0).last_valid);
    stm.ex[0].status = 1;
    stm.poll(0);
    f.take_dirty();
    stm.tick(&mut f);
    assert!(f.take_dirty());
    assert!(f.view(0).last_valid);
    assert_eq!(stm.next(&mut f), keep(0, true));
    assert_eq!(f.view(0).state, FlowState::Positioning);
    stm.result(&mut f, 0, FlowOutcome::Ok);
    assert_eq!(stm.codes(), [EventCode::FlowPositioned]);
    assert_eq!(
        (stm.events[0].valve, stm.events[0].arg1, stm.events[0].arg2),
        (0, 888, 37)
    );
    assert!(stm.events[0].text.is_empty());
    let v = f.view(0);
    assert_eq!(v.state, FlowState::Held);
    assert_eq!(
        (v.known, v.counts, v.target_counts, v.pct),
        (true, 888, 888, 37)
    );
    assert_eq!((v.last_valid, v.last_ms, v.last_peak), (true, 408 * 7, 123));
    assert!(!f.busy(0));
    // Held: nothing more while the flag arrives; the same target is served.
    stm.flags(0, KEPT);
    stm.tick(&mut f);
    assert_eq!(f.view(0).state, FlowState::Held);
    assert_eq!(stm.next(&mut f), None);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(stm.events.len(), 1);
}

#[test]
fn a_position_of_the_stm_counts_as_100_percent_at_most() {
    let c = curve();
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.stands(0, 150);
    stm.target(0, 37);
    // 2400 pulses; down to 888, and the play of 30 below it.
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 1542, 34));
    assert_eq!(f.view(0).pct, 100);
}

#[test]
fn the_position_of_the_stm_is_its_percent_times_the_pulses_it_makes_per_percent() {
    let c = curve();
    // (the opening stroke the STM learned, where its 20 % are, the move to 888)
    for (stroke, counts, first) in [
        // 46 whole pulses per %: 920, and down to 858
        (4641, 920, mv(0, MoveDir::Close, 62, 34)),
        (4699, 920, mv(0, MoveDir::Close, 62, 34)),
        (100, 20, mv(0, MoveDir::Open, 868, 30)),
        // no learned stroke: 20 % of strokeCounts
        (99, 480, FIRST),
        (0, 480, FIRST),
        // the range of a position ends it
        (50_000, 10_000, mv(0, MoveDir::Close, 9142, 34)),
        (u32::MAX, 10_000, mv(0, MoveDir::Close, 9142, 34)),
    ] {
        let mut f = layer(&c, &[0]);
        let mut stm = Stm::new(0x001);
        stm.ex[0].open_count = stroke;
        stm.poll(0);
        stm.target(0, 37);
        assert_eq!(stm.next(&mut f), first, "{stroke}");
        assert_eq!(f.view(0).counts, counts, "{stroke}");
    }
}

#[test]
fn a_valve_the_stm_is_still_to_drive_to_its_own_target_is_waited_for_10_min_at_most() {
    let c = curve();
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    // The STM reports 20 % and drives to 15: its move is still to come.
    stm.ex[0].drive = 15;
    stm.poll(0);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), None);
    let v = f.view(0);
    assert_eq!((v.state, v.known), (FlowState::Positioning, false));
    assert!(f.take_dirty());
    assert_eq!(stm.next(&mut f), None);
    assert!(!f.take_dirty()); // the wait began once
    stm.tick(&mut f);
    // It stands there: 360 pulses.
    stm.stands(0, 15);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 528, 30));
    // The STM never brings it there (a valve it cannot move): after 10 min the layer takes it
    // where the STM says it stands. The STM has a position of it: no failure.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.ex[0].drive = 15;
    stm.poll(0);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), None);
    let since = stm.now;
    stm.now = since + STM_SETTLE_MS - 3;
    assert_eq!(stm.next(&mut f), None); // 599.999 s
    stm.now = since + STM_SETTLE_MS;
    stm.tick(&mut f);
    assert!(stm.events.is_empty());
    assert_eq!(f.view(0).state, FlowState::Positioning);
    stm.now = since + STM_SETTLE_MS - 2;
    assert_eq!(stm.next(&mut f), FIRST); // 600 s
                                         // A valve the STM holds stays where it is: its position counts at once.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.ex[0].drive = 15;
    stm.flags(0, STM_FLAG_SVC_HOLD);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), FIRST);
}

#[test]
fn the_fallback_target_goes_first_when_the_stm_target_is_another_and_only_then() {
    let c = curve();
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.ex[0].target = 50;
    stm.poll(0);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), set_target(0, 15));
    assert_eq!(stm.next(&mut f), None);
    let v = f.view(0);
    assert_eq!((v.state, v.known), (FlowState::Positioning, false));
    stm.result(&mut f, 0, FlowOutcome::Ok);
    // What the model shows of the valve predates the stgtp: nothing before the next poll.
    assert_eq!(stm.next(&mut f), None);
    // The STM drives the valve to its target itself now: the layer waits until it stands there.
    stm.ex[0].target = 15;
    stm.ex[0].drive = 15;
    stm.poll(0);
    assert_eq!(stm.next(&mut f), None);
    stm.ex[0].status = 3;
    stm.poll(0);
    assert_eq!(stm.next(&mut f), None);
    stm.ex[0].status = 1;
    stm.stands(0, 15);
    // 15 % are 360 pulses: one move up to 888.
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 528, 30));
    assert_eq!(f.view(0).counts, 360);
    stm.done(&mut f, 0, MoveDir::Open, 528);
    // The STM target is the fallback now: a new target is one move, no stgtp.
    stm.now += 300_000;
    stm.target(0, 50);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 312, 30));
    // A poll that came in the millisecond of the acknowledgement is not one after it.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.ex[0].target = 50;
    stm.poll(0);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), set_target(0, 15));
    stm.result(&mut f, 0, FlowOutcome::Ok);
    stm.now -= 2;
    stm.poll(0);
    assert_eq!(stm.next(&mut f), None);
    stm.now -= 3;
    stm.poll(0); // 1 ms after it
    assert_eq!(stm.next(&mut f), FIRST);
    // The target changes while the STM drives the valve: the move goes to the new one, which
    // counts as served.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.ex[0].target = 50;
    stm.poll(0);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), set_target(0, 15));
    stm.target(0, 50);
    stm.fell(&mut f, 0);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 840, 30));
    assert_eq!((f.view(0).target_counts, f.v[0].target_pct), (1200, 50));
    stm.done(&mut f, 0, MoveDir::Open, 840);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(stm.events[0].arg2, 50);
}

#[test]
fn a_valve_the_stm_has_no_position_of_gets_no_target_and_stands_where_it_was_left() {
    // The STM and the ESP restarted (a power loss): the STM has no position of the valve and
    // would run it to an end stop for a target request. None goes out, although its target is
    // another one: the valve stands where the target that is back from storage left it, and the
    // keep is all that follows.
    let c = loop_cfg();
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.ex[0].target = 0;
    stm.flags(0, STM_FLAG_NEEDS_REF);
    stm.restored_flow(&c, 0, 1000);
    assert_eq!(stm.next(&mut f), keep(0, true));
    let v = f.view(0);
    assert_eq!(
        (v.state, v.known, v.counts, v.target_counts),
        (FlowState::Positioning, true, 888, 888)
    );
    stm.result(&mut f, 0, FlowOutcome::Ok);
    stm.flags(0, STM_FLAG_NEEDS_REF + STM_FLAG_SVC_KEEP);
    assert_eq!(stm.codes(), [EventCode::FlowPositioned]);
    for _ in 0..3 {
        stm.poll(0);
        stm.tick(&mut f);
        assert_eq!(stm.next(&mut f), None);
    }
    assert_eq!(f.view(0).state, FlowState::Held);
    // A new target is one move from there by the count of the layer, still without a stgtp: the
    // kept valve needs no hold for that.
    stm.flow(&c, 0, 2000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 140, 30));
    assert_eq!(stm.events.len(), 1);
    // A valve that closed last was left the play below its target; a closed one at its park
    // position.
    for (ml, counts) in [(1000, 858), (0, 580)] {
        let mut f = layer(&c, &[0]);
        let mut stm = Stm::new(0x001);
        stm.ex[0].last_move = record(MoveDir::Close, 170, 170, StopReason::Target);
        stm.flags(0, STM_FLAG_NEEDS_REF);
        stm.restored_flow(&c, 0, ml);
        assert_eq!(stm.next(&mut f), keep(0, true), "{ml}");
        assert_eq!(f.view(0).counts, counts);
    }
    // A command that comes before the valve is free does not change where the valve stands:
    // one move from the position of the stored target to that of the new one.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.ex[0].status = 3;
    stm.flags(0, STM_FLAG_NEEDS_REF);
    stm.restored_flow(&c, 0, 1000);
    assert_eq!(stm.next(&mut f), None);
    stm.flow(&c, 0, 2000);
    assert_eq!(stm.next(&mut f), None);
    stm.ex[0].status = 1;
    stm.poll(0);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 140, 30));
    assert_eq!((f.view(0).counts, f.view(0).target_counts), (888, 1028));
    // The same for a valve the STM kept over a restart of the ESP alone.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.ex[0].status = 3;
    stm.flags(0, KEPT);
    stm.restored_flow(&c, 0, 1000);
    assert_eq!(stm.next(&mut f), None);
    stm.flow(&c, 0, 2000);
    stm.ex[0].status = 1;
    stm.poll(0);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 140, 30));
    // Without a target from storage nobody knows where the valve stands: a target that came as
    // a command says nothing about it. No request goes out; after 10 min the positioning
    // fails, and its retry waits again.
    let c = curve();
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.flags(0, STM_FLAG_NEEDS_REF);
    stm.target(0, 37);
    f.take_dirty();
    assert_eq!(stm.next(&mut f), None);
    let v = f.view(0);
    assert_eq!((v.state, v.known), (FlowState::Positioning, false));
    assert_eq!((v.counts, v.pct), (0, 0));
    assert!(f.take_dirty());
    let since = stm.now;
    stm.now = since + STM_SETTLE_MS - 1001;
    stm.tick(&mut f); // 599.999 s
    assert!(stm.events.is_empty());
    assert_eq!(stm.next(&mut f), None);
    stm.now = since + STM_SETTLE_MS - 1000;
    f.take_dirty();
    stm.tick(&mut f); // 600 s
    assert!(f.take_dirty());
    assert_eq!(stm.codes(), [EventCode::FlowPositionFailed]);
    assert_eq!((stm.events[0].arg1, stm.events[0].arg2), (5, -3));
    assert_eq!(&stm.events[0].text[..], b"no position");
    let v = f.view(0);
    assert_eq!((v.state, v.known), (FlowState::Failed, false));
    assert_eq!(stm.next(&mut f), None);
    stm.now += FAILED_RETRY_MS[0];
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(f.view(0).state, FlowState::Positioning);
    // A calibration of the valve gives the STM a position: the layer moves from it.
    stm.flags(0, 0);
    assert_eq!(stm.next(&mut f), FIRST);
    assert_eq!(stm.events.len(), 1);
    // A valve without a position that the STM holds: the same wait and the same failure.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.flags(0, STM_FLAG_NEEDS_REF + STM_FLAG_SVC_HOLD);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(f.view(0).state, FlowState::Positioning);
    stm.now += STM_SETTLE_MS;
    stm.tick(&mut f);
    assert_eq!(stm.codes(), [EventCode::FlowPositionFailed]);
    // Once the layer knows where a valve stands, the STM's own position is of no account.
    let (mut stm, mut f) = adopted(&loop_cfg(), 1000);
    stm.flags(0, KEPT + STM_FLAG_NEEDS_REF);
    stm.flow(&loop_cfg(), 0, 2000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 140, 30));
}

#[test]
fn a_restart_of_the_stm_alone_leaves_the_count_of_the_layer_and_a_calibration_ends_it() {
    // The STM restarts without its positions while the ESP runs on: no valve moved, so each
    // stands where the layer counted it. The keep is all that goes out, whatever the target of
    // the new STM session is.
    let c = loop_cfg();
    let (mut stm, mut f) = adopted(&c, 1000);
    stm.rebooted(&mut f);
    assert_eq!(stm.codes(), [EventCode::FlowHoldLost]);
    let v = f.view(0);
    assert_eq!(
        (v.state, v.known, v.counts),
        (FlowState::Unknown, true, 888)
    );
    stm.ex[0].target = 0;
    stm.flags(0, STM_FLAG_NEEDS_REF);
    // The flags the model shows may be those of the STM before its restart (the read-back of
    // its target can come first): nothing before the next poll.
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(stm.next(&mut f), None);
    stm.poll(0);
    assert_eq!(stm.next(&mut f), keep(0, true));
    stm.result(&mut f, 0, FlowOutcome::Ok);
    stm.flags(0, STM_FLAG_NEEDS_REF + STM_FLAG_SVC_KEEP);
    let v = f.view(0);
    assert_eq!((v.state, v.counts), (FlowState::Held, 888));
    // The strokes of a calibration move the valve: the count of the layer ends with it, and
    // after one that was stopped (the STM has no position either) the valve cannot be located.
    stm.ex[0].calibrating = true;
    stm.flags(0, STM_FLAG_NEEDS_REF);
    stm.tick(&mut f);
    let v = f.view(0);
    assert_eq!((v.state, v.known, v.counts), (FlowState::Unknown, false, 0));
    stm.ex[0].calibrating = false;
    stm.flags(0, STM_FLAG_NEEDS_REF);
    stm.tick(&mut f);
    assert_eq!(stm.next(&mut f), None);
    let v = f.view(0);
    assert_eq!((v.state, v.known), (FlowState::Positioning, false));
    // One that ended leaves the STM with a position, from which the valve goes to its target.
    stm.flags(0, 0);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 408, 30));
}

#[test]
fn a_valve_the_stm_still_keeps_is_held_where_its_target_lies_without_a_request() {
    // A restart of the ESP: the targets are back from NVS, the STM kept every valve.
    let c = loop_cfg();
    let (mut stm, mut f) = adopted(&c, 1000);
    assert!(stm.events.is_empty());
    assert!(f.take_dirty());
    let v = f.view(0);
    assert_eq!(
        (v.known, v.counts, v.target_counts, v.pct),
        (true, 888, 888, 37)
    );
    assert!(!v.last_valid);
    assert!(!f.busy(0));
    for _ in 0..3 {
        stm.poll(0);
        stm.tick(&mut f);
        assert_eq!(stm.next(&mut f), None);
    }
    assert_eq!(f.view(0).state, FlowState::Held);
    assert!(stm.events.is_empty());
    // A target in % of the stroke: 50 % is 1200 pulses.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.flags(0, KEPT);
    stm.restored(0, 50);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!((f.view(0).state, f.view(0).counts), (FlowState::Held, 1200));
    // Closed, in l/min or in %: the park position, 75 pulses below the floor.
    let (_, f) = adopted(&c, 0);
    assert_eq!(f.view(0).counts, 580);
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.flags(0, KEPT);
    stm.restored(0, 0);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!((f.view(0).state, f.view(0).counts), (FlowState::Held, 580));
    // A valve that closed last was left the play below its target, and at its park position
    // as it is.
    for (ml, counts) in [(1000, 858), (0, 580)] {
        let mut f = layer(&c, &[0]);
        let mut stm = Stm::new(0x001);
        stm.ex[0].last_move = record(MoveDir::Close, 170, 170, StopReason::Target);
        stm.flags(0, KEPT);
        stm.restored_flow(&c, 0, ml);
        assert_eq!(stm.next(&mut f), None, "{ml}");
        let v = f.view(0);
        assert_eq!(
            (v.state, v.counts, v.target_counts),
            (FlowState::Held, counts, counts)
        );
    }
    // Another play.
    let mut f = layer(&c, &[0]);
    f.set_reg(&RegParams {
        play: 12,
        ..RegParams::DEFAULT
    });
    let mut stm = Stm::new(0x001);
    stm.ex[0].last_move = record(MoveDir::Close, 170, 170, StopReason::Target);
    stm.flags(0, KEPT);
    stm.restored_flow(&c, 0, 1000);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(f.view(0).counts, 876);
    // Another park distance, and none without a floor.
    let mut f = layer(&c, &[0]);
    f.set_reg(&RegParams {
        park: 100,
        ..RegParams::DEFAULT
    });
    let mut stm = Stm::new(0x001);
    stm.flags(0, KEPT);
    stm.restored(0, 0);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(f.view(0).counts, 555);
    let (_, f) = adopted(&curve(), 0);
    assert_eq!(f.view(0).counts, 0);
}

#[test]
fn a_valve_the_stm_holds_at_the_closed_end_stop_stands_at_0() {
    // A version before 2.2.16 closed to the end stop: that is where the valve is, kept or not.
    let c = loop_cfg();
    for flags in [KEPT, STM_FLAG_SVC_HOLD] {
        let mut f = layer(&c, &[0]);
        let mut stm = Stm::new(0x001);
        stm.ex[0].last_move = record(MoveDir::Close, 5000, 97, StopReason::EndStop);
        stm.flags(0, flags);
        stm.flow(&c, 0, 1000);
        assert_eq!(
            stm.next(&mut f),
            mv(0, MoveDir::Open, 888, 30),
            "{flags:#x}"
        );
        assert_eq!(f.view(0).counts, 0);
    }
    // Kept at the end stop with a closed target: held there, below the park position.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.ex[0].last_move = record(MoveDir::Close, 5000, 97, StopReason::EndStop);
    stm.flags(0, KEPT);
    stm.flow(&c, 0, 0);
    assert_eq!(stm.next(&mut f), None);
    let v = f.view(0);
    assert_eq!((v.state, v.known, v.counts), (FlowState::Held, true, 0));
    // Not held: the STM moved the valve since, and its own position counts (480; it closed
    // last, so it stands as if 30 higher, and 888 is still above that).
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.ex[0].last_move = record(MoveDir::Close, 5000, 97, StopReason::EndStop);
    stm.poll(0);
    stm.flow(&c, 0, 1000);
    assert_eq!(stm.next(&mut f), FIRST);
    // An opening move that ended at its end stop says nothing: the target, or the STM.
    for (flags, first) in [(KEPT, None), (STM_FLAG_SVC_HOLD, FIRST)] {
        let mut f = layer(&c, &[0]);
        let mut stm = Stm::new(0x001);
        stm.ex[0].last_move = record(MoveDir::Open, 5000, 97, StopReason::EndStop);
        stm.flags(0, flags);
        stm.restored_flow(&c, 0, 1000);
        assert_eq!(stm.next(&mut f), first, "{flags:#x}");
    }
    // The keep alone, without the hold flag: the target as well.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.flags(0, STM_FLAG_SVC_KEEP);
    stm.restored_flow(&c, 0, 1000);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!((f.view(0).state, f.view(0).counts), (FlowState::Held, 888));
    // A kept valve whose target did not come back from storage: nothing says where the layer
    // left it, so the STM's own position counts.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.flags(0, KEPT);
    stm.flow(&c, 0, 1000);
    assert_eq!(stm.next(&mut f), FIRST);
    // Nor does a target that came back after the first pass of the layer (there is none: the
    // targets are restored before it).
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.flags(0, KEPT);
    assert_eq!(stm.next(&mut f), None);
    stm.restored_flow(&c, 0, 1000);
    assert_eq!(stm.next(&mut f), FIRST);
}

#[test]
fn a_due_stgtp_ends_the_hold_so_the_position_of_the_stm_counts_after_it() {
    let c = loop_cfg();
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.ex[0].target = 50;
    stm.flags(0, KEPT);
    stm.flow(&c, 0, 1000);
    // Kept at its target, but the STM target is not the fallback: stgtp, which ends the keep,
    // and the STM drives the valve to those 15 %.
    assert_eq!(stm.next(&mut f), set_target(0, 15));
    assert!(!f.view(0).known);
    stm.fell(&mut f, 0);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 528, 30));
    assert_eq!(f.view(0).counts, 360);
    stm.done(&mut f, 0, MoveDir::Open, 528);
    assert_eq!(stm.codes(), [EventCode::FlowPositioned]);
}

// ================================================================ targets

#[test]
fn a_new_target_is_one_move_by_the_curve_with_the_play_of_the_spindle() {
    let c = loop_cfg();
    // 2.0 l/min: 1028 pulses, and the last move opened.
    let (mut stm, mut f) = adopted(&c, 2000);
    // Down to 1.0 l/min at 888: the curve was measured with opening moves, so the spindle goes
    // the play of 30 pulses further.
    stm.flow(&c, 0, 1000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 170, 34));
    assert_eq!(f.view(0).state, FlowState::Positioning);
    stm.done(&mut f, 0, MoveDir::Close, 170);
    assert_eq!((f.view(0).counts, f.view(0).target_counts), (858, 858));
    assert_eq!(f.v[0].served.unwrap().flow_ml, Some(1000));
    // It closed last, so it stands as if 30 higher: up to 958 the spindle goes to 958.
    stm.flow(&c, 0, 1500);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 100, 30));
    stm.done(&mut f, 0, MoveDir::Open, 100);
    assert_eq!(f.view(0).counts, 958);
    // Up again: no play.
    stm.flow(&c, 0, 2000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 70, 30));
    stm.done(&mut f, 0, MoveDir::Open, 70);
    // Down twice: the play once.
    stm.flow(&c, 0, 1500);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 100, 34));
    stm.done(&mut f, 0, MoveDir::Close, 100);
    assert_eq!(f.view(0).counts, 928);
    stm.flow(&c, 0, 1000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 70, 34));
    stm.done(&mut f, 0, MoveDir::Close, 70);
    assert_eq!(f.view(0).counts, 858);
    // A target where it stands already (37 % of the stroke is 888, and it stands as if there):
    // served without a move.
    stm.target(0, 37);
    f.take_dirty();
    assert_eq!(stm.next(&mut f), None);
    assert!(f.take_dirty());
    assert_eq!(f.view(0).state, FlowState::Held);
    assert_eq!(f.v[0].served, served(37));
    assert_eq!((f.view(0).counts, f.view(0).target_counts), (858, 858));
    // No positioning of a held valve is an event.
    assert!(stm.events.is_empty());
    // Another play.
    f.set_reg(&RegParams {
        play: 50,
        ..RegParams::DEFAULT
    });
    // (it stands as if at 908 now: 36 % is 864, 44 below that, and 50 further)
    stm.target(0, 36);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 44, 34));
}

#[test]
fn a_move_of_the_same_pulses_as_the_last_one_gets_a_record_of_its_own() {
    let c = curve();
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.ex[0].last_move = record(MoveDir::Open, 408, 408, StopReason::Target);
    stm.poll(0);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 409, 30));
    stm.done(&mut f, 0, MoveDir::Open, 409);
    assert_eq!((f.view(0).counts, f.view(0).target_counts), (889, 888));
    // At the end of the range one less.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.ex[0].last_move = record(MoveDir::Close, 10000, 97, StopReason::EndStop);
    stm.flags(0, STM_FLAG_SVC_HOLD);
    assert!(f.position_counts(0, 10000, None));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 9999, 30));
}

#[test]
fn closed_is_the_park_position_below_the_seat_and_a_valve_below_it_stays() {
    let c = loop_cfg();
    let (mut stm, mut f) = adopted(&c, 1000);
    stm.flow(&c, 0, 0);
    // 75 pulses below the floor of 655, no play: nothing is measured there.
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 308, 34));
    stm.done(&mut f, 0, MoveDir::Close, 308);
    assert_eq!((f.view(0).counts, f.view(0).pct), (580, 24));
    // 0 % is closed as well, and the valve stands there: no move.
    stm.target(0, 0);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(f.v[0].served, served(0));
    assert_eq!(f.view(0).state, FlowState::Held);
    // A valve below its park position stays where it is.
    f.v[0].est = 300;
    stm.flow(&c, 0, 0);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!((f.view(0).counts, f.view(0).target_counts), (300, 300));
    assert_eq!(f.v[0].served.unwrap().flow_ml, Some(0));
    // From closed, 1.0 l/min is the whole way up to 888 (it closed last, but 330 is below).
    stm.flow(&c, 0, 1000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 588, 30));
    // Without a floor the park position is the closed end of the believed stroke.
    let (mut stm, mut f) = adopted(&curve(), 1000);
    stm.flow(&curve(), 0, 0);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 888, 34));
}

#[test]
fn dead_band_and_interval_hold_a_new_target_back_closing_goes_at_once() {
    // 60 s between two targets, a dead band of 0.05 l/min.
    let c = FlowConfig {
        floor_counts: 655,
        ..curve()
    };
    let (mut stm, mut f) = adopted(&c, 1000);
    let at = stm.now;
    let inp = inputs(true, false);
    // 1.04 l/min: within the dead band of the target it serves, whenever.
    stm.flow(&c, 0, 1040);
    assert_eq!(f.next(&stm.m, inp, at + 300_000), None);
    stm.flow(&c, 0, 960);
    assert_eq!(f.next(&stm.m, inp, at + 300_000), None);
    assert_eq!(f.v[0].served.unwrap().flow_ml, Some(1000));
    // 1.05 l/min is outside it, but the interval has not passed ...
    stm.flow(&c, 0, 1050);
    assert_eq!(f.next(&stm.m, inp, at + 59_999), None);
    // ... now it has: 895 pulses.
    assert_eq!(
        f.next(&stm.m, inp, at + 60_000),
        mv(0, MoveDir::Open, 7, 30)
    );
    stm.now = at + 60_000;
    stm.done(&mut f, 0, MoveDir::Open, 7);
    assert_eq!(f.v[0].served.unwrap().flow_ml, Some(1050));
    // The interval counts from that positioning. No flow closes at once, past both.
    stm.flow(&c, 0, 1500);
    assert_eq!(stm.next(&mut f), None);
    stm.flow(&c, 0, 0);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 315, 34));
    stm.done(&mut f, 0, MoveDir::Close, 315);
    // 0 % after no flow, still inside the interval: closed is closed, nothing to wait for.
    stm.target(0, 0);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(f.v[0].served, served(0));
    // A target in % has no dead band: 37 % after the interval.
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), None);
    stm.now += 60_000;
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 308, 30));
}

#[test]
fn a_target_in_percent_is_a_position_of_the_stroke_also_above_the_curve() {
    let c = loop_cfg();
    let (mut stm, mut f) = adopted(&c, 1000);
    stm.target(0, 100);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 1512, 30));
    // The open end stop comes before the pulses are made: that is the open end.
    stm.ends(&mut f, 0, MoveDir::Open, 1512, 1400, StopReason::EndStop);
    stm.kept(&mut f, 0);
    assert_eq!((f.view(0).counts, f.view(0).pct), (2400, 100));
    assert!(stm.events.is_empty());
    // Two flows of the same whole % are two positions.
    stm.flow(&c, 0, 1000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 1542, 34));
    stm.done(&mut f, 0, MoveDir::Close, 1542);
    stm.flow(&c, 0, 1040); // 894, the same 37 %
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 36, 30));
}

// ================================================================ the end of a move

#[test]
fn a_closing_move_that_meets_the_end_stop_stands_at_0_and_opens_to_its_goal() {
    let c = loop_cfg();
    let (mut stm, mut f) = adopted(&c, 2000);
    stm.flow(&c, 0, 1000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 170, 34));
    // The valve stood lower than believed.
    stm.ends(&mut f, 0, MoveDir::Close, 170, 90, StopReason::EndStop);
    let v = f.view(0);
    assert_eq!((v.state, v.counts), (FlowState::Positioning, 0));
    // From the end stop it opens as the curve was measured: to 888, not 30 below it.
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 888, 30));
    assert_eq!(f.view(0).target_counts, 888);
    stm.done(&mut f, 0, MoveDir::Open, 888);
    assert_eq!(f.view(0).counts, 888);
    assert!(stm.events.is_empty());
    // So does a step of the regulator: 55 pulses down to 875, which meant 905 from below.
    let (mut stm, mut f, _) = regulated();
    stm.flow(&c, 0, 1250); // 923, held there
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 35, 30));
    stm.done(&mut f, 0, MoveDir::Open, 35);
    stm.read(&mut f, 0, Reading::Flow(1500)); // 958: 35 above, 21 of them and the play
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 51, 34));
    stm.ends(&mut f, 0, MoveDir::Close, 51, 20, StopReason::EndStop);
    assert_eq!((f.view(0).counts, f.view(0).target_counts), (0, 902));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 902, 30));
    // A goal at or below the park position: nothing is gained by opening again, it stays at 0.
    for goal in [580, 300] {
        let (mut stm, mut f) = adopted(&c, 1000);
        assert!(f.position_counts(0, goal, None));
        let way = 888 - goal;
        assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, way, 34));
        stm.ends(&mut f, 0, MoveDir::Close, way, 90, StopReason::EndStop);
        stm.kept(&mut f, 0);
        assert_eq!(
            (f.view(0).counts, f.view(0).target_counts),
            (0, 0),
            "{goal}"
        );
    }
    // One pulse above it: opened, to the position of the request itself.
    let (mut stm, mut f) = adopted(&c, 1000);
    assert!(f.position_counts(0, 581, None));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 307, 34));
    stm.ends(&mut f, 0, MoveDir::Close, 307, 90, StopReason::EndStop);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 581, 30));
}

#[test]
fn an_open_end_stop_below_the_open_end_fails_the_positioning() {
    let c = loop_cfg();
    let (mut stm, mut f) = adopted(&c, 1000);
    stm.target(0, 99); // 2376 pulses, 24 below the stroke
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 1488, 30));
    stm.ends(&mut f, 0, MoveDir::Open, 1488, 100, StopReason::EndStop);
    let v = f.view(0);
    assert_eq!((v.state, v.known, v.counts), (FlowState::Failed, true, 988));
    assert_eq!(stm.codes(), [EventCode::FlowPositionFailed]);
    assert_eq!((stm.events[0].arg1, stm.events[0].arg2), (5, 2));
    assert_eq!(&stm.events[0].text[..], b"endstop");
    // A closing move that reached the stroke counts as closing: not the open end.
    let (mut stm, mut f) = adopted(&c, 1000);
    assert!(f.position_counts(0, 2400, None));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 1512, 30));
    stm.ends(
        &mut f,
        0,
        MoveDir::Open,
        1512,
        1512,
        StopReason::EarlyEndStop,
    );
    assert_eq!(f.view(0).state, FlowState::Failed);
}

#[test]
fn any_other_stop_fails_the_positioning_where_the_pulses_left_the_valve() {
    let stops = [
        (StopReason::EarlyEndStop, 3, &b"early_endstop"[..]),
        (StopReason::Timeout, 4, b"timeout"),
        (StopReason::UnderCurrent, 5, b"undercurrent"),
        (StopReason::SafetyOverCurrent, 6, b"safety_overcurrent"),
        (StopReason::Aborted, 7, b"aborted"),
        (StopReason::None, 0, b"none"),
    ];
    for (stop, code, text) in stops {
        let c = curve();
        let mut f = layer(&c, &[0]);
        let mut stm = Stm::new(0x001);
        stm.target(0, 37);
        assert_eq!(stm.next(&mut f), FIRST);
        stm.ends(&mut f, 0, MoveDir::Open, 408, 100, stop);
        let v = f.view(0);
        assert_eq!(
            (v.state, v.known, v.counts),
            (FlowState::Failed, true, 580),
            "{text:?}"
        );
        assert_eq!((v.last_valid, v.last_ms), (true, 700));
        assert_eq!(stm.codes(), [EventCode::FlowPositionFailed]);
        assert_eq!((stm.events[0].valve, stm.events[0].arg1), (0, 5));
        assert_eq!(stm.events[0].arg2, code);
        assert_eq!(&stm.events[0].text[..], text);
        assert_eq!(stm.next(&mut f), None);
        assert!(!f.busy(0));
        // The retry goes the rest of the way: the STM still holds the valve there.
        stm.now += 300_000;
        assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 308, 30));
    }
    // A closing move: down by what it counted.
    let c = loop_cfg();
    let (mut stm, mut f) = adopted(&c, 1000);
    stm.flow(&c, 0, 0);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 308, 34));
    stm.ends(
        &mut f,
        0,
        MoveDir::Close,
        308,
        100,
        StopReason::UnderCurrent,
    );
    assert_eq!(
        (f.view(0).state, f.view(0).counts),
        (FlowState::Failed, 788)
    );
}

#[test]
fn the_believed_position_stays_inside_the_range_of_a_position() {
    let c = loop_cfg();
    let (mut stm, mut f) = adopted(&c, 1000);
    assert!(f.position_counts(0, 10000, None));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 9112, 30));
    stm.result(&mut f, 0, FlowOutcome::Ok);
    stm.tick(&mut f);
    // (a record no STM writes: more pulses than a move can ask for)
    stm.ex[0].last_move = MoveResult {
        counted_counts: 70000,
        ..record(MoveDir::Open, 9112, 0, StopReason::Target)
    };
    stm.poll(0);
    stm.tick(&mut f);
    assert_eq!(f.view(0).counts, 10000);
    stm.kept(&mut f, 0);
    assert!(f.position_counts(0, 100, None));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 9900, 34));
    stm.result(&mut f, 0, FlowOutcome::Ok);
    stm.tick(&mut f);
    stm.ex[0].last_move = MoveResult {
        counted_counts: 70000,
        ..record(MoveDir::Close, 9900, 0, StopReason::Target)
    };
    stm.poll(0);
    stm.tick(&mut f);
    assert_eq!(f.view(0).counts, 0);
}

#[test]
fn a_move_that_never_ends_times_out_after_120_s() {
    assert_eq!(MOVE_TIMEOUT_MS, 120_000);
    let c = curve();
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), FIRST);
    stm.result(&mut f, 0, FlowOutcome::Ok);
    for _ in 0..119 {
        stm.tick(&mut f);
    }
    assert_eq!(f.view(0).state, FlowState::Positioning);
    f.take_dirty();
    stm.tick(&mut f);
    assert!(f.take_dirty());
    assert_eq!(f.view(0).state, FlowState::Failed);
    assert_eq!((stm.events[0].arg1, stm.events[0].arg2), (5, -2));
    assert_eq!(&stm.events[0].text[..], b"timeout");
    assert_eq!(stm.next(&mut f), None);
}

#[test]
fn busy_and_calibration_pending_rejections_retry_later() {
    assert_eq!(BUSY_RETRY_MS, 3_000);
    assert_eq!(BUSY_RETRIES_MAX, 100);
    assert_eq!(CALIB_RETRY_MS, 60_000);
    let c = curve();
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), FIRST);
    stm.result(&mut f, 0, FlowOutcome::Rejected(2));
    assert_eq!(f.view(0).state, FlowState::Positioning);
    let at = stm.now;
    assert_eq!(stm.next(&mut f), None);
    stm.now = at + 2_990;
    assert_eq!(stm.next(&mut f), None);
    stm.now = at + 2_998;
    assert_eq!(stm.next(&mut f), FIRST);
    // Calibration pending: the end of the calibration or 60 s.
    stm.result(&mut f, 0, FlowOutcome::Rejected(3));
    let at = stm.now;
    stm.now = at + 59_000;
    assert_eq!(stm.next(&mut f), None);
    stm.ex[0].calibrating = true;
    stm.poll(0);
    stm.tick(&mut f);
    assert_eq!(stm.next(&mut f), None); // calibrating: not free
    stm.ex[0].calibrating = false;
    stm.poll(0);
    stm.tick(&mut f);
    assert_eq!(stm.next(&mut f), FIRST);
    stm.result(&mut f, 0, FlowOutcome::Rejected(3));
    stm.now += 60_000;
    assert_eq!(stm.next(&mut f), FIRST);
    // The end of a calibration does not cut the wait after a busy answer short.
    stm.result(&mut f, 0, FlowOutcome::Rejected(2));
    stm.ex[0].calibrating = true;
    stm.poll(0);
    stm.tick(&mut f);
    stm.ex[0].calibrating = false;
    stm.poll(0);
    stm.tick(&mut f);
    assert_eq!(stm.next(&mut f), None);
    stm.now += 3_000;
    assert_eq!(stm.next(&mut f), FIRST);
    // 100 busy answers are retried, the 101st fails the positioning.
    for _ in 0..98 {
        stm.result(&mut f, 0, FlowOutcome::Rejected(2));
        stm.now += 3_000;
        assert_eq!(stm.next(&mut f), FIRST);
    }
    stm.result(&mut f, 0, FlowOutcome::Rejected(2));
    assert_eq!(f.view(0).state, FlowState::Failed);
    assert_eq!(&stm.events[0].text[..], b"busy");
    assert_eq!((stm.events[0].arg1, stm.events[0].arg2), (5, 2));
}

#[test]
fn no_reply_and_a_rejected_keep_fail_the_positioning() {
    let c = curve();
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), FIRST);
    stm.result(&mut f, 0, FlowOutcome::NoReply);
    assert_eq!(f.view(0).state, FlowState::Failed);
    assert_eq!((stm.events[0].arg1, stm.events[0].arg2), (5, -1));
    assert_eq!(&stm.events[0].text[..], b"no reply");
    stm.target(0, 38); // 912
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 432, 30));
    stm.ends(&mut f, 0, MoveDir::Open, 432, 432, StopReason::Target);
    assert_eq!(stm.next(&mut f), keep(0, true));
    stm.result(&mut f, 0, FlowOutcome::Rejected(1));
    assert_eq!(f.view(0).state, FlowState::Failed);
    assert_eq!((stm.events[1].arg1, stm.events[1].arg2), (6, 1));
    assert_eq!(&stm.events[1].text[..], b"rejected");
    // A fallback target without an answer fails at step 1.
    let mut f = layer(&c, &[1]);
    let mut stm = Stm::new(0x002);
    stm.ex[1].target = 50;
    stm.poll(1);
    stm.target(1, 37);
    assert_eq!(stm.next(&mut f), set_target(1, 15));
    stm.result(&mut f, 1, FlowOutcome::NoReply);
    assert_eq!(f.view(1).state, FlowState::Failed);
    assert_eq!(
        (stm.events[0].valve, stm.events[0].arg1, stm.events[0].arg2),
        (1, 1, -1)
    );
}

#[test]
fn a_dropped_request_is_tried_again_after_3_s() {
    let c = curve();
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), FIRST);
    let at = stm.now;
    f.on_dropped(0, at);
    f.on_dropped(12, at); // no such valve
    stm.now = at + 2_000;
    assert_eq!(stm.next(&mut f), None);
    stm.now = at + 2_998;
    assert_eq!(stm.next(&mut f), FIRST);
    assert_eq!(f.view(0).state, FlowState::Positioning);
}

#[test]
fn a_request_whose_result_never_comes_frees_the_layer_after_30_s() {
    assert_eq!(FLOW_REQ_TIMEOUT_MS, 30_000);
    let c = curve();
    let mut f = layer(&c, &[0, 1]);
    let mut stm = Stm::new(0x003);
    stm.now += 100_000;
    stm.ex[0].target = 50;
    stm.poll(0);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), set_target(0, 15));
    let at = stm.now;
    // Another stgtp of valve 0 took its place in the queue: no result. Valve 1 waits ...
    stm.target(1, 37);
    let inp = inputs(true, false);
    assert_eq!(f.next(&stm.m, inp, at + FLOW_REQ_TIMEOUT_MS - 1), None);
    // ... until the request counts as not queued: valve 0 tries again after 3 s, valve 1
    // starts.
    stm.now = at + FLOW_REQ_TIMEOUT_MS;
    assert_eq!(f.next(&stm.m, inp, stm.now), mv(1, MoveDir::Open, 408, 30));
    assert_eq!(f.view(0).state, FlowState::Positioning);
    // A late result of the old request changes nothing.
    stm.result(&mut f, 0, FlowOutcome::Ok);
    assert!(stm.events.is_empty());
    stm.result(&mut f, 1, FlowOutcome::Rejected(1));
    stm.now += BUSY_RETRY_MS;
    assert_eq!(stm.next(&mut f), set_target(0, 15));
    // Disabled while its request waits for a result that never comes: the release goes out
    // 30 s after the request, not before; a release without a result goes out again.
    let at = stm.now;
    stm.now += 20_000;
    f.set_configs(&configs(&c, &[1]));
    assert_eq!(f.next(&stm.m, inp, at + FLOW_REQ_TIMEOUT_MS - 1), None);
    stm.now = at + FLOW_REQ_TIMEOUT_MS;
    assert_eq!(f.next(&stm.m, inp, stm.now), keep(0, false));
    let at = stm.now;
    assert_eq!(f.next(&stm.m, inp, at + FLOW_REQ_TIMEOUT_MS - 1), None);
    assert_eq!(
        f.next(&stm.m, inp, at + FLOW_REQ_TIMEOUT_MS),
        keep(0, false)
    );
    assert_eq!(f.view(0).state, FlowState::Off);
}

#[test]
fn the_result_of_a_release_frees_the_layer_at_once() {
    let c = curve();
    let mut f = layer(&c, &[0, 1]);
    let mut stm = Stm::new(0x003);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), FIRST);
    stm.done(&mut f, 0, MoveDir::Open, 408);
    f.set_configs(&configs(&c, &[1]));
    assert_eq!(stm.next(&mut f), keep(0, false));
    stm.target(1, 37);
    assert_eq!(stm.next(&mut f), None); // the release is in flight
    f.take_dirty();
    stm.result(&mut f, 0, FlowOutcome::Ok);
    assert!(f.take_dirty());
    assert_eq!(stm.next(&mut f), mv(1, MoveDir::Open, 408, 30));
    // A valve disabled between its request and the result: the release waits for that result.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), FIRST);
    f.set_configs(&configs(&c, &[]));
    assert_eq!(stm.next(&mut f), None);
    f.take_dirty();
    stm.result(&mut f, 0, FlowOutcome::Ok);
    assert!(f.take_dirty());
    assert_eq!(stm.next(&mut f), keep(0, false));
    // No release without a link.
    f.on_dropped(0, stm.now);
    assert_eq!(f.next(&stm.m, inputs(false, false), stm.now), None);
    assert_eq!(stm.next(&mut f), keep(0, false));
}

#[test]
fn a_retry_time_half_the_clock_range_ahead_is_not_reached() {
    let c = curve();
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), FIRST);
    let until = stm.now + BUSY_RETRY_MS;
    f.on_dropped(0, stm.now);
    let inp = inputs(true, false);
    assert_eq!(f.next(&stm.m, inp, until.wrapping_add(0x8000_0000)), None);
    assert_eq!(f.next(&stm.m, inp, until.wrapping_add(0x7fff_ffff)), FIRST);
}

/// The request of valve 0 that is out is refused: the positioning has failed.
fn refused(stm: &mut Stm, f: &mut FlowLayer) {
    stm.result(f, 0, FlowOutcome::Rejected(1));
    assert_eq!(f.view(0).state, FlowState::Failed);
}

/// The next retry comes `ms` after the failure to the ms: the same move again.
fn retry_after(stm: &mut Stm, f: &mut FlowLayer, ms: u32) {
    let inp = inputs(true, false);
    assert_eq!(f.next(&stm.m, inp, stm.now + ms - 1), None);
    stm.now += ms;
    assert_eq!(f.next(&stm.m, inp, stm.now), FIRST);
}

/// A valve 0 whose first positioning to 37 % failed.
fn failed_once(c: &FlowConfig) -> (Stm, FlowLayer) {
    let mut f = layer(c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), FIRST);
    refused(&mut stm, &mut f);
    (stm, f)
}

const MIN: u32 = 60_000;

#[test]
fn a_failed_positioning_is_tried_again_after_5_10_20_and_then_every_60_min() {
    let (mut stm, mut f) = failed_once(&curve());
    for ms in [5 * MIN, 10 * MIN, 20 * MIN, 60 * MIN, 60 * MIN, 60 * MIN] {
        retry_after(&mut stm, &mut f, ms);
        refused(&mut stm, &mut f);
    }
    // every failure is one event 417
    let failed = stm
        .codes()
        .iter()
        .filter(|c| **c == EventCode::FlowPositionFailed)
        .count();
    assert_eq!(failed, 7);
}

#[test]
fn the_failures_stop_counting_at_their_limit_and_the_wait_stays_60_min() {
    let (mut stm, mut f) = failed_once(&curve());
    f.v[0].failures = u8::MAX;
    retry_after(&mut stm, &mut f, 60 * MIN);
    refused(&mut stm, &mut f);
    assert_eq!(f.v[0].failures, u8::MAX);
}

#[test]
fn a_new_target_goes_out_at_once_and_starts_the_waits_again() {
    let (mut stm, mut f) = failed_once(&curve());
    retry_after(&mut stm, &mut f, 5 * MIN);
    refused(&mut stm, &mut f);
    stm.target(0, 40); // 960
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 480, 30));
    refused(&mut stm, &mut f);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), FIRST);
    refused(&mut stm, &mut f);
    retry_after(&mut stm, &mut f, 5 * MIN);
}

#[test]
fn a_success_starts_the_waits_again() {
    let (mut stm, mut f) = failed_once(&curve());
    retry_after(&mut stm, &mut f, 5 * MIN);
    refused(&mut stm, &mut f);
    retry_after(&mut stm, &mut f, 10 * MIN);
    stm.done(&mut f, 0, MoveDir::Open, 408);
    assert_eq!(f.v[0].failures, 0);
}

#[test]
fn a_counts_request_and_a_changed_curve_start_the_waits_again() {
    let c = curve();
    let (_, mut f) = failed_once(&c);
    assert!(f.position_counts(0, 700, served(37)));
    assert_eq!(f.v[0].failures, 0);
    let (_, mut f) = failed_once(&c);
    let moved = FlowConfig { offset: 5, ..c };
    f.set_configs(&configs(&moved, &[0]));
    assert_eq!(f.v[0].failures, 0);
}

#[test]
fn a_new_stm_session_tries_at_once_and_starts_the_waits_again() {
    let (mut stm, mut f) = failed_once(&curve());
    retry_after(&mut stm, &mut f, 5 * MIN);
    refused(&mut stm, &mut f);
    stm.rebooted(&mut f);
    stm.m.on_stm_rebooted(stm.now);
    assert_eq!(f.v[0].failures, 0);
    // The STM's target is not known before its read-back: the 50 of its start.
    assert_eq!(stm.next(&mut f), None);
    stm.ex[0].target = 50;
    stm.poll(0);
    assert_eq!(stm.next(&mut f), set_target(0, 15));
}

// ================================================================ the hold

#[test]
fn a_hold_the_stm_no_longer_keeps_is_lost_and_its_position_counts_again() {
    let c = loop_cfg();
    let (mut stm, mut f) = adopted(&c, 1000);
    // The last poll predates the hold: its flags do not count.
    stm.ex[0].flags = 0;
    stm.tick(&mut f);
    stm.tick(&mut f);
    assert_eq!(f.view(0).state, FlowState::Held);
    // A poll after it without the keep: lost. The STM drove the valve to its own target.
    f.take_dirty();
    stm.flags(0, STM_FLAG_SVC_HOLD);
    stm.tick(&mut f);
    assert!(f.take_dirty());
    assert_eq!(f.view(0).state, FlowState::Unknown);
    assert_eq!(stm.codes(), [EventCode::FlowHoldLost]);
    assert_eq!(
        (stm.events[0].valve, stm.events[0].arg1, stm.events[0].arg2),
        (0, i32::from(STM_FLAG_SVC_HOLD), 0)
    );
    // Still held, though: it stands where it was believed to stand, and the keep is enough.
    assert_eq!(stm.next(&mut f), keep(0, true));
    stm.result(&mut f, 0, FlowOutcome::Ok);
    assert_eq!(
        stm.codes(),
        [EventCode::FlowHoldLost, EventCode::FlowPositioned]
    );
    // No hold at all: the STM moved it, its 20 % are 480 pulses.
    stm.flags(0, 0);
    stm.tick(&mut f);
    assert_eq!(f.view(0).state, FlowState::Unknown);
    assert_eq!(stm.next(&mut f), FIRST);
    assert_eq!(f.view(0).counts, 480);
    stm.done(&mut f, 0, MoveDir::Open, 408);
    assert_eq!(
        stm.codes()[2..],
        [EventCode::FlowHoldLost, EventCode::FlowPositioned]
    );
}

#[test]
fn another_move_of_a_held_valve_is_counted_on_and_the_valve_goes_back() {
    let c = loop_cfg();
    let (mut stm, mut f) = adopted(&c, 1000);
    // A service move the layer did not ask for; the STM still keeps the valve.
    stm.moved(0, MoveDir::Close, 50, 50, StopReason::Target);
    stm.tick(&mut f);
    assert_eq!(f.view(0).state, FlowState::Unknown);
    assert_eq!(stm.codes(), [EventCode::FlowHoldLost]);
    assert_eq!(stm.events[0].arg1, i32::from(KEPT));
    // 838 now, and it closed last: as if at 868, 20 below the target, so the spindle goes up
    // to 888 (the same pulses as the move before: one more).
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 51, 30));
    assert_eq!(f.view(0).counts, 838);
    // An opening one.
    let (mut stm, mut f) = adopted(&c, 1000);
    stm.moved(0, MoveDir::Open, 50, 50, StopReason::Target);
    stm.tick(&mut f);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 80, 34));
    assert_eq!(f.view(0).counts, 938);
}

#[test]
fn a_valve_that_left_between_the_move_and_the_keep_is_located_again() {
    let c = loop_cfg();
    // Another move while the keep waits (a busy STM): counted on, and the valve moves again.
    let (mut stm, mut f) = adopted(&c, 1000);
    stm.flow(&c, 0, 2000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 140, 30));
    stm.ends(&mut f, 0, MoveDir::Open, 140, 140, StopReason::Target);
    stm.moved(0, MoveDir::Close, 40, 40, StopReason::Target);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 41, 30));
    assert_eq!(f.view(0).counts, 988);
    // The hold ran out and the STM drove the valve to its own target: its position counts.
    let (mut stm, mut f) = adopted(&c, 1000);
    stm.flow(&c, 0, 2000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 140, 30));
    stm.ends(&mut f, 0, MoveDir::Open, 140, 140, StopReason::Target);
    stm.flags(0, 0);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 548, 30));
    assert_eq!(f.view(0).counts, 480);
    // Where the move left it and held: the keep, also when the pulses were not exact.
    let (mut stm, mut f) = adopted(&c, 1000);
    stm.flow(&c, 0, 2000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 140, 30));
    stm.ends(&mut f, 0, MoveDir::Open, 140, 143, StopReason::Target);
    stm.kept(&mut f, 0);
    assert_eq!((f.view(0).counts, f.view(0).target_counts), (1031, 1028));
}

#[test]
fn stm_reboot_forgets_the_hold_and_the_request_in_flight_the_fallback_goes_first() {
    let c = curve();
    let mut f = layer(&c, &[0, 1]);
    let mut stm = Stm::new(0x003);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), FIRST);
    stm.done(&mut f, 0, MoveDir::Open, 408);
    stm.target(1, 50);
    assert_eq!(stm.next(&mut f), mv(1, MoveDir::Open, 720, 30));
    f.take_dirty();
    stm.rebooted(&mut f);
    assert!(f.take_dirty());
    assert_eq!(f.view(0).state, FlowState::Unknown);
    assert_eq!(f.view(1).state, FlowState::Unknown);
    // where the valve is believed to stand stays (a restart of the STM moves no valve), and
    // the last move stays on record
    assert_eq!((f.view(0).known, f.view(0).counts), (true, 888));
    assert!(f.view(0).last_valid);
    assert_eq!((f.view(0).last_ms, f.view(0).last_peak), (2856, 123));
    assert!(!f.busy(1));
    // The held valve lost its hold (event), the positioning valve silently.
    assert_eq!(
        stm.codes(),
        [EventCode::FlowPositioned, EventCode::FlowHoldLost]
    );
    assert_eq!((stm.events[1].valve, stm.events[1].arg1), (0, 0));
    // The STM's targets are unknown after the reboot: nothing before their read-back, which
    // shows the 50 of its start, so the fallback goes first (valve 0 first: the cursor moved
    // past valve 1).
    stm.m.on_stm_rebooted(stm.now);
    stm.result(&mut f, 1, FlowOutcome::NoReply); // the late answer of the old request
    assert_eq!(f.view(1).state, FlowState::Unknown);
    assert_eq!(stm.events.len(), 2); // no failure logged for it
    assert_eq!(stm.next(&mut f), None);
    for v in [0, 1] {
        let e = &mut stm.ex[usize::from(v)];
        e.flags = 0;
        e.last_move = MoveResult::default();
        e.target = 50;
        stm.poll(v);
    }
    assert_eq!(stm.next(&mut f), set_target(0, 15));
    stm.result(&mut f, 0, FlowOutcome::Ok);
    // Round robin: valve 1 starts (its fallback too) before valve 0 continues.
    assert_eq!(stm.next(&mut f), set_target(1, 15));
    stm.result(&mut f, 1, FlowOutcome::Ok);
    // The read-back shows the fallback from here on: it is not sent again. (The valves of this
    // STM stand at 20 %, where it drives them.)
    stm.ex[0].target = 15;
    stm.ex[1].target = 15;
    stm.poll(0);
    stm.poll(1);
    assert_eq!(stm.next(&mut f), FIRST);
    stm.ends(&mut f, 0, MoveDir::Open, 408, 408, StopReason::Target);
    assert_eq!(stm.next(&mut f), mv(1, MoveDir::Open, 720, 30));
    stm.ends(&mut f, 1, MoveDir::Open, 720, 720, StopReason::Target);
    assert_eq!(stm.next(&mut f), keep(0, true));
    stm.result(&mut f, 0, FlowOutcome::Ok);
    assert_eq!(stm.next(&mut f), keep(1, true));
    // A reboot of the model alone: the target of the STM is unknown until its read-back, which
    // shows the fallback, so none goes out.
    let (mut stm, mut f) = adopted(&loop_cfg(), 1000);
    stm.m.on_stm_rebooted(stm.now);
    stm.flow(&loop_cfg(), 0, 2000);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(f.view(0).state, FlowState::Held);
    stm.poll(0);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 140, 30));
}

#[test]
fn valves_wait_while_moving_calibrating_in_assembly_at_the_lease_failsafe_or_without_a_link() {
    let c = curve();
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.target(0, 37);
    let busy = [
        |e: &mut ValveEx| e.status = 2,
        |e: &mut ValveEx| e.status = 3,
        |e: &mut ValveEx| e.calibrating = true,
        |e: &mut ValveEx| e.flags = STM_FLAG_FS_LEASE,
    ];
    for (i, change) in busy.iter().enumerate() {
        let mut e = ex(0, 15, 0);
        change(&mut e);
        stm.ex[0] = e;
        stm.poll(0);
        assert_eq!(stm.next(&mut f), None, "case {i}");
    }
    stm.ex[0] = ex(0, 15, 0);
    stm.poll(0);
    assert_eq!(f.next(&stm.m, inputs(true, true), stm.now), None);
    // An assembly: the layer yields until the next target, which ends the assembly hold with
    // the fallback target first, once the read-back shows the STM target (100 then).
    stm.m.set_assembly(0, stm.now);
    assert_eq!(stm.next(&mut f), None);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), None);
    stm.ex[0].target = 100;
    stm.poll(0);
    assert_eq!(stm.next(&mut f), set_target(0, 15));
    stm.result(&mut f, 0, FlowOutcome::Ok);
    stm.ex[0].target = 15;
    stm.poll(0);
    assert_eq!(stm.next(&mut f), FIRST);
    // The valve starts to move before the request went out again: the move waits.
    f.on_dropped(0, stm.now);
    stm.now += BUSY_RETRY_MS;
    stm.ex[0].status = 2;
    stm.poll(0);
    assert_eq!(stm.next(&mut f), None);
    stm.ex[0].status = 1;
    stm.poll(0);
    assert_eq!(stm.next(&mut f), FIRST);
    // No v3 data (gvlvx): nothing either.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.ex[0].v3 = false;
    stm.poll(0);
    stm.target(0, 37);
    assert_eq!(stm.next(&mut f), None);
    // An inactive valve of the model is never known: nothing.
    let mut f = layer(&c, &[5]);
    let mut stm = Stm::new(0x001);
    assert_eq!(stm.next(&mut f), None);
}

#[test]
fn after_a_loss_of_the_link_a_valve_waits_until_it_was_polled_again() {
    let c = loop_cfg();
    let (mut stm, mut f) = adopted_all(&c, &[0, 1], 1000);
    stm.flow(&c, 0, 2000);
    stm.flow(&c, 1, 2000);
    f.take_dirty();
    assert_eq!(f.next(&stm.m, inputs(false, false), stm.now), None);
    // The link answers again, but what the model shows of the valves predates the loss.
    assert_eq!(stm.next(&mut f), None);
    assert!(!f.take_dirty());
    stm.poll(1);
    assert_eq!(stm.next(&mut f), mv(1, MoveDir::Open, 140, 30));
    stm.done(&mut f, 1, MoveDir::Open, 140);
    assert_eq!(stm.next(&mut f), None);
    stm.poll(0);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 140, 30));
    // A request in flight still times out while the link is down.
    let at = stm.now;
    let down = inputs(false, false);
    assert_eq!(f.next(&stm.m, down, at + FLOW_REQ_TIMEOUT_MS), None);
    stm.now = at + FLOW_REQ_TIMEOUT_MS + BUSY_RETRY_MS;
    stm.poll(0);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 140, 30));
}

#[test]
fn moves_of_different_valves_run_one_after_the_other_round_robin() {
    let c = curve();
    let mut f = layer(&c, &[0, 1, 2]);
    let mut stm = Stm::new(0x007);
    stm.target(0, 37);
    stm.target(1, 37);
    stm.target(2, 37);
    assert_eq!(stm.next(&mut f), FIRST);
    assert_eq!(stm.next(&mut f), None);
    stm.result(&mut f, 0, FlowOutcome::Ok);
    assert_eq!(stm.next(&mut f), None); // the move of valve 0 runs
    assert!(f.busy(0));
    assert!(!f.busy(1)); // not started yet: polled at the idle cadence
    stm.tick(&mut f);
    stm.moved(0, MoveDir::Open, 408, 408, StopReason::Target);
    stm.tick(&mut f);
    // Round robin: valve 1 starts before valve 0 continues.
    assert_eq!(stm.next(&mut f), mv(1, MoveDir::Open, 408, 30));
    stm.ends(&mut f, 1, MoveDir::Open, 408, 408, StopReason::Target);
    assert_eq!(stm.next(&mut f), mv(2, MoveDir::Open, 408, 30));
    stm.ends(&mut f, 2, MoveDir::Open, 408, 408, StopReason::Target);
    assert_eq!(stm.next(&mut f), keep(0, true));
    stm.result(&mut f, 0, FlowOutcome::Ok);
    assert_eq!(stm.next(&mut f), keep(1, true));
    stm.result(&mut f, 1, FlowOutcome::Ok);
    assert_eq!(stm.next(&mut f), keep(2, true));
    // The last valve is followed by the first.
    let mut f = layer(&c, &[0, 11]);
    let mut stm = Stm::new(0x801);
    stm.target(0, 37);
    stm.target(11, 37);
    assert_eq!(stm.next(&mut f), FIRST);
    stm.ends(&mut f, 0, MoveDir::Open, 408, 408, StopReason::Target);
    assert_eq!(stm.next(&mut f), mv(11, MoveDir::Open, 408, 30));
    stm.ends(&mut f, 11, MoveDir::Open, 408, 408, StopReason::Target);
    assert_eq!(stm.next(&mut f), keep(0, true));
    stm.result(&mut f, 0, FlowOutcome::Ok);
    assert_eq!(stm.next(&mut f), keep(11, true));
}

#[test]
fn a_counts_request_is_one_move_to_those_pulses_and_the_regulator_leaves_it_there() {
    let c = loop_cfg();
    let (mut stm, mut f, _) = regulated();
    f.take_dirty();
    assert!(f.position_counts(0, 1000, Served::of(stm.m.valve(0))));
    assert!(f.take_dirty());
    // No play, no curve: the pulses as they are.
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 112, 30));
    assert_eq!((f.view(0).target_counts, f.v[0].target_pct), (1000, 42));
    stm.done(&mut f, 0, MoveDir::Open, 112);
    assert_eq!(f.view(0).counts, 1000);
    // It announces itself.
    assert_eq!(stm.codes(), [EventCode::FlowPositioned]);
    assert_eq!((stm.events[0].arg1, stm.events[0].arg2), (1000, 42));
    // The desired target counts as served, and no reading moves the valve.
    assert_eq!(stm.next(&mut f), None);
    stm.read(&mut f, 0, Reading::Flow(300));
    assert_eq!(stm.next(&mut f), None);
    // Down, past the range: the end of it.
    assert!(f.position_counts(0, 60000, None));
    assert_eq!(f.v[0].pending_raw, Some(10000));
    assert!(f.position_counts(0, 900, None));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 100, 34));
    stm.done(&mut f, 0, MoveDir::Close, 100);
    // A request while a positioning runs follows it.
    assert!(f.position_counts(0, 950, None));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 50, 30));
    assert!(f.position_counts(0, 700, None));
    stm.done(&mut f, 0, MoveDir::Open, 50);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 250, 34));
    stm.done(&mut f, 0, MoveDir::Close, 250);
    // The next target ends it: by the curve again (it closed last: as if at 730), and the
    // regulator runs.
    stm.flow(&c, 0, 1000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 188, 30));
    stm.done(&mut f, 0, MoveDir::Open, 188);
    stm.read(&mut f, 0, Reading::Flow(300));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 76, 30));
    // Without a desired target the STM's keep says nothing of where the valve stands.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.flags(0, KEPT);
    assert!(f.position_counts(0, 700, None));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 220, 30));
    // A valve that stands there and is kept: held without a request.
    let (mut stm, mut f) = adopted(&c, 1000);
    assert!(f.position_counts(0, 888, None));
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(f.view(0).state, FlowState::Held);
    assert_eq!(f.v[0].pending_raw, None);
    // One the STM has no position of, and the layer neither: no target goes out (the STM
    // would run the valve to an end stop), and the request waits until the STM has one.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    stm.flags(0, STM_FLAG_NEEDS_REF);
    assert!(f.position_counts(0, 700, None));
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(f.v[0].pending_raw, None);
    assert_eq!(f.view(0).state, FlowState::Positioning);
    stm.flags(0, 0);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 220, 30));
    assert_eq!((f.view(0).target_counts, f.v[0].target_pct), (700, 29));
}

#[test]
fn disabling_releases_the_keep_a_changed_curve_moves_the_valve_from_where_it_stands() {
    let c = loop_cfg();
    let (mut stm, mut f) = adopted(&c, 1000);
    // The offset moves every position of the curve by 5 pulses.
    f.take_dirty();
    f.set_configs(&configs(&FlowConfig { offset: 5, ..c }, &[0]));
    assert!(f.take_dirty());
    assert_eq!(f.view(0).state, FlowState::Unknown);
    assert!(f.view(0).known);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 5, 30));
    stm.done(&mut f, 0, MoveDir::Open, 5);
    assert_eq!(stm.codes(), [EventCode::FlowPositioned]);
    // The same configuration again: nothing.
    f.take_dirty();
    f.set_configs(&configs(&FlowConfig { offset: 5, ..c }, &[0]));
    assert!(!f.take_dirty());
    assert_eq!(f.view(0).state, FlowState::Held);
    // Each of the members that place a target; the ones that do not leave the valve alone.
    let moving = [
        FlowConfig { qmax_ml: 900, ..c },
        FlowConfig {
            gain_milli: 1010,
            ..c
        },
        FlowConfig {
            stroke_counts: 2500,
            ..c
        },
        FlowConfig {
            floor_counts: 700,
            ..c
        },
        FlowConfig { count: 4, ..c },
    ];
    for (i, new) in moving.iter().enumerate() {
        let (_, mut f) = adopted(&c, 1000);
        f.set_configs(&configs(new, &[0]));
        assert_eq!(f.view(0).state, FlowState::Unknown, "{i}");
    }
    let staying = [
        FlowConfig {
            ref_side: RefSide::Open,
            ..c
        },
        FlowConfig {
            pre_close: true,
            ..c
        },
        FlowConfig {
            deadband_ml: 7,
            ..c
        },
        FlowConfig {
            fallback_pct: 20,
            ..c
        },
    ];
    for (i, new) in staying.iter().enumerate() {
        let (_, mut f) = adopted(&c, 1000);
        f.take_dirty();
        f.set_configs(&configs(new, &[0]));
        assert_eq!(f.view(0).state, FlowState::Held, "{i}");
        assert!(!f.take_dirty());
    }
    // While a positioning runs: it ends, then the valve is positioned again.
    let (mut stm, mut f) = adopted(&c, 1000);
    stm.flow(&c, 0, 2000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 140, 30));
    f.set_configs(&configs(&FlowConfig { offset: 5, ..c }, &[0]));
    assert_eq!(f.view(0).state, FlowState::Positioning);
    stm.ends(&mut f, 0, MoveDir::Open, 140, 140, StopReason::Target);
    assert_eq!(stm.next(&mut f), keep(0, true));
    stm.result(&mut f, 0, FlowOutcome::Ok);
    assert_eq!(f.view(0).state, FlowState::Unknown);
    stm.flags(0, KEPT);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 5, 30));
    // Disabled: the keep is released, the valve is off; enabled again it starts afresh.
    let (mut stm, mut f) = adopted(&c, 1000);
    f.take_dirty();
    f.set_configs(&configs(&c, &[]));
    assert!(f.take_dirty());
    assert_eq!(f.view(0).state, FlowState::Off);
    assert_eq!(stm.next(&mut f), keep(0, false));
    stm.result(&mut f, 0, FlowOutcome::Ok);
    assert_eq!(stm.next(&mut f), None);
    f.set_configs(&configs(&c, &[0]));
    assert_eq!(f.view(0).state, FlowState::Unknown);
    assert!(!f.view(0).known);
    // A valve the layer never ran on has nothing to release.
    let mut f = layer(&c, &[0]);
    let mut stm = Stm::new(0x001);
    f.set_configs(&configs(&c, &[]));
    assert_eq!(stm.next(&mut f), None);
}

// ================================================================ the regulator

#[test]
fn the_regulator_is_off_until_it_is_enabled() {
    let (mut stm, mut f) = adopted(&loop_cfg(), 1000);
    stm.read(&mut f, 0, Reading::Flow(700));
    assert!(f.take_dirty());
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(f.view(0).reading, Some(Reading::Flow(700)));
    f.set_reg(&reg_on());
    assert_eq!(*f.reg(), reg_on());
    // 0.7 l/min is at 833 pulses, the target of 1.0 at 888: 60 % of the 55 between them.
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 33, 30));
}

#[test]
fn a_reading_makes_one_step_and_is_used_once() {
    let (mut stm, mut f, _) = regulated();
    stm.read(&mut f, 0, Reading::Flow(700));
    f.take_dirty();
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 33, 30));
    assert!(f.take_dirty());
    assert_eq!((f.view(0).counts, f.view(0).target_counts), (888, 921));
    stm.done(&mut f, 0, MoveDir::Open, 33);
    assert_eq!(f.view(0).counts, 921);
    // A step is no event, and the reading it came from makes no second one.
    assert!(stm.events.is_empty());
    assert_eq!(stm.next(&mut f), None);
    // The next reading: 0.8 l/min at 851, 37 below the target.
    stm.read(&mut f, 0, Reading::Flow(800));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 22, 30));
    stm.done(&mut f, 0, MoveDir::Open, 22);
    // A reading inside the dead band of 0.1 l/min is used up as well: other settings later do
    // not bring it back.
    stm.read(&mut f, 0, Reading::Flow(1050));
    assert_eq!(stm.next(&mut f), None);
    f.set_reg(&RegParams {
        deadband_ml: 0,
        ..reg_on()
    });
    assert_eq!(stm.next(&mut f), None);
    // A new one with them: 7 pulses down are 4 at 60 %, so the smallest step of 10, and the
    // play of 30 as the valve opened last.
    stm.read(&mut f, 0, Reading::Flow(1050));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 40, 34));
}

#[test]
fn a_reading_counts_45_s_after_the_valve_stopped() {
    let (mut stm, mut f, since) = regulated();
    f.set_reading(0, Reading::Flow(700), since + 44_999);
    assert_eq!(stm.next(&mut f), None);
    // One that came before the valve stood.
    f.set_reading(0, Reading::Flow(700), since.wrapping_sub(1));
    assert_eq!(stm.next(&mut f), None);
    f.set_reading(0, Reading::Flow(700), since + 45_000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 33, 30));
    stm.done(&mut f, 0, MoveDir::Open, 33);
    // The time counts from the keep of the last move.
    let since = stm.now;
    f.set_reading(0, Reading::Flow(800), since + 40_000);
    assert_eq!(stm.next(&mut f), None);
    // The time of the settings.
    f.set_reg(&RegParams {
        settle_s: 40,
        ..reg_on()
    });
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 22, 30));
}

#[test]
fn the_dead_band_the_smallest_and_the_largest_step() {
    // 0.1 l/min from the target: no step; a little more: the smallest step of 10.
    for (ml, step) in [
        (1100, None),
        (1101, mv(0, MoveDir::Close, 40, 34)), // 10 and the play
        (900, None),
        (899, mv(0, MoveDir::Open, 10, 30)), // 18 pulses, 60 % of them
    ] {
        let (mut stm, mut f, _) = regulated();
        stm.read(&mut f, 0, Reading::Flow(ml));
        assert_eq!(stm.next(&mut f), step, "{ml}");
    }
    // Without a dead band: 9 pulses below, 5 at 60 %, so 10.
    let (mut stm, mut f, _) = regulated();
    f.set_reg(&RegParams {
        deadband_ml: 0,
        ..reg_on()
    });
    stm.read(&mut f, 0, Reading::Flow(950));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 10, 30));
    // Far from the target: 80 pulses at most, up and down.
    let c = loop_cfg();
    let (mut stm, mut f) = adopted(&c, 2000);
    f.set_reg(&reg_on());
    stm.read(&mut f, 0, Reading::Flow(301)); // 268 pulses below
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 80, 30));
    let (mut stm, mut f) = adopted(&c, 300);
    f.set_reg(&reg_on());
    stm.read(&mut f, 0, Reading::Flow(2300)); // 310 above
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 110, 34));
    // Other settings: 100 % of the way, steps of 5 to 120, no play.
    let (mut stm, mut f) = adopted(&c, 2000);
    f.set_reg(&RegParams {
        gain_pct: 100,
        min_step: 5,
        max_step: 120,
        play: 0,
        ..reg_on()
    });
    stm.read(&mut f, 0, Reading::Flow(301));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 120, 30));
    stm.done(&mut f, 0, MoveDir::Open, 120);
    stm.read(&mut f, 0, Reading::Flow(2140)); // 1048: 20 above the target
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 20, 34));
    stm.done(&mut f, 0, MoveDir::Close, 20);
    stm.read(&mut f, 0, Reading::Flow(2110)); // 1043: 15 above; below the old smallest step
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 15, 34));
}

#[test]
fn a_step_that_reverses_takes_up_the_play_and_hunting_halves_the_steps() {
    let (mut stm, mut f, _) = regulated();
    // 1.3 l/min at 930: 42 pulses down, 25 of them, and the play as the valve opened last.
    stm.read(&mut f, 0, Reading::Flow(1300));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 55, 34));
    stm.done(&mut f, 0, MoveDir::Close, 55);
    // Back up: 33 and the play.
    stm.read(&mut f, 0, Reading::Flow(700));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 63, 30));
    stm.done(&mut f, 0, MoveDir::Open, 63);
    // The third reversal in a row: half the step (12), and the play.
    stm.read(&mut f, 0, Reading::Flow(1300));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 42, 34));
    stm.done(&mut f, 0, MoveDir::Close, 42);
    // On in the same direction: still half (35 pulses: 21, then 10), no play ...
    stm.read(&mut f, 0, Reading::Flow(1250));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 10, 34));
    stm.done(&mut f, 0, MoveDir::Close, 10);
    // ... and the hunting is over: the whole 25 again.
    stm.read(&mut f, 0, Reading::Flow(1300));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 25, 34));
    assert_eq!(f.view(0).counts, 844);
}

#[test]
fn a_float_past_the_scale_puts_the_valve_at_the_top_of_the_curve_at_least() {
    let (mut stm, mut f, _) = regulated();
    stm.read(&mut f, 0, Reading::Over);
    // The top of the curve is at 1180: down to the 888 of the target at once, and the play.
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 322, 34));
    assert_eq!((f.view(0).counts, f.view(0).target_counts), (1180, 858));
    stm.done(&mut f, 0, MoveDir::Close, 322);
    assert_eq!(f.view(0).counts, 858);
    // A valve believed above the top stays there: 1250 down to 888.
    let (mut stm, mut f, _) = regulated();
    f.v[0].est = 1250;
    stm.read(&mut f, 0, Reading::Over);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 392, 34));
    assert_eq!(f.view(0).counts, 1250);
    // A closed valve: to its park position.
    let (mut stm, mut f) = adopted(&loop_cfg(), 0);
    f.set_reg(&reg_on());
    stm.read(&mut f, 0, Reading::Over);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 630, 34));
    assert_eq!((f.view(0).counts, f.view(0).target_counts), (1180, 550));
    // A target at the top of the curve: the smallest step down.
    let (mut stm, mut f) = adopted(&loop_cfg(), 2600);
    f.set_reg(&reg_on());
    stm.read(&mut f, 0, Reading::Over);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 40, 34));
}

#[test]
fn a_loop_without_flow_opens_only_with_water_in_the_manifold_or_as_the_one_that_looks_for_it() {
    let c = loop_cfg();
    let (mut stm, mut f) = adopted_all(&c, &[0, 1, 2], 1000);
    f.set_reg(&RegParams {
        max_step: 200,
        ..reg_on()
    });
    // No loop shows a flow (the pump is off, or every valve is below its seat): the first
    // valve with a target looks for it, the others wait.
    stm.now += 60_000;
    for v in 0..3 {
        f.set_reading(v, Reading::Flow(0), stm.now);
    }
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 200, 30));
    stm.done(&mut f, 0, MoveDir::Open, 200);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!((f.view(1).counts, f.view(2).counts), (888, 888));
    // It goes on to the top of the curve and 100 pulses more (1280), and stops there.
    stm.read(&mut f, 0, Reading::Flow(0));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 192, 30));
    stm.done(&mut f, 0, MoveDir::Open, 192);
    stm.read(&mut f, 0, Reading::Flow(0));
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(f.view(0).counts, 1280);
    // Water: valve 0 shows a flow. Now the others open as well, each from its own reading.
    stm.read(&mut f, 0, Reading::Flow(1050));
    f.set_reading(1, Reading::Flow(0), stm.now);
    f.set_reading(2, Reading::Flow(0), stm.now);
    assert_eq!(stm.next(&mut f), mv(1, MoveDir::Open, 200, 30));
    stm.ends(&mut f, 1, MoveDir::Open, 200, 200, StopReason::Target);
    assert_eq!(stm.next(&mut f), mv(2, MoveDir::Open, 200, 30));
    // A float past the scale is water too.
    let (mut stm, mut f) = adopted_all(&c, &[0, 1], 1000);
    f.set_reg(&reg_on());
    stm.now += 60_000;
    f.set_reading(0, Reading::Over, stm.now);
    f.set_reading(1, Reading::Flow(0), stm.now);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 322, 34));
    stm.ends(&mut f, 0, MoveDir::Close, 322, 322, StopReason::Target);
    assert_eq!(stm.next(&mut f), mv(1, MoveDir::Open, 80, 30));
    // A frame without a number is neither water nor a loop that looks for it.
    let (mut stm, mut f) = adopted_all(&c, &[0, 1], 1000);
    f.set_reg(&reg_on());
    stm.now += 60_000;
    f.set_reading(0, Reading::Bad, stm.now);
    f.set_reading(1, Reading::Flow(0), stm.now);
    assert_eq!(stm.next(&mut f), mv(1, MoveDir::Open, 80, 30));
    // The valve that looks: the first with a target above 0 l/min, not a closed one, not one
    // at a % of its stroke.
    let (mut stm, mut f) = adopted_all(&c, &[0, 1, 2], 1000);
    f.set_reg(&reg_on());
    stm.flow(&c, 0, 0);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 308, 34));
    stm.done(&mut f, 0, MoveDir::Close, 308);
    stm.target(1, 37);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(f.v[1].served, served(37));
    stm.now += 60_000;
    for v in 0..3 {
        f.set_reading(v, Reading::Flow(0), stm.now);
    }
    assert_eq!(stm.next(&mut f), mv(2, MoveDir::Open, 80, 30));
}

#[test]
fn with_water_a_loop_that_stops_flowing_has_its_valve_at_the_seat_at_most_once() {
    let c = loop_cfg();
    let (mut stm, mut f) = adopted_all(&c, &[0, 1], 1000);
    f.set_reg(&reg_on());
    // Both loops flow, at their target.
    stm.now += 60_000;
    f.set_reading(0, Reading::Flow(1050), stm.now);
    f.set_reading(1, Reading::Flow(1050), stm.now);
    assert_eq!(stm.next(&mut f), None);
    // Loop 0 stops while loop 1 still flows: its valve cannot stand above the floor of 655,
    // whatever was believed (888), and opens from there.
    stm.read(&mut f, 0, Reading::Flow(0));
    f.set_reading(1, Reading::Flow(1050), stm.now);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 80, 30));
    assert_eq!((f.view(0).counts, f.view(0).target_counts), (655, 735));
    stm.done(&mut f, 0, MoveDir::Open, 80);
    // Still no flow: on from 735, not from the floor again (a loop shut by hand would be
    // opened without end). The same pulses as the last move: one more.
    stm.read(&mut f, 0, Reading::Flow(0));
    f.set_reading(1, Reading::Flow(1050), stm.now);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 81, 30));
    assert_eq!((f.view(0).counts, f.view(0).target_counts), (735, 815));
    // A valve believed below the floor is not raised to it.
    let (mut stm, mut f) = adopted_all(&c, &[0, 1], 1000);
    f.set_reg(&reg_on());
    stm.now += 60_000;
    f.set_reading(0, Reading::Flow(1050), stm.now);
    f.set_reading(1, Reading::Flow(1050), stm.now);
    assert_eq!(stm.next(&mut f), None);
    f.v[0].est = 500;
    stm.read(&mut f, 0, Reading::Flow(0));
    f.set_reading(1, Reading::Flow(1050), stm.now);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 80, 30));
    assert_eq!(f.view(0).counts, 500);
    // Without water in the manifold a loop that stops says nothing of its valve: the one that
    // looks for the flow opens from where it stands.
    let (mut stm, mut f, _) = regulated();
    stm.read(&mut f, 0, Reading::Flow(1050));
    assert_eq!(stm.next(&mut f), None);
    stm.read(&mut f, 0, Reading::Flow(0));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 80, 30));
    assert_eq!(f.view(0).counts, 888);
    // Without a floor the seat is the first point of the curve with a flow, at 760.
    let c = FlowConfig {
        floor_counts: 0,
        ..loop_cfg()
    };
    let (mut stm, mut f) = adopted_all(&c, &[0, 1], 1000);
    f.set_reg(&reg_on());
    stm.now += 60_000;
    f.set_reading(0, Reading::Flow(1050), stm.now);
    f.set_reading(1, Reading::Flow(1050), stm.now);
    assert_eq!(stm.next(&mut f), None);
    stm.read(&mut f, 0, Reading::Flow(0));
    f.set_reading(1, Reading::Flow(1050), stm.now);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 80, 30));
    assert_eq!(f.view(0).counts, 760);
}

#[test]
fn a_closed_valve_whose_loop_still_flows_closes_further_until_its_end_stop() {
    let c = loop_cfg();
    let (mut stm, mut f) = adopted(&c, 0);
    f.set_reg(&reg_on());
    assert_eq!(f.view(0).counts, 580);
    // No flow: closed, nothing to do.
    stm.read(&mut f, 0, Reading::Flow(0));
    assert_eq!(stm.next(&mut f), None);
    // 0.5 l/min is at 797 on the curve: that is where the valve really stands, 217 pulses
    // above its park position; and the play, as it opened last.
    stm.read(&mut f, 0, Reading::Flow(500));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 247, 34));
    stm.done(&mut f, 0, MoveDir::Close, 247);
    assert_eq!(f.view(0).counts, 333);
    // A flow below the first of the curve (0.3 l/min) has no position: the largest step.
    stm.read(&mut f, 0, Reading::Flow(299));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 80, 34));
    stm.done(&mut f, 0, MoveDir::Close, 80);
    // 0.3 l/min itself is on the curve, at 760: 180 down.
    stm.read(&mut f, 0, Reading::Flow(300));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 180, 34));
    stm.done(&mut f, 0, MoveDir::Close, 180);
    assert_eq!(f.view(0).counts, 73);
    // The believed position is lower than the next step is long: the valve stands at least
    // that high.
    stm.read(&mut f, 0, Reading::Flow(500));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 217, 34));
    assert_eq!((f.view(0).counts, f.view(0).target_counts), (217, 0));
    // The closed end stop: it stays there, 0 for certain ...
    stm.ends(&mut f, 0, MoveDir::Close, 217, 100, StopReason::EndStop);
    stm.kept(&mut f, 0);
    assert_eq!(f.view(0).counts, 0);
    // ... and closes no further, whatever the loop shows.
    stm.read(&mut f, 0, Reading::Flow(500));
    assert_eq!(stm.next(&mut f), None);
    stm.read(&mut f, 0, Reading::Over);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(f.view(0).counts, 1180);
    // A flow just above the park position by the curve: the smallest step.
    let c = FlowConfig {
        floor_counts: 830,
        ..loop_cfg()
    };
    let (mut stm, mut f) = adopted(&c, 0);
    f.set_reg(&reg_on());
    stm.read(&mut f, 0, Reading::Flow(300)); // 760, 5 pulses above the park position of 755
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 40, 34));
    // 0 % is closed as well.
    let c = loop_cfg();
    let mut f = layer(&c, &[0]);
    f.set_reg(&reg_on());
    let mut stm = Stm::new(0x001);
    stm.ex[0].last_move = record(MoveDir::Open, 100, 100, StopReason::Target);
    stm.flags(0, KEPT);
    stm.target(0, 0);
    assert_eq!(stm.next(&mut f), None);
    stm.read(&mut f, 0, Reading::Flow(500));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 247, 34));
}

#[test]
fn a_new_target_goes_by_the_reading_when_there_is_a_settled_one_with_a_flow() {
    let c = loop_cfg();
    // 0.7 l/min was read at 1.0: the curve is off for this loop. 2.0 l/min is 195 pulses above
    // the position of 0.7, all of them at once (by the curve from 888 it would be 140).
    let (mut stm, mut f, _) = regulated();
    stm.read(&mut f, 0, Reading::Flow(700));
    stm.flow(&c, 0, 2000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 195, 30));
    assert_eq!(f.v[0].served.unwrap().flow_ml, Some(2000));
    stm.done(&mut f, 0, MoveDir::Open, 195);
    assert!(stm.events.is_empty());
    // The steps after it are parts again: 1.6 l/min at 972, 56 below, 33 of them.
    stm.read(&mut f, 0, Reading::Flow(1600));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 33, 30));
    // A reading that was used for a step counts for a new target all the same.
    let (mut stm, mut f, _) = regulated();
    stm.read(&mut f, 0, Reading::Flow(1050));
    assert_eq!(stm.next(&mut f), None);
    stm.flow(&c, 0, 2000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 133, 30));
    // Past the scale: from the top of the curve.
    let (mut stm, mut f, _) = regulated();
    stm.read(&mut f, 0, Reading::Over);
    stm.flow(&c, 0, 2000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 182, 34));
    // Hunting before the new target does not halve its steps.
    let (mut stm, mut f, _) = regulated();
    f.v[0].reg.flips = 5;
    stm.read(&mut f, 0, Reading::Flow(700));
    stm.flow(&c, 0, 2000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 195, 30));
    stm.done(&mut f, 0, MoveDir::Open, 195);
    stm.read(&mut f, 0, Reading::Flow(1600));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 33, 30));
    // By the curve from where it stands (140 pulses): without a reading, with one that has
    // not settled, with no flow or no number in it, with the regulator off.
    let (mut stm, mut f, _) = regulated();
    stm.flow(&c, 0, 2000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 140, 30));
    let (mut stm, mut f, since) = regulated();
    f.set_reading(0, Reading::Flow(700), since + 44_999);
    stm.flow(&c, 0, 2000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 140, 30));
    for r in [Reading::Flow(0), Reading::Bad] {
        let (mut stm, mut f, _) = regulated();
        stm.read(&mut f, 0, r);
        stm.flow(&c, 0, 2000);
        assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 140, 30), "{r:?}");
        // and the regulator starts afresh from there: its first step is a part
        stm.done(&mut f, 0, MoveDir::Open, 140);
        stm.read(&mut f, 0, Reading::Flow(1600));
        assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 33, 30));
    }
    let (mut stm, mut f) = adopted(&c, 1000);
    stm.read(&mut f, 0, Reading::Flow(700));
    stm.flow(&c, 0, 2000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 140, 30));
    // A valve that is not held (the hold was lost) goes by the curve too.
    let (mut stm, mut f, _) = regulated();
    stm.read(&mut f, 0, Reading::Flow(700));
    stm.flags(0, STM_FLAG_SVC_HOLD);
    stm.tick(&mut f);
    stm.flow(&c, 0, 2000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 140, 30));
    // Closed and a % of the stroke are no flow to steer to: the park position, the position.
    let (mut stm, mut f, _) = regulated();
    stm.read(&mut f, 0, Reading::Flow(700));
    stm.flow(&c, 0, 0);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 308, 34));
    let (mut stm, mut f, _) = regulated();
    stm.read(&mut f, 0, Reading::Flow(700));
    stm.target(0, 50);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 312, 30));
}

#[test]
fn a_valve_at_a_percentage_of_its_stroke_is_not_regulated_and_a_frame_without_a_number_is_no_step()
{
    let c = loop_cfg();
    let mut f = layer(&c, &[0]);
    f.set_reg(&reg_on());
    let mut stm = Stm::new(0x001);
    stm.flags(0, KEPT);
    stm.restored(0, 37);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(f.view(0).state, FlowState::Held);
    stm.read(&mut f, 0, Reading::Flow(300));
    assert_eq!(stm.next(&mut f), None);
    stm.read(&mut f, 0, Reading::Over);
    assert_eq!(stm.next(&mut f), None);
    assert_eq!(f.view(0).counts, 888);
    // No number.
    let (mut stm, mut f, _) = regulated();
    stm.read(&mut f, 0, Reading::Bad);
    f.take_dirty();
    assert_eq!(stm.next(&mut f), None);
    assert!(!f.take_dirty());
    assert_eq!(f.view(0).reading, Some(Reading::Bad));
    // A reading older than 180 s is none.
    let (mut stm, mut f, _) = regulated();
    stm.read(&mut f, 0, Reading::Flow(700));
    stm.now += 179_000;
    stm.tick(&mut f);
    assert_eq!(f.view(0).reading, None);
    assert_eq!(stm.next(&mut f), None);
    // No desired target: nothing to regulate to.
    let c = loop_cfg();
    let mut f = layer(&c, &[0]);
    f.set_reg(&reg_on());
    let mut stm = Stm::new(0x001);
    stm.read(&mut f, 0, Reading::Flow(700));
    assert_eq!(stm.next(&mut f), None);
    // The largest settings do not leave the range of a position.
    let (mut stm, mut f) = adopted(&c, 0);
    f.set_reg(&RegParams {
        max_step: REG_STEP_MAX,
        play: REG_STEP_MAX,
        ..reg_on()
    });
    f.v[0].est = 0;
    stm.read(&mut f, 0, Reading::Flow(299));
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Close, 2000, 34));
    assert_eq!((f.view(0).counts, f.view(0).target_counts), (2000, 0));
}

#[test]
fn a_layer_the_stm_does_not_support_shows_no_position_of_a_valve_it_placed() {
    let (_stm, mut f) = adopted(&loop_cfg(), 1000);
    let v = f.view(0);
    assert_eq!(
        (v.state, v.known, v.counts, v.pct),
        (FlowState::Held, true, 888, 37)
    );
    // the count stays in the layer for the day the STM supports it again, the view hides it
    f.set_supported(false);
    let v = f.view(0);
    assert_eq!(
        (v.state, v.known, v.counts, v.pct, v.last_valid),
        (FlowState::Unsupported, false, 0, 0, false)
    );
}

#[test]
fn a_new_target_by_the_reading_starts_where_a_move_of_the_stm_left_the_valve() {
    let c = loop_cfg();
    // The STM moved the held valve 20 pulses further open by itself, and the layer has not
    // looked since. 0.7 l/min is read a minute later, then 2.0 l/min is asked for: 195 pulses
    // above the position of 0.7, counted from 908, where the valve stands.
    let (mut stm, mut f, _) = regulated();
    stm.moved(0, MoveDir::Open, 20, 20, StopReason::Target);
    stm.read(&mut f, 0, Reading::Flow(700));
    stm.flow(&c, 0, 2000);
    assert_eq!(stm.next(&mut f), mv(0, MoveDir::Open, 195, 30));
    assert_eq!(f.view(0).target_counts, 1103);
    stm.done(&mut f, 0, MoveDir::Open, 195);
    let v = f.view(0);
    assert_eq!((v.known, v.counts), (true, 1103));
}
