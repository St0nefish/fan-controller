# fan-controller

A config-driven fan controller, shipped as a NixOS module. It maps sensors
(temperatures, and GPU temperature and power) to fan duty through per-input curves and drives the
host's fan backend (Framework EC, hwmon pwm, IPMI, or monitor-only). A controller failure always
ends in the firmware's own automatic fan control.

Status: **first implementation, not yet deployed.** It has only been run as a read-only `probe`
(on an RTX 5090 workstation and an ASUS X570-E desktop). No fan, EC, BMC or pwm setting has been written by it anywhere; every write
path is tested against a fake sysfs tree and a mock command runner. First target is the ASUS X570-E desktop
(monitor-only), then the Framework Desktop, then the Supermicro H12 IPMI machine. The first fan write on any host needs the owner
physically present.

- [`docs/design.md`](docs/design.md): architecture, backends, GPU model, config schema, safety
  design, metrics, ASUS X570-E notes, rollout plan, decisions and open decisions.
- [`examples/`](examples/): NixOS configs for the ASUS X570-E (nct6798), Framework Desktop, Supermicro H12 (IPMI) and an AMD/NVIDIA GPU sensor
  block.

## Usage

```sh
fan-controller probe [--json] [--ipmi] [--framework-tool]   # read-only inventory
fan-controller check-config --config fc.toml [--resolve]    # validate; --resolve reads each sensor once
fan-controller run --config fc.toml                         # poll loop in the configured mode
fan-controller restore --config fc.toml                     # hand all fans back to firmware auto
```

Modes: `monitor` (default; reads and exports metrics, never writes), `dry-run` (also computes and
exports the duty it would set, never writes), `control` (writes). `restore` is idempotent and a
no-op outside `control`.

### NixOS

Add this repo as a flake input (from your NixOS configuration flake), then:

```nix
imports = [ inputs.fan-controller.nixosModules.default ];
services.fanControllerHomelab = {
  enable = true;
  mode = "monitor";
  sensors.cpu = { type = "hwmon"; chip = "k10temp"; label = "Tctl"; };
};
```

The module renders the TOML from typed options, runs `fan-controller check-config` on it at build
time (with a build-platform binary, so cross builds work), and runs the controller as a hardened `Type=notify` unit with `WatchdogSec` and an
`ExecStopPost` restore. Metrics go to `/var/lib/node_exporter/textfile/fan-controller.prom`.
NVIDIA GPUs are read through NVML (`libnvidia-ml.so.1`, then
`/run/opengl-driver/lib/libnvidia-ml.so.1`), falling back to `nvidia-smi`; AMD GPUs through
amdgpu hwmon sysfs. lm_sensors is installed for diagnostics (`lmSensors = false` to skip).

## Development

```sh
nix develop                     # cargo, clippy, rustfmt, lm_sensors
cargo fmt && cargo clippy -- -D warnings && cargo test
nix build                       # package (runs cargo test)
nix flake check                 # package (cargo test), clippy, formatting, every example through the module
```
