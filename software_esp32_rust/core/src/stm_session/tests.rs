//! Port of test/native/test_stm_session.cpp: StmSession end to end against a scripted STM (line
//! level) and a fake port: start-up per protocol, unsupported STMs, lease and failsafe
//! emulation, assembly, restored targets, scheduled calibration results, EEPROM-safe resets and
//! restarts, link recovery, flashing, protocol 3 commands.

use super::*;
use crate::config::MqttMode;
use crate::failsafe::{HaStatus, LeaseMode, LeaseState};
use crate::test_support::session_rig::{cmd, cmd0, name, Rig};
use crate::valve_model::{TargetSource, TargetSync, HEALTH_FLOW_FAILED};
use std::cell::Cell;
use std::format;
use std::rc::Rc;
use std::string::String;
use std::vec::Vec;

fn text(e: &Event) -> String {
    String::from_utf8(e.text.to_vec()).expect("ASCII")
}

/// Position of the first line that `pred` accepts.
fn position(lines: &[String], pred: impl Fn(&str) -> bool) -> Option<usize> {
    lines.iter().position(|l| pred(l))
}

// ================================================================ start-up

#[test]
fn protocol_3_start_up_gproto_and_gvers_first_then_polls_lease_and_learn_time() {
    let mut r = Rig::new(3, 0);
    r.cfg.calib.day_mask = 0;
    r.start();
    r.run(10000);
    let lines = &r.stm().lines;
    assert!(lines.len() >= 3);
    assert_eq!(lines[0], "gproto");
    assert_eq!(lines[1], "gvers");
    let last = &r.port().last;
    assert_eq!(last.link, LinkState::Up);
    assert_eq!(last.proto, 3);
    assert_eq!(last.support, StmSupport::Supported);
    assert!(r.count("gvlvy 0") >= 1);
    assert!(r.count("gstax") >= 1);
    assert_eq!(r.count("slhbt 1"), 1); // MQTT off: the regulator is alive
    assert_eq!(r.count("glcfg"), 2); // read, push, verify
    assert_eq!(r.stm().lines_of("sfspo"), ["sfspo 255 255"]); // no valve active
    assert_eq!(last.lease.mode, LeaseMode::Stm);
    assert!(last.lease.config_synced);
    assert_eq!(r.count("gtlnt"), 1); // schedule off, the STM holds the default already
    assert!(last.have_learn_time);
    assert_eq!(last.learn_time_s, 604800);
    assert_eq!(r.count("stgtp"), 0);
    assert!(!r.port().has(EventCode::StmRebootDetected));
    assert!(r.port().lease_records >= 9);
    assert!(!r.port().lease.lost);
    // Rust additions: the ghwin id, and every line written counts as sent.
    assert_eq!(last.hw_id, 1073);
    assert_eq!(r.s.link().stats().sent as usize, r.stm().lines.len());
}

#[test]
fn protocol_1_start_up_polls_gvlvd_and_gtgtp_no_protocol_3_command() {
    let mut r = Rig::new(1, 0x00F);
    r.start();
    r.run(15000);
    assert_eq!(r.port().last.link, LinkState::Up);
    assert_eq!(r.port().last.proto, 1);
    assert!(r.count("gvlvd 0") >= 1);
    assert!(r.count("gtgtp 0") >= 1);
    assert_eq!(r.count("slhbt"), 0);
    assert_eq!(r.count("glcfg"), 0);
    assert_eq!(r.count("gtlnt"), 0);
    assert_eq!(r.count("gstat"), 0);
    assert_eq!(r.port().last.lease.mode, LeaseMode::Emulated);
}

#[test]
fn the_first_snapshot_waits_for_a_change_and_100_ms_between_snapshots() {
    let mut r = Rig::new(3, 0x00F);
    r.start();
    r.run(4);
    assert_eq!(r.port().publishes, 1);
    let rev = r.port().last.revision;
    r.run(50);
    assert_eq!(r.port().publishes, 1); // within 100 ms
    r.run(20000);
    assert!(r.port().last.revision > rev);
    assert!(r.port().last.taken_ms <= r.now);
}

// ================================================================ unsupported STM (W13)

#[test]
fn an_stm_below_1_4_0_gets_gvers_every_30_s_and_targets_only() {
    let mut r = Rig::new(1, 0x00F);
    r.stm_mut().too_old = true;
    r.start();
    r.run(10000);
    assert_eq!(r.port().last.support, StmSupport::TooOld);
    assert_eq!(r.count("gproto"), 3); // one probe, three attempts
    let gvers = r.count("gvers");
    assert_eq!(r.count("gvlvd"), 0);
    assert_eq!(r.count("gowvc"), 0);
    assert_eq!(r.count("ghwin"), 0);
    let t = r.target(1, 33, TargetSource::Web);
    r.command(&t);
    r.run(2000);
    assert_eq!(r.stm().lines_of("stgtp"), ["stgtp 1 33"]);
    assert!(r.count("gtgtp 1") >= 1);
    assert_eq!(r.port().last.valves[1].sync, TargetSync::Synced);
    // Other STM commands are dropped; a scheduled calibration reports it.
    let mut c = cmd(StmCommandType::Calibrate, ALL_VALVES);
    c.scheduled = true;
    c.attempt = 7;
    r.command(&c);
    r.command(&cmd0(StmCommandType::Detect));
    r.command(&cmd(StmCommandType::Assembly, 2));
    r.run(1000);
    assert_eq!(r.count("staln"), 0);
    assert_eq!(r.count("stdet"), 0);
    assert_eq!(r.count("staop"), 0);
    let calibs = &r.port().calibs;
    assert_eq!(calibs.len(), 1);
    assert_eq!(calibs[0].attempt, 7);
    assert!(!calibs[0].ok);
    assert_eq!(calibs[0].reason, CalibFailure::Unsupported);
    r.run(10 * 60000);
    assert!(r.count("gvers") >= gvers + 20);
    assert!(!r.port().has(EventCode::LinkDegraded));
    assert_eq!(r.port().with_code(EventCode::StmIncompatible).len(), 1);
    assert!(!r.port().last.valves[0].known);
    // Rust addition: the later gvers replies forget nothing, the target is not pushed again.
    assert_eq!(r.stm().lines_of("stgtp"), ["stgtp 1 33"]);
}

#[test]
fn flashing_a_supported_firmware_after_an_unsupported_one_re_syncs() {
    let mut r = Rig::new(3, 0x00F);
    r.stm_mut().too_old = true;
    r.start();
    r.run(8000);
    assert_eq!(r.port().last.support, StmSupport::TooOld);
    r.stm_mut().too_old = false;
    r.run(31000);
    assert_eq!(r.port().last.support, StmSupport::Supported);
    assert_eq!(r.port().last.proto, 3);
    assert_eq!(r.count("gproto"), 4); // three unanswered attempts, then the answered one
}

// ================================================================ lease and failsafe (K1)

#[test]
fn protocol_3_heartbeat_every_60_s_and_slhbt_0_within_a_second_of_ha_offline() {
    let mut r = Rig::new(3, 0x00F);
    r.reg.mode = MqttMode::MqttHa;
    r.reg.broker_connected = true;
    r.start();
    r.run(130000);
    assert_eq!(r.count("slhbt 1"), 3);
    let hb = r.stm().lines_of("slhbt");
    r.reg.ha = HaStatus::Offline;
    let before = r.count("slhbt 0");
    r.run(1100);
    assert_eq!(r.count("slhbt 0"), before + 1);
    assert_eq!(hb.len(), 3);
    r.reg.ha = HaStatus::Online;
    r.run(1100);
    assert_eq!(r.count("slhbt 1"), 4);
}

#[test]
fn an_old_stm_gets_the_failsafe_positions_from_the_esp_after_the_timeout() {
    let mut r = Rig::new(1, 0x003);
    r.cfg.failsafe.timeout_min = 5;
    r.cfg.valves[1].failsafe_pct = 20;
    r.reg.mode = MqttMode::Mqtt;
    r.reg.broker_connected = true;
    r.start();
    r.run(15000);
    let t0 = r.target(0, 33, TargetSource::Mqtt);
    let t1 = r.target(1, 44, TargetSource::Mqtt);
    r.command(&t0);
    r.command(&t1);
    r.run(5000);
    assert_eq!(r.stm().target[0], 33);
    assert_eq!(r.stm().target[1], 44);
    r.reg.broker_connected = false; // the broker goes away
    r.run(5 * 60000 - 2000);
    assert_eq!(r.stm().target[0], 33);
    r.run(4000);
    assert_eq!(r.stm().target[0], 50);
    assert_eq!(r.stm().target[1], 20);
    assert_eq!(r.port().last.valves[0].desired, 33); // the MQTT target is unchanged
    assert!(r.port().last.valves[0].fs_override);
    assert_eq!(r.port().last.lease.state, LeaseState::Expired);
    let active = r.port().with_code(EventCode::FailsafeActive);
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].arg1, 0x003);
    assert_eq!(active[0].arg2, 2);
    assert!(r.port().lease.active);
    // Broker back: renewed after 120 s of life (no command), the targets return.
    r.reg.broker_connected = true;
    r.run(119000);
    assert_eq!(r.stm().target[0], 50);
    r.run(4000);
    assert_eq!(r.stm().target[0], 33);
    assert_eq!(r.stm().target[1], 44);
    assert!(r.port().has(EventCode::FailsafeEnded));
}

#[test]
fn after_an_esp_restart_an_active_lease_record_drives_the_failsafe_at_once() {
    let mut r = Rig::new(2, 0x001);
    r.cfg.failsafe.timeout_min = 5;
    let rec = LeaseClientSnapshot {
        lost: true,
        active: true,
        mask: 0x001,
        lost_elapsed_ms: 400000,
    };
    let mut t = PersistedTargets::default();
    t.valid[0] = true;
    t.pos[0] = 30;
    t.source[0] = TargetSource::Mqtt;
    r.reg.mode = MqttMode::Mqtt;
    r.stm_mut().target[0] = 30;
    r.start_with(&t, RestoreSource::Rtc, Some(&rec));
    r.run(20000);
    let pushes = r.stm().lines_of("stgtp 0");
    assert!(!pushes.is_empty());
    assert_eq!(pushes[0], "stgtp 0 50");
    assert!(!r.port().has(EventCode::FailsafeActive));
    assert_eq!(r.port().with_code(EventCode::TargetsRestored).len(), 1);
}

#[test]
fn an_assembly_valve_is_never_overridden_and_gets_staop_again_after_a_reboot() {
    let mut r = Rig::new(2, 0x001);
    r.cfg.failsafe.timeout_min = 5;
    r.reg.mode = MqttMode::Mqtt; // broker never up: the regulator is dead
    r.start();
    r.run(15000);
    r.command(&cmd(StmCommandType::Assembly, 0));
    r.run(2000);
    assert_eq!(r.count("staop 0"), 1);
    assert_eq!(r.port().last.valves[0].source, TargetSource::Assembly);
    // STM cold reboot (uptime back to 0).
    let now = r.now;
    r.stm_mut().reset(u64::from(now));
    r.run(20000);
    assert!(r.count("staop 0") >= 2);
    r.run(6 * 60000);
    assert_eq!(r.count("stgtp"), 0);
    assert!(!r.port().last.valves[0].fs_override);
    assert_eq!(r.stm().target[0], 100);
}

// ================================================================ assembly (W1)

#[test]
fn assembly_sends_staop_and_no_stgtp_a_web_target_afterwards_is_pushed() {
    let mut r = Rig::new(3, 0x004);
    r.start();
    r.run(10000);
    let t = r.target(2, 30, TargetSource::Web);
    r.command(&t);
    r.run(3000);
    assert_eq!(r.stm().target[2], 30);
    r.command(&cmd(StmCommandType::Assembly, 2));
    r.run(60000);
    assert_eq!(r.count("staop 2"), 1);
    assert_eq!(r.stm().lines_of("stgtp"), ["stgtp 2 30"]);
    let v = &r.port().last.valves[2];
    assert_eq!(v.desired, 100);
    assert_eq!(v.source, TargetSource::Assembly);
    assert_eq!(v.sync, TargetSync::Synced);
    let set = r.port().with_code(EventCode::TargetSet);
    let last = set.last().expect("TargetSet");
    assert_eq!(last.arg1, 100);
    assert_eq!(last.arg2, 5);
    let t = r.target(2, 40, TargetSource::Web);
    r.command(&t);
    r.run(3000);
    assert_eq!(
        r.stm().lines_of("stgtp").last().map(String::as_str),
        Some("stgtp 2 40")
    );
}

// ================================================================ restored targets (W2)

#[test]
fn restored_targets_no_stgtp_when_the_stm_holds_them_pushed_when_it_does_not() {
    let mut r = Rig::new(3, 0x003);
    let mut t = PersistedTargets::default();
    t.valid[0] = true;
    t.pos[0] = 33;
    t.source[0] = TargetSource::Mqtt;
    t.valid[1] = true;
    t.pos[1] = 77;
    t.source[1] = TargetSource::Web;
    r.stm_mut().target[0] = 33;
    r.start_with(&t, RestoreSource::Rtc, None);
    r.run(15000);
    assert_eq!(r.stm().lines_of("stgtp"), ["stgtp 1 77"]);
    assert_eq!(r.port().last.valves[0].source, TargetSource::Restored);
    assert_eq!(r.port().last.valves[0].sync, TargetSync::Synced);
    let ev = r.port().with_code(EventCode::TargetsRestored);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].arg1, 2);
    assert_eq!(ev[0].arg2, 1);
    assert!(!r.port().has(EventCode::TargetSet));
}

#[test]
fn desired_target_changes_go_to_the_port_once_per_change() {
    let mut r = Rig::new(3, 0x001);
    r.start();
    r.run(10000);
    let n = r.port().targets.len();
    assert!(n >= 1); // the adopted STM target
    let t = r.target(0, 20, TargetSource::Web);
    r.command(&t);
    r.run(3000);
    let targets = &r.port().targets;
    assert_eq!(targets.len(), n + 1);
    let last = targets.last().expect("targets");
    assert!(last.valid[0]);
    assert_eq!(last.pos[0], 20);
    assert_eq!(last.source[0], TargetSource::Web);
    r.run(10000);
    assert_eq!(r.port().targets.len(), n + 1);
}

// ================================================================ scheduled calibration (E1)

#[test]
fn a_scheduled_staln_reports_its_stm_result_with_the_attempt() {
    let mut r = Rig::new(3, 0x00F);
    r.start();
    r.run(10000);
    let mut c = cmd(StmCommandType::Calibrate, ALL_VALVES);
    c.scheduled = true;
    c.attempt = 4;
    r.command(&c);
    r.run(1000);
    assert_eq!(r.count("staln 255"), 1);
    let calibs = &r.port().calibs;
    assert_eq!(calibs.len(), 1);
    assert_eq!(calibs[0].attempt, 4);
    assert!(calibs[0].ok);
    assert_eq!(calibs[0].reason, CalibFailure::None);
    // A manual one reports nothing.
    r.command(&cmd(StmCommandType::Calibrate, 1));
    r.run(1000);
    assert_eq!(r.port().calibs.len(), 1);
}

#[test]
fn a_scheduled_staln_without_an_answer_reports_no_reply() {
    let mut r = Rig::new(3, 0x00F);
    r.start();
    r.run(10000);
    r.stm_mut().set_answer("staln", |_, _| String::new());
    let mut c = cmd(StmCommandType::Calibrate, ALL_VALVES);
    c.scheduled = true;
    c.attempt = 9;
    r.command(&c);
    r.run(5000);
    let calibs = &r.port().calibs;
    assert_eq!(calibs.len(), 1);
    assert_eq!(calibs[0].attempt, 9);
    assert!(!calibs[0].ok);
    assert_eq!(calibs[0].reason, CalibFailure::NoReply);
}

// ================================================================ EEPROM-safe resets (E4)

#[test]
fn a_user_reset_waits_for_the_eeprom_motor_settings_eepst_until_1_then_nrst() {
    let mut r = Rig::new(3, 0x00F);
    r.start();
    r.run(10000);
    r.stm_mut().eep = 0;
    let mut m = cmd0(StmCommandType::SetMotorSettings);
    m.has_motor = true;
    m.motor.min_counts = 3100;
    r.command(&m);
    r.command(&cmd0(StmCommandType::ResetStm));
    r.run(1600);
    assert!(r.port().pulses.is_empty());
    let l = &r.stm().lines;
    let smotc = position(l, |s| s.starts_with("smotc")).expect("smotc");
    let eep = position(l, |s| s == "eepst").expect("eepst");
    assert!(smotc < eep);
    assert!(r.count("eepst") >= 3); // at once, then every 500 ms
    r.stm_mut().eep = 1;
    r.run(600);
    assert_eq!(r.port().pulses.len(), 1);
    assert!(r.port().has(EventCode::StmResetByUser));
    assert!(!r.port().has(EventCode::StmEepromWaitTimeout));
    r.command(&cmd0(StmCommandType::ResetStm));
    r.command(&cmd0(StmCommandType::ResetStm)); // a second one while the gate runs is ignored
    r.run(12000);
    assert_eq!(r.port().pulses.len(), 2);
}

#[test]
fn a_reset_gives_up_waiting_after_10_s_and_reports_it() {
    let mut r = Rig::new(3, 0x00F);
    r.start();
    r.run(10000);
    r.stm_mut().eep = 0;
    let t0 = r.now;
    r.command(&cmd0(StmCommandType::ResetStm));
    r.run(9990);
    assert!(r.port().pulses.is_empty());
    r.run(20);
    assert_eq!(r.port().pulses.len(), 1);
    assert_eq!(r.port().pulses[0] - t0, 10000);
    let ev = r.port().with_code(EventCode::StmEepromWaitTimeout);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].arg1, 10000);
    assert_eq!(ev[0].arg2, 1);
}

#[test]
fn a_silent_stm_is_reset_at_once_by_the_user() {
    let mut r = Rig::new(3, 0x00F);
    r.start();
    r.stm_mut().silent = true;
    r.run(30000);
    assert_eq!(r.port().last.link, LinkState::Down);
    r.command(&cmd0(StmCommandType::ResetStm));
    r.run(4);
    assert_eq!(r.port().pulses.len(), 1);
    assert_eq!(r.count("eepst"), 0);
}

#[test]
fn the_stm_save_before_an_esp_restart_eepst_until_1_saved() {
    let mut r = Rig::new(3, 0x00F);
    r.start();
    r.run(10000);
    r.stm_mut().eep = 0;
    r.save = StmSaveState::Waiting;
    r.run(1100);
    let first = r.count("eepst");
    assert!(first >= 1);
    r.run(1000);
    assert!(r.count("eepst") >= first + 2);
    assert!(r.port().saves.is_empty());
    r.stm_mut().eep = 1;
    r.run(600);
    assert_eq!(r.port().saves, [StmSaveState::Saved]);
}

#[test]
fn the_stm_save_no_link_unavailable_at_once_no_answer_timed_out_at_10_s() {
    let mut down = Rig::new(3, 0x00F);
    down.start();
    down.run(3000); // still in the start-up hold: the STM does not answer yet
    down.save = StmSaveState::Waiting;
    down.run(1000);
    assert_eq!(down.port().saves, [StmSaveState::Unavailable]);
    assert_eq!(down.count("eepst"), 0);

    let mut r = Rig::new(3, 0x00F);
    r.start();
    r.run(10000);
    r.stm_mut().eep = 0;
    r.save = StmSaveState::Waiting;
    r.run_until(|r| r.count("eepst") > 0, 2000);
    let t0 = r.now;
    r.run_until(|r| !r.port().saves.is_empty(), 12000);
    assert_eq!(r.port().saves, [StmSaveState::TimedOut]);
    assert!(r.now - t0 >= 9000);
    let ev = r.port().with_code(EventCode::StmEepromWaitTimeout);
    assert_eq!(ev.len(), 1);
    assert!(ev[0].arg1 >= 10000);
    assert_eq!(ev[0].arg2, 3);
}

// ================================================================ link recovery (E8)

#[test]
fn a_link_interruption_on_protocol_3_checks_gstax_and_is_no_reboot() {
    let mut r = Rig::new(3, 0x00F);
    r.start();
    r.run(15000);
    let gproto = r.count("gproto");
    r.stm_mut().silent = true;
    r.run(8000);
    assert!(r.port().has(EventCode::LinkDown));
    let gstax = r.count("gstax");
    r.stm_mut().silent = false;
    r.run(3000);
    assert!(r.port().has(EventCode::LinkUp));
    assert!(r.count("gstax") > gstax); // C++ >= gstax + 1
    assert!(!r.port().has(EventCode::StmRebootDetected));
    assert_eq!(r.count("gproto"), gproto);
}

#[test]
fn an_stm_reset_while_the_link_was_down_is_detected_by_the_uptime() {
    let mut r = Rig::new(3, 0x00F);
    r.start();
    r.run(15000);
    r.stm_mut().silent = true;
    r.run(8000);
    let now = r.now;
    r.stm_mut().reset(u64::from(now));
    r.stm_mut().silent = false;
    r.run(5000);
    let ev = r.port().with_code(EventCode::StmRebootDetected);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].arg1, 1);
    assert_eq!(r.count("gproto"), 2);
}

#[test]
fn a_link_interruption_on_protocol_1_is_a_reboot() {
    let mut r = Rig::new(1, 0x00F);
    r.start();
    r.run(15000);
    r.stm_mut().silent = true;
    r.run(8000);
    r.stm_mut().silent = false;
    r.run(5000);
    let ev = r.port().with_code(EventCode::StmRebootDetected);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].arg1, 4);
}

// ================================================================ sensors (E5, E9)

#[test]
fn a_sensor_scan_on_a_v1_stm_matches_the_sensors_5_s_later() {
    let mut r = Rig::new(1, 0x00F);
    r.start();
    r.run(15000);
    r.command(&cmd0(StmCommandType::ScanSensors));
    r.run(4000);
    assert_eq!(r.count("stons"), 1);
    assert_eq!(r.count("masns"), 0);
    r.run(2000);
    assert_eq!(r.count("masns"), 1);
    r.run(1000);
    assert!(r.stm().lines_of("gvlon 255").len() >= 2);
}

#[test]
fn no_masns_after_a_scan_on_protocol_2_3() {
    let mut r = Rig::new(3, 0x00F);
    r.start();
    r.run(10000);
    r.command(&cmd0(StmCommandType::ScanSensors));
    r.run(8000);
    assert_eq!(r.count("stons"), 1);
    assert_eq!(r.count("masns"), 0);
}

#[test]
fn a_goned_reply_with_another_id_does_not_answer_the_request_and_lands_by_id() {
    let mut r = Rig::new(1, 0x00F);
    let id_a = "28-84-37-94-97-ff-03-23";
    let id_b = "28-aa-bb-cc-dd-ee-01-67";
    r.stm_mut().set_answer("gonec", move |l, _| {
        if l == "gonec" {
            String::from("gonec 2 ")
        } else {
            format!("gonec 2 {id_a},{id_b} ")
        }
    });
    let calls = Rc::new(Cell::new(0));
    let counter = calls.clone();
    r.stm_mut().set_answer("goned", move |l, _| {
        counter.set(counter.get() + 1);
        // bus 0 answers with sensor B's reading (a late reply for the other index)
        if l == "goned 0" {
            return format!("goned {id_b} 201 ");
        }
        format!("goned {id_b} 201 ")
    });
    r.start();
    r.run(40000);
    assert!(calls.get() > 0);
    assert_eq!(r.s.sensors().temp(1).raw, 201);
    assert!(r.s.sensors().temp(1).seen);
    assert!(!r.s.sensors().temp(0).seen); // never answered with its own id
    assert!(r.s.link().stats().stray_lines > 0);
}

// ================================================================ protocol 3 commands (S3, S8, S9)

#[test]
fn stop_and_safe_mode_exit_on_protocol_3_dropped_below() {
    let mut r = Rig::new(3, 0x007);
    r.start();
    r.run(10000);
    r.command(&cmd(StmCommandType::StopValve, 2));
    r.run(2);
    assert_eq!(r.count("sstop 2"), 1);
    r.run(200);
    assert!(r.count("gvlvy 2") >= 2); // read back at once
    r.command(&cmd(StmCommandType::StopValve, ALL_VALVES));
    r.command(&cmd0(StmCommandType::LeaveSafeMode));
    r.run(500);
    assert_eq!(r.count("sstop 255"), 1);
    assert_eq!(r.count("ssafe 0"), 1);
    let mut old = Rig::new(2, 0x00F);
    old.start();
    old.run(10000);
    old.command(&cmd(StmCommandType::StopValve, 2));
    old.command(&cmd0(StmCommandType::LeaveSafeMode));
    old.run(1000);
    assert_eq!(old.count("sstop"), 0);
    assert_eq!(old.count("ssafe"), 0);
}

#[test]
fn the_esp_schedule_switches_the_stm_time_trigger_off() {
    let mut r = Rig::new(3, 0x00F);
    r.cfg.calib.day_mask = 0x7F;
    r.cfg.calib.hour = 3;
    r.start();
    r.run(10000);
    assert_eq!(r.stm().lines_of("stlnt"), ["stlnt 0"]);
    assert_eq!(r.stm().learn_time, 0);
    assert_eq!(r.port().last.learn_time_s, 0);
    r.cfg.calib.day_mask = 0;
    let cfg = r.cfg.clone();
    r.s.apply_config(&cfg, true);
    r.run(2000);
    assert_eq!(r.stm().learn_time, 604800);
}

// ================================================================ flashing (W8, E4)

#[test]
fn a_flash_of_an_image_for_another_board_fails_in_validating_the_stm_untouched() {
    let mut r = Rig::new(3, 0x00F);
    r.start();
    r.run(10000);
    assert_eq!(&r.port().last.version.hw[..], b"C2");
    let mut img = vec_of(4096, 0x80);
    img[0..4].copy_from_slice(&0x2002_0000u32.to_le_bytes());
    img[4..8].copy_from_slice(&0x0800_01C5u32.to_le_bytes());
    let strs = b"\x01DEADBEEF\0\x01BEEFIT\0\x01VDM-HW:C1\0";
    img[2000..2000 + strs.len()].copy_from_slice(strs);
    r.port_mut().image.data = img;
    let mut c = cmd0(StmCommandType::StartFlash);
    c.image = name("vdm.bin");
    r.command(&c);
    assert_eq!(r.port().flash_marks, 1);
    assert!(r.s.flash_pending());
    r.run(3000);
    assert!(!r.s.flashing());
    assert!(!r.s.flash_pending());
    assert!(r.count("eepst") >= 1);
    assert_eq!(r.port().opened, ["vdm.bin"]);
    assert_eq!(r.port().closed, 1);
    let ev = r.port().with_code(EventCode::StmFlashFailed);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].arg1, FlashError::BoardMismatch as i32);
    assert!(r.sim.resets.is_empty());
    assert!(r.port().pulses.is_empty());
    assert_eq!(r.port().last.flash.error, FlashError::BoardMismatch);
}

fn vec_of(n: usize, b: u8) -> Vec<u8> {
    std::vec![b; n]
}

#[test]
fn flash_requests_busy_restart_pending_unreadable_image_abort_while_waiting() {
    let mut r = Rig::new(3, 0x00F);
    r.start();
    r.run(10000);
    r.stm_mut().eep = 0;
    let mut c = cmd0(StmCommandType::StartFlash);
    c.image = name("a.bin");
    r.command(&c);
    assert!(r.s.flash_pending());
    r.command(&c); // a second one while waiting
    let failed = r.port().with_code(EventCode::StmFlashFailed);
    assert_eq!(text(failed.last().expect("failed")), "busy");
    r.command(&cmd0(StmCommandType::AbortFlash));
    assert!(!r.s.flash_pending());
    r.run(12000);
    assert!(r.port().opened.is_empty());
    r.port_mut().restart = true;
    r.command(&c);
    let failed = r.port().with_code(EventCode::StmFlashFailed);
    assert_eq!(text(failed.last().expect("failed")), "restart pending");
    assert!(!r.s.flash_pending());
    r.port_mut().restart = false;
    r.port_mut().image_ok = false;
    c.blank = true; // blank mode: no EEPROM wait
    r.command(&c);
    assert_eq!(r.port().opened.len(), 1);
    let failed = r.port().with_code(EventCode::StmFlashFailed);
    assert_eq!(
        failed.last().expect("failed").arg1,
        FlashError::ImageRead as i32
    );
    assert!(!r.s.flashing());
}

#[test]
fn constants() {
    type S = crate::test_support::session_rig::Session;
    assert_eq!(S::SENSOR_STALE_MS, 60_000);
    assert_eq!(S::SENSOR_GRACE_MS, 30_000);
    assert_eq!(S::SERVICE_MOVE_WAIT_MS, 300_000);
    assert_eq!(S::SCHEDULED_CALIB_WINDOW_MS, 14_400_000);
    assert_eq!(S::PUBLISH_MIN_MS, 100);
    assert_eq!(S::TAG_SCHEDULED_CALIB, 1);
    assert_eq!(S::STM_BAUD, 115_200);
    assert_eq!(GateAction::None as i32, 0);
    assert_eq!(GateAction::StmReset as i32, 1);
    assert_eq!(GateAction::Flash as i32, 2);
    assert_eq!(GateAction::EspRestart as i32, 3);
}

// ================================================================ flow layer (Rust 2.2.8)

use crate::flow_layer::{FlowConfig, FlowPoint, FlowState};

/// The flow configuration of every valve: `valve` with a curve (630 pulses without flow,
/// 1 l/min at 888, 2.6 at 1180), the others at their defaults.
fn flow_configs(valve: usize, enabled: bool) -> [FlowConfig; 12] {
    let mut all = [FlowConfig::DEFAULT; 12];
    let c = &mut all[valve];
    c.enabled = enabled;
    c.qmax_ml = 2600;
    c.stroke_counts = 2400;
    c.count = 3;
    c.points[0] = FlowPoint {
        counts: 630,
        flow_ml: 0,
    };
    c.points[1] = FlowPoint {
        counts: 888,
        flow_ml: 1000,
    };
    c.points[2] = FlowPoint {
        counts: 1180,
        flow_ml: 2600,
    };
    all
}

/// A protocol 3 STM of 2.2.8 with the layer on valve 0, the link up. The STM stands at its
/// target of 50 % and drives a valve to a new one at once; it makes 31 pulses per % (a stroke of
/// 3120 learned).
fn flow_rig() -> Rig {
    let mut r = Rig::new(3, 0x001);
    r.stm_mut().version = String::from("2.2.8-revamped_C2 1712345678 ");
    r.stm_mut().drives = true;
    r.stm_mut().pos = [50; 12];
    r.start();
    r.s.apply_flow_config(&flow_configs(0, true));
    r.run(10_000);
    r
}

#[test]
fn flow_layer_positions_a_valve_with_svmov_and_skeep_and_reports_the_flow_percent() {
    let mut r = flow_rig();
    assert_eq!(r.port().last.flow[0].state, FlowState::Unknown);
    assert!(r.port().last.flow[0].enabled);
    assert_eq!(r.port().last.flow[1].state, FlowState::Off);
    assert_eq!(r.count("svmov"), 0);
    assert_eq!(r.count("stgtp"), 0);
    assert_eq!(r.s.model().flow_mask(), 0x001);
    let t = r.target(0, 37, TargetSource::Web);
    r.command(&t);
    r.run(30_000);
    // The fallback target (the STM held 50), which the STM drives the valve to: 15 % are 465
    // pulses. Then one opening move to 37 % of 2400 pulses and the keep: no move to an end stop.
    assert_eq!(r.stm().lines_of("stgtp"), ["stgtp 0 15"]);
    assert_eq!(r.stm().lines_of("svmov"), ["svmov 0 0 423 30"]);
    assert_eq!(r.stm().lines_of("skeep"), ["skeep 0 1"]);
    assert!(r.stm().keep[0]);
    assert_eq!(r.stm().target[0], 15);
    let v = r.port().last.valves[0];
    assert_eq!((v.desired, v.position, v.stm_target), (37, 37, 15));
    assert_eq!(v.sync, TargetSync::Synced);
    assert_eq!(v.source, TargetSource::Web);
    let f = r.port().last.flow[0];
    assert_eq!(f.state, FlowState::Held);
    assert_eq!((f.counts, f.pct, f.target_counts), (888, 37, 888));
    assert!(f.last_valid);
    assert_eq!((f.last_ms, f.last_peak), (8123, 412));
    let done = r.port().with_code(EventCode::FlowPositioned);
    assert_eq!(done.len(), 1);
    assert_eq!((done[0].valve, done[0].arg1, done[0].arg2), (0, 888, 37));
    // The layer's moves are not service moves of a user: no event 414.
    assert!(!r.port().has(EventCode::ServiceMoveDone));
    assert!(!r.port().has(EventCode::FlowPositionFailed));
    // Held: nothing more for a long time, the same target changes nothing.
    r.run(600_000);
    r.command(&t);
    r.run(10_000);
    assert_eq!(r.count("svmov"), 1);
    assert_eq!(r.count("stgtp"), 1);
    assert_eq!(r.port().last.flow[0].state, FlowState::Held);
    // The target persisted is the flow target.
    let stored = r.port().targets.last().expect("stored").pos[0];
    assert_eq!(stored, 37);
}

#[test]
fn flow_layer_counts_command_positions_at_once_and_a_reboot_positions_again() {
    let mut r = flow_rig();
    let t = r.target(0, 37, TargetSource::Web);
    r.command(&t);
    r.run(30_000);
    assert_eq!(r.port().last.flow[0].state, FlowState::Held);
    // 700 pulses: one closing move from the 888 held, the keep; 29 % of the stroke.
    let mut c = cmd(StmCommandType::FlowCounts, 0);
    c.counts = 700;
    r.command(&c);
    r.run(30_000);
    assert_eq!(r.stm().lines_of("svmov")[1..], ["svmov 0 1 188 34"]);
    assert_eq!(r.count("skeep"), 2);
    let f = r.port().last.flow[0];
    assert_eq!((f.state, f.counts, f.pct), (FlowState::Held, 700, 29));
    assert_eq!(r.port().last.valves[0].position, 29);
    assert_eq!(r.port().last.valves[0].desired, 37);
    assert_eq!(r.count("stgtp"), 1);
    // An STM reboot: the hold is lost (event), the fallback goes out again (the STM target is
    // 50 after its start) and the STM drives the valve there; one move to the target from it.
    let now = r.now;
    r.stm_mut().reset(u64::from(now));
    r.run(60_000);
    assert!(r.port().has(EventCode::StmRebootDetected));
    let lost = r.port().with_code(EventCode::FlowHoldLost);
    assert!(!lost.is_empty());
    assert!(lost.iter().all(|e| e.valve == 0));
    assert!(r.count("stgtp") >= 2);
    assert_eq!(
        r.stm().lines_of("stgtp").last().map(String::as_str),
        Some("stgtp 0 15")
    );
    assert_eq!(r.stm().lines_of("svmov")[2..], ["svmov 0 0 423 30"]);
    assert!(r.count("skeep") >= 3);
    assert_eq!(r.port().last.flow[0].state, FlowState::Held);
    assert_eq!(r.port().last.valves[0].position, 37);
    assert!(r.port().with_code(EventCode::FlowPositioned).len() >= 3);
}

#[test]
fn flow_layer_a_target_in_l_min_goes_through_the_curve_and_stops_at_qmax() {
    let mut r = flow_rig();
    let mut t = r.target(0, 0, TargetSource::Web);
    t.flow_ml = Some(1000);
    r.command(&t);
    r.run(30_000);
    assert_eq!(r.stm().lines_of("svmov"), ["svmov 0 0 423 30"]);
    let v = r.port().last.valves[0];
    assert_eq!((v.desired, v.flow_target()), (37, Some(1000)));
    assert_eq!(v.source, TargetSource::Web);
    assert_eq!(r.port().last.flow[0].target_ml, Some(1000));
    // A flow in the same whole % is a target of its own.
    r.now = r.now.wrapping_add(300_000);
    t.flow_ml = Some(1060);
    r.command(&t);
    r.run(10_000);
    let v = r.port().last.valves[0];
    assert_eq!((v.desired, v.flow_target()), (37, Some(1060)));
    assert_eq!(r.stm().lines_of("svmov")[1..], ["svmov 0 0 11 30"]);
    // Above qmax it is qmax.
    r.now = r.now.wrapping_add(300_000);
    t.flow_ml = Some(u16::MAX);
    r.command(&t);
    r.run(10_000);
    let v = r.port().last.valves[0];
    assert_eq!((v.desired, v.flow_target()), (49, Some(2600)));
    assert_eq!(r.stm().lines_of("svmov")[2..], ["svmov 0 0 281 30"]);
    // A target in % ends it: down to 960, and the play of 30 pulses below it.
    r.now = r.now.wrapping_add(300_000);
    let t = r.target(0, 40, TargetSource::Web);
    r.command(&t);
    r.run(10_000);
    let v = r.port().last.valves[0];
    assert_eq!((v.desired, v.flow_target()), (40, None));
    assert_eq!(r.port().last.flow[0].target_ml, None);
    assert_eq!(r.stm().lines_of("svmov")[3..], ["svmov 0 1 250 34"]);
    assert_eq!(r.port().last.flow[0].counts, 930);
    // A closing move that meets the closed end stop: the valve stands at 0, and opens to its
    // target from there.
    r.stm_mut().close_end[0] = Some(97);
    r.now = r.now.wrapping_add(300_000);
    let t = r.target(0, 30, TargetSource::Web);
    r.command(&t);
    r.run(10_000);
    assert_eq!(
        r.stm().lines_of("svmov")[4..],
        ["svmov 0 1 240 34", "svmov 0 0 720 30"]
    );
    let f = r.port().last.flow[0];
    assert_eq!((f.state, f.counts), (FlowState::Held, 720));
}

#[test]
fn flow_layer_a_target_in_l_min_survives_a_restart_of_the_stm_and_of_the_esp() {
    let mut r = flow_rig();
    let mut t = r.target(0, 0, TargetSource::Web);
    t.flow_ml = Some(1060);
    r.command(&t);
    r.run(30_000);
    assert_eq!(r.stm().lines_of("svmov"), ["svmov 0 0 434 30"]);
    let stored = *r.port().targets.last().expect("stored");
    assert_eq!((stored.pos[0], stored.flow_ml[0]), (37, Some(1060)));
    // The STM restarts: the flow is positioned again, not its whole %.
    let now = r.now;
    r.stm_mut().reset(u64::from(now));
    r.run(60_000);
    assert_eq!(r.stm().lines_of("svmov")[1..], ["svmov 0 0 434 30"]);
    assert_eq!(r.port().last.valves[0].flow_target(), Some(1060));
    assert_eq!(r.port().last.flow[0].counts, 899);
    // The ESP restarts while the STM keeps the valve: it is held where its target lies,
    // without a request.
    let mut r = Rig::new(3, 0x001);
    r.stm_mut().version = String::from("2.2.8-revamped_C2 1712345678 ");
    r.stm_mut().target[0] = 15;
    r.stm_mut().svc_hold[0] = true;
    r.stm_mut().keep[0] = true;
    r.stm_mut().last_move[0] = (0, 434, 434, 1);
    r.start_with(&stored, RestoreSource::Rtc, None);
    r.s.apply_flow_config(&flow_configs(0, true));
    r.run(40_000);
    let v = r.port().last.valves[0];
    assert_eq!((v.desired, v.flow_target()), (37, Some(1060)));
    assert_eq!(v.source, TargetSource::Restored);
    assert_eq!(r.count("svmov"), 0);
    assert_eq!(r.count("stgtp"), 0);
    assert_eq!(r.count("skeep"), 0);
    let f = r.port().last.flow[0];
    assert_eq!((f.state, f.counts), (FlowState::Held, 899));
    assert!(r.stm().keep[0]);
}

#[test]
fn flow_layer_an_stm_without_positions_gets_no_target_and_no_move_only_the_keep() {
    // The STM restarts cold while the ESP runs on: it has no position of the valve, and a target
    // request would make it run the valve to an end stop. The layer asks for none: the valve
    // stands where the layer counted it, and the keep is all that goes out.
    let mut r = flow_rig();
    let mut t = r.target(0, 0, TargetSource::Web);
    t.flow_ml = Some(1060);
    r.command(&t);
    r.run(30_000);
    assert_eq!(r.port().last.flow[0].counts, 899);
    let stored = *r.port().targets.last().expect("stored");
    let (stgtp, svmov, skeep) = (r.count("stgtp"), r.count("svmov"), r.count("skeep"));
    let now = r.now;
    r.stm_mut().reset(u64::from(now));
    r.stm_mut().needs_ref[0] = true;
    // (it has no record of a move either)
    r.stm_mut().last_move[0] = (0, 0, 0, 0);
    r.run(60_000);
    assert!(r.port().has(EventCode::StmRebootDetected));
    assert_eq!(r.count("stgtp"), stgtp);
    assert_eq!(r.count("svmov"), svmov);
    assert_eq!(r.count("skeep"), skeep + 1);
    assert_eq!(r.stm().references, 0);
    assert!(r.stm().keep[0]);
    // the target of the new STM session is another one, and stays
    assert_eq!(r.stm().target[0], 50);
    let f = r.port().last.flow[0];
    assert_eq!((f.state, f.counts), (FlowState::Held, 899));
    assert!(!r.port().has(EventCode::FlowPositionFailed));
    // A new target is one move from there.
    r.now = r.now.wrapping_add(300_000);
    t.flow_ml = Some(1000);
    r.command(&t);
    r.run(10_000);
    assert_eq!(r.stm().lines_of("svmov")[svmov..], ["svmov 0 1 41 34"]);
    assert_eq!(r.stm().references, 0);

    // The STM and the ESP both restart (a power loss): the target is back from storage, the STM
    // has no position. Again no target and no move: the keep alone.
    let mut r = Rig::new(3, 0x001);
    r.stm_mut().version = String::from("2.2.8-revamped_C2 1712345678 ");
    r.stm_mut().target[0] = 0;
    r.stm_mut().needs_ref[0] = true;
    r.stm_mut().last_move[0] = (0, 0, 0, 0);
    r.start_with(&stored, RestoreSource::Rtc, None);
    r.s.apply_flow_config(&flow_configs(0, true));
    r.run(40_000);
    assert_eq!(r.count("stgtp"), 0);
    assert_eq!(r.count("svmov"), 0);
    assert_eq!(r.stm().lines_of("skeep"), ["skeep 0 1"]);
    assert_eq!(r.stm().references, 0);
    let f = r.port().last.flow[0];
    assert_eq!((f.state, f.counts), (FlowState::Held, 899));
}

/// Valves 0 and 1 as 2.2.15 ran them: the open reference with a lift of 100 above a floor of 664,
/// a stroke of 4766 and a curve of 24 points, without flow up to 897 pulses (0.5 l/min) and then
/// 0.1 l/min every 15 pulses up to 2.7 l/min at 1227.
fn configs_of_2_2_15() -> [FlowConfig; 12] {
    use crate::flow_layer::{validate_flow_config, RefSide};
    let mut all = [FlowConfig::DEFAULT; 12];
    for c in &mut all[..2] {
        c.enabled = true;
        c.qmax_ml = 2700;
        c.ref_side = RefSide::Open;
        c.stroke_counts = 4766;
        c.lift_counts = 100;
        c.floor_counts = 664;
        c.count = 24;
        for (p, k) in c.points[1..24].iter_mut().zip(0u16..) {
            *p = FlowPoint {
                counts: 897 + 15 * k,
                flow_ml: 500 + 100 * k,
            };
        }
        assert_eq!(validate_flow_config(c), Ok(()));
    }
    all
}

#[test]
fn flow_layer_the_update_from_2_2_15_moves_no_valve_and_takes_each_where_it_stands() {
    // The ESP restarts with the new firmware; the STM runs on and keeps both valves as 2.2.15
    // left them. Valve 0 was closed: 2.2.15 drove it to the closed end stop. Valve 1 serves
    // 0.5 l/min: its positioning ended with the lift, an opening move of 100 pulses.
    let cfgs = configs_of_2_2_15();
    let mut stored = PersistedTargets::default();
    for (v, (pct, ml)) in [(0, 0), (19, 500)].into_iter().enumerate() {
        stored.valid[v] = true;
        stored.pos[v] = pct;
        stored.flow_ml[v] = Some(ml);
        stored.source[v] = TargetSource::Mqtt;
    }
    let mut r = Rig::new(3, 0x003);
    r.stm_mut().version = String::from("2.2.9-revamped_C2 1712345678 ");
    for v in 0..2 {
        r.stm_mut().target[v] = 15;
        r.stm_mut().svc_hold[v] = true;
        r.stm_mut().keep[v] = true;
    }
    r.stm_mut().pos[..2].copy_from_slice(&[0, 19]);
    r.stm_mut().last_move[0] = (1, 5383, 1125, 2);
    r.stm_mut().last_move[1] = (0, 100, 100, 1);
    r.start_with(&stored, RestoreSource::Rtc, None);
    r.s.apply_flow_config(&cfgs);
    r.run(40_000);
    // No request at all: the closed valve stands at 0, the other at the position of its target.
    assert_eq!(
        (r.count("stgtp"), r.count("svmov"), r.count("skeep")),
        (0, 0, 0)
    );
    let f = r.port().last.flow;
    assert_eq!(
        (f[0].state, f[0].known, f[0].counts),
        (FlowState::Held, true, 0)
    );
    assert_eq!(
        (f[1].state, f[1].known, f[1].counts),
        (FlowState::Held, true, 897)
    );
    assert!(!r.port().has(EventCode::FlowPositionFailed));
    assert!(!r.port().has(EventCode::FlowHoldLost));
    // Nor does anything go out later (past the longest wait of the layer, 10 min).
    r.run(900_000);
    assert_eq!(
        (r.count("stgtp"), r.count("svmov"), r.count("skeep")),
        (0, 0, 0)
    );
    // 0.5 l/min on the closed valve: one opening move from the end stop it stands at.
    let mut t = r.target(0, 0, TargetSource::Mqtt);
    t.flow_ml = Some(500);
    r.command(&t);
    r.run(30_000);
    assert_eq!(r.stm().lines_of("svmov"), ["svmov 0 0 897 30"]);
    assert_eq!(r.stm().lines_of("skeep"), ["skeep 0 1"]);
    let f = r.port().last.flow[0];
    assert_eq!((f.state, f.counts), (FlowState::Held, 897));
    // 0 on the other: one closing move to its park position, 75 pulses below the floor.
    let mut t = r.target(1, 0, TargetSource::Mqtt);
    t.flow_ml = Some(0);
    r.command(&t);
    r.run(30_000);
    assert_eq!(r.stm().lines_of("svmov")[1..], ["svmov 1 1 308 34"]);
    assert_eq!(r.stm().lines_of("skeep")[1..], ["skeep 1 1"]);
    let f = r.port().last.flow[1];
    assert_eq!((f.state, f.counts), (FlowState::Held, 589));
    assert_eq!(r.count("stgtp"), 0);
    assert_eq!(r.stm().references, 0);
    assert!(!r.port().has(EventCode::FlowPositionFailed));
}

#[test]
fn flow_layer_a_reading_of_the_camera_makes_a_step_once_the_regulator_is_on() {
    use crate::flow_reg::{Reading, RegParams};
    let mut r = flow_rig();
    let mut t = r.target(0, 0, TargetSource::Web);
    t.flow_ml = Some(1800);
    r.command(&t);
    r.run(30_000);
    // 1.8 l/min lie at 1034 pulses.
    assert_eq!(r.stm().lines_of("svmov"), ["svmov 0 0 569 30"]);
    assert_eq!(r.port().last.flow[0].state, FlowState::Held);
    assert_eq!(r.port().last.flow[0].reading, None);
    // The regulator is off: a reading shows, and moves nothing.
    r.run(60_000);
    let now = r.now;
    r.s.flow_reading(0, Reading::Flow(1400), now);
    r.run(5_000);
    assert_eq!(r.port().last.flow[0].reading, Some(Reading::Flow(1400)));
    assert_eq!(r.count("svmov"), 1);
    // On: the next reading makes a step. 1.4 l/min lie 73 pulses below 1.8, 60 % of them.
    r.s.apply_flow_reg(&RegParams {
        enabled: true,
        ..RegParams::DEFAULT
    });
    let now = r.now;
    r.s.flow_reading(0, Reading::Flow(1400), now);
    r.run(10_000);
    assert_eq!(r.stm().lines_of("svmov")[1..], ["svmov 0 0 43 30"]);
    let f = r.port().last.flow[0];
    assert_eq!((f.state, f.counts), (FlowState::Held, 1077));
    // A valve out of range: nothing.
    r.s.flow_reading(12, Reading::Over, now);
    r.run(5_000);
    assert_eq!(r.count("svmov"), 2);
}

#[test]
fn flow_layer_a_target_in_l_min_needs_the_layer_on_the_valve() {
    let mut r = flow_rig();
    r.s.apply_flow_config(&flow_configs(0, false));
    r.run(10_000);
    let t = r.target(0, 40, TargetSource::Web);
    r.command(&t);
    r.run(5_000);
    let mut t = r.target(0, 0, TargetSource::Web);
    t.flow_ml = Some(1000);
    r.command(&t);
    r.run(5_000);
    let v = r.port().last.valves[0];
    assert_eq!((v.desired, v.flow_target()), (40, None));
    let ev = r.port().with_code(EventCode::MqttCommandRejected);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].arg1, 1);
    assert_eq!(&ev[0].text[..], b"rejected by model");
}

#[test]
fn flow_layer_a_new_curve_gives_a_target_in_l_min_the_percent_of_its_stroke() {
    let mut r = flow_rig();
    let mut t = r.target(0, 0, TargetSource::Web);
    t.flow_ml = Some(1000);
    r.command(&t);
    r.run(30_000);
    assert_eq!(r.port().last.valves[0].desired, 37);
    let mut longer = flow_configs(0, true);
    longer[0].stroke_counts = 4800;
    r.s.apply_flow_config(&longer);
    r.run(30_000);
    let v = r.port().last.valves[0];
    assert_eq!((v.desired, v.flow_target()), (19, Some(1000)));
    assert_eq!(v.source, TargetSource::Web);
    assert_eq!(r.port().last.flow[0].target_ml, Some(1000));
    // Without the layer the valve shows no flow target, and keeps it for its return.
    r.s.apply_flow_config(&flow_configs(0, false));
    r.run(10_000);
    assert_eq!(r.port().last.flow[0].target_ml, None);
    assert_eq!(r.port().last.valves[0].flow_target(), Some(1000));
    r.s.apply_flow_config(&longer);
    r.run(30_000);
    assert_eq!(r.port().last.flow[0].target_ml, Some(1000));
    // A target in % stays what it was asked for.
    let t = r.target(0, 25, TargetSource::Web);
    r.command(&t);
    r.run(30_000);
    r.s.apply_flow_config(&flow_configs(0, true));
    r.run(1_000);
    assert_eq!(r.port().last.valves[0].desired, 25);
}

#[test]
fn flow_layer_needs_stm_2_2_8_an_older_firmware_keeps_the_valve_in_normal_mode() {
    let mut r = Rig::new(3, 0x001);
    r.start();
    r.s.apply_flow_config(&flow_configs(0, true));
    r.run(10_000);
    assert_eq!(r.port().last.flow[0].state, FlowState::Unsupported);
    assert!(r.port().last.flow[0].enabled);
    assert_eq!(r.s.model().flow_mask(), 0);
    let t = r.target(0, 37, TargetSource::Web);
    r.command(&t);
    r.run(5_000);
    assert_eq!(r.stm().lines_of("stgtp"), ["stgtp 0 37"]);
    assert_eq!(r.count("svmov"), 0);
    assert_eq!(r.count("skeep"), 0);
    let v = r.port().last.valves[0];
    assert_eq!(
        (v.desired, v.position, v.sync),
        (37, 40, TargetSync::Synced)
    );
    let mut c = cmd(StmCommandType::FlowCounts, 0);
    c.counts = 700;
    r.command(&c);
    r.run(5_000);
    assert_eq!(r.count("svmov"), 0);
}

#[test]
fn flow_layer_disabled_releases_the_keep_and_the_desired_target_is_pushed_again() {
    let mut r = flow_rig();
    let t = r.target(0, 37, TargetSource::Web);
    r.command(&t);
    r.run(30_000);
    assert_eq!(r.port().last.flow[0].state, FlowState::Held);
    r.s.apply_flow_config(&flow_configs(0, false));
    r.run(10_000);
    assert_eq!(r.stm().lines_of("skeep"), ["skeep 0 1", "skeep 0 0"]);
    assert!(!r.stm().keep[0]);
    assert_eq!(r.stm().lines_of("stgtp"), ["stgtp 0 15", "stgtp 0 37"]);
    assert_eq!(r.stm().target[0], 37);
    let v = r.port().last.valves[0];
    assert_eq!(
        (v.desired, v.position, v.sync),
        (37, 37, TargetSync::Synced)
    );
    assert_eq!(r.port().last.flow[0].state, FlowState::Off);
    assert_eq!(r.s.model().flow_mask(), 0);
    // Enabled again: the fallback target first, then the move (one pulse more than the last
    // one of the same length, so its record differs).
    r.s.apply_flow_config(&flow_configs(0, true));
    r.run(30_000);
    assert_eq!(
        r.stm().lines_of("stgtp"),
        ["stgtp 0 15", "stgtp 0 37", "stgtp 0 15"]
    );
    assert_eq!(
        r.stm().lines_of("svmov"),
        ["svmov 0 0 423 30", "svmov 0 0 424 30"]
    );
    assert_eq!(r.port().last.flow[0].state, FlowState::Held);
}

#[test]
fn flow_layer_a_fallback_target_replaced_in_the_queue_stalls_the_layer_30_s_at_most() {
    let mut r = Rig::new(3, 0x001);
    r.stm_mut().version = String::from("2.2.8-revamped_C2 1712345678 ");
    r.start();
    r.run(10_000);
    let t = r.target(0, 37, TargetSource::Web);
    r.command(&t);
    r.run(5_000);
    assert_eq!(r.stm().lines_of("stgtp"), ["stgtp 0 37"]);
    // A slow STM: the layer's fallback target waits in the queue behind a poll ...
    r.reply_delay_ms = 300;
    r.run_until(|r| r.s.link().busy_with(Priority::Poll), 1_000);
    r.s.apply_flow_config(&flow_configs(0, true));
    r.step();
    assert_eq!(r.s.link().queued_with(Priority::User), 1);
    // ... when the layer is disabled again: the model's stgtp of the valve takes its place.
    r.s.apply_flow_config(&flow_configs(0, false));
    r.step();
    assert_eq!(r.s.link().queued_with(Priority::User), 1);
    r.reply_delay_ms = 3;
    r.run(25_000);
    assert_eq!(r.stm().lines_of("stgtp"), ["stgtp 0 37", "stgtp 0 37"]);
    assert_eq!(r.count("skeep"), 0);
    // The release of the keep goes out once the fallback's result counts as lost.
    r.run(10_000);
    assert_eq!(r.stm().lines_of("skeep"), ["skeep 0 0"]);
}

#[test]
fn flow_layer_a_lost_keep_repositions_a_rejected_move_fails_the_positioning() {
    let mut r = flow_rig();
    let t = r.target(0, 37, TargetSource::Web);
    r.command(&t);
    r.run(30_000);
    assert_eq!(r.port().last.flow[0].state, FlowState::Held);
    // Another client's stgtp on the STM: the keep is gone and the STM drives the valve to that
    // target; the layer positions the valve again (its fallback target first: the STM target
    // is not it).
    r.stm_mut().target[0] = 60;
    r.stm_mut().pos[0] = 60;
    r.stm_mut().keep[0] = false;
    r.stm_mut().svc_hold[0] = false;
    r.run(30_000);
    assert_eq!(r.port().with_code(EventCode::FlowHoldLost).len(), 1);
    assert_eq!(r.stm().lines_of("stgtp"), ["stgtp 0 15", "stgtp 0 15"]);
    assert_eq!(
        r.stm().lines_of("svmov"),
        ["svmov 0 0 423 30", "svmov 0 0 424 30"]
    );
    assert_eq!(r.port().last.flow[0].state, FlowState::Held);
    // The STM refuses the next move (err 1): the positioning fails, event 417, the state
    // failed; the valve stands where it stood.
    r.stm_mut()
        .set_answer("svmov", |line, _| format!("svmov {} err 1", &line[6..7]));
    let t = r.target(0, 100, TargetSource::Web);
    r.now = r.now.wrapping_add(300_000);
    r.command(&t);
    r.run(10_000);
    let failed = r.port().with_code(EventCode::FlowPositionFailed);
    assert_eq!(failed.len(), 1);
    assert_eq!((failed[0].valve, failed[0].arg1, failed[0].arg2), (0, 5, 1));
    assert_eq!(&failed[0].text[..], b"rejected");
    let f = r.port().last.flow[0];
    assert_eq!(f.state, FlowState::Failed);
    assert_eq!((f.known, f.counts), (true, 889));
    assert_eq!(r.port().last.valves[0].position, 37);
    assert_eq!(r.port().last.valves[0].desired, 100);
    // It reaches MQTT through the health of the valve: the problem topic, the on-change key.
    assert_eq!(
        r.port().last.valves[0].health & HEALTH_FLOW_FAILED,
        HEALTH_FLOW_FAILED
    );
    assert!(crate::mqtt_values::valve_problem(&r.port().last.valves[0]));
    // The next target that goes through clears it.
    r.stm_mut().answers.remove("svmov");
    let t = r.target(0, 37, TargetSource::Web);
    r.now = r.now.wrapping_add(300_000);
    r.command(&t);
    r.run(30_000);
    assert_eq!(r.port().last.flow[0].state, FlowState::Held);
    assert_eq!(r.port().last.valves[0].health & HEALTH_FLOW_FAILED, 0);
}

#[test]
fn flow_layer_constants() {
    assert_eq!(FLOW_MIN_STM_VERSION, "2.2.8");
    type S = crate::test_support::session_rig::Session;
    assert_eq!(S::TAG_FLOW, 2);
    assert_eq!(S::TAG_BRAKE, 0x8000);
}

// ================================================================ brake (STM 2.2.9)

#[test]
fn brake_sends_sbrak_and_posts_the_stm_answer_for_the_attempt() {
    assert_eq!(BRAKE_MIN_STM_VERSION, "2.2.9");
    let mut r = Rig::new(3, 0x001);
    r.stm_mut().version = String::from("2.2.9-revamped_C2 1712345678 ");
    r.start();
    r.run(10_000);
    let mut c = cmd(StmCommandType::Brake, 0);
    c.max_ms = 40;
    c.gap_ms = 5;
    c.attempt = 7;
    r.command(&c);
    r.run(3_000);
    assert_eq!(r.stm().lines_of("sbrak"), ["sbrak 0 40 5"]);
    assert_eq!(r.port().brakes, [(0, 7, true, 0)]);
    // All valves, off, with the multiplier; a rejected one carries the STM's code; no reply
    // gives -1.
    c.valve = ALL_VALVES;
    c.max_ms = 0;
    c.gap_ms = 0;
    c.mult = 3;
    c.attempt = 0x8008; // only the low 15 bits name the attempt
    r.command(&c);
    r.run(3_000);
    assert_eq!(r.stm().lines_of("sbrak")[1], "sbrak 255 0 0 3");
    assert_eq!(r.port().brakes[1], (ALL_VALVES, 8, true, 0));
    c.mult = 0;
    r.stm_mut()
        .set_answer("sbrak", |_, _| String::from("sbrak -1 err 1"));
    c.valve = 3;
    c.attempt = 9;
    r.command(&c);
    r.run(3_000);
    assert_eq!(r.port().brakes[2], (3, 9, false, 1));
    r.stm_mut().set_answer("sbrak", |_, _| String::new());
    c.attempt = 10;
    r.command(&c);
    r.run(5_000);
    assert_eq!(r.port().brakes[3], (3, 10, false, -1));
    // No service-move bookkeeping, nothing else logged for it.
    assert!(!r.port().has(EventCode::ServiceMoveDone));
    // Below protocol 3: nothing is sent, the answer is "no reply" at once.
    let mut r = Rig::new(2, 0x001);
    r.stm_mut().version = String::from("2.2.9-revamped_C2 1712345678 ");
    r.start();
    r.run(10_000);
    c.attempt = 11;
    r.command(&c);
    r.run(1_000);
    assert_eq!(r.count("sbrak"), 0);
    assert_eq!(r.port().brakes, [(3, 11, false, -1)]);
    // Below STM 2.2.9 (which would not answer): the same.
    let mut r = Rig::new(3, 0x001);
    r.stm_mut().version = String::from("2.2.8-revamped_C2 1712345678 ");
    r.start();
    r.run(10_000);
    c.attempt = 12;
    r.command(&c);
    r.run(1_000);
    assert_eq!(r.count("sbrak"), 0);
    assert_eq!(r.port().brakes, [(3, 12, false, -1)]);
}
