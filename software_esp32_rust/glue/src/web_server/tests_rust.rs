//! New cases of the Rust server (design 4.7 and 7): the switch back to the other image, uploads
//! refused while the image is on trial, the serial server (stalled and silent clients, one
//! buffer), the multipart framing of the uploads, and the parts of the pipeline the C++ suites
//! reached only through the library (URL decoding, the simple STM routes, the time members).
#![allow(clippy::large_stack_frames, clippy::large_stack_arrays)]

use std::collections::VecDeque;

use vdm_esp_core::common::ALL_VALVES;
use vdm_esp_core::event_log::{EventCode, Severity};
use vdm_esp_core::flow_layer::{FlowState, FlowView};
use vdm_esp_core::flow_reg::Reading;
use vdm_esp_core::json_api::HttpMethod;
use vdm_esp_core::stm_flasher::FlashPhase;
use vdm_esp_core::stm_types::StmCommandType;
use vdm_esp_core::valve_model::TargetSource;
use vdm_esp_core::version::{parse_version, StmSupport};

use super::rig::*;
use super::{
    parse_epoch, BODY_TIMEOUTS, BRAKE_POLL_MS, BRAKE_WAIT_MS, MAX_BODY_SIZE, MAX_CONNECTIONS,
    MAX_STM_IMAGE_SIZE, MULTIPART_SLACK, RESPONSE_SIZE,
};
use crate::boot_guard::BootGuard;
use crate::ota::{OtaPorts, OtaService};
use crate::port::{BodyRead, Clock, HttpRequest};
use crate::shared::BrakeResult;
use crate::storage::ImageResult;
use crate::testkit::board::TestPlatform;
use crate::testkit::ota::SLOT_ADDR;
use crate::testkit::{run, Ended, FakeRequest};

/// A request whose first `zeros` body reads deliver nothing (`Data(0)`).
struct ZeroReads {
    inner: FakeRequest,
    zeros: u32,
}

impl HttpRequest for ZeroReads {
    fn method(&self) -> HttpMethod {
        self.inner.method()
    }
    fn target(&self) -> &[u8] {
        self.inner.target()
    }
    fn header(&self, name: &str, out: &mut [u8]) -> Option<usize> {
        self.inner.header(name, out)
    }
    fn content_length(&self) -> usize {
        self.inner.content_length()
    }
    fn remote_ip(&self) -> u32 {
        self.inner.remote_ip()
    }
    fn local_ip(&self) -> u32 {
        self.inner.local_ip()
    }
    fn read_body(&mut self, out: &mut [u8]) -> BodyRead {
        if self.zeros > 0 {
            self.zeros -= 1;
            return BodyRead::Data(0);
        }
        self.inner.read_body(out)
    }
    fn respond(&mut self, status: u16, ct: &str, h: &[(&str, &str)], body: &[u8]) -> bool {
        self.inner.respond(status, ct, h, body)
    }
    fn begin_chunked(&mut self, status: u16, ct: &str, h: &[(&str, &str)]) -> bool {
        self.inner.begin_chunked(status, ct, h)
    }
    fn chunk(&mut self, data: &[u8]) -> bool {
        self.inner.chunk(data)
    }
}

/// `r` stalls `n` times (receive timeouts) once `at` body bytes were read (the segments end
/// there).
fn stalled(mut r: FakeRequest, at: usize, n: usize) -> FakeRequest {
    r.stalls = VecDeque::from(vec![at; n]);
    r.segment = at;
    r
}

// ---------------------------------------------------------------- switch back (design 6.3)

const SWITCH_BACK: &str = "/api/system/ota/switch-back";
const CONFIRMED: &str = "{\"confirm\":\"switch-back\"}";

#[test]
fn switch_back_restarts_into_the_other_image() {
    let rig = Rig::with_fallback();
    let st = rig.storage();
    let mut web = rig.web(&st);
    rig.dev.clock.set_ms(7000);
    let r = perform(&mut web, api_post(SWITCH_BACK, CONFIRMED));
    assert_eq!(r.status, 202);
    assert_eq!(r.content_type, "application/json");
    assert_eq!(text(&r), "{\"result\":\"restarting\"}");
    assert!(rig.ota_shared.restart_pending());
    let ev = rig.host.with_code(EventCode::RebootRequested);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].arg1, 7);
    assert_eq!(ev[0].severity, Severity::Info);
    // the restart path selects the other slot and restarts
    let d = &rig.dev;
    let (guard, _) = run(|| BootGuard::boot(&d.nvs, &d.ota, &d.rtc, &d.system)).returned();
    let ports = OtaPorts::<TestPlatform> {
        clock: &d.clock,
        tcp: &d.tcp,
        nvs: &d.nvs,
        ota: &d.ota,
        rtc: &d.rtc,
        system: &d.system,
    };
    let mut svc = OtaService::new(ports, &rig.ota_shared, &rig.host, guard);
    d.clock.set_ms(7999);
    svc.service_restart(d.clock.now_ms(), true, false);
    assert_eq!(rig.state().save_requests, 0);
    d.clock.set_ms(8000);
    svc.service_restart(d.clock.now_ms(), true, false); // asks the STM to save
    let ended = run(|| svc.service_restart(d.clock.now_ms(), true, false));
    assert_eq!(ended, Ended::Reset(crate::testkit::Reset::Software));
    assert_eq!(d.ota.knobs().set_boots, [SLOT_ADDR[1]]);
}

#[test]
fn switch_back_needs_the_confirmation() {
    let rig = Rig::with_fallback();
    let st = rig.storage();
    let mut web = rig.web(&st);
    for bad in [
        "{}",
        "{\"confirm\":\"switchback\"}",
        "{\"confirm\":true}",
        "{\"confirm\":\"factory-reset\"}",
    ] {
        let r = perform(&mut web, api_post(SWITCH_BACK, bad));
        assert_eq!(r.status, 400, "{bad}");
        assert_eq!(
            text(&r),
            error_body("confirm_required", "{\\\"confirm\\\":\\\"switch-back\\\"}")
        );
    }
    let r = perform(&mut web, api_post(SWITCH_BACK, ""));
    assert_eq!(text(&r), error_body("bad_request", "JSON body required"));
    let r = perform(&mut web, post(SWITCH_BACK, CONFIRMED)); // no X-VdMot
    assert_eq!(r.status, 403);
    assert!(!rig.ota_shared.restart_pending());
}

#[test]
fn switch_back_is_refused_during_an_upload_or_a_flash_and_while_restarting() {
    let rig = Rig::with_fallback();
    let st = rig.storage();
    let mut web = rig.web(&st);
    let busy = error_body("busy", "upload or flash running");
    rig.state().flash_active = true;
    let r = perform(&mut web, api_post(SWITCH_BACK, CONFIRMED));
    assert_eq!(r.status, 409);
    assert_eq!(text(&r), busy);
    rig.state().flash_active = false;
    let mut other = rig.ota_upload();
    assert!(other.upload_begin(10, b""));
    assert_eq!(
        text(&perform(&mut web, api_post(SWITCH_BACK, CONFIRMED))),
        busy
    );
    assert!(!other.upload_end(false));
    assert_eq!(st.image_upload_begin(b"x", 10), ImageResult::Ok);
    assert_eq!(
        text(&perform(&mut web, api_post(SWITCH_BACK, CONFIRMED))),
        busy
    );
    st.image_upload_abort();
    assert!(!rig.ota_shared.restart_pending());
    // a pending restart: another request is refused
    let now = rig.dev.clock.now_ms();
    let _ = rig.ota_shared.request_restart(now, 0, 1000, 0);
    let r = perform(&mut web, api_post(SWITCH_BACK, CONFIRMED));
    assert_eq!(r.status, 409);
    assert_eq!(text(&r), error_body("restarting", "ESP restart pending"));
    assert!(rig.host.with_code(EventCode::RebootRequested).is_empty());
}

#[test]
fn switch_back_without_an_image_in_the_other_slot() {
    let rig = Rig::new(); // slot 1 empty
    let st = rig.storage();
    let mut web = rig.web(&st);
    let r = perform(&mut web, api_post(SWITCH_BACK, CONFIRMED));
    assert_eq!(r.status, 409);
    assert_eq!(
        text(&r),
        error_body("no_fallback", "no image in the other slot")
    );
    // nor without a second slot
    let rig = Rig::with_fallback();
    rig.dev.ota.knobs().no_other = true;
    let st = rig.storage();
    let mut web = rig.web(&st);
    let r = perform(&mut web, api_post(SWITCH_BACK, CONFIRMED));
    assert_eq!(r.status, 409);
    assert!(!rig.ota_shared.restart_pending());
}

// ---------------------------------------------------------------- STM sector 0 (4.7 row 12)

/// An STM flash with sector 0 erased and not written (D9, F4): a pass of sector 0 runs, or
/// (`pending`) it waits for its next round.
fn sector0_open(rig: &Rig, pending: bool) {
    let mut s = rig.state();
    s.flash_active = true;
    s.snapshot.flash.sector0_at_risk = true;
    s.snapshot.flash.phase = if pending {
        FlashPhase::Sector0Pending
    } else {
        FlashPhase::Writing
    };
}

#[test]
fn restarts_uploads_and_the_abort_are_refused_while_the_stm_sector_0_is_not_written() {
    let rig = Rig::with_fallback();
    let st = rig.storage();
    let mut web = rig.web(&st);
    sector0_open(&rig, false);
    let refused = error_body(
        "stm_sector0_pending",
        "STM sector 0 not written: keep the power on",
    );
    let requests = [
        ("reboot", api_post("/api/system/reboot", "")),
        (
            "factory reset",
            api_post(
                "/api/system/factory-reset",
                "{\"confirm\":\"factory-reset\"}",
            ),
        ),
        ("switch back", api_post(SWITCH_BACK, CONFIRMED)),
        ("abort", api_post("/api/stm/flash/abort", "")),
        (
            "esp upload",
            api_upload("/api/ota/esp", "fw.bin", &esp_image(64)),
        ),
        ("stm image", api_upload("/api/stm/images", "fw.bin", b"abc")),
    ];
    for (what, req) in requests {
        let r = perform(&mut web, req);
        assert_eq!(r.status, 409, "{what}");
        assert_eq!(text(&r), refused, "{what}");
    }
    assert!(!rig.ota_shared.restart_pending());
    assert!(rig.host.with_code(EventCode::RebootRequested).is_empty());
    assert!(rig.state().submitted.is_empty());
    assert_eq!(rig.dev.ota.knobs().begins, 0);
    // sector 0 verified: a restart waits for the end of the flash, as in C++
    rig.state().snapshot.flash.sector0_at_risk = false;
    let r = perform(&mut web, api_post("/api/system/reboot", ""));
    assert_eq!(r.status, 202);
    assert!(rig.ota_shared.restart_pending());
}

#[test]
fn a_flash_request_while_sector_0_is_pending_repeats_its_pass() {
    let rig = Rig::with_fallback();
    let st = rig.storage();
    let mut web = rig.web(&st);
    sector0_open(&rig, true);
    // any image: the run holds its own; the session takes the request as the next round
    let r = perform(&mut web, api_post("/api/stm/flash", "{\"image\":\"none\"}"));
    assert_eq!(r.status, 202);
    assert_eq!(text(&r), "{\"result\":\"queued\"}");
    let submitted = rig.state().submitted.clone();
    assert_eq!(submitted.len(), 1);
    assert_eq!(submitted[0].kind, StmCommandType::StartFlash);
    // during a round (sector 0 erased, no longer waiting) the flash is busy as any other
    sector0_open(&rig, false);
    let r = perform(&mut web, api_post("/api/stm/flash", "{\"image\":\"none\"}"));
    assert_eq!(r.status, 409);
    assert_eq!(text(&r), error_body("busy", "upload or flash running"));
    // a body without an image is refused before
    sector0_open(&rig, true);
    let r = perform(&mut web, api_post("/api/stm/flash", "{}"));
    assert_eq!(r.status, 400);
    assert_eq!(rig.state().submitted.len(), 1);
}

// ---------------------------------------------------------------- the image on trial (4.7 row 10)

#[test]
fn an_esp_upload_is_refused_while_the_image_is_on_trial() {
    let rig = Rig::with_fallback(); // A runs, not confirmed: on trial with B as the fallback
    let d = &rig.dev;
    let (guard, report) = run(|| BootGuard::boot(&d.nvs, &d.ota, &d.rtc, &d.system)).returned();
    let ports = OtaPorts::<TestPlatform> {
        clock: &d.clock,
        tcp: &d.tcp,
        nvs: &d.nvs,
        ota: &d.ota,
        rtc: &d.rtc,
        system: &d.system,
    };
    let mut svc = OtaService::new(ports, &rig.ota_shared, &rig.host, guard);
    svc.begin(&report);
    assert!(rig.ota_shared.on_trial());
    let st = rig.storage();
    let mut web = rig.web(&st);
    let r = perform(
        &mut web,
        api_upload("/api/ota/esp", "fw.bin", &esp_image(64)),
    );
    assert_eq!(r.status, 409);
    assert_eq!(text(&r), error_body("upload_failed", "image on trial"));
    assert_eq!(d.ota.knobs().begins, 0);
    // an STM image is not refused
    assert_eq!(
        perform(&mut web, api_upload("/api/stm/images", "fw.bin", b"abc")).status,
        201
    );
}

// ---------------------------------------------------------------- the serial server (4.7)

#[test]
fn body_a_client_that_stalls_three_times_in_a_row_gets_no_answer() {
    let rig = Rig::started();
    let st = rig.storage();
    let mut web = rig.web(&st);
    let mut r = stalled(api_post("/api/valves/1/target", "{\"target\":50}"), 4, 3);
    r.unchecked = true; // no answer: the adapter closes the session
    let r = served(&mut web, r);
    assert_eq!(r.response.answers, 0);
    assert_eq!(r.body_read(), 4);
    drop(r);
    assert!(rig.submitted().is_empty());
    // two timeouts, then the rest: answered; the count starts again after data
    let r = api_post("/api/valves/1/target", "{\"target\":50}");
    let mut r = stalled(r, 4, 2);
    r.stalls.extend([8, 8]);
    assert_eq!(perform(&mut web, r).status, 202);
    assert_eq!(rig.submitted().len(), 1);
    assert_eq!(BODY_TIMEOUTS, 3);
}

#[test]
fn body_reads_that_deliver_nothing_count_as_stalls() {
    let rig = Rig::started();
    let st = rig.storage();
    let mut web = rig.web(&st);
    let mut silent = ZeroReads {
        inner: api_post("/api/valves/1/target", "{\"target\":50}"),
        zeros: 3,
    };
    silent.inner.unchecked = true;
    web.handle(&mut silent);
    assert_eq!(silent.inner.response.answers, 0);
    let mut slow = ZeroReads {
        inner: api_post("/api/valves/1/target", "{\"target\":50}"),
        zeros: 2,
    };
    web.handle(&mut slow);
    assert_eq!(slow.inner.response.status, 202);
    // an upload too
    let mut up = ZeroReads {
        inner: api_upload("/api/stm/images", "fw.bin", b"abc"),
        zeros: 3,
    };
    up.inner.unchecked = true;
    web.handle(&mut up);
    assert_eq!(up.inner.response.answers, 0);
    let mut up = ZeroReads {
        inner: api_upload("/api/stm/images", "fw.bin", b"abc"),
        zeros: 2,
    };
    web.handle(&mut up);
    assert_eq!(up.inner.response.status, 201);
}

#[test]
fn upload_a_client_that_stalls_three_times_in_a_row_aborts_it() {
    let rig = Rig::started();
    let st = rig.storage();
    let mut web = rig.web(&st);
    let mut u = stalled(
        api_upload("/api/stm/images", "fw.bin", &[b'x'; 3000]),
        1460,
        3,
    );
    u.unchecked = true;
    let u = served(&mut web, u);
    assert_eq!(u.response.answers, 0);
    drop(u);
    assert!(!st.image_upload_active());
    assert!(rig.dev.fs.read("/stm/fw.bin.part").is_none());
    let mut o = stalled(
        api_upload("/api/ota/esp", "fw.bin", &esp_image(3000)),
        1460,
        3,
    );
    o.unchecked = true;
    let o = served(&mut web, o);
    assert_eq!(o.response.answers, 0);
    drop(o);
    assert!(!rig.ota_shared.upload_active());
    assert_eq!(rig.host.with_code(EventCode::EspOtaFailed)[0].arg1, -1);
    // two stalls only: the upload completes
    let u = stalled(
        api_upload("/api/stm/images", "fw.bin", &[b'y'; 3000]),
        1460,
        2,
    );
    assert_eq!(perform(&mut web, u).status, 201);
    assert_eq!(rig.dev.fs.read("/stm/fw.bin").unwrap(), [b'y'; 3000]);
}

#[test]
fn upload_sleeps_one_tick_per_chunk() {
    let rig = Rig::started();
    let st = rig.storage();
    let mut web = rig.web(&st);
    let u = api_upload("/api/stm/images", "fw.bin", &[b'z'; 4000]);
    let chunks = u.body.len().div_ceil(1460);
    assert_eq!(perform(&mut web, u).status, 201);
    assert_eq!(rig.dev.clock.sleeps(), vec![1; chunks]);
    // a JSON body does not sleep
    assert_eq!(
        perform(&mut web, api_post("/api/valves/1/target", "{\"target\":5}")).status,
        202
    );
    assert_eq!(rig.dev.clock.sleeps().len(), chunks);
}

// ---------------------------------------------------------------- multipart framing (4.7 row 7)

#[test]
fn upload_bytes_after_the_close_delimiter_are_ignored() {
    let rig = Rig::started();
    let st = rig.storage();
    let mut web = rig.web(&st);
    let mut u = api_upload("/api/stm/images", "fw.bin", b"abc");
    u.body.extend_from_slice(b"epilogue of the client");
    let r = perform(&mut web, u);
    assert_eq!(r.status, 201);
    assert_eq!(rig.dev.fs.read("/stm/fw.bin").unwrap(), b"abc");
}

#[test]
fn upload_a_body_without_the_boundary_has_no_file() {
    let rig = Rig::started();
    let st = rig.storage();
    let mut web = rig.web(&st);
    // a preamble before the first boundary
    let mut u = api_upload("/api/stm/images", "fw.bin", b"abc");
    u.body.splice(0..0, b"preamble\r\n".iter().copied());
    let r = perform(&mut web, u);
    assert_eq!(r.status, 400);
    assert_eq!(text(&r), error_body("bad_request", "no file in request"));
    // no boundary in the Content-Type
    let u = with_type(
        api_upload("/api/stm/images", "fw.bin", b"abc"),
        "multipart/form-data",
    );
    let r = perform(&mut web, u);
    assert_eq!(text(&r), error_body("bad_request", "no file in request"));
    // an empty file part begins no upload
    let empty = multipart("/api/stm/images", &[Part::file("file", "fw.bin", b"")])
        .with_header("X-VdMot", "1");
    let r = perform(&mut web, empty);
    assert_eq!(text(&r), error_body("bad_request", "no file in request"));
    assert!(st.find_image(b"fw").is_none());
}

#[test]
fn upload_an_empty_file_part_before_the_file_begins_nothing() {
    let rig = Rig::started();
    let st = rig.storage();
    let mut web = rig.web(&st);
    let parts = multipart(
        "/api/stm/images",
        &[
            Part::file("file", "a.bin", b""),
            Part::file("file", "fw.bin", b"abc"),
        ],
    )
    .with_header("X-VdMot", "1");
    let r = perform(&mut web, parts);
    assert_eq!(r.status, 201);
    assert!(text(&r).starts_with("{\"name\":\"fw\","));
    assert!(st.find_image(b"a").is_none());
}

#[test]
fn upload_md5_fields_count_only_before_the_file_the_first_of_a_name_wins() {
    let rig = Rig::started();
    let st = rig.storage();
    let mut web = rig.web(&st);
    let image = esp_image(64);
    let md5 = md5_hex(&image);
    let wrong = "0123456789abcdef0123456789abcdef";
    let url = "/api/ota/esp";
    // a field after the file part does not count
    let after = multipart(
        url,
        &[
            Part::file("file", "fw.bin", &image),
            Part::field("md5", wrong),
        ],
    )
    .with_header("X-VdMot", "1");
    assert_eq!(perform(&mut web, after).status, 200);
    // the first md5 field wins
    let twice = multipart(
        url,
        &[
            Part::field("md5", &md5),
            Part::field("md5", wrong),
            Part::file("file", "fw.bin", &image),
        ],
    )
    .with_header("X-VdMot", "1");
    assert_eq!(perform(&mut web, twice).status, 200);
    let twice = multipart(
        url,
        &[
            Part::field("md5", wrong),
            Part::field("md5", &md5),
            Part::file("file", "fw.bin", &image),
        ],
    )
    .with_header("X-VdMot", "1");
    assert_eq!(perform(&mut web, twice).status, 500);
    // "md5" before "MD5", another field name is no MD5
    let both = multipart(
        url,
        &[
            Part::field("MD5", wrong),
            Part::field("md5", &md5),
            Part::field("Md5", wrong),
            Part::file("file", "fw.bin", &image),
        ],
    )
    .with_header("X-VdMot", "1");
    assert_eq!(perform(&mut web, both).status, 200);
    let upper = multipart(
        url,
        &[
            Part::field("MD5", &md5),
            Part::file("file", "fw.bin", &image),
        ],
    )
    .with_header("X-VdMot", "1")
    .with_header("X-Update-MD5", wrong);
    assert_eq!(perform(&mut web, upper).status, 200);
}

// ---------------------------------------------------------------- the pipeline

#[test]
fn the_path_is_decoded_before_it_is_routed() {
    let rig = Rig::started();
    let st = rig.storage();
    let mut web = rig.web(&st);
    assert_eq!(perform(&mut web, get("/api/st%61tus")).status, 200);
    // a NUL in the path: no route, the detail ends at it (a C string)
    let r = perform(&mut web, get("/api/status%00x"));
    assert_eq!(r.status, 404);
    assert_eq!(text(&r), error_body("not_found", "/api/status"));
    // a dashboard path is compared as a C string
    let r = perform(&mut web, get("/index.html%00junk"));
    assert_eq!(r.status, 200);
    assert_eq!(r.header("ETag"), "\"1a2b3c4d\"");
    // a query is not part of the path
    assert_eq!(perform(&mut web, get("/?x=1")).status, 200);
}

#[test]
fn every_simple_stm_route_queues_its_command() {
    let rig = Rig::started();
    let st = rig.storage();
    let mut web = rig.web(&st);
    for url in [
        "/api/valves/2/calibrate",
        "/api/valves/3/assembly",
        "/api/valves/calibrate",
        "/api/valves/assembly",
        "/api/valves/detect",
        "/api/sensors/scan",
    ] {
        let r = perform(&mut web, api_post(url, ""));
        assert_eq!(r.status, 202, "{url}");
        assert_eq!(text(&r), "{\"result\":\"queued\"}");
    }
    let s: Vec<(StmCommandType, u8)> = rig.submitted().iter().map(|c| (c.kind, c.valve)).collect();
    assert_eq!(
        s,
        [
            (StmCommandType::Calibrate, 1),
            (StmCommandType::Assembly, 2),
            (StmCommandType::Calibrate, ALL_VALVES),
            (StmCommandType::Assembly, ALL_VALVES),
            (StmCommandType::Detect, ALL_VALVES),
            (StmCommandType::ScanSensors, vdm_esp_core::common::NO_VALVE),
        ]
    );
    rig.state().flash_active = true;
    let r = perform(&mut web, api_post("/api/valves/detect", ""));
    assert_eq!(r.status, 409);
    assert_eq!(text(&r), error_body("flashing", "STM flash in progress"));
}

#[test]
fn status_shows_the_clock_the_last_sync_and_the_board_figures() {
    let rig = Rig::started();
    rig.state().last_sync = 1_790_000_000;
    rig.dev.wall.set(1_790_000_100);
    rig.state().info.ip = 0x3301_A8C0;
    rig.state().snapshot.proto = 3;
    let st = rig.storage();
    let mut web = rig.web(&st);
    let r = text(&perform(&mut web, get("/api/status")));
    assert!(
        r.contains("\"time\":{\"valid\":true,\"epoch\":1790000100,\"local\":\"2026-09-21T14:15:00\",\"lastSync\":1790000000}"),
        "{r}"
    );
    assert!(r.contains("\"ip\":\"192.168.1.51\""));
    assert!(r.contains("\"proto\":3,"));
    assert!(r.contains("\"heap\":{\"free\":150000,\"min\":120000,\"largest\":110000}"));
}

#[test]
fn status_the_next_calibration_is_valid_with_a_bare_conversion() {
    // C++ set nextCalibLocal.valid itself once localtime_r had converted the slot: the time
    // shows also when the conversion gives the broken-down time only
    let rig = Rig::started();
    rig.state().calib.next_epoch = 1_790_000_000; // 2026-09-21 14:13:20 UTC
    rig.dev.wall.bare_conversion();
    let st = rig.storage();
    let mut web = rig.web(&st);
    let r = text(&perform(&mut web, get("/api/status")));
    assert!(r.contains("\"next\":\"2026-09-21T14:13:20\"}"), "{r}");
}

#[test]
fn answers_without_content_carry_no_content_type() {
    let rig = Rig::started();
    rig.dev.fs.put("/x.bin", b"x");
    let st = rig.storage();
    let mut web = rig.web(&st);
    let r = perform(&mut web, api_del("/api/files?path=/x.bin"));
    assert_eq!((r.status, r.content_type.as_str()), (204, ""));
    let etag = ASSETS[0].etag;
    let r = perform(
        &mut web,
        get(ASSETS[0].path).with_header("If-None-Match", etag),
    );
    assert_eq!((r.status, r.content_type.as_str()), (304, ""));
    assert!(r.headers.is_empty());
}

/// A dashboard source as the image embeds it (`minify` of gen_web_assets.py): its lines without
/// indentation, without the blank ones and without those that are one comment.
#[cfg(feature = "dashboard")]
fn minified(ext: &str, src: &[u8]) -> Vec<u8> {
    let mut out = String::new();
    let text = std::str::from_utf8(src).unwrap();
    for line in text.split('\n').map(|l| l.trim_matches([' ', '\t', '\r'])) {
        let comment = match ext {
            "js" => line.starts_with("//"),
            "css" => {
                line.starts_with("/*") && line.ends_with("*/") && line.matches("*/").count() == 1
            }
            _ => false,
        };
        if !line.is_empty() && !comment {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.into_bytes()
}

/// The table of the firmware (`--features vdm-esp-glue/dashboard`): every file of the dashboard,
/// minified and gzip as gen_web_assets.py writes it (the trailer proves the source), its ETag,
/// served.
#[cfg(feature = "dashboard")]
#[test]
fn the_dashboard_is_every_file_of_web_gzipped_with_its_etag() {
    use super::assets::DASHBOARD;
    use vdm_esp_core::config::crc32;
    assert_eq!(crc32(b"123456789", 0), 0xCBF4_3926); // the CRC-32 of zlib
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../web");
    let mut files: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| !n.starts_with('.'))
        .map(|n| format!("/{n}"))
        .collect();
    files.sort();
    let paths: Vec<String> = DASHBOARD.iter().map(|a| a.path.to_string()).collect();
    assert_eq!(paths, files);
    let mut total = 0;
    for a in DASHBOARD {
        let ext = a.path.rsplit('.').next().unwrap();
        let src = minified(ext, &std::fs::read(dir.join(&a.path[1..])).unwrap());
        assert!(!src.is_empty(), "{}", a.path);
        let d = a.data;
        let n = d.len();
        // magic, deflate, no flags, mtime 0, XFL 2 (level 9), OS 255 (Python's gzip)
        assert_eq!(
            d[..10],
            [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 2, 0xff],
            "{}",
            a.path
        );
        assert_eq!(d[n - 8..n - 4], crc32(&src, 0).to_le_bytes(), "{}", a.path);
        assert_eq!(d[n - 4..], (src.len() as u32).to_le_bytes(), "{}", a.path);
        assert_eq!(a.etag, format!("\"{:08x}\"", crc32(d, 0)));
        let want = match ext {
            "html" => "text/html; charset=utf-8",
            "js" => "application/javascript; charset=utf-8",
            "css" => "text/css; charset=utf-8",
            other => panic!("unexpected file type {other}"),
        };
        assert_eq!(a.content_type, want);
        total += n;
    }
    assert!(total <= 160 * 1024);
    let rig = Rig::started();
    let st = rig.storage();
    let mut web = rig.web_with(&st, DASHBOARD);
    for a in DASHBOARD {
        let r = perform(&mut web, get(a.path));
        assert_eq!(r.status, 200);
        assert_eq!(r.body, a.data);
        assert_eq!(r.header("ETag"), a.etag);
    }
    let index = DASHBOARD.iter().find(|a| a.path == "/index.html").unwrap();
    assert_eq!(perform(&mut web, get("/")).body, index.data);
}

#[test]
fn the_binding_numbers_are_the_ones_of_web_server_h() {
    // kResponseSlotSize, kMaxBodySize, kMaxConnections, kMaxStmImageSize, kMultipartSlack: the
    // limit cases use the names, so the values are pinned here
    assert_eq!(RESPONSE_SIZE, 16 * 1024); // Rust 2.2.8: 12 KiB in the C++
    assert_eq!(MAX_BODY_SIZE, 8192);
    assert_eq!(MAX_CONNECTIONS, 4);
    assert_eq!(MAX_STM_IMAGE_SIZE, 512 * 1024);
    assert_eq!(MULTIPART_SLACK, 8 * 1024);
}

#[test]
fn a_build_epoch_is_read_from_its_decimal_text() {
    assert_eq!(parse_epoch(b"1790000000"), 1_790_000_000);
    assert_eq!(parse_epoch(b"0"), 0);
    assert_eq!(parse_epoch(b""), 0);
    assert_eq!(parse_epoch(b"17x"), 0);
    assert_eq!(parse_epoch(b"4294967295"), u32::MAX);
}

#[test]
fn upload_into_a_full_store_names_the_image_it_removed() {
    let rig = Rig::started();
    let image = |version: &str| {
        let mut s = vec![0x80u8; 4096];
        s[0..4].copy_from_slice(&0x2002_0000u32.to_le_bytes());
        s[4..8].copy_from_slice(&0x0800_0101u32.to_le_bytes());
        let h = format!("\x01DEADBEEF\0\x01BEEFIT\0\x01{version}\0");
        s[3000..3000 + h.len()].copy_from_slice(h.as_bytes());
        s
    };
    let fallback = "f".repeat(31);
    let old = "o".repeat(31);
    rig.dev
        .fs
        .put(&format!("/stm/{fallback}.bin"), &image("2.1.7-revamped"));
    rig.dev
        .fs
        .put(&format!("/stm/{old}.bin"), &image("2.2.5-revamped"));
    rig.dev.fs.put("/stm/stm226.bin", &image("2.2.6-revamped"));
    rig.dev
        .fs
        .put("/stm/last_good.bin", &image("2.2.6-revamped"));
    let st = rig.storage();
    for _ in 0..4 {
        st.service();
    }
    let mut web = rig.web(&st);
    let data = image("2.2.7-revamped");
    let name = "n".repeat(31);
    let r = perform(
        &mut web,
        api_upload("/api/stm/images", &format!("{name}.bin"), &data),
    );
    assert_eq!(r.status, 201);
    assert_eq!(
        text(&r),
        format!(
            "{{\"name\":\"{name}\",\"size\":4096,\"crc32\":\"0x{:08x}\",\"version\":null,\
             \"check\":null,\"hw\":null,\"evicted\":\"{old}\"}}",
            vdm_esp_core::config::crc32(&data, 0)
        )
    );
    assert!(st.find_image(old.as_bytes()).is_none());
    assert!(st.find_image(fallback.as_bytes()).is_some());
    // nothing left to remove: 507 as before
    let r = perform(&mut web, api_upload("/api/stm/images", "x.bin", &data));
    assert_eq!(r.status, 507);
    assert_eq!(text(&r), error_body("upload_failed", "too_many_images"));
}

// ---------------------------------------------------------------- the flow layer (Rust 2.2.8)

/// The flow member of a valve without the layer.
const FLOW_OFF: &str = concat!(
    r#""flow":{"enabled":false,"state":"off","counts":null,"targetCounts":0,"#,
    r#""lpm":null,"targetLpm":null,"ms":null,"peak":null}"#
);

#[test]
fn flow_config_is_read_patched_saved_and_refused() {
    let rig = Rig::started();
    let st = rig.storage();
    assert!(!st.load_flow_configs()); // the boot load: nothing stored
    let mut web = rig.web(&st);
    let r = perform(&mut web, get("/api/valves/1/flow"));
    assert_eq!(r.status, 200);
    let t = text(&r);
    assert!(t.starts_with(r#"{"valve":1,"config":{"enabled":false,"qmax":2.700,"#));
    assert!(t.ends_with(concat!(
        r#""flow":{"enabled":false,"state":"off","counts":null,"targetCounts":0,"lpm":null,"#,
        r#""targetLpm":null,"ms":null,"peak":null},"refDelta":null,"curveCut":false}"#
    )));
    let before = st.shared().flow_revision();
    let body = concat!(
        r#"{"enabled":true,"qmax":2.3,"strokeCounts":2400,"#,
        r#""points":[[630,0],[760,0.3],[1070,2.3]]}"#
    );
    let r = perform(&mut web, api_post("/api/valves/1/flow", body));
    assert_eq!(r.status, 200);
    let t = text(&r);
    assert!(t.starts_with(r#"{"valve":1,"config":{"enabled":true,"qmax":2.300,"#));
    assert!(t.contains(r#""points":[[630,0.000],[760,0.300],[1070,2.300]]},"#));
    // Stored: the revision moved, NVS holds the blob, the GET reads it back; the other valves
    // keep their defaults.
    assert_eq!(st.shared().flow_revision(), before + 1);
    assert!(rig.dev.nvs.has("vdmrev", "flow"));
    assert_eq!(rig.dev.nvs.get_blob("vdmrev", "flow").len(), 1006);
    let r = perform(&mut web, get("/api/valves/1/flow"));
    assert!(text(&r).contains(r#""qmax":2.300,"#));
    let r = perform(&mut web, get("/api/valves/2/flow"));
    assert!(text(&r).starts_with(r#"{"valve":2,"config":{"enabled":false,"qmax":2.700,"#));
    assert!(st.shared().flow_config(0).enabled);
    assert!(!st.shared().flow_config(1).enabled);
    // A second patch keeps the members it does not name.
    let r = perform(&mut web, api_post("/api/valves/1/flow", r#"{"offset":-7}"#));
    assert_eq!(r.status, 200);
    assert!(text(&r).contains(r#""qmax":2.300,"#));
    assert!(text(&r).contains(r#""offset":-7,"#));
    // The lift and the floor (Rust 2.2.14), with the open reference: NVS `flow` stays the blob
    // Rust 2.2.13 reads, they go to `flowlift`.
    let lift = r#"{"refSide":"open","liftCounts":100,"floorCounts":700}"#;
    let r = perform(&mut web, api_post("/api/valves/1/flow", lift));
    assert_eq!(r.status, 200);
    assert!(text(&r).contains(r#""preClose":false,"liftCounts":100,"floorCounts":700,"points":"#));
    assert_eq!(rig.dev.nvs.get_blob("vdmrev", "flow").len(), 1006);
    assert_eq!(rig.dev.nvs.get_blob("vdmrev", "flowlift").len(), 58);
    let r = perform(&mut web, get("/api/valves/1/flow"));
    assert!(text(&r).contains(r#""liftCounts":100,"floorCounts":700,"#));
    let none = r#"{"refSide":"closed","liftCounts":0,"floorCounts":0}"#;
    let r = perform(&mut web, api_post("/api/valves/1/flow", none));
    assert_eq!(r.status, 200);
    // Refusals, nothing changed.
    let cases = [
        ("{", "malformed", "malformed JSON"),
        (r#"{"x":1}"#, "invalid", "unknown key"),
        (r#"{"qmax":0}"#, "out_of_range", "qmax 0.01..20 l/min"),
        (
            r#"{"liftCounts":1001}"#,
            "out_of_range",
            "liftCounts 0 or 60..1000",
        ),
        (
            r#"{"floorCounts":2400}"#,
            "out_of_range",
            "floorCounts 0..10000, below strokeCounts",
        ),
        (
            r#"{"liftCounts":100,"floorCounts":700}"#,
            "out_of_range",
            "liftCounts above 0 needs refSide open",
        ),
        (
            r#"{"refSide":"open","liftCounts":100}"#,
            "out_of_range",
            "liftCounts above 0 needs floorCounts above 0",
        ),
        (
            r#"{"points":[[1,0],[1,1]]}"#,
            "out_of_range",
            "points counts 0..10000, increasing",
        ),
        (r#"{"refSide":"up"}"#, "out_of_range", "refSide closed|open"),
    ];
    for (body, code, detail) in cases {
        let r = perform(&mut web, api_post("/api/valves/1/flow", body));
        assert_eq!(r.status, 400, "{body}");
        assert_eq!(text(&r), error_body(code, detail), "{body}");
    }
    assert_eq!(st.shared().flow_revision(), before + 4);
    let r = perform(&mut web, get("/api/valves/1/flow"));
    assert!(text(&r).contains(r#""offset":-7,"#));
    // A stored set that cannot be read is not saved over (the load is tried again first).
    let mut bad = rig.dev.nvs.get_blob("vdmrev", "flow");
    bad[10] ^= 1;
    rig.dev.nvs.set_blob("vdmrev", "flow", &bad);
    assert!(!st.load_flow_configs());
    let r = perform(&mut web, api_post("/api/valves/2/flow", r#"{"offset":1}"#));
    assert_eq!(r.status, 500);
    assert_eq!(text(&r), error_body("nvs", "stored flow config unreadable"));
    assert_eq!(rig.dev.nvs.get_blob("vdmrev", "flow"), bad);
    assert_eq!(st.shared().flow_revision(), before + 6);
}

#[test]
fn flow_config_takes_and_shows_32_points_a_33rd_is_refused() {
    let rig = Rig::started();
    let st = rig.storage();
    assert!(!st.load_flow_configs());
    let mut web = rig.web(&st);
    // [0, 0], then 1070 pulses at 0.5 l/min and 10 more for each 0.1 l/min up to 3.5 l/min.
    let mut points = vec![String::from("[0,0.000]")];
    points.extend(
        (0..31).map(|i| format!("[{},{}.{}00]", 1070 + 10 * i, (5 + i) / 10, (5 + i) % 10)),
    );
    let list = points.join(",");
    let body = format!(r#"{{"enabled":true,"qmax":3.5,"strokeCounts":2400,"points":[{list}]}}"#);
    assert!(body.len() < 700);
    let r = perform(&mut web, api_post("/api/valves/1/flow", &body));
    assert_eq!(r.status, 200);
    let shown = format!(r#""points":[{list}]}},"#);
    assert!(text(&r).contains(&shown));
    assert!(text(&r).contains(r#"[1360,3.400],[1370,3.500]]"#));
    assert_eq!(st.shared().flow_config(0).count, 32);
    // NVS: 16 of them in `flow`, all of them in `flowpts`; the GET reads them back.
    assert_eq!(rig.dev.nvs.get_blob("vdmrev", "flow").len(), 1006);
    assert_eq!(
        rig.dev.nvs.get_blob("vdmrev", "flowpts").len(),
        6 + 48 + 12 + 4 * 32 + 4
    );
    assert!(st.load_flow_configs());
    let r = perform(&mut web, get("/api/valves/1/flow"));
    assert_eq!(r.status, 200);
    assert!(text(&r).contains(&shown));
    // A 33rd point.
    let body = format!(r#"{{"points":[{list},[1380,3.6]]}}"#);
    let r = perform(&mut web, api_post("/api/valves/1/flow", &body));
    assert_eq!(r.status, 400);
    assert_eq!(
        text(&r),
        error_body("out_of_range", "points 2..32 (enabled needs them)")
    );
    // 16 points: `flowpts` goes.
    let body = format!(r#"{{"points":[{}]}}"#, points[..16].join(","));
    let r = perform(&mut web, api_post("/api/valves/1/flow", &body));
    assert_eq!(r.status, 200);
    assert!(!rig.dev.nvs.has("vdmrev", "flowpts"));
    assert_eq!(st.shared().flow_config(0).count, 16);
}

#[test]
fn flow_a_post_after_a_failed_save_keeps_every_point_and_a_cut_curve_shows() {
    let rig = Rig::started();
    let st = rig.storage();
    assert!(!st.load_flow_configs());
    let mut web = rig.web(&st);
    // [0, 0], then 1070 pulses at 0.5 l/min and 10 more for each 0.1 l/min up to 2.7 l/min.
    let mut points = vec![String::from("[0,0.000]")];
    points.extend(
        (0..23).map(|i| format!("[{},{}.{}00]", 1070 + 10 * i, (5 + i) / 10, (5 + i) % 10)),
    );
    let list = points.join(",");
    let shown = format!(r#""points":[{list}]}},"#);
    let body = format!(r#"{{"enabled":true,"qmax":2.7,"strokeCounts":2400,"points":[{list}]}}"#);
    let r = perform(&mut web, api_post("/api/valves/1/flow", &body));
    assert_eq!(r.status, 200);
    assert!(text(&r).ends_with(r#""curveCut":false}"#));
    // `flowpts` of a longer curve written, `flow` not: 500.
    rig.dev.nvs.knobs().fail_set.insert("flow".to_string());
    let longer = format!(r#"{{"qmax":2.8,"points":[{list},[1300,2.8]]}}"#);
    let r = perform(&mut web, api_post("/api/valves/1/flow", &longer));
    assert_eq!(r.status, 500);
    assert_eq!(text(&r), error_body("nvs", "flow config not saved"));
    rig.dev.nvs.knobs().fail_set.clear();
    // A POST without points after it keeps the 24 points, in NVS too.
    let r = perform(
        &mut web,
        api_post("/api/valves/1/flow", r#"{"enabled":false}"#),
    );
    assert_eq!(r.status, 200);
    assert!(text(&r).contains(&shown));
    assert!(text(&r).ends_with(r#""curveCut":false}"#));
    assert!(st.load_flow_configs());
    let r = perform(&mut web, get("/api/valves/1/flow"));
    assert!(text(&r).contains(&shown));
    // A bad `flowpts` and RAM without the curve (no memory for it): the 16 points of `flow`,
    // without 0.5 l/min, and curveCut.
    let mut bad = rig.dev.nvs.get_blob("vdmrev", "flowpts");
    bad[20] ^= 1;
    rig.dev.nvs.set_blob("vdmrev", "flowpts", &bad);
    rig.dev.heap.state().next.extend([true, false]);
    assert!(st.load_flow_configs());
    let kept: Vec<&str> = [0, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18, 20, 21, 23]
        .iter()
        .map(|&i| points[i].as_str())
        .collect();
    let r = perform(&mut web, get("/api/valves/1/flow"));
    let t = text(&r);
    assert!(t.contains(&format!(r#""points":[{}]}},"#, kept.join(","))));
    assert!(!t.contains("[1070,0.500]"));
    assert!(t.ends_with(r#""curveCut":true}"#));
    let r = perform(&mut web, get("/api/valves/2/flow"));
    assert!(text(&r).ends_with(r#""curveCut":false}"#));
    // A POST without points keeps it; one with points clears it.
    let r = perform(
        &mut web,
        api_post("/api/valves/1/flow", r#"{"enabled":true}"#),
    );
    assert_eq!(r.status, 200);
    assert!(text(&r).ends_with(r#""curveCut":true}"#));
    let body = format!(r#"{{"points":[{list}]}}"#);
    let r = perform(&mut web, api_post("/api/valves/1/flow", &body));
    assert_eq!(r.status, 200);
    assert!(text(&r).contains(&shown));
    assert!(text(&r).ends_with(r#""curveCut":false}"#));
}

#[test]
fn flow_counts_need_a_running_layer_and_queue_the_command() {
    let rig = Rig::started();
    let st = rig.storage();
    let mut web = rig.web(&st);
    let counts = |n: &str| api_post("/api/valves/1/flow/counts", n);
    let r = perform(&mut web, counts(r#"{"counts":800}"#));
    assert_eq!(r.status, 409);
    assert_eq!(text(&r), error_body("flow_off", "flow layer not enabled"));
    rig.state().snapshot.flow[0] = FlowView {
        enabled: true,
        state: FlowState::Unsupported,
        ..FlowView::default()
    };
    let r = perform(&mut web, counts(r#"{"counts":800}"#));
    assert_eq!(r.status, 409);
    assert_eq!(text(&r), error_body("unsupported", "STM 2.2.8 required"));
    rig.state().snapshot.flow[0].state = FlowState::Unknown;
    let bodies = [
        (r#"{"counts":800}"#, true),
        (r#"{"counts":0}"#, true),
        (r#"{"counts":10000}"#, true),
        (r#"{"counts":10001}"#, false),
        (r#"{"counts":-1}"#, false),
        (r#"{"counts":1.5}"#, false),
        (r#"{"counts":"8"}"#, false),
        ("{}", false),
        (r#"{"counts":1,"x":2}"#, false),
    ];
    for (body, ok) in bodies {
        let r = perform(&mut web, counts(body));
        if ok {
            assert_eq!(r.status, 202, "{body}");
        } else {
            assert_eq!(r.status, 400, "{body}");
            assert_eq!(text(&r), error_body("out_of_range", "counts 0..10000"));
        }
    }
    let s = rig.submitted();
    assert_eq!(s.len(), 3);
    assert!(s
        .iter()
        .all(|c| c.kind == StmCommandType::FlowCounts && c.valve == 0));
    assert_eq!(
        s.iter().map(|c| c.counts).collect::<Vec<_>>(),
        [800, 0, 10000]
    );
    // The valve document shows the flow block of the snapshot (and the flow % as the position).
    rig.state().snapshot.flow[0] = FlowView {
        enabled: true,
        qmax_ml: 2700,
        state: FlowState::Held,
        known: true,
        counts: 891,
        target_counts: 888,
        pct: 37,
        last_valid: true,
        last_ms: 5684,
        last_peak: 123,
        target_ml: Some(1250),
        reading: Some(Reading::Flow(1012)),
    };
    rig.state().snapshot.valves[0].position = 37;
    let r = perform(&mut web, get("/api/valves"));
    let t = text(&r);
    assert!(t.contains(concat!(
        r#""flow":{"enabled":true,"state":"held","counts":891,"targetCounts":888,"#,
        r#""lpm":1.012,"targetLpm":1.250,"ms":5684,"peak":12.3}},{"idx":2,"#
    )));
    assert!(t.contains(r#","pos":37,"#));
    assert_eq!(count_of(&t, FLOW_OFF), 11);
    // `lpm` is what the camera reads (Rust 2.2.16): a float past the scale is no number, `over`
    // stands in its place; a frame without a number or no reading at all is null.
    rig.state().snapshot.flow[0].reading = Some(Reading::Over);
    let t = text(&perform(&mut web, get("/api/valves")));
    assert!(t.contains(r#""targetCounts":888,"over":true,"targetLpm":1.250,"#));
    for none in [Some(Reading::Bad), None] {
        rig.state().snapshot.flow[0].reading = none;
        let t = text(&perform(&mut web, get("/api/valves")));
        assert!(t.contains(r#""targetCounts":888,"lpm":null,"targetLpm":1.250,"#));
        assert!(!t.contains("over"));
    }
    // A full queue, a flash and a too-old STM refuse as every STM action.
    rig.state().submit_result = false;
    let r = perform(&mut web, counts(r#"{"counts":5}"#));
    assert_eq!(r.status, 503);
    rig.state().submit_result = true;
    rig.state().flash_active = true;
    let r = perform(&mut web, counts(r#"{"counts":5}"#));
    assert_eq!(r.status, 409);
    assert_eq!(text(&r), error_body("flashing", "STM flash in progress"));
    assert_eq!(rig.submitted().len(), 3);
}

// ---------------------------------------------------------------- l/min (Rust 2.2.10)

#[test]
fn a_flow_in_lpm_needs_a_running_layer_and_becomes_a_target() {
    let rig = Rig::started();
    let st = rig.storage();
    assert!(!st.load_flow_configs());
    let mut web = rig.web(&st);
    let curve = concat!(
        r#"{"enabled":true,"qmax":2.6,"strokeCounts":2400,"#,
        r#""points":[[630,0],[760,0.3],[1070,2.3]]}"#
    );
    assert_eq!(
        perform(&mut web, api_post("/api/valves/1/flow", curve)).status,
        200
    );
    let lpm = |b: &str| api_post("/api/valves/1/flow/target", b);
    let r = perform(&mut web, lpm(r#"{"lpm":1}"#));
    assert_eq!(r.status, 409);
    assert_eq!(text(&r), error_body("flow_off", "flow layer not enabled"));
    rig.state().snapshot.flow[0] = FlowView {
        enabled: true,
        state: FlowState::Unsupported,
        ..FlowView::default()
    };
    let r = perform(&mut web, lpm(r#"{"lpm":1}"#));
    assert_eq!(r.status, 409);
    assert_eq!(text(&r), error_body("unsupported", "STM 2.2.8 required"));
    rig.state().snapshot.flow[0].state = FlowState::Held;
    let cases = [
        (
            r#"{"lpm":1.3}"#,
            r#"{"valve":1,"lpm":1.300,"target":38,"clipped":false}"#,
        ),
        (
            r#"{"lpm":0}"#,
            r#"{"valve":1,"lpm":0.000,"target":0,"clipped":false}"#,
        ),
        (
            r#"{"lpm":2.3}"#,
            r#"{"valve":1,"lpm":2.300,"target":45,"clipped":false}"#,
        ),
        (
            r#"{"lpm":2.5}"#,
            r#"{"valve":1,"lpm":2.300,"target":45,"clipped":true}"#,
        ),
    ];
    for (body, answer) in cases {
        let r = perform(&mut web, lpm(body));
        assert_eq!(r.status, 202, "{body}");
        assert_eq!(text(&r), answer, "{body}");
    }
    let s = rig.submitted();
    assert_eq!(s.len(), 4);
    assert!(s.iter().all(|c| c.kind == StmCommandType::SetTarget
        && c.valve == 0
        && c.source == TargetSource::Web));
    assert_eq!(s.iter().map(|c| c.pos).collect::<Vec<_>>(), [38, 0, 45, 45]);
    assert_eq!(
        s.iter().map(|c| c.flow_ml).collect::<Vec<_>>(),
        [Some(1300), Some(0), Some(2300), Some(2500)]
    );
    let refused = [
        (r#"{"lpm":-1}"#, "out_of_range", LPM_RULE),
        (r#"{"lpm":"1"}"#, "out_of_range", LPM_RULE),
        (r#"{"lpm":1.25}"#, "out_of_range", LPM_RULE),
        (r#"{"lpm":0.4}"#, "out_of_range", LPM_RULE),
        (r#"{"lpm":2.6}"#, "out_of_range", LPM_RULE),
        ("{", "malformed", "malformed JSON"),
        (r#"{"x":1}"#, "invalid", "unknown key"),
        (r#"{"lpm":1,"x":2}"#, "malformed", "malformed JSON"),
    ];
    for (body, code, detail) in refused {
        let r = perform(&mut web, lpm(body));
        assert_eq!(r.status, 400, "{body}");
        assert_eq!(text(&r), error_body(code, detail), "{body}");
    }
    assert_eq!(rig.submitted().len(), 4);
    // The refusals of a target in percent, and of a flash and a too-old STM.
    rig.config(|c| c.valves[0].active = false);
    let r = perform(&mut web, lpm(r#"{"lpm":1}"#));
    assert_eq!(r.status, 409);
    assert_eq!(text(&r), error_body("inactive", "valve not active"));
    rig.config(|c| c.valves[0].active = true);
    rig.state().submit_result = false;
    assert_eq!(perform(&mut web, lpm(r#"{"lpm":1}"#)).status, 503);
    rig.state().submit_result = true;
    rig.state().flash_active = true;
    let r = perform(&mut web, lpm(r#"{"lpm":1}"#));
    assert_eq!(r.status, 409);
    assert_eq!(text(&r), error_body("flashing", "STM flash in progress"));
    rig.state().flash_active = false;
    rig.state().support = StmSupport::TooOld;
    assert_eq!(perform(&mut web, lpm(r#"{"lpm":1}"#)).status, 409);
    assert_eq!(rig.submitted().len(), 4);
}

/// The flows `POST /api/valves/{n}/flow/target` takes.
const LPM_RULE: &str = "lpm 0 or 0.5..2.5 in steps of 0.1";

#[test]
fn a_flow_below_the_first_flow_of_the_curve_is_clipped_to_it() {
    let rig = Rig::started();
    let st = rig.storage();
    assert!(!st.load_flow_configs());
    let mut web = rig.web(&st);
    let curve = concat!(
        r#"{"enabled":true,"qmax":2.6,"strokeCounts":2400,"refSide":"open","#,
        r#""liftCounts":100,"floorCounts":700,"points":[[630,0],[760,0.7],[1070,2.3]]}"#
    );
    assert_eq!(
        perform(&mut web, api_post("/api/valves/1/flow", curve)).status,
        200
    );
    rig.state().snapshot.flow[0] = FlowView {
        enabled: true,
        state: FlowState::Held,
        ..FlowView::default()
    };
    let lpm = |b: &str| api_post("/api/valves/1/flow/target", b);
    // 0.5 l/min lies below the first flow of the curve: the position is that of 0.7 l/min.
    let cases = [
        (
            r#"{"lpm":0.5}"#,
            r#"{"valve":1,"lpm":0.700,"target":32,"clipped":true}"#,
        ),
        (
            r#"{"lpm":0.7}"#,
            r#"{"valve":1,"lpm":0.700,"target":32,"clipped":false}"#,
        ),
        (
            r#"{"lpm":0}"#,
            r#"{"valve":1,"lpm":0.000,"target":0,"clipped":false}"#,
        ),
    ];
    for (body, answer) in cases {
        let r = perform(&mut web, lpm(body));
        assert_eq!(r.status, 202, "{body}");
        assert_eq!(text(&r), answer, "{body}");
    }
    let s = rig.submitted();
    assert_eq!(
        s.iter().map(|c| (c.pos, c.flow_ml)).collect::<Vec<_>>(),
        [(32, Some(500)), (32, Some(700)), (0, Some(0))]
    );
}

// ---------------------------------------------------------------- brake (STM 2.2.9)

#[test]
fn brake_sends_sbrak_with_an_attempt_and_answers_with_the_stm_reply() {
    let rig = Rig::started();
    rig.state().proto = 3;
    rig.state().snapshot.version = parse_version(b"2.2.9-revamped_C2");
    let st = rig.storage();
    let mut web = rig.web(&st);
    let brake = |b: &str| api_post("/api/valves/2/brake", b);
    // The answer arrives after a few polls: 200 ok, the attempt of the command.
    rig.state().brake_result = Some(BrakeResult {
        attempt: 1,
        valve: 1,
        ok: true,
        code: 0,
    });
    rig.state().brake_after = 3;
    let t0 = rig.dev.clock.ms();
    let r = perform(&mut web, brake(r#"{"maxMs":40,"gapMs":5}"#));
    assert_eq!(r.status, 200);
    assert_eq!(text(&r), "{\"valve\":2,\"result\":\"ok\"}");
    let s = rig.submitted();
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].kind, StmCommandType::Brake);
    assert_eq!(
        (
            s[0].valve,
            s[0].max_ms,
            s[0].gap_ms,
            s[0].mult,
            s[0].attempt
        ),
        (1, 40, 5, 0, 1)
    );
    assert_eq!(rig.state().brake_polls, 4);
    assert_eq!(rig.dev.clock.ms() - t0, 3 * u64::from(BRAKE_POLL_MS));
    // Rejected by the STM (a value outside its ranges): 400 with its code; the attempt counts
    // up; the multiplier goes with the command.
    rig.state().brake_polls = 0;
    rig.state().brake_after = 0;
    rig.state().brake_result = Some(BrakeResult {
        attempt: 2,
        valve: 1,
        ok: false,
        code: 1,
    });
    let r = perform(&mut web, brake(r#"{"maxMs":100,"gapMs":0,"mult":10}"#));
    assert_eq!(r.status, 400);
    assert_eq!(text(&r), error_body("stm_rejected", "sbrak err 1"));
    assert_eq!(rig.submitted()[1].attempt, 2);
    assert_eq!(
        (rig.submitted()[1].max_ms, rig.submitted()[1].mult),
        (100, 10)
    );
    // No answer (another attempt's or none): 504 after 3 s.
    rig.state().brake_result = Some(BrakeResult {
        attempt: 9,
        valve: 1,
        ok: true,
        code: 0,
    });
    let t0 = rig.dev.clock.ms();
    let r = perform(&mut web, brake(r#"{"maxMs":1,"gapMs":1}"#));
    assert_eq!(r.status, 504);
    assert_eq!(text(&r), error_body("stm_timeout", "no reply from the STM"));
    assert_eq!(rig.dev.clock.ms() - t0, u64::from(BRAKE_WAIT_MS));
    assert_eq!(rig.submitted()[2].attempt, 3);
    // The body: both times, whole numbers 0..100, an optional multiplier 0..10, nothing else
    // (refused here, no UART round trip).
    for body in [
        r#"{"maxMs":40}"#,
        r#"{"maxMs":101,"gapMs":5}"#,
        r#"{"maxMs":40,"gapMs":101}"#,
        r#"{"maxMs":70000,"gapMs":5}"#,
        r#"{"maxMs":-1,"gapMs":5}"#,
        r#"{"maxMs":40,"gapMs":-1}"#,
        r#"{"maxMs":4.5,"gapMs":5}"#,
        r#"{"maxMs":"40","gapMs":5}"#,
        r#"{"maxMs":40,"gapMs":5,"x":1}"#,
        r#"{"maxMs":40,"gapMs":5,"mult":11}"#,
        r#"{"maxMs":40,"gapMs":5,"mult":-1}"#,
        r#"{"maxMs":40,"gapMs":5,"mult":1.5}"#,
        "{}",
    ] {
        let r = perform(&mut web, brake(body));
        assert_eq!(r.status, 400, "{body}");
        assert_eq!(
            text(&r),
            error_body("out_of_range", "maxMs 0..100, gapMs 0..100, mult 0..10")
        );
    }
    // A brake by time alone would drive the stopped motor backwards: refused.
    let r = perform(&mut web, brake(r#"{"maxMs":1,"gapMs":0}"#));
    assert_eq!(r.status, 400);
    assert_eq!(
        text(&r),
        error_body("invalid", "maxMs above 0 needs gapMs or mult")
    );
    let r = perform(&mut web, brake(r#"{"maxMs":1,"gapMs":0,"mult":0}"#));
    assert_eq!(r.status, 400);
    assert_eq!(rig.submitted().len(), 3);
    // With the gap or the multiplier, or off: sent (no answer here).
    for (n, body) in [
        r#"{"maxMs":1,"gapMs":0,"mult":1}"#,
        r#"{"maxMs":1,"gapMs":1}"#,
        r#"{"maxMs":0,"gapMs":0}"#,
    ]
    .iter()
    .enumerate()
    {
        let r = perform(&mut web, brake(body));
        assert_eq!(r.status, 504, "{body}");
        assert_eq!(rig.submitted().len(), 4 + n);
    }
    // Below STM 2.2.9 (it would not answer) or of an unknown version: 409 at once, nothing
    // sent.
    for version in [&b"2.2.8-revamped_C2"[..], b""] {
        rig.state().snapshot.version = parse_version(version);
        let t0 = rig.dev.clock.ms();
        let r = perform(&mut web, brake(r#"{"maxMs":1,"gapMs":1}"#));
        assert_eq!(r.status, 409);
        assert_eq!(
            text(&r),
            error_body("stm_unsupported", "STM 2.2.9 required")
        );
        assert_eq!(rig.dev.clock.ms(), t0);
    }
    rig.state().snapshot.version = parse_version(b"2.3.0");
    let r = perform(&mut web, brake(r#"{"maxMs":1,"gapMs":1}"#));
    assert_eq!(r.status, 504);
    assert_eq!(rig.submitted().len(), 7);
    // Below protocol 3 and while flashing: refused as the stop is.
    rig.state().proto = 2;
    let r = perform(&mut web, brake(r#"{"maxMs":1,"gapMs":1}"#));
    assert_eq!(r.status, 409);
    assert_eq!(
        text(&r),
        error_body("stm_unsupported", "STM protocol 3 required")
    );
    rig.state().proto = 3;
    rig.state().flash_active = true;
    let r = perform(&mut web, brake(r#"{"maxMs":1,"gapMs":1}"#));
    assert_eq!(r.status, 409);
    rig.state().flash_active = false;
    rig.state().submit_result = false;
    let r = perform(&mut web, brake(r#"{"maxMs":1,"gapMs":1}"#));
    assert_eq!(r.status, 503);
    assert_eq!(rig.submitted().len(), 7);
}

// ---------------------------------------------------------------- the flow regulator (Rust 2.2.16)

/// The settings of the flow regulator nobody changed.
const REG_DEFAULT: &str = concat!(
    r#"{"enabled":false,"gainPct":60,"deadbandLpm":0.100,"minStep":10,"maxStep":80,"#,
    r#""playCounts":30,"settleS":45,"staleS":180,"parkCounts":75,"topCounts":100}"#
);

#[test]
fn the_settings_of_the_flow_regulator_are_read_patched_saved_and_refused() {
    let rig = Rig::started();
    let st = rig.storage();
    st.load_flow_reg(); // the boot load: nothing stored
    let mut web = rig.web(&st);
    let url = "/api/flow/reg";
    let r = perform(&mut web, get(url));
    assert_eq!(r.status, 200);
    assert_eq!(text(&r), REG_DEFAULT);
    // A patch: the members it names, saved to NVS and answered like the GET.
    let before = st.shared().flow_reg_revision();
    let patch = r#"{"enabled":true,"gainPct":40,"deadbandLpm":0.05}"#;
    let r = perform(&mut web, api_post(url, patch));
    assert_eq!(r.status, 200);
    let patched = concat!(
        r#"{"enabled":true,"gainPct":40,"deadbandLpm":0.050,"minStep":10,"maxStep":80,"#,
        r#""playCounts":30,"settleS":45,"staleS":180,"parkCounts":75,"topCounts":100}"#
    );
    assert_eq!(text(&r), patched);
    assert_eq!(st.shared().flow_reg_revision(), before + 1);
    assert!(st.shared().flow_reg().enabled);
    assert_eq!(rig.dev.nvs.get_blob("vdmrev", "flowreg").len(), 28);
    assert_eq!(text(&perform(&mut web, get(url))), patched);
    // A second patch keeps the members it does not name.
    let r = perform(&mut web, api_post(url, r#"{"staleS":240}"#));
    assert_eq!(r.status, 200);
    assert!(text(&r).starts_with(r#"{"enabled":true,"gainPct":40,"#));
    assert!(text(&r).contains(r#""settleS":45,"staleS":240,"#));
    // Refusals, nothing changed.
    let cases = [
        ("{", "malformed", "malformed JSON"),
        (r#"{"x":1}"#, "invalid", "unknown key"),
        (r#"{"gainPct":9}"#, "out_of_range", "gainPct 10..100"),
        (r#"{"enabled":1}"#, "out_of_range", "enabled true|false"),
        (
            r#"{"settleS":240}"#,
            "out_of_range",
            "staleS above settleS, at most 3600",
        ),
    ];
    for (body, code, detail) in cases {
        let r = perform(&mut web, api_post(url, body));
        assert_eq!(r.status, 400, "{body}");
        assert_eq!(text(&r), error_body(code, detail), "{body}");
    }
    assert_eq!(st.shared().flow_reg_revision(), before + 2);
    assert_eq!(st.shared().flow_reg().stale_s, 240);
    // The request guard of every POST, and the methods of the route.
    let r = perform(&mut web, post(url, r#"{"enabled":false}"#));
    assert_eq!(r.status, 403);
    assert_eq!(text(&r), error_body("header_required", "X-VdMot: 1"));
    let r = perform(&mut web, api_del(url));
    assert_eq!(r.status, 405);
    assert_eq!(text(&r), error_body("method_not_allowed", url));
    assert!(st.shared().flow_reg().enabled);
    // A failed write: 500, the settings as they were.
    rig.dev.nvs.knobs().fail_set.insert("flowreg".to_string());
    let r = perform(&mut web, api_post(url, r#"{"enabled":false}"#));
    assert_eq!(r.status, 500);
    assert_eq!(
        text(&r),
        error_body("nvs", "flow regulator settings not saved")
    );
    assert!(st.shared().flow_reg().enabled);
    assert_eq!(st.shared().flow_reg_revision(), before + 2);
    // Paths next to it are no routes.
    for path in [
        "/api/flow/reg/",
        "/api/flow/regs",
        "/api/flow",
        "/api/flow/reg/x",
    ] {
        let r = perform(&mut web, get(path));
        assert_eq!(r.status, 404, "{path}");
        assert_eq!(text(&r), error_body("not_found", path), "{path}");
    }
}

/// The rule of a camera topic, the detail of its refusals.
const TOPIC_RULE: &str = "topic at most 95 bytes, no wildcard, no escape";

#[test]
fn the_camera_topic_of_a_valve_is_read_set_removed_and_refused() {
    let rig = Rig::started();
    let st = rig.storage();
    assert!(st.load_camera_topics()); // the boot load: nothing stored
    let mut web = rig.web(&st);
    let topic_of = |valve: u8| st.shared().with_camera_topics(|t| t.get(valve).to_vec());
    let url = "/api/valves/3/flow/camera";
    let r = perform(&mut web, get(url));
    assert_eq!(r.status, 200);
    assert_eq!(text(&r), r#"{"valve":3,"topic":""}"#);
    // A topic: saved to NVS, answered like the GET, a new revision for the mqtt thread.
    let before = st.shared().camera_revision();
    let r = perform(
        &mut web,
        api_post(url, r#"{"topic":"fm/rotameters/3/flow"}"#),
    );
    assert_eq!(r.status, 200);
    let set = r#"{"valve":3,"topic":"fm/rotameters/3/flow"}"#;
    assert_eq!(text(&r), set);
    assert_eq!(text(&perform(&mut web, get(url))), set);
    assert_eq!(st.shared().camera_revision(), before + 1);
    assert_eq!(topic_of(2), b"fm/rotameters/3/flow");
    assert!(rig.dev.nvs.has("vdmrev", "flowcam"));
    // The other valves keep theirs: none, and the longest topic on the last valve.
    let r = perform(&mut web, get("/api/valves/2/flow/camera"));
    assert_eq!(text(&r), r#"{"valve":2,"topic":""}"#);
    let longest = "t".repeat(95);
    let last = "/api/valves/12/flow/camera";
    let r = perform(
        &mut web,
        api_post(last, &format!(r#"{{"topic":"{longest}"}}"#)),
    );
    assert_eq!(r.status, 200);
    assert_eq!(text(&r), format!(r#"{{"valve":12,"topic":"{longest}"}}"#));
    assert_eq!(topic_of(11), longest.as_bytes());
    assert_eq!(topic_of(2), b"fm/rotameters/3/flow");
    // Refusals, nothing changed: no JSON, an unknown member, a wildcard, an escape, a control
    // byte, no string, no topic at all, 96 bytes.
    let too_long = format!(r#"{{"topic":"{longest}t"}}"#);
    let cases = [
        ("{", "malformed", "malformed JSON"),
        (r#"{"x":1}"#, "invalid", "unknown key"),
        (r#"{"topic":"fm/+/flow"}"#, "out_of_range", TOPIC_RULE),
        (r##"{"topic":"fm/#"}"##, "out_of_range", TOPIC_RULE),
        (r#"{"topic":"fm\"x"}"#, "out_of_range", TOPIC_RULE),
        ("{\"topic\":\"fm\u{1}x\"}", "out_of_range", TOPIC_RULE),
        (r#"{"topic":7}"#, "out_of_range", TOPIC_RULE),
        ("{}", "out_of_range", TOPIC_RULE),
        (too_long.as_str(), "out_of_range", TOPIC_RULE),
    ];
    for (body, code, detail) in cases {
        let r = perform(&mut web, api_post(url, body));
        assert_eq!(r.status, 400, "{body}");
        assert_eq!(text(&r), error_body(code, detail), "{body}");
    }
    assert_eq!(st.shared().camera_revision(), before + 2);
    assert_eq!(topic_of(2), b"fm/rotameters/3/flow");
    // The request guard of every POST, and the methods of the route.
    let r = perform(&mut web, post(url, r#"{"topic":""}"#));
    assert_eq!(r.status, 403);
    assert_eq!(text(&r), error_body("header_required", "X-VdMot: 1"));
    let r = perform(&mut web, api_del(url));
    assert_eq!(r.status, 405);
    assert_eq!(text(&r), error_body("method_not_allowed", url));
    assert_eq!(topic_of(2), b"fm/rotameters/3/flow");
    // A failed write: 500, the topic as it was.
    rig.dev.nvs.knobs().fail_set.insert("flowcam".to_string());
    let r = perform(&mut web, api_post(url, r#"{"topic":"x/y"}"#));
    assert_eq!(r.status, 500);
    assert_eq!(text(&r), error_body("nvs", "camera topic not saved"));
    assert_eq!(topic_of(2), b"fm/rotameters/3/flow");
    rig.dev.nvs.knobs().fail_set.clear();
    // An empty topic takes the camera of the valve away.
    let r = perform(&mut web, api_post(url, r#"{"topic":""}"#));
    assert_eq!(r.status, 200);
    assert_eq!(text(&r), r#"{"valve":3,"topic":""}"#);
    assert_eq!(topic_of(2), b"");
    assert_eq!(topic_of(11), longest.as_bytes());
    assert_eq!(st.shared().camera_revision(), before + 3);
    // Valves that do not exist and paths next to the route are no routes.
    for path in [
        "/api/valves/0/flow/camera",
        "/api/valves/13/flow/camera",
        "/api/valves/03/flow/camera",
        "/api/valves/3/flow/camera/",
        "/api/valves/3/flow/cameras",
        "/api/valves/3/flow/target/camera",
        "/api/valves/3/camera",
        "/api/valves/camera",
    ] {
        let r = perform(&mut web, get(path));
        assert_eq!(r.status, 404, "{path}");
        assert_eq!(text(&r), error_body("not_found", path), "{path}");
    }
    // The topics and the settings are not in the document of the valves.
    let t = text(&perform(&mut web, get("/api/valves")));
    assert_eq!(count_of(&t, FLOW_OFF), 12);
    assert!(!t.contains("topic") && !t.contains("camera") && !t.contains("gainPct"));
}
