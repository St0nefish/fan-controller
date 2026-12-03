# Framework Desktop (AMD Strix Halo), 3 EC fans, EC duty floor 20%,
# no EC watchdog. Phase 1 is monitor-only; the group below is what dry-run will
# evaluate. EC fan index -> header mapping is OPEN (needs a supervised write).
# UNVERIFIED: framework_tool output formats (RPM is parsed from --thermal), the
# hwmon labels below (from the design's sensor list, not a fresh probe), and
# that amdgpu power1 on an APU is package power.
{
  services.fanControllerHomelab = {
    enable = true;
    mode = "monitor";
    backend.type = "framework-ec";

    sensors = {
      apu = { type = "hwmon"; chip = "k10temp"; label = "Tctl"; };
      apu_gfx = { type = "amdgpu"; metric = "edge"; gpuIndex = 0; };
      apu_power = { type = "amdgpu"; metric = "power"; gpuIndex = 0; };
      nvme = { type = "hwmon"; chip = "nvme"; label = "Composite"; };
      # NIC die temperature, if a reader exposes it as a file (path is a placeholder):
      # nic = { type = "file"; path = "/run/x550-temp"; scale = 0.001; };
    };

    fans = {
      ec0 = { index = 0; };
      ec1 = { index = 1; };
      ec2 = { index = 2; };
    };

    curves = {
      apu = { points = [ { at = 50; duty = 20; } { at = 70; duty = 45; } { at = 90; duty = 100; } ]; hysteresis = 3; };
      nvme = { points = [ { at = 45; duty = 20; } { at = 70; duty = 60; } ]; hysteresis = 2; };
      apu_power = { unit = "watts"; points = [ { at = 40; duty = 20; } { at = 120; duty = 70; } ]; };
    };

    groups.chassis = {
      fans = [ "ec0" "ec1" "ec2" ];
      curve = "apu";
      inputs = [
        { sensor = "apu"; }
        { sensor = "apu_gfx"; }
        { sensor = "apu_power"; curve = "apu_power"; }
        { sensor = "nvme"; curve = "nvme"; }
      ];
      minDuty = 20;
      maxStepPerPoll = 5;
    };

    safety.sensorLoss = { staleAfter = 15; action = "auto"; };
  };
}
