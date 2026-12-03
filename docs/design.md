# Fan controller design

This
file is the single home of the design.

Status (2026-12-03): first implementation written (Rust crate, Nix flake, NixOS module). It has
run only as `fan-controller probe` (read-only) on an RTX 5090 workstation and an ASUS X570-E desktop. **No fan, EC, BMC or pwm file
has been written by it on any host.** Every write path is tested only against a tempdir fake
sysfs and a mock command runner.

## Goal and non-goals

Goals:

- One controller, configured declaratively per host, that maps sensors (temperatures and GPU
  power) to fan duty through curves and drives whichever fan backend the host has.
- Delivered as a NixOS module following common NixOS module conventions (`services.<name>Homelab`-style
  options, `mkEnableOption`, systemd unit, config rendered from options). The module is exposed
  from this repo's flake and imported from your NixOS configuration flake as a flake input.
- Safe by construction: any controller failure ends in the firmware's own automatic fan control,
  never a fixed manual duty.
- Observable: fan RPM, sensor values, chosen duty and controller health are exported as metrics.

Non-goals:

- Replacing firmware fan control on hosts where it is adequate.
- Overclocking, power limits or any non-fan EC feature.
- GPU fan control. GPUs keep their own fan control; GPU temperature and power are inputs for case
  fans only.
- Fan control inside containers. A legacy Ubuntu script may exist on the Supermicro machine until its cutover (see
  Open decisions); the `ipmi` backend is the path that would replace it.

## Target machines and priority

1. **ASUS X570-E desktop** (priority 1): ASUS ROG STRIX X570-E GAMING (BIOS 3604), Ryzen, RTX 3080 Ti, NixOS,
   kernel 6.18.64. Phase 1 is monitor-only; see the ASUS X570-E section.
2. **Framework Desktop**: Framework Desktop, `framework-ec` backend.
3. **Supermicro H12SSL-NT machine**: Supermicro H12SSL-NT, `ipmi` backend, replaces the legacy Python script.

## Architecture as built

A single Rust binary (`fan-controller`, plus a library crate for tests) with a plain poll loop;
no async runtime. Modules (all under `src/`):

| Module | Role |
|---|---|
| `config` | TOML schema (camelCase keys, unknown keys rejected), defaults, `Config::validate` |
| `curve` | `Curve` (piecewise linear), `Ewma`, `Hysteresis` |
| `control` | `Engine`: sensor state, staleness, per-group decisions; pure, time passed in |
| `sensors` | `SensorReader`: hwmon, file, nvidia, amdgpu |
| `nvidia` | NVML (primary) and `nvidia-smi` CSV (fallback) snapshots, GPU selection |
| `sysfs` | hwmon chip and amdgpu card discovery under a configurable root |
| `backend` | `FanReader`/`TachReader` (read), `FanWriter` (write), `ControlToken`, `WritableBackend`; `hwmon_pwm`, `ipmi`, `framework_ec` writers |
| `daemon` | `Daemon::poll`, `run` (signals, lock, sd_notify), `restore` |
| `metrics` | Prometheus textfile, atomic rename |
| `probe` | read-only inventory |
| `runner` | `CommandRunner` trait, `SystemRunner` (hard time bound, bounded output), `MockRunner` |

Subcommands: `run --config`, `probe [--json] [--ipmi] [--framework-tool] [--no-nvidia]`,
`restore --config` (the `ExecStopPost` step), `check-config --config [--resolve]`.

### Backend abstraction

The four operations are split by capability:

- `FanReader` (`list_fans`, `read_rpm`) is available in every mode. `TachReader` reads a fan's RPM
  from a hwmon `fanN_input` if the fan has `chip` + `tach`, else from the backend
  (`ipmitool sensor get`, `framework_tool --thermal`).
- `FanWriter` (`take`, `set_duty`, `set_auto`) is reachable only through `WritableBackend`, whose
  only constructor `WritableBackend::open` consumes a `ControlToken`. `ControlToken::for_mode`
  returns `None` for `monitor` and `dry-run`, and the writer types' constructors are private to
  the `backend` module tree. Monitor and dry-run therefore hold `Actuator::ReadOnly` and have no
  value that can write. Tests (`daemon::tests::dry_run_never_writes_hwmon`,
  `daemon::tests::monitor_and_dry_run_never_call_ipmi_writes`) check it end to end.
- `WritableBackend` enforces the backend floor, takes control on first write, and on `Drop`
  (including a panic unwind) hands every configured fan back to firmware auto. It treats a fan it
  has not written yet as "unknown" (a previous run may have left it manual), so a group with no
  duty hands its fans back once even if this process never took them. `Daemon::new` refuses a
  writable backend unless the config's mode is `control`
  (`daemon::tests::writable_actuator_outside_control_is_refused`).
- `WritableBackend::release_all` (shutdown, drop, `restore`) sends the backend's global hand-back
  form once first (IPMI Optimal; bare `framework_tool --autofanctrl`), per-fan forms only if that
  is missing or fails, and starts no new command after a 20 s budget (`RELEASE_BUDGET`).

| Backend | Mechanism | Write path | Notes |
|---|---|---|---|
| `framework-ec` | `framework_tool` | `--fansetduty <id> <pct>`; `--autofanctrl <id>`, falling back to bare `--autofanctrl`; `release_all` sends the bare form first | Floor 20% (configurable upward only); duty rewritten every poll (no EC watchdog) |
| `hwmon-pwm` | hwmon `pwmN`, `pwmN_enable` (chip resolved by name and device path on every call) | record original `pwmN_enable`, set 1, write pwm 0-255; `set_auto` restores the recorded value | Original saved to `<stateDir>/hwmon-pwm-original.json` before any write, keyed by chip name, device path (without `hwmonN`) and pwm channel, so `restore` in a fresh process can use it; an unparseable state file fails the takeover rather than being overwritten. With no recorded original, `set_auto` writes the fan's `autoEnable` only if the channel is manual now (a stop that never took a fan leaves the BIOS mode alone). `autoEnable` is required for grouped fans and may not be 1; nothing is ever "restored" to 1. Two fans resolving to one pwm are refused at startup. Re-takes manual if the mode flips under it. |
| `ipmi` | `ipmitool` | per-board profile; default `supermicro-h12`: Full mode `raw 0x30 0x45 0x01 0x01`, zone duty `raw 0x30 0x70 0x66 0x01 <zone> <pct>`, Optimal `raw 0x30 0x45 0x01 0x02` | Every command overridable. Optional `lowerCriticalRpm` (`sensor thresh <s> lcr <v>`) on every BMC fan sensor (`sdr type Fan`) plus all configured `rpmSensors`, as the legacy script did. Every `verifyEvery` polls reads back every commanded zone; on a >5-point mismatch cycles Optimal -> Full and re-applies (BMC failsafe latch recovery). Fan mode is board-global: if any group goes to auto all do, and a failed write or read-back stops that poll's writes and hands every group back. |
| `none` | read-only | none | Tach reads only |

Framework facts (from the framework-system `EXAMPLES.md`): `--fansetduty` takes 0-100 and
optionally a fan ID first; `--fansetrpm` is limited by the EC fan table maximum; `--autofanctrl`
returns to automatic control, optionally per fan. `framework_tool --thermal` is documented to
print fan speed and is the RPM read path; the parser takes every `<label>: <n> RPM` line in order
and maps EC fan index N to the Nth line, which is unverified.

Framework Desktop specifics:

- Three fan channels; EC duty floor is 20%.
- The hwmon `cros_ec` device exposes no pwm, so `hwmon-pwm` cannot drive these fans.
- There is no firmware watchdog: if the controller dies after a manual duty is set, the EC keeps
  that duty indefinitely. `ExecStopPost` restore is the guard.
- The module packages `framework_tool` (`pkgs.framework-tool`) explicitly.

### GPU model

GPU temperature and power are first-class curve inputs for case fans. Each input of a group has
its own curve (in its own unit), and the group's duty is the maximum over inputs. This replaces
the legacy script's rule of including the GPU only when its own fan was above 50% or it was above 75 C.

- **NVIDIA**: NVML, loaded at runtime with `dlopen` through the `nvml-wrapper` crate (temperature,
  power in mW, utilisation, fan percent). The library is tried as `libnvidia-ml.so.1` on the
  loader path, then `/run/opengl-driver/lib/libnvidia-ml.so.1` (where NixOS links the driver's
  libraries); `nvidia.nvmlLibrary` overrides it. If NVML cannot initialise and `nvidia.source` is
  `auto`, the controller falls back to one
  `nvidia-smi --query-gpu=index,pci.bus_id,uuid,temperature.gpu,power.draw,utilization.gpu,fan.speed,name --format=csv,noheader,nounits`
  per poll. Seen working: NVML on an RTX 5090 workstation (non-NixOS); the `nvidia-smi` fallback on the ASUS X570-E desktop
  (the static test binary copied there cannot dlopen). NVML from the Nix-built binary on a NixOS
  host has not been run yet.
- **AMD**: amdgpu hwmon sysfs only, the same source lm_sensors reads; no `rocm-smi`. Cards are
  found under `/sys/class/drm/card*/device/hwmon/hwmon*/` with `name` = `amdgpu`. `edge`,
  `junction`, `mem` match `tempN_label` and fall back to temp1/temp2/temp3; `power` reads
  `power1_average`, else `power1_input` (microwatts). Seen on an AMD iGPU (labels `edge`, `PPT`;
  only `power1_input`). Not yet seen on a discrete card.
- Multiple GPUs of mixed vendor: every GPU sensor selects its card by `pciBusId` (preferred),
  NVIDIA `uuid`, amdgpu `devicePath`, or `gpuIndex` (unstable, discouraged). the ASUS X570-E desktop may gain an
  RX 7900 XTX next to the 3080 Ti; the Supermicro machine has two R9700s.
- Watts sensors have no default max-temp override; `overrideAbove` can set one.

### Sensor matching

hwmon chips are matched by `name` plus an optional `devicePath` substring of the resolved sysfs
path, never by `hwmonN` (assigned at probe time; it differs between boots). Two chips with the
same name and no `devicePath` is an error that lists the candidates. Channels are matched by exact
`tempN_label`/`powerN_label`, or by an explicit `channel` for unlabelled chips. Resolved paths are
cached as canonical `/sys/devices/...` paths (never through the `/sys/class/hwmon/hwmonN` or
`drm/cardN` symlinks) and re-resolved after a read error. When a device goes away its canonical
path goes with it, so a reused `hwmonN` index cannot feed another device's value
(`sensors::tests::cached_path_does_not_follow_a_reused_hwmon_index`). For `devicePath` use a
PCI address (from `fan-controller probe`), never `nvmeN` or SCSI host/target numbers, which are
probe order.

Plausible range: every sensor has `validMin`/`validMax` (defaults: celsius -20..125, watts
0..2000). A reading outside it, like a non-finite one, is a read error: it never feeds a curve or
the override, counts in `sensor_errors_total`, and makes the sensor stale after `staleAfter`. This
catches unconnected inputs (asusec `T_Sensor` reads -40 C on the ASUS X570-E desktop and -63 C on the RTX 5090 workstation) and floating
Super I/O inputs at the 127/-128 rails.

## Config schema

The NixOS module's options mirror the TOML one to one (camelCase, nulls dropped):

```nix
services.fanControllerHomelab = {
  enable = true;
  mode = "monitor";            # "monitor" | "dry-run" | "control"
  pollInterval = 5;            # seconds
  smoothing.alpha = 0.3;       # EWMA weight of the newest sample
  backend.type = "none";       # "none" | "hwmon-pwm" | "ipmi" | "framework-ec"
  sensors.cpu = { type = "hwmon"; chip = "k10temp"; label = "Tctl"; };
  sensors.gpu_power = { type = "nvidia"; metric = "power"; pciBusId = "0000:0a:00.0"; };
  sensors.rx_hot = { type = "amdgpu"; metric = "junction"; pciBusId = "0000:0c:00.0"; };
  sensors.nic = { type = "file"; path = "/run/nic-temp"; scale = 0.001; };
  fans.front = { chip = "nct6798"; pwm = 2; tach = 2; autoEnable = 5; };
  curves.cpu = { points = [ { at = 40; duty = 30; } { at = 80; duty = 100; } ]; hysteresis = 3; };
  curves.gpu_w = { unit = "watts"; points = [ { at = 100; duty = 30; } { at = 350; duty = 100; } ]; };
  groups.case = {
    fans = [ "front" ];
    curve = "cpu";                                 # default curve
    inputs = [ { sensor = "cpu"; } { sensor = "gpu_power"; curve = "gpu_w"; } ];
    minDuty = 30; maxDuty = 100;
    maxStepPerPoll = 10;                           # down
    maxStepUpPerPoll = null;                       # up: unlimited
    initialDuty = null;                            # takeover ramps down from maxDuty
  };
  safety = {
    maxTempOverride = { temp = 90; duty = 100; };
    sensorLoss = { staleAfter = 15; action = "auto"; };   # or "duty:70"
    failSafe = "auto";                                    # the only accepted value
  };
  nvidia = { source = "auto"; nvmlLibrary = null; };
  metrics = { enable = true; textfileDir = "/var/lib/node_exporter/textfile"; };
};
```

(The chip name, pwm channel and `autoEnable` above are illustrative, not facts about any machine.) Full
examples: `examples/asus-x570-nct6798.nix`, `examples/framework-desktop.nix`,
`examples/supermicro-h12-ipmi.nix`,
`examples/amdgpu-sensors.nix`.

Semantics (as implemented in `control::Engine`):

- Each input is EWMA-smoothed (`smoothing.alpha`, per-sensor `alpha`), passed through its
  curve's `Hysteresis` (a rise applies at once; a fall only once the input is `hysteresis` below
  the value that raised it), then through its curve. The group's target is the max over inputs.
- Clamp to `max(minDuty, backend floor)`..`maxDuty`. Then rate limit from the last commanded
  duty: down by at most `maxStepPerPoll`, up by at most `maxStepUpPerPoll` if set. On takeover the
  previous duty is `initialDuty` (default `maxDuty`), which reproduces the legacy script's gradual ramp-down
  from 100%.
- Max-temp override: any fresh sensor whose raw (unsmoothed) value exceeds its threshold forces
  every group to at least the override duty, bypassing the up-limit and `maxDuty`. The
  sensor-loss `duty:N` likewise bypasses the up-limit.
- Sensor loss: a sensor with no valid reading for `staleAfter` seconds is failed. If an input of a
  group is failed, the group takes the `sensorLoss.action`: `auto` (firmware control for that
  group) or `duty:N` (at least N, and at least the healthy inputs' curve output). If every sensor
  is failed, all groups go to firmware auto. On recovery the EWMA is reseeded.
- Start state: until each input of a group has a valid reading the group stays on firmware auto
  (`not_ready`); an input that never reads becomes a sensor loss after `staleAfter`.
- Validation (`Config::validate`, run on the rendered file at build time by `check-config`; the
  module's assertions are a subset with clearer messages, not a mirror): unknown
  sensor/curve/fan references, curves not strictly increasing in `at` or decreasing in duty,
  curve unit not matching the sensor unit, `minDuty` below the backend floor, a fan in two groups
  or listed twice, two fans that may drive the same actuator (for hwmon-pwm a missing
  `devicePath` matches any, and two that contain one another overlap), sensor or fan fields that
  do not apply to the sensor type or backend, non-finite numbers anywhere (TOML allows
  `nan`/`inf`), `validMin` not below `validMax`, `control` with backend `none`,
  `dry-run`/`control` without groups, hwmon-pwm grouped fans without `autoEnable`, and
  `autoEnable = 1`.

## Safety design

- **Fail-safe to firmware auto control.** Clean exit and SIGTERM/SIGINT call `set_auto` for every
  configured fan (`Daemon::shutdown`); `WritableBackend`'s `Drop` does the same on a panic. The
  unit's `ExecStopPost` runs `fan-controller restore`, a fresh process independent of controller
  state, after crashes, `SIGKILL` and watchdog timeouts. `restore` is idempotent and a no-op in
  monitor and dry-run.
- **Backend errors.** A failed write hands that group back to firmware auto (for IPMI every group,
  and no further writes that poll) and counts a backend error and a failsafe activation; failed
  hand-backs are counted too. After 3 consecutive polls with a failed write, writes pause and
  every group stays on firmware auto for 60 s, doubling on each further failure up to 1 h
  (`fan_controller_backend_suspended`); a poll that writes successfully resets it. This avoids a
  restart loop that would cycle the fans (and the IPMI mode) on a persistent fault.
- **Heartbeat.** `Type=notify`, `READY=1` after the first poll in which every hand-back to
  firmware auto succeeded, `WATCHDOG=1` after every such poll, `WatchdogSec` (default 30 s,
  asserted at least twice `pollInterval`). The ping is withheld only when a fan could not be
  confirmed on firmware auto, so systemd kills the controller and `ExecStopPost` retries the
  restore from a fresh process; a failed duty write whose hand-back succeeded does not restart it.
  Duty is rewritten on every poll in control mode (the EC has no watchdog).
- **Bounded commands.** `SystemRunner` drains stdout/stderr on threads (capped at 1 MiB each),
  kills a command after 10 s and never blocks on reaping it (a child stuck in uninterruptible
  sleep is left to a reaper thread). The poll is therefore bounded by the sum of its commands'
  timeouts, not by one timeout; the watchdog is the backstop. `restore` starts no command after
  20 s, inside `TimeoutStopSec = 45`. The systemd docs do not say whether `ExecStopPost` is bounded
  by `TimeoutStopSec`, so the budget does not rely on it.
- **Single writer.** Control mode takes an exclusive lock on `<stateDir>/control.lock` and refuses
  to start if another instance holds it. Other fan tools (fancontrol, BIOS Q-Fan) are not
  detected.
- **Modes.** `monitor` never calls a write operation (see Backend abstraction for how that is
  structural). `dry-run` computes and exports the duty it would set. `control` writes.
- **Systemd hardening.** `ProtectSystem=strict`, `ProtectHome`, `PrivateTmp`, `PrivateNetwork`,
  `NoNewPrivileges`, empty capability bounding set (`CAP_SYS_RAWIO` for framework-ec, an
  unverified need), `DevicePolicy=closed` with `DeviceAllow` limited to `char-nvidia` (major 195:
  every GPU node and `nvidiactl`; the group name checked in `/proc/devices` on an RTX 5090 workstation, driver
  620.70), `char-ipmidev` (the name `ipmi_devintf` registers, checked in the module) or
  `/dev/cros_ec` (a misc device, so a path rule) as needed. systemd resolves device groups when
  the unit starts and drops unresolvable ones (systemd.resource-control(5), `DeviceAllow=`), so
  the unit `Wants`/`After` `modprobe@` for the providing modules (`nvidia`; `ipmi_si`,
  `ipmi_devintf`; `cros_ec_lpcs`, `cros_ec_chardev`). Not yet run under systemd on a real host.
  `ReadWritePaths` for the textfile directory is `-`-prefixed (a missing directory does not fail
  the unit), and
  `ProtectKernelTunables` (read-only `/sys`) in every case except control mode on hwmon-pwm, so
  monitor and dry-run cannot write sysfs even through a bug. Runs as root because sysfs pwm files
  and `/dev/ipmi0` are root-owned.

## Observability

- Prometheus textfile (`fan-controller.prom`, temp file + rename) in the directory a Prometheus
  textfile collector reads (default `/var/lib/node_exporter/textfile/*.prom`; e.g. node_exporter's
  textfile collector or telegraf's file input).
- Metrics (`fan_controller_` prefix): `mode{mode,backend}`, `last_poll_timestamp_seconds`,
  `sensor_value`, `sensor_smoothed_value`, `sensor_stale`, `sensor_age_seconds`,
  `sensor_errors_total` (`sensor_value` and `sensor_smoothed_value` are omitted while the sensor
  is stale), `fan_rpm{fan,tach}`, `fan_duty_percent{fan,group,applied}` (dry-run
  exports `applied="false"`), `group_state{group,state}`, `group_firmware_auto`,
  `override_active`, `failsafe_activations_total`, `backend_errors_total`, `backend_suspended`,
  `backend_recoveries_total`.
- Alerts (not yet written): controller down (poll timestamp older than a few polls), sensor stale,
  override active, fan RPM zero while duty is non-zero, failsafe activations increasing. Delivery
  goes through your alerting stack (e.g. Alertmanager).

## ASUS X570-E desktop

The owner-verified read-only probe (2026-12-03) and the controller's own `probe`, run read-only
on a machine of this type the same day (before nct6775 was loaded), agree:

- hwmon: `k10temp` (Tctl, Tccd1), `nvme` (Composite, Sensor 1, Sensor 2), `asusec` (temps
  Chipset, CPU, Motherboard, T_Sensor (reads -40 C, no thermistor: rejected by the
  default valid range); one fan tach labelled Chipset; CPU current and core
  voltage; no VRM temperature on this board), `asus` (eeepc-wmi, no channels), `iwlwifi_1`
  (unreadable). No amdgpu card. GPU: RTX 3080 Ti at `0000:0a:00.0`. No radiators.
- **nct6775 is now loaded** (via the host NixOS configuration). Owner-verified with `modprobe`: it binds
  cleanly through ASUS WMI as `nct6798` without `acpi_enforce_resources=lax` and exposes six pwm
  channels. pwm1-3 are populated (fan1-3 at about 750/900/1100 RPM at BIOS duty 127/150/127);
  pwm4-6 read 0 RPM and are treated as unpopulated; every `pwmN_enable` is 5 (BIOS Smart Fan),
  the value the hwmon-pwm backend records at takeover and restores.
- Each populated channel drives one splitter: **intake** (3 front fans), **exhaust** (1 rear),
  **cpu** (2 on the cooler). Which pwmN is which is **unknown** until the identification below.
- The nct6798 temperature inputs (AUXTIN etc.) are unlabelled and unidentified and are not used.
- `examples/asus-x570-nct6798.nix` is monitor-only with groups `intake` = max(GPU temp, GPU power, CPU Tctl),
  `exhaust` = the same GPU inputs plus the hottest chassis temperature (NVMe, asusec Chipset),
  `cpu` = k10temp Tctl. Its pwm channel numbers are placeholders.
- The module installs lm_sensors (`sensors`, `sensors-detect`) as an optional diagnostics package
  (`lmSensors`, default on). The controller itself reads hwmon sysfs directly and never parses
  `sensors` output.

### Identifying the channels

Owner present, by hand, never by an agent; the controller service stopped or in monitor mode. For
each N in 1..3 in turn: note `pwmN_enable` (expected 5), set `pwmN_enable` to 1 and `pwmN` to a
clearly different duty for a few seconds, watch which fan group (intake, exhaust, cpu) responds
and which `fanN_input` moves, then write the noted value back to `pwmN_enable` and confirm the
fans return to BIOS behaviour. Record the mapping, replace the placeholders in the host config,
then go to dry-run. A guarded, owner-run `identify` subcommand that does exactly this (one
channel, short timeout, unconditional restore) is a possible follow-up; it is not implemented.

## Rollout plan

1. **ASUS X570-E desktop monitor-only.** Deploy the `examples/asus-x570-nct6798.nix` shape; confirm metrics in your metrics stack and
   the controller-down alert.
2. **ASUS X570-E channel identification** (owner present, see above), then **dry-run** against observed
   thermals, then **supervised control**: the first write with the owner present, including
   `SIGKILL` of the process to prove the `ExecStopPost` restore returns `pwmN_enable` to 5.
3. **Framework Desktop**: monitor (confirm the `framework_tool` RPM read path), dry-run, supervised control
   (fan index to header mapping, `--autofanctrl` restore, `SIGKILL` test).
4. **Supermicro H12SSL-NT machine**: monitor and dry-run next to the legacy script, compare duty; cutover timing is open.

## Sources and review status

- framework-system README: <https://github.com/FrameworkComputer/framework-system> (does not
  document the fan commands).
- framework-system examples (fan commands quoted above):
  <https://raw.githubusercontent.com/FrameworkComputer/framework-system/main/EXAMPLES.md>
- Framework Desktop facts (3 fans, 20% floor, no watchdog, `cros_ec` without pwm, temperature sources) were
  supplied by the owner's prior verification.
- The legacy Python IPMI fan script this was derived from (script body read for
  this implementation: IPMI raw commands, the `lcr` threshold syntax, Optimal/Full cycling,
  read-back every 6 polls, gradual ramp-down, 95 C emergency, 3 C hysteresis) and
  BMC fan-control notes. The script on the host itself was
  not read.
- ASUS X570-E desktop: owner-verified read-only probe, 2026-12-03, plus `fan-controller probe` run read-only on
  a machine of this type (static binary in `/tmp`, removed after).
- nct6775 on the ASUS X570-E desktop: loaded via the host NixOS configuration; binding through WMI, six pwm channels, RPMs and
  `pwm_enable` = 5 verified by the owner. The ASUS WMI board table entry was found by a source read
  of mainline v6.18 `nct6775-platform.c`.
- Unverified: `framework_tool` output formats and the per-fan `--autofanctrl <id>` form; IPMI raw
  commands as issued by this code on any board; hwmon names on the Supermicro machine (`drivetemp`, `bnxt_en`) and
  every PCI address or device path in `examples/supermicro-h12-ipmi.nix`; the Framework Desktop hwmon labels in
  `examples/framework-desktop.nix`; amdgpu on a discrete card; the `DeviceAllow` rules and `modprobe@`
  ordering under systemd on a real host, and whether framework_tool needs `CAP_SYS_RAWIO`;
  `ipmitool sdr type Fan` output on the Supermicro BMC; whether systemd keeps `RuntimeDirectory` until
  `ExecStopPost` has run (the per-fan `autoEnable` covers the case where it does not).
- NVIDIA recovery paths (re-opening NVML after errors, per-device failure handling) are tested
  only with fakes.

## Decisions

- DECIDED 2026-11-10: a standalone repo (this one), with the NixOS module exposed from its flake
  and imported by a NixOS configuration flake as a flake input.
- DECIDED 2026-12-03: implementation in Rust (single binary plus library crate, plain poll loop, no
  async runtime), packaged with a Nix flake (`packages.default` via `buildRustPackage` on the
  committed `Cargo.lock`, `checks`, `devShells.default`, `nixosModules.default`).
- DECIDED 2026-12-03: the ASUS X570-E desktop is in scope and priority 1, then the Framework Desktop, then the Supermicro H12SSL-NT machine.
- DECIDED 2026-12-03: GPU temperature and power are first-class curve inputs for case fans
  (per-input curves, group duty = max). This replaces the legacy script's "include GPU only when struggling".
- DECIDED 2026-12-03: GPU sensing is NVML (dlopen via `nvml-wrapper`) on NVIDIA, with the
  `nvidia-smi` CSV query as fallback only when NVML fails to initialise; amdgpu hwmon sysfs on AMD
  with no `rocm-smi` dependency; multiple GPUs of mixed vendor are supported, selected by PCI
  address.
- DECIDED 2026-12-03: the daemon reads motherboard / Super I/O sensors from hwmon sysfs directly,
  never from `sensors` output; lm_sensors ships in the module only as an optional diagnostics
  package. Extra packages may be added to the module's closure as needed.
- DECIDED 2026-12-03: sensors are matched by hwmon `name` plus label / device-path substring,
  never by `hwmonN`.
- Implementation choices made 2026-12-03 without owner review (open to change): TOML keys are
  camelCase so the module renders options without renaming; the module validates the rendered
  file at build time with `check-config`; default `sensorLoss.action` is `auto`; the max-temp
  override applies to every group; monitor and dry-run run with `/sys` read-only; the hwmon-pwm
  original `pwmN_enable` is persisted under `/run/fan-controller`; no `identify` subcommand yet
  (channel identification is a documented manual procedure).
- Implementation choices made 2026-12-03 in the review fix pass, without owner review (open to
  change): after 3 consecutive polls with a failed write, writes pause with backoff (60 s doubling
  to 1 h) while the fans stay on firmware auto, and the watchdog is withheld only when a hand-back
  fails (previously every failed write withheld it, which restart-looped on a persistent fault);
  `release_all` has a 20 s budget and `TimeoutStopSec` is 45 s; NVIDIA sources are re-opened
  after 3 failed snapshots and NVML is retried every 60 polls after an `auto` fallback; the
  module runs `check-config` with a build-platform binary (`checkPackage`).

## Open decisions

- OPEN: which nct6798 pwm channel on the ASUS X570-E desktop drives intake, exhaust and cpu. Needs the
  owner-present identification; the example config's channel numbers are placeholders.
- OPEN (unverified risks of control on the ASUS X570-E desktop): pwm writes go through the BIOS-mediated ASUS WMI
  interface and may fight Q-Fan; coexistence of `asus-ec-sensors` and `nct6775` under writes is
  unverified; whether pwm writes through WMI take effect at all is unverified.
- OPEN: whether the Supermicro machine is migrated to this controller before or after its NixOS cutover.
  Undecided.
- OPEN: which EC fan index maps to which physical header on the Framework Desktop. This cannot be determined
  without a fan write, so the first write must be done with the owner present.
- OPEN: whether the IPMI `supermicro-h12` command set and the H12SSL thresholds behave as the
  legacy script did when issued by this controller; to be checked in supervised control on the Supermicro machine.
- OPEN: the default sensor valid ranges (celsius -20..125, watts 0..2000). Chosen to reject the
  unconnected and floating readings seen so far; a real sensor above 125 C would be treated as a
  read error (sensor loss) rather than triggering the override. Owner review wanted; per-sensor
  `validMin`/`validMax` override them.
- OPEN: a stable per-disk selector for `drivetemp` disks behind one controller (they share its
  PCI address, and SCSI host/target numbers are probe order). `examples/supermicro-h12-ipmi.nix` uses one PCI
  address per HDD input as a placeholder.
