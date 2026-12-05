> This fork ships **VdMot Revamped** (unofficial), firmware in Rust since 2.2.0 — see [docs/revamped/README.md](docs/revamped/README.md) and [docs/rust/README.md](docs/rust/README.md)

## VdMot Revamped: this fork

VdMot Revamped is an unofficial firmware for the VdMot Controller: the ESP32 (WT32-ETH01) and the
STM32 BlackPill (F401, F411), in Rust since 2.2.0. It is a fork of VdMot_Controller by Lenti84 and
SurfGargano. The upstream project does not support it.

**Status: finished.** The fork does what one installation needs, the author's own, and is not
developed further. Fork it and change what you need.

- **Download:** the
  [latest release](https://github.com/hubertciebiada/VdMot_Controller/releases/latest),
  2.2.15-revamped. The branch `revamped-rust` holds 2.2.16-revamped, which has no release
  ([docs/rust/CHANGES.md](docs/rust/CHANGES.md)).
- **Install, update, way back:** [docs/rust/INSTALL.md](docs/rust/INSTALL.md)

### How it differs from the upstream firmware

The comparison is with the upstream release 1.4.12.

**It regulates no room temperature.** The controller takes a position in % for each valve and
reads the 1-Wire temperatures. The regulator has to run outside it: Home Assistant, ioBroker, FHEM.

Missing here:

| The upstream has | VdMot Revamped |
|---|---|
| a PI controller per valve: the modes heating, cooling, manual and park, linked valves, the Control page, the Home Assistant `climate` entity | none, in no version of VdMot Revamped. The import of the 1.4.x settings reports a PI controller that was in use and does not take it over. The upstream ESP firmware with its PI controller is kept in `software_esp32` |
| the window logic | none |
| messages by Pushover and e-mail | none |
| a login of the web UI | none |
| °F | °C only |
| a scan for WiFi networks | none, the SSID is typed |
| WiFi in WPA3-only and OWE networks | not joined since 2.2.16. By its configuration the station joins WPA2 networks, and WPA2/WPA3 mixed ones as WPA2 |
| the MQTT topics and Home Assistant entities of the PI controller and of the window logic | neither published nor subscribed. The rest of the legacy topic tree is kept ([docs/revamped/MQTT.md](docs/revamped/MQTT.md)) |
| the HTTP paths of 1.4.x | `/valves`, `/temps`, `/volts` and `/setvalve` are kept. 27 others answer 410 with the path that replaces them; the API lives under `/api` ([docs/revamped/API.md](docs/revamped/API.md)) |
| RS485, Modbus and CAN in the source, switched off in its build | not part of VdMot Revamped |

Added here:

- A failsafe on the STM, on after the update: 60 minutes without a live regulator take every valve
  to 50 %, also with a dead ESP. Both numbers are settings.
- Targets and calibrations survive restarts.
- A new dashboard with an event log, diagnostics and an export and import of the settings.
- A trial of every new ESP image with a way back, and a checked STM flash from the dashboard.
- A wider Home Assistant discovery (369 entities, without `climate`), and commands on MQTT
  (`cmd/*`).
- Valve targets in l/min from a measured flow curve per loop, and since 2.2.16 a regulator that
  corrects a valve by the reading of its rotameter, which a camera publishes on MQTT. Both are off
  by default and made for one installation: the camera is a separate device that is not in this
  repository, the motion rules hold for normally closed valve inserts only, and the targets
  (0 or 0.5 to 2.5 l/min) follow the scale of one rotameter model.

Not tested: the WiFi of 2.2.16 on hardware. The controllers it runs on use Ethernet.

The way from the original 1.4.x leads through the C++ image 2.1.7-revamped
([docs/rust/INSTALL.md §6](docs/rust/INSTALL.md#6-from-the-original-firmware-14x)). The way back
leads through it too: from Rust to C++ 2.1.7
([§3.6](docs/rust/INSTALL.md#36-back-to-c-217)), from there to 1.4.x
([docs/revamped/INSTALL.md §5](docs/revamped/INSTALL.md#5-rollback-and-downgrade)).

The rest of this page is the description of the upstream project. It holds for the hardware; notes
mark what differs in VdMot Revamped.

# VdMot_Controller
This is a controller for HmIP-VdMot actuators.

It controls up to 12 HmIP-VdMot actuators or other DC motor valves and is based on custom hardware/software.

It's an alternative to the original HmIP-FALMOT-C12 hardware.
My intention was to create a cheap solution to operate my 18 valves (floor heating + radiators).
I wanted a pure offline system (no cloud connection) and to be free of the constraint to use further components like CCU2/CCU3.

**Hardware for VdMot_Controller is available via mail. Please write to vdmot@storbecknet.de. **

![-](./hardware/c2-sample_pcb_soldered.jpg "C2 sample PCB with soldered components")

## Features:
- controls up to 12 HmIP-VdMot actuators or other DC motor valves
- learns valve movement by counting motor revolutions based on Back EMF
  - so positioning accuracy should be (very) good
- valve current is evaluated and can be monitored
- interfaces
  - actual: MQTT, JSON
  - optional: MODBUS-RTU via RS485, CAN via external MCP2515 (not built in VdMot Revamped)
- integrated 1-wire master
  - a lot of additional temperature sensors like DS18B20 could be connected
  - sensor values can be linked to a valve for combined data evaluation
  - usefull for hydraulic balancing ("Hydraulischer Abgleich")
  
## Status
- b-sample hardware is working
- c-sample hardware is working
- c2-sample hardware finished and working
- valve learning, opening and closing is working
- connection to [FHEM](https://fhem.de/) or [IOBroker] established via MQTT
- read and set values via JSON
- first productive test passed
- tests of 2 different actuators done, see [system/actuators.md](./system/actuators.md)
- one wire sensors working
  - sensors can be coupled to a valve
  - therefore the sensor adresses are stored and assigned at startup
- eeprom working
- STM32 can be flashed by ESP32 via WebUI without additional hardware
- simple test of RS485 interface with modbus-rtu master sucessfully performed
- simple test of CAN interface via MCP2515 sucessfully performed
- replaced relay with fet transistors

## Hardware
- find description of hardware here [hardware/hardware.md](./hardware/hardware.md)

## Software
For details please see [software.md](./software.md) (upstream firmware; VdMot Revamped is in Rust, see above)
- written in C / C++
- uses great arduino libraries
- developed using PlatformIO
- STM32 BlackPill
  - controls the valves / dc-motors
    - endstop by real current measurement
    - counting motor revolutions by back-EMF
    - state detection
  - controlls 1-wire devices via GPIO
    - optional via DS2482-100 1-wire bus master ic (not built in VdMot Revamped)
  - 
- ESP32 / WT32-ETH01
  - communication with MQTT broker or JSON interface
  - visualize system status
    - valve state
    - temperature sensors
    - optional: integrated control algorithm 
  - OTA software update (of ESP32 and STM32)

Latest Software can be found here :
https://github.com/SurfGargano/VdMot_Controller/releases/latest

That link is the official upstream firmware. VdMot Revamped is not there, its releases are at
https://github.com/hubertciebiada/VdMot_Controller/releases/latest

Hardware can be found here:
**Hardware for VdMot_Controller is available via mail. Please write to vdmot@storbecknet.de. **

## License
This project is licensed under the terms of the GNU General Public License v3.0 license.
