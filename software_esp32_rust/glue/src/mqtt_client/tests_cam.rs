//! The readings of the cameras on the rotameters (Rust 2.2.16): one subscription per camera
//! topic, the first message of a valve after every subscription dropped, the later ones handed
//! to the stm thread through [`MqttShared::take_flow_readings`], and none of them a command.
// host test code: the stack rule of the glue (design 2.4) is for the device
#![allow(clippy::large_stack_frames, clippy::large_stack_arrays)]

use super::rig::Rig;
use super::*;

/// The topics of the cameras of three loops.
const CAM_A: &str = "fm/rotameters/3/flow";
const CAM_B: &str = "fm/rotameters/7/flow";
const CAM_C: &str = "fm/rotameters/9/flow";
/// The subscriptions of the commands in mode MQTT come first.
const COMMAND_FILTERS: usize = 4;

/// What a camera publishes for a loop: the flow in l/min (or `null`) and the status.
fn payload(lpm: &str, status: &str) -> String {
    format!(
        r#"{{"lpm":{lpm},"n":1,"reasons":[],"spread":0.012,"status":"{status}","t":"2026-11-29T10:00:00Z"}}"#
    )
}

fn subs(v: &[&str]) -> Vec<(String, u8)> {
    v.iter().map(|f| (f.to_string(), 0)).collect()
}

/// A session with the cameras of `cameras` (valve 0-based, topic).
fn session<'r>(rig: &'r Rig, cameras: &[(u8, &str)]) -> super::rig::Client<'r> {
    let mut c = rig.client();
    rig.use_mqtt(MqttMode::Mqtt);
    for &(valve, topic) in cameras {
        rig.camera(valve, topic);
    }
    rig.settle(&mut c, 2);
    c
}

/// `text` arrives on `topic` and the task handles it.
fn message(rig: &Rig, c: &mut super::rig::Client<'_>, topic: &str, text: &str) {
    rig.deliver(topic, text);
    rig.run(c, 2);
}

#[test]
fn every_camera_topic_is_subscribed_once_at_qos_0_after_the_commands() {
    let rig = Rig::new();
    // two loops may share a camera message: valves 1 and 5, valves 3 and 8
    let cameras = [(0, CAM_B), (2, CAM_A), (4, CAM_B), (7, CAM_A), (11, CAM_C)];
    let mut c = session(&rig, &cameras);
    let all = rig.subscribed();
    assert_eq!(all.len(), COMMAND_FILTERS + 3);
    assert_eq!(all[COMMAND_FILTERS..], subs(&[CAM_B, CAM_A, CAM_C]));
    // once: not again while the topics stay
    rig.run(&mut c, 50);
    assert_eq!(rig.subscribed().len(), COMMAND_FILTERS + 3);
    assert_eq!(rig.connects(), 1);
}

#[test]
fn without_a_camera_only_the_commands_are_subscribed() {
    let rig = Rig::new();
    let mut c = session(&rig, &[]);
    rig.run(&mut c, 50);
    assert_eq!(rig.subscribed().len(), COMMAND_FILTERS);
    assert_eq!(rig.readings(), []);
}

#[test]
fn the_first_message_of_a_valve_is_dropped_the_later_ones_go_to_the_stm_thread() {
    let rig = Rig::new();
    let mut c = session(&rig, &[(2, CAM_A), (4, CAM_B), (7, CAM_A)]);
    assert_eq!(rig.readings(), []);
    // The retained message the broker sends with the subscription: of unknown age.
    message(&rig, &mut c, CAM_A, &payload("0.9", "ok"));
    assert_eq!(rig.readings(), []);
    // The next one is the reading of both valves of the topic. Its payload is longer than a
    // command may be and is read whole.
    let long = payload("1.25", "ok");
    assert!(long.len() > INBOUND_PAYLOAD_MAX);
    message(&rig, &mut c, CAM_A, &long);
    assert_eq!(
        rig.readings(),
        [(2, Reading::Flow(1250)), (7, Reading::Flow(1250))]
    );
    // ... taken once ...
    assert_eq!(rig.readings(), []);
    // ... and so is every later one.
    message(&rig, &mut c, CAM_A, &payload("1.3", "ok"));
    assert_eq!(
        rig.readings(),
        [(2, Reading::Flow(1300)), (7, Reading::Flow(1300))]
    );
    // The other camera has a first message of its own; a float past the scale and a frame
    // without a number are readings too.
    message(&rig, &mut c, CAM_B, &payload("0.5", "ok"));
    assert_eq!(rig.readings(), []);
    message(&rig, &mut c, CAM_B, &payload("null", "over"));
    assert_eq!(rig.readings(), [(4, Reading::Over)]);
    message(&rig, &mut c, CAM_B, &payload("null", "bad"));
    assert_eq!(rig.readings(), [(4, Reading::Bad)]);
}

#[test]
fn a_reading_not_taken_yet_gives_way_to_the_newer_one_and_a_burst_is_no_command() {
    let rig = Rig::new();
    let mut c = session(&rig, &[(2, CAM_A), (5, CAM_B)]);
    message(&rig, &mut c, CAM_A, &payload("0.9", "ok"));
    message(&rig, &mut c, CAM_B, &payload("0.4", "ok"));
    let seq = rig.shared.regulator_state().command_seq;
    // more messages than the queue of the commands holds, before the stm thread takes one
    for i in 0..6 {
        rig.deliver(CAM_A, &payload(&format!("1.{i}"), "ok"));
    }
    rig.deliver(CAM_B, &payload("0.5", "ok"));
    rig.run(&mut c, 10);
    assert_eq!(
        rig.readings(),
        [(2, Reading::Flow(1500)), (5, Reading::Flow(500))]
    );
    assert!(rig.rejected().is_empty());
    assert_eq!(rig.shared.status().commands_rejected, 0);
    assert_eq!(rig.shared.regulator_state().command_seq, seq);
    assert!(rig.submitted().is_empty());
}

#[test]
fn a_payload_that_is_no_reading_is_dropped_but_still_is_the_first_message() {
    let rig = Rig::new();
    let mut c = session(&rig, &[(2, CAM_A)]);
    // the retained message, whatever it holds
    message(&rig, &mut c, CAM_A, "no reading");
    message(&rig, &mut c, CAM_A, &payload("1.1", "ok"));
    assert_eq!(rig.readings(), [(2, Reading::Flow(1100))]);
    for text in ["no reading", "", "{}", r#"{"lpm":"#] {
        message(&rig, &mut c, CAM_A, text);
        assert_eq!(rig.readings(), [], "{text}");
    }
    assert!(rig.rejected().is_empty());
    assert_eq!(rig.shared.status().commands_rejected, 0);
}

#[test]
fn a_message_on_a_camera_topic_is_never_a_command() {
    // The topic of a command of this controller, as a control: the reading on it is refused as
    // a target that is no number.
    let topic = "VdMot/valves/1/target/set";
    let reading = payload("1.25", "ok");
    let rig = Rig::new();
    let mut c = session(&rig, &[]);
    message(&rig, &mut c, topic, &reading);
    assert_eq!(rig.shared.status().commands_rejected, 1);
    assert_eq!(rig.count(topic), 1); // the retained clear of a command
    assert_eq!(rig.readings(), []);
    // The same topic as that of a camera: the message is the reading and nothing else, and a
    // target on it is no command either (here it is the first message, dropped).
    let rig = Rig::new();
    let mut c = session(&rig, &[(0, topic)]);
    let seq = rig.shared.regulator_state().command_seq;
    message(&rig, &mut c, topic, "40");
    message(&rig, &mut c, topic, &reading);
    assert_eq!(rig.readings(), [(0, Reading::Flow(1250))]);
    message(&rig, &mut c, topic, "40");
    assert!(rig.submitted().is_empty());
    assert!(rig.rejected().is_empty());
    assert_eq!(rig.shared.status().commands_rejected, 0);
    assert_eq!(rig.shared.regulator_state().command_seq, seq);
    assert_eq!(rig.count(topic), 0);
    // The commands of the other valves go on.
    message(&rig, &mut c, "VdMot/valves/2/target/set", "40");
    assert_eq!(rig.shared.status().commands_rejected, 1); // valve 2 is not active
}

#[test]
fn changed_camera_topics_are_subscribed_again_and_every_valve_waits_for_its_first_message() {
    let rig = Rig::new();
    let mut c = session(&rig, &[(2, CAM_A)]);
    message(&rig, &mut c, CAM_A, &payload("0.9", "ok"));
    message(&rig, &mut c, CAM_A, &payload("1.0", "ok"));
    assert_eq!(rig.readings(), [(2, Reading::Flow(1000))]);
    // A camera for another valve: every topic again, in the running session, by the next pass.
    let before = rig.subscribed().len();
    rig.camera(4, CAM_B);
    rig.run(&mut c, 1);
    assert_eq!(rig.subscribed()[before..], subs(&[CAM_A, CAM_B]));
    assert_eq!(rig.connects(), 1);
    // The broker sends the retained messages of both again: dropped, the next ones taken.
    message(&rig, &mut c, CAM_A, &payload("1.0", "ok"));
    message(&rig, &mut c, CAM_B, &payload("0.4", "ok"));
    assert_eq!(rig.readings(), []);
    message(&rig, &mut c, CAM_A, &payload("1.1", "ok"));
    message(&rig, &mut c, CAM_B, &payload("0.5", "ok"));
    assert_eq!(
        rig.readings(),
        [(2, Reading::Flow(1100)), (4, Reading::Flow(500))]
    );
    rig.run(&mut c, 50);
    assert_eq!(rig.subscribed().len(), before + 2);
    // A camera taken away: its topic is not subscribed again, and what still arrives on it in
    // this session is neither a reading nor a command.
    rig.camera(2, "");
    rig.run(&mut c, 1);
    assert_eq!(rig.subscribed()[before + 2..], subs(&[CAM_B]));
    message(&rig, &mut c, CAM_A, &payload("1.2", "ok"));
    message(&rig, &mut c, CAM_A, &payload("1.3", "ok"));
    assert_eq!(rig.readings(), []);
    assert!(rig.rejected().is_empty());
    // No camera at all: nothing is subscribed.
    rig.camera(4, "");
    rig.run(&mut c, 50);
    assert_eq!(rig.subscribed().len(), before + 3);
}

#[test]
fn a_new_session_subscribes_the_cameras_again_and_drops_their_first_messages() {
    let rig = Rig::new();
    let mut c = session(&rig, &[(2, CAM_A)]);
    message(&rig, &mut c, CAM_A, &payload("0.9", "ok"));
    message(&rig, &mut c, CAM_A, &payload("1.0", "ok"));
    assert_eq!(rig.readings(), [(2, Reading::Flow(1000))]);
    rig.shared.request_reconnect();
    rig.run(&mut c, 2);
    assert_eq!(rig.connects(), 2);
    let all = rig.subscribed();
    assert_eq!(all.len(), 2 * (COMMAND_FILTERS + 1));
    assert_eq!(all[all.len() - 1..], subs(&[CAM_A]));
    message(&rig, &mut c, CAM_A, &payload("1.0", "ok"));
    assert_eq!(rig.readings(), []);
    message(&rig, &mut c, CAM_A, &payload("1.1", "ok"));
    assert_eq!(rig.readings(), [(2, Reading::Flow(1100))]);
}

#[test]
fn a_reading_waits_for_the_stm_thread_across_a_dropped_session() {
    let rig = Rig::new();
    let mut c = session(&rig, &[(2, CAM_A)]);
    message(&rig, &mut c, CAM_A, &payload("0.9", "ok"));
    message(&rig, &mut c, CAM_A, &payload("1.0", "ok"));
    rig.broker.drop_connection();
    rig.refuse_connects(true);
    rig.run(&mut c, 2);
    assert!(!rig.session_up());
    assert_eq!(rig.readings(), [(2, Reading::Flow(1000))]);
}
