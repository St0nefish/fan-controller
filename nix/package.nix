{ lib, rustPlatform }:

let
  cargoToml = lib.importTOML ../Cargo.toml;
in
rustPlatform.buildRustPackage {
  pname = "fan-controller";
  version = cargoToml.package.version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../src
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;

  # `cargo test` runs in checkPhase. All write-path tests use a tempdir fake
  # sysfs and a mock command runner; nothing touches real hardware.
  doCheck = true;

  # NVML is dlopen()ed at runtime, not linked: the binary tries
  # `libnvidia-ml.so.1` on the loader path, then
  # /run/opengl-driver/lib/libnvidia-ml.so.1 (where NixOS's hardware.graphics
  # links the driver's libraries), and falls back to nvidia-smi.

  meta = {
    description = "Config-driven fan controller that fails safe to firmware automatic fan control";
    license = lib.licenses.mit;
    platforms = lib.platforms.linux;
    mainProgram = "fan-controller";
  };
}
