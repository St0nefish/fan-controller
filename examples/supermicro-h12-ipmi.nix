# Supermicro H12SSL-NT (AST2500 BMC), EPYC 7302P, 2x Radeon AI PRO R9700
# (blower), 10 HDDs. Translates the legacy Python IPMI fan script this was
# derived from: zone 0 dynamic 45-90C ->
# 35-100%, zone 1 (PCIe/HBA fan) fixed 65%, 3C hysteresis, 95C emergency 100%,
# Lower Critical lowered to 100 RPM, BMC latch read-back every ~60 s, gradual
# ramp-down from 100%. GPU temp and power are first-class curve inputs instead
# of the old "include GPU only when struggling" rule.
# UNVERIFIED: the IPMI raw commands on this BMC from this code, the hwmon names
# (drivetemp needs the drivetemp module; bnxt_en NIC temp), all PCI addresses
# and device paths below (placeholders). devicePath values are PCI addresses,
# never SCSI host/target or nvmeN numbers (probe order). Disks behind one
# controller share its PCI address; a stable per-disk selector is OPEN
# (docs/design.md), so each HDD input here names a different controller.
{
  services.fanControllerHomelab = {
    enable = true;
    mode = "monitor";
    pollInterval = 10;
    backend = {
      type = "ipmi";
      ipmi = {
        profile = "supermicro-h12";
        lowerCriticalRpm = 100;   # every BMC fan sensor, as the legacy script did
        verifyEvery = 6;          # polls
        floor = 35;
      };
    };

    sensors = {
      cpu = { type = "hwmon"; chip = "k10temp"; label = "Tctl"; };
      hdd_a = { type = "hwmon"; chip = "drivetemp"; channel = "temp1"; devicePath = "0000:01:00.0"; };
      hdd_b = { type = "hwmon"; chip = "drivetemp"; channel = "temp1"; devicePath = "0000:02:00.0"; };
      nic = { type = "hwmon"; chip = "bnxt_en"; channel = "temp1"; devicePath = "0000:41:00.0"; overrideAbove = 95; };
      gpu0_junction = { type = "amdgpu"; metric = "junction"; pciBusId = "0000:c1:00.0"; overrideAbove = 105; };
      gpu1_junction = { type = "amdgpu"; metric = "junction"; pciBusId = "0000:81:00.0"; overrideAbove = 105; };
      gpu0_power = { type = "amdgpu"; metric = "power"; pciBusId = "0000:c1:00.0"; };
      gpu1_power = { type = "amdgpu"; metric = "power"; pciBusId = "0000:81:00.0"; };
    };

    fans = {
      zone0 = { zone = 0; rpmSensors = [ "FAN1" "FAN2" "FAN4" "FAN5" ]; };
      zone1 = { zone = 1; rpmSensors = [ "FANA" ]; };
    };

    curves = {
      cpu = { points = [ { at = 45; duty = 35; } { at = 90; duty = 100; } ]; hysteresis = 3; };
      hdd = { points = [ { at = 35; duty = 35; } { at = 45; duty = 60; } { at = 50; duty = 100; } ]; hysteresis = 2; };
      nic = { points = [ { at = 70; duty = 35; } { at = 85; duty = 100; } ]; hysteresis = 3; };
      gpu_junction = { points = [ { at = 75; duty = 35; } { at = 95; duty = 100; } ]; hysteresis = 3; };
      gpu_power = { unit = "watts"; points = [ { at = 150; duty = 35; } { at = 300; duty = 80; } ]; };
      fixed65 = { points = [ { at = 0; duty = 65; } ]; };
    };

    groups = {
      system = {
        fans = [ "zone0" ];
        curve = "cpu";
        inputs = [
          { sensor = "cpu"; }
          { sensor = "hdd_a"; curve = "hdd"; }
          { sensor = "hdd_b"; curve = "hdd"; }
          { sensor = "nic"; curve = "nic"; }
          { sensor = "gpu0_junction"; curve = "gpu_junction"; }
          { sensor = "gpu1_junction"; curve = "gpu_junction"; }
          { sensor = "gpu0_power"; curve = "gpu_power"; }
          { sensor = "gpu1_power"; curve = "gpu_power"; }
        ];
        minDuty = 35;
        maxStepPerPoll = 20;   # ramp-down from initialDuty 100: 80, 60, 40, ...
      };
      pcie = {
        fans = [ "zone1" ];
        inputs = [ { sensor = "cpu"; curve = "fixed65"; } ];
        minDuty = 65;
      };
    };

    safety = {
      maxTempOverride = { temp = 95; duty = 100; };
      sensorLoss = { staleAfter = 30; action = "duty:100"; };
    };
  };
}
