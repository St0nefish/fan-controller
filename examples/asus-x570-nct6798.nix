# ASUS ROG STRIX X570-E GAMING, Ryzen (k10temp), RTX 3080 Ti. No radiators.
#
# Monitor-only. nct6775 is loaded (in the host NixOS configuration) and binds through ASUS
# WMI as `nct6798` with six pwm channels. Operator-verified: pwm1-3 are populated
# (fan1-3 at about 750/900/1100 RPM at BIOS duty 127/150/127), pwm4-6 read 0 RPM
# and are treated as unpopulated, and every pwmN_enable is 5 (BIOS Smart Fan),
# which the hwmon-pwm backend records at takeover and restores.
#
# Each populated channel feeds one splitter: intake (3 front fans), exhaust
# (1 rear), cpu (2 on the cooler). WHICH pwmN IS WHICH IS UNKNOWN: the pwm/tach
# numbers on the fans below are PLACEHOLDERS until the operator-present
# identification (docs/design.md, "Identifying the channels"). Do not switch to
# dry-run or control before they are confirmed.
#
# nct6798 temperature inputs (AUXTIN etc.) are unlabelled and unidentified, so
# none are used. asusec on this board exposes Chipset, CPU, Motherboard and
# T_Sensor temps and the chipset fan tach; no VRM temperature.
{
  services.fanControllerHomelab = {
    enable = true;
    mode = "monitor";
    backend.type = "hwmon-pwm";

    sensors = {
      cpu_tctl = { type = "hwmon"; chip = "k10temp"; label = "Tctl"; };
      cpu_ccd1 = { type = "hwmon"; chip = "k10temp"; label = "Tccd1"; };
      chipset = { type = "hwmon"; chip = "asusec"; label = "Chipset"; };
      motherboard = { type = "hwmon"; chip = "asusec"; label = "Motherboard"; };
      # One NVMe drive: no devicePath needed (two matching chips is an error,
      # never a silent pick). With a second drive, set devicePath to the
      # controller's PCI address from `fan-controller probe` (e.g.
      # "0000:01:00.0"), never nvmeN, which is probe order.
      nvme = { type = "hwmon"; chip = "nvme"; label = "Composite"; };
      gpu_temp = { type = "nvidia"; metric = "temperature"; pciBusId = "0000:0a:00.0"; };
      gpu_power = { type = "nvidia"; metric = "power"; pciBusId = "0000:0a:00.0"; };
    };

    fans = {
      # PLACEHOLDER channel numbers: the mapping is unknown until identified.
      intake = { chip = "nct6798"; pwm = 1; tach = 1; autoEnable = 5; };
      exhaust = { chip = "nct6798"; pwm = 2; tach = 2; autoEnable = 5; };
      cpu = { chip = "nct6798"; pwm = 3; tach = 3; autoEnable = 5; };
      chipset_fan = { chip = "asusec"; tach = 1; };   # tach only, never written
    };

    # Starting curves for dry-run; tune against observed thermals.
    curves = {
      cpu = { points = [ { at = 50; duty = 30; } { at = 70; duty = 55; } { at = 85; duty = 100; } ]; hysteresis = 3; };
      gpu_temp = { points = [ { at = 50; duty = 30; } { at = 75; duty = 70; } { at = 83; duty = 100; } ]; hysteresis = 3; };
      gpu_power = { unit = "watts"; points = [ { at = 100; duty = 30; } { at = 250; duty = 60; } { at = 350; duty = 100; } ]; };
      chassis = { points = [ { at = 45; duty = 30; } { at = 60; duty = 60; } { at = 70; duty = 100; } ]; hysteresis = 2; };
    };

    groups = {
      # max(GPU temp, GPU power, CPU Tctl)
      intake = {
        fans = [ "intake" ];
        inputs = [
          { sensor = "gpu_temp"; curve = "gpu_temp"; }
          { sensor = "gpu_power"; curve = "gpu_power"; }
          { sensor = "cpu_tctl"; curve = "cpu"; }
        ];
        minDuty = 30;
        maxStepPerPoll = 5;
      };
      # the same GPU inputs plus the hottest chassis temperature
      exhaust = {
        fans = [ "exhaust" ];
        inputs = [
          { sensor = "gpu_temp"; curve = "gpu_temp"; }
          { sensor = "gpu_power"; curve = "gpu_power"; }
          { sensor = "nvme"; curve = "chassis"; }
          { sensor = "chipset"; curve = "chassis"; }
        ];
        minDuty = 30;
        maxStepPerPoll = 5;
      };
      cpu = {
        fans = [ "cpu" ];
        inputs = [ { sensor = "cpu_tctl"; curve = "cpu"; } ];
        minDuty = 30;
        maxStepPerPoll = 5;
      };
    };
  };
}
