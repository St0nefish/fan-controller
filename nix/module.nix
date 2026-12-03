# NixOS module for fan-controller (services.fanControllerHomelab).
#
# Options mirror the controller's TOML schema (src/config.rs) one to one, with
# the same camelCase names, so the rendered file is the options with nulls
# dropped. The rendered file is validated at build time by running
# `fan-controller check-config` on it (with a build-platform binary, so cross
# builds work), so an invalid config fails the build; the assertions below
# are a subset that catches common mistakes earlier with clearer messages.
#
# The default mode is "monitor": read sensors and fans, export metrics, never
# write. `ExecStopPost` runs `fan-controller restore`, which hands every
# configured fan back to firmware automatic control after any stop, crash,
# SIGKILL or watchdog timeout (a no-op outside control mode).
{ config, lib, pkgs, ... }:

let
  cfg = config.services.fanControllerHomelab;
  inherit (lib) mkOption mkEnableOption types optionalAttrs;

  nullOr = types.nullOr;
  num = types.number;
  optStr = desc: mkOption { type = nullOr types.str; default = null; description = desc; };
  optNum = desc: mkOption { type = nullOr num; default = null; description = desc; };

  sensorType = types.submodule {
    options = {
      type = mkOption {
        type = types.enum [ "hwmon" "file" "nvidia" "amdgpu" ];
        description = "Sensor source.";
      };
      unit = mkOption {
        type = nullOr (types.enum [ "celsius" "watts" ]);
        default = null;
        description = "hwmon/file: unit of the value (default celsius). GPU sensors derive it from `metric`.";
      };
      chip = optStr "hwmon: the chip's `name` (k10temp, asusec, nvme, nct6798, ...).";
      label = optStr "hwmon: exact tempN_label / powerN_label to match.";
      channel = optStr "hwmon: explicit channel (temp1, power1) for unlabelled chips.";
      devicePath = optStr "hwmon/amdgpu: substring of the resolved sysfs device path (never the hwmonN index).";
      path = optStr "file: path to read; the first number is used.";
      scale = optNum "file: multiplier for the number read (0.001 for millidegrees).";
      metric = mkOption {
        type = nullOr (types.enum [ "temperature" "power" "edge" "junction" "mem" ]);
        default = null;
        description = "nvidia: temperature|power. amdgpu: edge|junction|mem|power.";
      };
      pciBusId = optStr "nvidia/amdgpu: PCI address, e.g. 0000:0a:00.0. Preferred GPU selector.";
      uuid = optStr "nvidia: GPU UUID.";
      gpuIndex = mkOption {
        type = nullOr types.ints.unsigned;
        default = null;
        description = "nvidia/amdgpu: ordinal. Unstable across hardware changes; prefer pciBusId.";
      };
      alpha = optNum "Per-sensor EWMA weight in (0, 1]; overrides smoothing.alpha.";
      overrideAbove = optNum "Raw value that triggers the max-temp override (celsius sensors default to safety.maxTempOverride.temp).";
      validMin = optNum "Lowest plausible reading; below it the read is an error (default -20 for celsius, 0 for watts).";
      validMax = optNum "Highest plausible reading; above it the read is an error (default 125 for celsius, 2000 for watts).";
    };
  };

  fanType = types.submodule {
    options = {
      chip = optStr "hwmon chip name holding pwmN / fanN_input.";
      devicePath = optStr "Substring of the hwmon chip's resolved device path.";
      pwm = mkOption { type = nullOr types.ints.positive; default = null; description = "hwmon-pwm: N in pwmN."; };
      tach = mkOption { type = nullOr types.ints.positive; default = null; description = "N in fanN_input (RPM read)."; };
      autoEnable = mkOption {
        type = nullOr types.ints.unsigned;
        default = null;
        description = ''
          hwmon-pwm: the chip's automatic pwmN_enable value, used by `restore`
          only if the value recorded at takeover is lost. Chip-specific; required
          for hwmon-pwm fans in a group.
        '';
      };
      zone = mkOption { type = nullOr (types.ints.between 0 255); default = null; description = "ipmi: fan zone."; };
      rpmSensors = mkOption { type = types.listOf types.str; default = [ ]; description = "ipmi: BMC fan sensor names in the zone."; };
      index = mkOption { type = nullOr (types.ints.between 0 255); default = null; description = "framework-ec: EC fan index."; };
    };
  };

  curveType = types.submodule {
    options = {
      points = mkOption {
        type = types.listOf (types.submodule {
          options = {
            at = mkOption { type = num; description = "Input value (degrees C or watts)."; };
            duty = mkOption { type = num; description = "Duty percent."; };
          };
        });
        description = "Strictly increasing in `at`, non-decreasing in `duty`.";
      };
      hysteresis = mkOption { type = num; default = 0; description = "Input must fall this far below the value that raised the duty before it drops."; };
      unit = mkOption { type = types.enum [ "celsius" "watts" ]; default = "celsius"; description = "Unit of `at`; must match the sensors it is applied to."; };
    };
  };

  groupType = types.submodule {
    options = {
      fans = mkOption { type = types.listOf types.str; description = "Fans this group writes."; };
      inputs = mkOption {
        type = types.listOf (types.submodule {
          options = {
            sensor = mkOption { type = types.str; description = "Sensor name."; };
            curve = mkOption { type = nullOr types.str; default = null; description = "Curve for this input (default: the group's curve)."; };
          };
        });
        description = "Duty = max over inputs of curve(smoothed input).";
      };
      curve = optStr "Default curve for inputs that name none.";
      minDuty = mkOption { type = num; default = 30; description = "Lowest duty; must be >= the backend floor."; };
      maxDuty = mkOption { type = num; default = 100; description = "Highest curve duty (override and sensor-loss may exceed it)."; };
      maxStepPerPoll = mkOption { type = num; default = 10; description = "Largest decrease per poll, percentage points."; };
      maxStepUpPerPoll = optNum "Largest increase per poll; null = unlimited. The override ignores it.";
      initialDuty = optNum "Duty assumed at takeover so the rate limit ramps down from it (default maxDuty).";
    };
  };

  # Drop nulls recursively: absent keys take the controller's defaults.
  clean = v:
    if builtins.isAttrs v then lib.mapAttrs (_: clean) (lib.filterAttrs (_: x: x != null) v)
    else if builtins.isList v then map clean v
    else v;

  backendSettings =
    { type = cfg.backend.type; }
    // optionalAttrs (cfg.backend.type == "hwmon-pwm") { hwmonPwm = cfg.backend.hwmonPwm; }
    // optionalAttrs (cfg.backend.type == "ipmi") {
      ipmi = cfg.backend.ipmi // { ipmitool = lib.getExe cfg.ipmitoolPackage; };
    }
    // optionalAttrs (cfg.backend.type == "framework-ec") {
      frameworkEc = cfg.backend.frameworkEc // {
        frameworkTool = lib.getExe' cfg.frameworkToolPackage "framework_tool";
      };
    };

  settings = clean {
    inherit (cfg) mode pollInterval smoothing sensors fans curves groups safety;
    backend = backendSettings;
    nvidia = cfg.nvidia;
    metrics = { inherit (cfg.metrics) enable textfileDir; fileName = "fan-controller.prom"; };
    stateDir = "/run/fan-controller";
  };

  rawConfig = (pkgs.formats.toml { }).generate "fan-controller-unchecked.toml" settings;

  # Exact validation: the controller's own parser, at build time, run by a
  # binary for the build platform (cfg.checkPackage).
  configFile = pkgs.runCommand "fan-controller.toml" { } ''
    ${lib.getExe cfg.checkPackage} check-config --config ${rawConfig}
    cp ${rawConfig} $out
  '';
  canRunHost = pkgs.stdenv.buildPlatform.canExecute pkgs.stdenv.hostPlatform;

  writes = cfg.mode == "control";
  usesNvidia = lib.any (s: s.type == "nvidia") (lib.attrValues cfg.sensors);
  floor = {
    none = 0;
    hwmon-pwm = cfg.backend.hwmonPwm.floor;
    ipmi = cfg.backend.ipmi.floor;
    framework-ec = lib.max 20 cfg.backend.frameworkEc.floor;
  }.${cfg.backend.type};

  groupFans = lib.concatMap (g: g.fans) (lib.attrValues cfg.groups);

  # Device groups are names from /proc/devices, resolved when the unit starts
  # (systemd.resource-control(5), DeviceAllow=); the modules that register
  # them are loaded first (deviceModules). "nvidia" is major 195, every GPU
  # node plus nvidiactl (checked in /proc/devices on an RTX 5090 workstation, driver 620.70).
  # "ipmidev" is the name ipmi_devintf registers (checked in the module's
  # strings). /dev/cros_ec is a misc device (major 10, shared with every misc
  # node), so it stays a path rule; framework_tool falls back to port I/O
  # (CAP_SYS_RAWIO) without it.
  defaultDeviceAllow =
    lib.optionals usesNvidia [ "char-nvidia rw" ]
    ++ lib.optionals (cfg.backend.type == "ipmi") [ "char-ipmidev rw" ]
    ++ lib.optionals (cfg.backend.type == "framework-ec") [ "/dev/cros_ec rw" ];

  # Loaded (modprobe@<name>.service) before the unit starts, so the
  # DeviceAllow groups and paths above exist when systemd resolves them.
  deviceModules =
    lib.optionals usesNvidia [ "nvidia" ]
    ++ lib.optionals (cfg.backend.type == "ipmi") [ "ipmi_si" "ipmi_devintf" ]
    ++ lib.optionals (cfg.backend.type == "framework-ec") [ "cros_ec_lpcs" "cros_ec_chardev" ];
  modprobeUnits = map (m: "modprobe@${m}.service") deviceModules;

  ipmiCommand = mkOption {
    type = nullOr (types.listOf types.str);
    default = null;
    description = "ipmitool args overriding the profile's command.";
  };
in
{
  options.services.fanControllerHomelab = {
    enable = mkEnableOption "the homelab fan controller (default mode: monitor, never writes)";

    package = mkOption {
      type = types.package;
      default = pkgs.callPackage ./package.nix { };
      defaultText = lib.literalMD "built from this repository";
      description = "The fan-controller package.";
    };

    mode = mkOption {
      type = types.enum [ "monitor" "dry-run" "control" ];
      default = "monitor";
      description = ''
        monitor: read and export, never write. dry-run: also compute and export
        the duty it would set, never write. control: write. The first write on
        any host is done with the operator physically present.
      '';
    };

    pollInterval = mkOption { type = num; default = 5; description = "Seconds between polls."; };

    smoothing.alpha = mkOption { type = num; default = 0.3; description = "EWMA weight of the newest sample, (0, 1]."; };

    backend = {
      type = mkOption {
        type = types.enum [ "none" "hwmon-pwm" "ipmi" "framework-ec" ];
        default = "none";
        description = "Fan backend. `none` is read-only.";
      };
      hwmonPwm.floor = mkOption { type = num; default = 20; description = "Lowest duty percent for hwmon-pwm fans."; };
      ipmi = {
        profile = mkOption { type = types.enum [ "supermicro-h12" ]; default = "supermicro-h12"; description = "Command set (UNVERIFIED beyond the legacy Python IPMI script this was derived from)."; };
        manualModeCommand = ipmiCommand;
        autoModeCommand = ipmiCommand;
        setDutyCommand = ipmiCommand;
        getDutyCommand = ipmiCommand;
        lowerCriticalRpm = mkOption {
          type = nullOr types.ints.unsigned;
          default = null;
          description = "Lower the BMC Lower Critical threshold of every fan sensor (`ipmitool sdr type Fan` plus all configured rpmSensors) to this before taking control (the legacy script used 100).";
        };
        verifyEvery = mkOption { type = types.ints.positive; default = 6; description = "Read back every commanded zone's duty every N polls."; };
        modeSettleSecs = mkOption { type = num; default = 3; description = "Wait after a fan mode change."; };
        floor = mkOption { type = num; default = 25; description = "Lowest duty percent."; };
      };
      frameworkEc.floor = mkOption { type = num; default = 20; description = "Lowest duty percent (the EC floor of 20 always applies)."; };
    };

    sensors = mkOption { type = types.attrsOf sensorType; default = { }; description = "Named sensors."; };
    fans = mkOption { type = types.attrsOf fanType; default = { }; description = "Named fans / fan zones."; };
    curves = mkOption { type = types.attrsOf curveType; default = { }; description = "Named curves."; };
    groups = mkOption { type = types.attrsOf groupType; default = { }; description = "Fan groups: which fans follow which inputs."; };

    safety = {
      maxTempOverride = {
        temp = mkOption { type = num; default = 90; description = "Any celsius sensor above this (raw) forces every group to `duty`."; };
        duty = mkOption { type = num; default = 100; description = "Override duty."; };
      };
      sensorLoss = {
        staleAfter = mkOption { type = num; default = 15; description = "Seconds without a valid reading before a sensor counts as failed."; };
        action = mkOption {
          type = types.strMatching "auto|duty:[0-9]+(\\.[0-9]+)?";
          default = "auto";
          description = "\"auto\" (firmware control for the group) or \"duty:N\". All sensors lost always means auto.";
        };
      };
      failSafe = mkOption {
        type = types.enum [ "auto" ];
        default = "auto";
        description = "Every failure ends in firmware automatic control. Not configurable.";
      };
    };

    nvidia = {
      source = mkOption {
        type = types.enum [ "auto" "nvml" "nvidia-smi" ];
        default = "auto";
        description = "auto: NVML, falling back to nvidia-smi if NVML cannot be loaded.";
      };
      nvmlLibrary = optStr "libnvidia-ml to dlopen. null tries libnvidia-ml.so.1, then /run/opengl-driver/lib/libnvidia-ml.so.1.";
      nvidiaSmi = mkOption {
        type = types.str;
        default = "/run/current-system/sw/bin/nvidia-smi";
        description = "nvidia-smi for the fallback path.";
      };
    };

    metrics = {
      enable = mkOption { type = types.bool; default = true; description = "Write the Prometheus textfile."; };
      textfileDir = mkOption {
        type = types.str;
        default = "/var/lib/node_exporter/textfile";
        description = "Directory a Prometheus textfile collector reads (*.prom), e.g. node_exporter textfile collector or telegraf file input.";
      };
    };

    watchdogSec = mkOption {
      type = types.ints.positive;
      default = 30;
      description = "systemd WatchdogSec. The controller pings after each poll unless handing a fan back to firmware auto failed.";
    };

    deviceAllow = mkOption {
      type = types.listOf types.str;
      default = defaultDeviceAllow;
      defaultText = lib.literalMD "`char-nvidia rw` if any nvidia sensor; `char-ipmidev rw` for ipmi; `/dev/cros_ec rw` for framework-ec";
      description = "systemd DeviceAllow entries (DevicePolicy is closed). Not yet exercised under systemd on a real host.";
    };

    lmSensors = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Install lm_sensors (`sensors`, `sensors-detect`) for diagnostics, e.g.
        identifying a Super I/O chip. The controller itself reads hwmon sysfs
        directly and does not use it.
      '';
    };

    ipmitoolPackage = mkOption {
      type = types.package;
      default = pkgs.ipmitool;
      defaultText = lib.literalExpression "pkgs.ipmitool";
      description = "ipmitool for the ipmi backend.";
    };

    frameworkToolPackage = mkOption {
      type = types.package;
      default = pkgs.framework-tool;
      defaultText = lib.literalExpression "pkgs.framework-tool";
      description = "framework_tool for the framework-ec backend.";
    };

    checkPackage = mkOption {
      type = types.package;
      default = if canRunHost then cfg.package else pkgs.buildPackages.callPackage ./package.nix { };
      defaultText = lib.literalMD "`package` when the build platform can run it, else this repository's package built for the build platform";
      description = "fan-controller used at build time to run `check-config` on the rendered config.";
    };

    configFile = mkOption {
      type = types.path;
      readOnly = true;
      default = configFile;
      defaultText = lib.literalMD "rendered from the options and validated by `fan-controller check-config`";
      description = "The rendered, validated TOML config.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions =
      let
        a = assertion: message: { inherit assertion message; };
        p = "services.fanControllerHomelab";
      in
      [
        (a (!(writes && cfg.backend.type == "none")) "${p}: mode \"control\" needs a backend other than \"none\".")
        (a (cfg.mode == "monitor" || cfg.groups != { }) "${p}: mode \"${cfg.mode}\" needs at least one group.")
        (a (lib.length groupFans == lib.length (lib.unique groupFans)) "${p}: a fan is listed in more than one group (duplicate writers).")
        (a (cfg.watchdogSec >= 2 * cfg.pollInterval) "${p}: watchdogSec must be at least twice pollInterval.")
      ]
      ++ lib.concatLists (lib.mapAttrsToList (gname: g:
        map (f: a (cfg.fans ? ${f}) "${p}.groups.${gname}: unknown fan \"${f}\".") g.fans
        ++ map (i: a (cfg.sensors ? ${i.sensor}) "${p}.groups.${gname}: unknown sensor \"${i.sensor}\".") g.inputs
        ++ map (i:
          let c = if i.curve != null then i.curve else g.curve; in
          a (c != null && cfg.curves ? ${c}) "${p}.groups.${gname}: input \"${i.sensor}\" has no known curve.") g.inputs
        ++ [
          (a (g.minDuty >= floor) "${p}.groups.${gname}: minDuty ${toString g.minDuty} is below the ${cfg.backend.type} backend floor ${toString floor}.")
          (a (g.minDuty <= g.maxDuty) "${p}.groups.${gname}: minDuty > maxDuty.")
        ]
        ++ lib.optionals (cfg.backend.type == "hwmon-pwm") (map (f:
          a (cfg.fans ? ${f} && cfg.fans.${f}.autoEnable != null && cfg.fans.${f}.pwm != null)
            "${p}.fans.${f}: hwmon-pwm fans in a group need pwm and autoEnable.") g.fans)
      ) cfg.groups)
      ++ lib.mapAttrsToList (cname: c:
        let pts = c.points; in
        a (pts != [ ] && lib.all (i: (lib.elemAt pts (i + 1)).at > (lib.elemAt pts i).at)
            (lib.range 0 (lib.length pts - 2)))
          "${p}.curves.${cname}: points must be non-empty and strictly increasing in `at`.")
        cfg.curves
      ++ lib.mapAttrsToList (fname: f:
        a (f.autoEnable != 1) "${p}.fans.${fname}: autoEnable must not be 1 (pwmN_enable = 1 is manual mode).")
        cfg.fans;

    environment.systemPackages = [ cfg.package ] ++ lib.optional cfg.lmSensors pkgs.lm_sensors;

    systemd.tmpfiles.rules = lib.optional cfg.metrics.enable "d ${cfg.metrics.textfileDir} 0755 root root -";

    systemd.services.fan-controller = {
      description = "fan-controller (${cfg.mode}, backend ${cfg.backend.type})";
      wantedBy = [ "multi-user.target" ];
      after = [ "systemd-modules-load.service" ] ++ modprobeUnits;
      wants = modprobeUnits;
      restartTriggers = [ configFile ];
      startLimitIntervalSec = 600;
      startLimitBurst = 10;
      serviceConfig = {
        Type = "notify";
        NotifyAccess = "main";
        WatchdogSec = cfg.watchdogSec;
        ExecStart = "${lib.getExe cfg.package} run --config ${configFile}";
        # Runs after every stop: clean, crash, SIGKILL, watchdog. Hands all
        # configured fans back to firmware auto; a no-op unless mode = control.
        ExecStopPost = "${lib.getExe cfg.package} restore --config ${configFile}";
        Restart = "on-failure";
        RestartSec = 10;
        # restore starts no new command after 20 s (WritableBackend::release_all,
        # RELEASE_BUDGET) and each command is bounded at 10 s (SystemRunner).
        TimeoutStopSec = 45;

        User = "root";
        RuntimeDirectory = "fan-controller";
        RuntimeDirectoryMode = "0700";
        # "-": a missing directory does not fail the unit with 226/NAMESPACE
        ReadWritePaths = lib.optional cfg.metrics.enable "-${cfg.metrics.textfileDir}";

        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        PrivateNetwork = true;
        NoNewPrivileges = true;
        # Root without capabilities can still write root-owned sysfs and /dev
        # nodes; framework_tool may need raw I/O (UNVERIFIED).
        # A string, not a list: an empty list would emit no line and leave the
        # full bounding set; "" empties it.
        CapabilityBoundingSet = if cfg.backend.type == "framework-ec" then "CAP_SYS_RAWIO" else "";
        AmbientCapabilities = lib.optional (cfg.backend.type == "framework-ec") "CAP_SYS_RAWIO";
        DevicePolicy = "closed";
        DeviceAllow = cfg.deviceAllow;
        # /sys is read-only unless hwmon-pwm is writing: monitor and dry-run
        # cannot write sysfs even through a bug.
        ProtectKernelTunables = !(writes && cfg.backend.type == "hwmon-pwm");
        ProtectKernelModules = true;
        ProtectKernelLogs = true;
        ProtectControlGroups = true;
        ProtectClock = true;
        ProtectHostname = true;
        RestrictAddressFamilies = [ "AF_UNIX" ];
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        LockPersonality = true;
        SystemCallArchitectures = "native";
        UMask = "0022";
      };
    };
  };
}
