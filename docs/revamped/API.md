# VdMot Revamped: HTTP API

The dashboard uses this JSON API; scripts can use it too. Base URL
`http://<device>/`, port 80. Source of truth:
`software_esp32_rust/core/src/json_api.rs` (routes, documents),
`web_guard.rs` (request guard), `legacy_http.rs` (legacy aliases) and
`software_esp32_rust/glue/src/web_server.rs` (handlers). Event codes: DESIGN.md section 13.

## Security

Every request to `/api/*` and to the legacy aliases passes a guard before
anything else (static files and `410` answers are not checked). The first
failing check answers:

| Check | Rule | Answer |
|---|---|---|
| Host | absent is fine. Port and a trailing `.` are ignored. An IPv4 must be the address the request came in on, the device's IP, or an IPv4 listed in `web.allowedHosts`; a name must be the device's host name (`<name>` or `<name>.local`, case-insensitive; the device announces no mDNS name, so they work when a local DNS serves them) or a name listed in `web.allowedHosts`. IPv6 literals fail | `403 host_not_allowed`, detail `<host>: use <device IP> or add the name to web.allowedHosts` |
| Origin | absent is fine; `null` fails; `http(s)://<host>` must pass the Host rule | `403 origin_not_allowed` |
| X-VdMot | every POST and DELETE on `/api/*` (uploads included) needs the header `X-VdMot: 1`. Not needed for GET/HEAD and for `POST /setvalve` | `403 header_required` |
| Content-Type | a POST with a body that is not an upload must be `application/json`; uploads must be `multipart/form-data` | `415 unsupported_media_type` |

The rules block DNS rebinding and cross-site requests from a browser: a web
page cannot set `X-VdMot` without a CORS preflight, which the device never
grants. Refusals are logged (`request_refused`, at most once per kind per
minute).

`web.allowedHosts` (Settings → Web): up to 4 host names or IPv4 addresses,
comma-separated, for names under which the device is reached besides its own
host name (e.g. a router DNS name `vdmot.fritz.box`).

Scripts and Home Assistant `rest_command`s must send the header, e.g.
```yaml
rest_command:
  vdmot_target:
    url: "http://192.168.1.51/api/valves/{{ valve }}/target"
    method: POST
    headers:
      X-VdMot: "1"
    content_type: "application/json"
    payload: '{"target": {{ target }}}'
```

## No login

There is no login (the web login went in 2.1.0): every endpoint answers
without credentials, and an `Authorization` header is ignored. Keep the device
in a network that only trusted clients reach; the guard above still keeps web
pages of other sites out.

## Conventions

- Request bodies are JSON objects, at most 8 KB (`413 too_large` otherwise).
  Unknown keys are rejected where a handler lists its keys.
- `{n}` = valve number 1..12. Paths have no trailing `/`.
- Errors: `{"error":"<code>","detail":"<text>"}`.
- Actions that go to the STM answer `202 {"result":"queued"}`; the effect shows
  up in later reads and in the event log.
- Targets are JSON numbers 0..100; a fraction is rounded half up (`43.5` ->
  44); a value below 0 or above 100 (also `100.4`), a string or a bool is
  `400 out_of_range`.

Error codes:

| Status | error | When |
|---|---|---|
| 400 | `bad_request`, `invalid` (detail = key path), `out_of_range`, `unknown_key`, `confirm_required`, `invalid_image`, `bad_path`, `bad_name` | invalid request |
| 403 | `host_not_allowed`, `origin_not_allowed`, `header_required` | guard |
| 403 | `protected` | file that cannot be deleted |
| 404 | `not_found` | unknown path, image, file, profile, import report |
| 405 | `method_not_allowed` | wrong method |
| 409 | `inactive` | target for an inactive valve |
| 409 | `unsupported` | needs STM protocol 2 |
| 409 | `stm_unsupported` | STM below 1.4.0 (every STM action except target, reset and flash), or stop / safe mode below protocol 3 |
| 409 | `flashing`, `busy`, `restarting`, `validating`, `idle` | STM flash, upload or restart state |
| 409 | `board_mismatch`, `board_required` | STM image for another board revision |
| 409 | `unknown` | motor or breakaway settings not read from the STM yet: send all values |
| 409 | `no_trial` | no network trial running |
| 409 | `disabled`, `separate_required` | MQTT discovery not possible |
| 410 | `gone` | legacy path; detail = the replacement |
| 411 | `length_required` | upload without Content-Length |
| 413 | `too_large` | body or file too large |
| 415 | `unsupported_media_type` | wrong Content-Type |
| 500 | `internal`, `io_error`, `nvs` | device error |
| 503 | `busy` | both response buffers in use (nothing applied); retry. Also when the device has no memory for a request (detail `out of memory`, nothing applied): its working set, a JSON body, the patched copy of a config save |
| 503 | `queue_full` | STM command queue full |
| 503 | `retry` | state changed while answering; retry |
| 503 | `unavailable` | no file system |

## Endpoints

### Status and data

| Method | Path | Response |
|---|---|---|
| GET | `/api/health` | health document (below) |
| GET | `/api/status` | status document (below) |
| GET | `/api/valves` | `{"valves":[...]}`, always 12 entries (below) |
| GET | `/api/valves/{n}/profile` | `{"valve":n,"count":k,"samples":[[count,current_0.1mA],...]}`; `404` when none |
| GET | `/api/sensors` | `{"temps":[...],"volts":[...]}`: per slot `slot`, `name`, `id`, `active`, `onBus`, `temp` (temps, °C incl. offset, null = failed) or `value` (volts, `(raw/100 + offset) × factor`, null = failed), `raw`, `age`, `valve` |
| GET | `/api/events` | query `since` (seq, default 0), `minSeverity` (`debug`/`info`/`warning`/`error`/`critical`), `valve` (1..12), `limit` (1..50, default 50). Response `{"first","last","next","dropped","events":[...]}`; pass `next` as `since` to poll |
| GET | `/api/stm/motor` | `{"motor":{"lowC","highC","startOnPower","noOfMinCount","maxCalReps"},"learnMovements":n,"breakaway":{...}\|null,"known":bool}` |
| GET | `/api/stm/flash` | flasher state (below) |
| GET | `/api/import-report` | legacy import report (below); `404` when there is none |
| GET | `/api/log` | `text/plain`, previous + current log file (the log is flushed first) |

`/api/status`:
- `station` (first member);
- `esp`: `version`, `build`, `uptime`, `resetReason`, `boots`, `heap`
  (`free`, `min`, `largest`), `flash` (`used`, `size`);
- `time`: `valid`, `epoch`, `local`, `lastSync`;
- `net`: `state` (`down`/`ethernet`/`wifi`), `ip`, `mask`, `gw`, `dns`,
  `mac`, `rssi` (dBm on WiFi, else `null`), `hostname`, `trial` (`null` or
  `{"remainS":n}` while a network change is on trial);
- `mqtt`: `state`, `rc`, `reconnects`, `publishFailures`, `clientId`,
  `haStatus` (`unknown`/`online`/`offline`);
- `stm`: `link`, `proto`, `version`, `build`, `hwId`, `chip`, `compatible`,
  `minVersion`, `support` (`unknown`/`ok`/`too_old`), link statistics, `status`
  (`gstat` values; with protocol 3 also `lease`, `leaseRemainS`, `leaseClient`,
  `leaseTimeoutMin`, `failsafeMask`, `safeMode`, `wdgResets`, `uartOre`,
  `uartFe`, `uartNe`, `rxDropped`, `cfgFlags` (names), `cfgEvents`,
  `eepWrites`, `tempAgeS`, `owScanAgeS`, `protectSuspended`), `espRx`
  (`overflow`, `malformed`), `lease` (`null` or `{"mode":"stm|esp","state":"off|running|expired","remainS","timeoutMin","failsafeMask","regulator":"alive|broker_down|ha_offline","regulatorLostS","configSynced","configFailed","configTrusted"}`),
  `learnTime` (STM time trigger in s, or null);
- `calibration`: `active`, `lastScheduled`, `nextSlot`, `next` (local ISO time
  or null);
- `lastEventSeq`;
- `config`: `{"source":"stored|imported|defaults|defaults_after_error|backup","repairs":<mask>,"newerSchema":bool}`;
- `importReport`: true while a legacy import report is stored.

`/api/health` (for monitors; the OTA self-check uses it too):
```json
{"ok":true,"version":"2.1.0-revamped","uptime":1234,
 "heap":{"free":142336,"min":118420,"largest":90100,"minLargest":65536},
 "tasks":[{"name":"stm","stack":6656,"minFree":2100},{"name":"app","stack":7168,"minFree":3200}],
 "net":{"ip":true,"reachable":true,"proven":true,"pingArmed":true,"evidence":"ping","evidenceAgeS":12,"ifaceRestarts":0,"trial":null},
 "ota":null,
 "log":{"persist":true,"backlog":3,"flushes":12,"lastFlushAgeS":40,"lost":0,"failures":0}}
```
`ota` while a new ESP image waits for validation:
`{"stmRequired":bool,"checks":{"net":b,"http":b,"stm":b},"healthyForS":n,"remainS":n}`
(`remainS` = time left before the rollback).

Valve entry (`/api/valves`):
```json
{"idx":1,"name":"Room 1","active":true,"known":true,"state":1,"stateKey":"idle",
 "calibrating":false,"pos":15,"target":15,"targetSource":"mqtt","sync":"synced","stmTarget":15,
 "meanCur":16,"moves":3937,"oc":408,"cc":445,"dc":37,"cr":0,"health":[],"age":3,
 "sensors":[{"sensor":1,"slot":1,"name":"Room 1","temp":20.9}],
 "ext":{"calState":0,"calEarlyStop":false,"calLastFailed":false,"earlyStops":0,"cmdRejected":0,
        "lastMove":{"dir":"open","req":408,"cnt":395,"stop":"endstop","peak":29.9,"ms":15784},"moveSeq":1,
        "coastOpen":12,"coastClose":9,
        "v3":{"flags":["calRestored"],"fault":"none","drive":15,"retryS":0,"retries":0}},
 "failsafe":{"state":"off","pct":50},
 "calibrationEnd":"2026-09-23T03:12:40",
 "flow":{"enabled":false,"state":"off","counts":null,"targetCounts":0,"lpm":null,"targetLpm":null,"ms":null,"peak":null}}
```
- `target` / `stmTarget`: null while unknown.
- `targetSource`: `none`, `stm`, `web`, `mqtt`, `restored` (from RTC/NVS after
  a restart), `assembly`.
- `sync` (target delivery): `unknown`, `synced`, `pending`, `await_ack`,
  `await_verify`, `failed`.
- `health`: `blocked`, `failed`, `noValve`, `calibRetries`, `earlyStop`,
  `cmdRejected`, `stale`, `targetUnconfirmed`, `tempFailed`, `failsafe`,
  `strokeShort` (a calibration stroke close to minCounts).
- `sensors`: `sensor` 1 or 2 (temp1/temp2: the supply and the return of the
  valve's heating loop), `slot` = config slot, `temp` null when failed.
- `ext` is null with a protocol 1 STM; `ext.v3` is null below protocol 3
  (flag and fault names: PROTOCOL_V2.md). `lastMove.peak` is in mA here (MQTT
  uses 0.1 mA).
- `ext.coastOpen` / `ext.coastClose`: the coast the STM learned for an opening
  and a closing step, in motor pulses (the unit of `oc`/`cc`; `gvlvy` fields 26
  and 27). The STM shortens partial closing moves by `coastClose`. 0 = not
  learned since the STM started; `coastOpen` is always 0 since STM 2.2.5 (the
  opening coast is not learned); null while the STM does not report it (below
  STM 2.2.4).
- `failsafe.state`: `off`, `lease` (regulator silent), `blocked`; `pct` null =
  hold.
- `calibrationEnd`: end of the last calibration seen since the ESP booted, or
  null.
- `flow` (Rust 2.2.8, the flow layer below): `enabled`; `state` `off`,
  `unsupported` (STM below 2.2.8), `unknown` (no position: a positioning
  follows when the valve is free), `positioning`, `held`, `failed` (tried again
  after 5, 10, 20 min, then every 60 min, or at once with a new target); `counts`
  the believed position in motor pulses above the closed end stop (0 = closed),
  null while it is not known. Since Rust 2.2.16 it is counted on from every move
  and no move to an end stop checks it; `targetCounts` the pulses of the current
  or last positioning; `lpm` (Rust 2.2.16) the flow the camera reads on the
  rotameter of the loop, null without a reading (none yet, the last one older
  than `staleS`, a frame without a number); while the float stands past the
  scale `"over":true` takes the place of `lpm`. Up to 2.2.15 `lpm` was the flow
  of the curve at the held position, which the controller does not measure;
  `targetLpm` the target in l/min while the layer runs, null for a target in %;
  `ms` and `peak` (mA) of the last move of a positioning, null before the first.
  With the layer enabled, `pos` is the believed position in % of `strokeCounts`
  (0 while unknown), `target` the target in % of the stroke, and `stmTarget` the
  STM's own target, which is the layer's `fallbackPct`. `state` and `targetLpm`
  also go out on the MQTT topic `valves/<V>/flow` (MQTT.md).

Flasher state (`GET /api/stm/flash`): `phase`, `status` (legacy code),
`percent`, `bytesDone`, `bytesTotal`, `bootloaderVersion`, `attempt`,
`error` (`{"code","phase","addr"}` or null), `startedMs`, `finishedMs`, `image`
(`name`, `size`, `crc32`, `version`, `hw`), `appVersion`, `board`
(`ok`/`untagged`/`mismatch`/`board_required`), `boardHw` (board of this
controller), `manualReset` (blank mode done: remove BOOT0, then reset the
STM), `baud`, `pending` (the flash waits for the STM EEPROM).

Import report (`GET /api/import-report`), written once by the legacy import:
```json
{"imported":57,"rejected":2,"ignored":14,"firstRejected":"valvesCfg/valves.5.name",
 "piValves":3,"windowValves":1,"dropped":["pi","window","messenger","ds18Timeout"],
 "legacyFailsafe":{"enabled":true,"timeoutMin":120,"pct":10},
 "rootTopic":"VdMotFBH",
 "renamed":[{"kind":"valve","n":3,"name":"Bad_WC","topic":"Bad/WC"}],
 "syslogDebug":true,"voltsBlob448":false}
```
`legacyFailsafe` shows the legacy MQTT timeout of PI valves; it is **not**
imported (the new failsafe starts with 60 min / 50 %).

### Valve actions

| Method | Path | Body | Response |
|---|---|---|---|
| POST | `/api/valves/{n}/target` | `{"target":0..100}` | `202 {"valve":n,"target":t}` (t rounded); `409 inactive` |
| POST | `/api/valves/{n}/stop` | – | 202; stops the valve where it is (STM 2.1) |
| POST | `/api/valves/stop` | – | 202; stops every valve (STM 2.1) |
| POST | `/api/valves/{n}/calibrate` | – | 202 |
| POST | `/api/valves/{n}/assembly` | – | 202 (fully open, target 100 until the next target; excluded from the failsafe) |
| POST | `/api/valves/{n}/service-move` | `{"dir":"open"\|"close","counts":1..10000,"maxmA":5..60}` | 202; `409 unsupported` on a protocol 1 STM |
| POST | `/api/valves/{n}/sensors` | `{"slot1":0..34,"slot2":0..34}` (0 = none; the slot must hold a sensor id) | 202 |
| POST | `/api/valves/{n}/profile` | – | 202, reads a fresh profile (protocol 2+) |
| POST | `/api/valves/calibrate` | – | 202, all valves |
| POST | `/api/valves/assembly` | – | 202, all valves |
| POST | `/api/valves/detect` | – | 202, valve detection |
| POST | `/api/sensors/scan` | – | 202, 1-Wire bus scan |
| POST | `/api/stm/safe-mode/leave` | – | 202 (STM 2.1) |
| GET | `/api/valves/{n}/flow` | – | `{"valve":n,"config":{...},"flow":{...},"refDelta":null,"curveCut":false}` (Rust 2.2.8, below; `curveCut` Rust 2.2.15; `refDelta` always null since Rust 2.2.16) |
| POST | `/api/valves/{n}/flow` | a patch of the config members (below) | 200 with the document of the GET; `400 malformed` / `invalid` (unknown key) / `out_of_range` with the rule as the detail, nothing changed; `500 nvs` `flow config not saved` (the write failed) or `stored flow config unreadable` (NVS `flow` is there but could not be read, event 124 `flow_config_unreadable`: the save would put the defaults over the other valves) |
| POST | `/api/valves/{n}/flow/counts` | `{"counts":0..10000}` | 202; moves the valve to that believed position (pulses above the closed end stop, 0 = closed) with one move from where it stands (Rust 2.2.16; before, from the reference end stop), outside the dead band and the interval; the regulator leaves the valve there until its next target; `409 flow_off` / `409 unsupported` while the layer does not run on the valve |
| GET | `/api/flow/reg` | – | the settings of the flow regulator (Rust 2.2.16, below): `{"enabled":false,"gainPct":60,"deadbandLpm":0.100,"minStep":10,"maxStep":80,"playCounts":30,"settleS":45,"staleS":180,"parkCounts":75,"topCounts":100}` |
| POST | `/api/flow/reg` | a patch of those members | 200 with the document of the GET; `400 malformed` / `invalid` (unknown key) / `out_of_range` with the rule as the detail, nothing changed; `500 nvs` `flow regulator settings not saved` |
| GET | `/api/valves/{n}/flow/camera` | – | `{"valve":n,"topic":"..."}` (Rust 2.2.16): the MQTT topic on which the camera publishes the flow of the loop of the valve; empty without a camera |
| POST | `/api/valves/{n}/flow/camera` | `{"topic":"..."}` (empty: none) | 200 with the document of the GET; `400 malformed` / `invalid` (unknown key) / `out_of_range` (longer than 95 bytes, a wildcard `+` or `#`, a JSON escape), nothing changed; `500 nvs` `camera topic not saved` |
| POST | `/api/valves/{n}/flow/target` | `{"lpm":2.5}`: 0, which closes the valve, or 0.5 to 2.5 in steps of 0.1 (Rust 2.2.16; any plain decimal from 0 before), at most three decimals | 202 `{"valve":n,"lpm":2.512,"target":46,"clipped":false}`: what the curve gives at the position of the target and that position in % of the stroke; above `qmax` the flow is clipped (Rust 2.2.10, below); `409 flow_off` / `409 unsupported` while the layer does not run on the valve; `400 out_of_range` `lpm 0 or 0.5..2.5 in steps of 0.1`, `malformed`, `invalid` (another key); then the refusals of a target (`409 inactive`, `503 queue_full`) |
| POST | `/api/valves/{n}/brake` | `{"maxMs":0..100,"gapMs":0..100,"mult":0..10}` (both times 0 = off; `mult` optional, sent to the STM only when above 0; `maxMs` above 0 needs `gapMs` or `mult`) | the STM's answer to `sbrak` (STM 2.2.9, plug braking at the end of a counted move; RAM only): `200 {"valve":n,"result":"ok"}`, `400 stm_rejected` with the error code, `504 stm_timeout` after 3 s without an answer. Refused without sending: `400 out_of_range` for a value outside the ranges, `400 invalid` for `maxMs` above 0 with neither `gapMs` nor `mult` (a brake by time alone drives the stopped motor backwards), `409 stm_unsupported` below protocol 3 and below STM 2.2.9 (`STM 2.2.9 required`, also while the STM version is unknown). The server serves nothing else while it waits (Rust 2.2.8) |

Calibrate, assembly, service move and profile are accepted for inactive valves
too. Stop and safe mode answer `409 stm_unsupported` below protocol 3. While the
failsafe is active, a target is stored and applied once the regulator is back;
to open a valve at once use assembly or change its failsafe position.

#### Flow layer (Rust 2.2.8, STM 2.2.8)

A valve with a measured curve takes its target as a percentage of its whole
stroke, or as a flow in l/min through the curve. 0 % is closed, 100 % the open
end stop, and t % is round(t x `strokeCounts` / 100) pulses above the closed end
stop, on every path that sets or shows a target (this API, MQTT, Home
Assistant). The ESP positions the valve itself with service moves and asks the
STM to keep the position (`skeep`); the STM's own target of the valve is
`fallbackPct`, the position it drives to when the hold is lost (STM reset, lease
failsafe, calibration).

Since Rust 2.2.16 the layer makes no move to an end stop. Every move is a number
of pulses from where the valve is believed to stand, and with a camera on the
manifold the valve is regulated on the flow the camera reads (the flow regulator
below). `GET /api/valves/{n}/flow` returns the stored configuration and the
`flow` block of the valve entry:
```json
{"valve":1,
 "config":{"enabled":true,"qmax":2.400,"refmA":34,"openmA":30,"fallbackPct":15,
           "minIntervalS":60,"deadbandLpm":0.050,"offset":0,"gain":1.000,
           "refSide":"open","strokeCounts":4150,"preClose":false,
           "liftCounts":0,"floorCounts":565,
           "points":[[540,0.000],[650,0.200],[770,1.000],[980,2.000],[1070,2.400]]},
 "flow":{"enabled":true,"state":"held","counts":770,"targetCounts":770,"lpm":0.950,
         "targetLpm":1.000,"ms":5390,"peak":12.3},
 "refDelta":null,"curveCut":false}
```
- `refDelta` is always null (Rust 2.2.16): it was a measure of the openings to
  the end stop, which no longer happen.
- `enabled` (default false: nothing changes for the valve); `qmax` 0.01..20
  l/min, the highest flow a target in l/min asks for; `refmA` and `openmA` 5..60
  mA, the current limits of the closing and the opening moves;
  `fallbackPct` 0..100, the STM target while the layer runs: a % of the STM's
  own scale (`stgtp`), not of `strokeCounts`; `minIntervalS` 0..3600 (default
  60), the least time between two positionings of the valve to a new target;
  `deadbandLpm` 0..5, a target in l/min closer than this to the one the valve
  serves is not applied; `offset` -10000..10000 pulses and `gain` 0.1..10: the
  curve counts are multiplied by `gain` and then `offset` is added (the
  correction of the verification tool; a target in % has no part in it);
  `strokeCounts` 0..10000, the counted open stroke of the valve from the closed
  end stop, a constant of the curve that no calibration changes: it is 100 % of
  a target. It is 1..10000 with `refSide` `open` and on an enabled valve:
  without it a % has no position. A stored configuration from before Rust 2.2.11
  that is enabled with 0 comes back disabled; `floorCounts` 0..10000 and below
  `strokeCounts` (default 0): the seat of the insert plus a margin, in corrected
  pulses from the closed end stop. A closed valve stands `parkCounts` below it
  (the regulator settings below), without a floor at 0.
- `refSide`, `preClose` and `liftCounts` are kept, checked and stored as before
  (`refSide` `closed` or `open`, `liftCounts` 0 or 60..1000 with `refSide`
  `open` and a `floorCounts`), and no longer change a move (Rust 2.2.16): they
  described the way from an end stop.
- `points`: 2..32 pairs `[counts, lpm]` (2..16 up to Rust 2.2.14), pulses from
  the closed end stop strictly increasing (the first may be 0, every one at most
  10000), the flow non-decreasing. A flow maps to the first position where the
  curve reaches it (linear between the points, the last point above the last
  flow; Rust 2.2.15: a flow above 0 below the first flow above 0 of the curve is
  the point of that flow, nothing between a point without flow and it), so the
  flow of a point is exactly its counts, then round(offset + gain x counts),
  1..10000. Only the rising part of the curve changes the flow: below its first
  point with a flow the valve is closed wherever it stands, above its last point
  the flow no longer rises.
- Numbers are plain decimals with at most three decimals; `POST` applies the
  members it names (`points` replaces every point) and checks the result;
  the set is stored in NVS (`flow`) and survives restarts; a factory reset drops
  it. The config import/export (`/api/config`) does not carry it. `liftCounts`
  and `floorCounts` are stored in a key of their own (`flowlift`, Rust 2.2.14):
  Rust 2.2.13 reads the rest of the set and leaves them out. Of a curve of more
  than 16 points `flow` holds 16 (the first, the last and 14 evenly spaced by
  index between them) and the key `flowpts` all of them (Rust 2.2.15): an older
  version reads and shows those 16 (DESIGN.md section 9). A save writes `flowpts`
  first, so after a `500` the next `POST`, also one without `points`, saves a
  whole curve: the one the valve had, or the new one where NVS already holds all
  of it. `curveCut` true (Rust 2.2.15): the valve
  keeps 16 points of `flow` that `flowpts` did not vouch for at the last load (a
  bad `flowpts`, a power loss between the two writes, a save of an older version),
  which may be 16 of a longer curve; event 419 `flow_curve_cut` was logged then. A
  `POST` that changes the points clears it. A `POST` without `points` saves those
  16 points as the curve and keeps the mark until the next restart, whose load
  finds `flow` and `flowpts` in step. A curve of exactly 16 points can show it too
  after a failed removal of `flowpts`.
- Where the valve stands (Rust 2.2.16). The layer keeps a believed position in
  pulses above the closed end stop and counts every move on by the pulses the
  STM counted. It takes the position by the first rule that fits: its own count
  while the STM holds or keeps the valve, or has no position of it (`needsRef`:
  the STM moves no such valve), with a move the layer did not make counted on; 0
  when the STM holds the valve where a closing move ended at the closed end
  stop; after a restart of the ESP, while the STM still keeps the valve or has
  no position of it (both restarted, a power loss), where the curve puts the
  target that came back from storage (no move goes out: only the keep, or
  nothing for a valve that is kept); else the STM's own position, its % times
  the pulses the STM makes per % (a hundredth of the opening stroke it
  learned), once the STM has driven the valve to its own target. While the STM
  is still to drive it there the layer waits, 10 min at most. The position of a
  target from storage is where a positioning without a reading left the valve:
  the steps the regulator made since, a target inside the dead band and a
  position of `/flow/counts` are not in it. A calibration ends the count of the
  layer: its strokes move the valve. A valve of which neither the STM nor the
  layer has a position (a calibration that was stopped, a first target after a
  start of the STM without positions) is not moved: its positioning fails after
  10 min with the code -3 (`no position`), and a calibration of the valve gives
  the STM one.
- The scale of the count (Rust 2.2.16). 0 is the closed end stop: the count
  starts there where a closing move ended at it, and the STM's own position
  counts from it. A curve that ran with `refSide` `open` up to 2.2.15 was
  measured from the open end stop, at `strokeCounts` minus the pulses closed
  from it. On such a valve the two scales differ by the opening stroke of the
  valve minus `strokeCounts`, which was tens to a few hundred pulses on the
  valves it was read on, in either direction; how well it repeats is not
  measured. A position by the curve that is counted from the closed end stop is
  off by that much, and the readings of the camera have to correct the flow. A
  valve that stood at a target when 2.2.16 took over keeps its place on the
  curve for as long as the count goes on from move to move.
- A positioning is one service move of the pulses between the believed position
  and the goal, opening at `openmA`, closing at `refmA`, then `skeep`. The curve
  was measured with opening moves, so a valve that goes down stops `playCounts`
  below the position of its target, and one that closed last counts as standing
  that much higher. A target of 0 (l/min or %) takes the valve to its park
  position, `floorCounts` minus `parkCounts`; a valve at or below it stays. The
  moves of different valves run one after the other. A closing move that meets
  the closed end stop leaves the valve at 0 for certain, and it opens from there
  to its target (a step of the regulator: only to a goal above the park
  position). An opening move that meets an end stop is the arrival for a goal at
  or above `strokeCounts` and fails the positioning otherwise; any other stop
  (a stall, a current fault, a timeout) fails it where the pulses left the
  valve, and the retry goes the rest of the way.
- When the STM's target is not `fallbackPct` (the first enable, a new STM
  session, another client, an assembly) the `stgtp` goes first. It ends the hold,
  and the STM drives the valve to `fallbackPct` itself; the layer waits until
  the valve stands there and moves it from that position. After a new STM
  session the layer first waits for the read-back of the STM's target and for
  the next poll of the valve. A valve the STM has no position of gets no
  `stgtp`, whatever the STM's target is: a target makes the STM run such a valve
  to an end stop first, and the layer asks for no such move. The STM's own
  moves to an end stop stay as they are: its calibrations, the lease failsafe of
  a valve without a position, and a target another client sends.
- A new target is applied once `minIntervalS` passed since the last positioning
  to a target (the latest target wins then). A target in l/min must also differ
  from the one the valve serves by `deadbandLpm`. A target of 0 and the first
  positioning after a start are not delayed. The layer waits while the valve
  moves, calibrates, is in assembly, is at its lease failsafe or the STM does
  not answer, and after a loss of the link until the valve was polled again; a
  service move the STM refuses for a pending calibration (`err 3`) is sent again
  when the calibration ended, a busy one (`err 2`) after 3 s.
- `/flow/counts` names the position of the spindle: no play is allowed for, and
  the regulator leaves the valve there until its next target.
- The layer runs only on an STM 2.2.8 or newer (`skeep`); older firmware shows
  `state` `unsupported` and the valve stays in normal mode. After an STM reset
  or a lost keep (the `svcKeep` flag of `gvlvy` gone, another move of the valve)
  the state is `unknown` and the valve is positioned again once it is free.
  Disabling the layer releases the keep (`skeep 0`) and hands the valve back to
  the normal target delivery with its current target.
- `failsafePct` of the config and `sfspo` stay % of the STM's own scale, as
  `fallbackPct`.
- Events 416 `flow_positioned` (a positioning that did not start from a held
  position, and `/flow/counts`), 417 `flow_position_failed` (arg1 the step: 1
  the fallback target, 5 the move, 6 the keep; arg2 the STM's error code, the
  stop reason of the move, -1 no reply, -2 a move that did not end in 120 s, -3
  no position), 418 `flow_hold_lost`, 419 `flow_curve_cut` (Rust 2.2.15, in the
  log only; DESIGN.md section 13).

##### The flow regulator (Rust 2.2.16)

The controller does not measure a flow. A camera on the manifold reads the
rotameter of each loop about once a minute and publishes it on MQTT, retained:
`{"lpm":1.25,"status":"ok",...}`, `status` `over` for a float past the end of
the scale, `bad` or `"lpm":null` for a frame without a number; the other
members are ignored. `POST /api/valves/{n}/flow/camera` names the topic of the
loop of a valve; the ESP subscribes to it on its own MQTT connection, so the
regulator needs MQTT enabled and connected. The topics are stored in NVS
(`flowcam`), the settings in `flowreg`; neither is part of `/api/config`, and a
factory reset drops both.

With `enabled` true, a held valve with a target in l/min (or a closed one) makes
one step per reading that came at least `settleS` after its last move:
- the reading within `deadbandLpm` of the target: no step;
- a flow on the scale: `gainPct` of the pulses the curve gives between the flow
  that was read and the target, at least `minStep` and at most `maxStep`, half
  of it once two steps in a row reversed. The first step to a new target of a
  valve whose loop shows a flow is all of those pulses, at least `minStep`;
- past the scale: down to the position of the target, counted from the top of
  the curve;
- no flow at a target above 0: `maxStep` up per reading, but only while another
  loop of the controller shows a flow, or as the one valve that looks for water
  (the first with such a target) while none does: without water in the manifold
  every loop reads 0 wherever its valve stands;
- a target of 0 with a flow: to the park position at once, from the position
  the curve gives for the flow that was read; with a flow below the first flow
  of the curve `maxStep` down per reading; no flow: no step.

A step that reverses the last move of the valve is longer by `playCounts`. An
opening step ends `topCounts` above the position of `qmax`, where the flow no
longer rises; a valve whose last move ended at the closed end stop closes no
further. A reading older than `staleS` is dropped. A valve at a target in % and
one that `/flow/counts` placed are not regulated. With `enabled` false, without
a topic or without a reading a target is one move by the curve, as described
above.

Settings (`/api/flow/reg`, one set for the valves of the controller): `enabled`
(default false); `gainPct` 10..100 (60); `deadbandLpm` 0..1 (0.100); `minStep`
1..1000 pulses (10) and `maxStep` from `minStep` to 1000 (80); `playCounts`
0..1000 (30); `settleS` 0..600 (45); `staleS` above `settleS`, at most 3600
(180); `parkCounts` 0..1000 (75); `topCounts` 0..1000 (100).

##### A target in l/min (Rust 2.2.10)

`POST /api/valves/{n}/flow/target` keeps the flow itself: at 1 l/min one percent
of the stroke is 0.21..0.44 l/min, so a whole percent is too coarse. `target` of
the valve is the position of that flow in % of the stroke, rounded, as MQTT and
Home Assistant show it, `flow.targetLpm` the flow to 1 ml/min, and the layer
positions on the curve for that flow, so two flows in one whole percent are two
positions. `POST /api/valves/{n}/target` and the MQTT `target/set` end it. It
survives a restart of the STM and of the ESP (the RTC record and NVS `flowtgt`
beside the targets; without a good record the target in % comes back).

A flow above `qmax` is no error: it is clipped to `qmax`, and `clipped` is true.
Between the top of the curve and `qmax` the target is the position of the top of
the curve, `clipped` true as well. A flow above 0 below the first flow above 0 of
the curve has the position of the point of that flow, `clipped` true (Rust
2.2.15; before, it lay between that point and the point before it); 0 still
closes. `lpm` of the answer is the flow of the curve at that position, `target`
the position in % of the stroke. A legacy valve, without the layer, answers
`409 flow_off`. (With R2, Rust 2.2.14 and 2.2.15, a position below `floorCounts`
+ 60 was raised to it; Rust 2.2.16 has no such rule.)

### Configuration

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/config` | – | full config, secrets replaced by `wifiPasswordSet` / `passwordSet` flags |
| POST | `/api/config` | partial config with the same structure, optional `"clearSecrets":true` | 200 with the new config plus `"restartRequired":bool,"netTrial":bool`; `400 {"error":"invalid","detail":"<key path>"}` |
| POST | `/api/config?dryRun=1` | same | 200 `{"restartRequired":bool,"netTrial":bool}`, nothing saved |
| GET | `/api/config/export` | – | config as download `vdmot-config.json`; never with a secret (a `secrets` query parameter is ignored) |
| POST | `/api/stm/motor` | any of `motor` (all five values unless read already), `learnMovements` (0 or 50..65534), `breakaway` `{enable,stepPct 0..100,maxmA 20..60}` (protocol 2+) | 202 |
| POST | `/api/system/network/confirm` | – | 202: keep the network settings on trial; `409 no_trial` |
| POST | `/api/system/network/revert` | – | 202: go back to the previous network settings now; `409 no_trial` |

An empty secret in `POST /api/config` keeps the stored one. The save is
validated first (for example: mode MQTT + HA needs `separate` and no
`germanDecimal`; valve topic segments and their HA ids must be unique). When
`restartRequired` is true the ESP restarts after the response: network
settings that are in use, or a station name that changes the host name. With
`netTrial` the new network settings run on trial: confirm them within 2 min
(dashboard "Keep these settings" or the confirm route), otherwise the ESP goes
back to the old ones. With jumper X20 an ESP restart also resets the STM
(INSTALL.md). MQTT settings reconnect MQTT; the failsafe settings are pushed to
the STM at once.

Keys of removed settings are accepted with any value and ignored, so an
export of an older firmware imports unchanged; they never appear in an export
or in `GET /api/config`: `web.user`, `web.password`, `web.passwordSet`,
`web.protectRead` (the web login, removed in 2.1.0).

New config keys in 2.1: `web.allowedHosts`, `mqtt.rootTopic`, `mqtt.clientId`,
`mqtt.discoveryPrefix`, `failsafe.timeoutMin` (0 = off, or 5..1440, default 60),
`valves.N.failsafePct` (0..100, 255 = hold, default 50), `valves.N.topic`,
`temps.N.topic`, `volts.N.topic` (MQTT topic overrides, MQTT.md). The JSON
`schema` is 2; an ESP 2.0.0 after a downgrade still reads the settings it
knows.

Example:
```sh
curl -X POST http://vdmot/api/config \
  -H 'X-VdMot: 1' -H 'Content-Type: application/json' \
  -d '{"calib":{"dayMask":9,"hour":3,"minute":15}}'
```

### STM firmware

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/stm/images` | – | stored images `[{"name","size","crc32","version","check","hw"}]`; `check` = validation result (`none` = ok, null while not checked yet), `hw` = board marker `C1`/`C2` or null |
| POST | `/api/stm/images` | multipart, one `.bin` file, <= 512 KiB | `201` image info and `evicted`: the image removed to make room or null; `413`; `507` no space, or 3 images and none can be removed; `409` while flashing |
| DELETE | `/api/stm/images/{name}` | – | `204`; `404`; `409` |
| POST | `/api/stm/flash` | `{"image":"<name>","mode":"normal"\|"blank","force":false,"board":"C1"\|"C2"}` | 202; `400 invalid_image` with the validation error; `409 board_mismatch` / `board_required`; `409` busy or restart pending |
| POST | `/api/stm/flash/abort` | – | 202 |
| POST | `/api/stm/reset` | `{"confirm":true}` | 202, pulses the STM reset after the STM stored its EEPROM (at most 10 s) |

Board check: an image with a `VDM-HW:C1`/`C2` marker must match the board of
this controller: the tag of the running STM, else `board`. Blank mode (STM in
its ROM bootloader, BOOT0 held) cannot ask the STM, so `board` is required
there. Images without a marker (1.x, 2.0.0) flash with a warning. `force:true`
overrides the check for the update handshake strings and the board checks.
After a blank-mode flash `manualReset` is true: remove BOOT0, then reset the
STM.

### ESP firmware, files and system

| Method | Path | Body | Response |
|---|---|---|---|
| POST | `/api/ota/esp` | multipart ESP32 application image; optional MD5 as query `md5`, form field `md5`, or header `X-Update-MD5` | `200 {"result":"ok","restart":true}`, restart after 1 s; error with the reason otherwise |
| POST | `/api/system/reboot` | – | 202, ESP restart after 1 s (after the STM stored its EEPROM) |
| POST | `/api/system/factory-reset` | `{"confirm":"factory-reset"}` | 202, erases the new firmware's settings and restarts |
| GET | `/api/files` | – | `{"total":B,"used":B,"truncated":bool,"files":[{"path","size","kind","deletable"}]}` (LittleFS); at most 32 entries (2.1.5: 48), `truncated` when there are more |
| DELETE | `/api/files?path=<path>` | – | `204`; `400 bad_path`; `403 protected`; `404`; `500 io_error` |
| DELETE | `/api/import-report` | – | `204` / `404`: dismisses the import report |
| POST | `/api/mqtt/reconnect` | – | 202 |
| POST | `/api/mqtt/discovery` | `{"action":"publish"\|"delete"\|"republish"}` | 202 (modes MQTT and MQTT + HA); `409 disabled` when MQTT is off; `409 separate_required` for publish/republish without `mqtt.separate` |

Only one upload or STM flash runs at a time; no ESP update is accepted during an
STM flash, and a second ESP update is refused while the running image still
waits for its validation (`GET /api/health` → `ota.remainS`).

```sh
# ESP update from the command line
curl -H 'X-VdMot: 1' -F "file=@VdMot-Revamped_2.1.0-revamped_ESP32-WT32-ETH01.bin" \
  "http://vdmot/api/ota/esp?md5=$(md5sum VdMot-Revamped_2.1.0-revamped_ESP32-WT32-ETH01.bin | cut -d' ' -f1)"
```

## Legacy endpoints

Scripts written for the legacy firmware keep a few endpoints (guarded like the
API; `POST /setvalve` without `X-VdMot`):

| Method | Path | Response |
|---|---|---|
| GET | `/valves` | legacy valve list `{"valves":[{"idx","name","state","pos","meanCur","targetPos","link","moves","oc","cc","dc","cr","tIdxName1","temp1",...,"controlActive":0}]}` (valves with data only) |
| GET | `/temps` | `[{"id","name","temp"}]` of the published temperature slots |
| GET | `/volts` | `[{"id","name","unit","value"}]` of the active voltage slots |
| POST | `/setvalve` | `{"valve":1..12,"value":<number>}` (`Content-Type: application/json`) → `200 {"res":"ok"}` |

The other legacy paths answer `410 {"error":"gone","detail":"<replacement>"}`
for any method: `/netinfo`, `/sysinfo`, `/sysdyninfo`, `/update/identity` →
`/api/status`; `/netconfig`, `/protconfig`, `/valvesconfig`, `/tempsconfig`,
`/voltsconfig`, `/sysconfig`, `/sysLogCfg` → `/api/config`; `/motorconfig` →
`/api/stm/motor`; `/tempsensorsid`, `/voltsensorsid` → `/api/sensors`; `/fsdir` →
`/api/files`; `/fupload` → `/api/stm/images`; `/stmupdate` → dashboard;
`/stmupdstatus`, `/stmdoupdate` → `/api/stm/flash`; `/update` → `/api/ota/esp`;
`/cmd` → the matching `/api` action; `/valvesctrlconfig`, `/msgconfig`,
`/testPO`, `/testEmail`, `/ssidinfo`, `/auth` → removed.

## Development mock

`software_esp32_rust/tools/mock_api.py` serves the dashboard with a
simulated API (standard library only) that follows the firmware, including the
request guard; `tools/test_mock_api.py` checks it.

```sh
python3 software_esp32_rust/tools/mock_api.py --port 8080            # protocol 2 STM
python3 software_esp32_rust/tools/mock_api.py --proto 1              # legacy STM 1.4.x
python3 software_esp32_rust/tools/mock_api.py --proto 3              # STM 2.1: failsafe lease, stop, safe mode
python3 software_esp32_rust/tools/mock_api.py --scenario health,busy,queue,failsafe,safemode,tooold,haoffline
python3 software_esp32_rust/tools/mock_api.py --proto 3 --scenario flow    # the flow layer with made-up curves
python3 software_esp32_rust/tools/mock_api.py --import-report        # a legacy import report
python3 software_esp32_rust/tools/mock_api.py --station 2 --station-name "Dom 1"
```

Scenarios: `health` (stale, unconfirmed target, failed temperature), `busy`
(503 busy), `queue` (every second valve action answers 503 queue_full), `failsafe` (lease expired), `safemode`,
`tooold` (STM below 1.4.0), `haoffline` (HA reports offline), `flow` (protocol 3 only: STM 2.2.12, made-up curves on
the active valves but the last, flow targets, one target in %, one failed positioning).
