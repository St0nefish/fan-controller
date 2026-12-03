{
  description = "fan-controller: config-driven fan control that fails safe to firmware automatic control";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      # Evaluate an example host config through the module (no system build).
      evalExample = system: example: (nixpkgs.lib.nixosSystem {
        inherit system;
        modules = [
          self.nixosModules.default
          example
          {
            boot.isContainer = true;
            system.stateVersion = "26.05";
          }
        ];
      }).config;
    in
    {
      packages = forAll (pkgs: rec {
        fan-controller = pkgs.callPackage ./nix/package.nix { };
        default = fan-controller;
      });

      overlays.default = final: _prev: {
        fan-controller = final.callPackage ./nix/package.nix { };
      };

      nixosModules.default = { pkgs, lib, ... }: {
        imports = [ ./nix/module.nix ];
        services.fanControllerHomelab.package =
          lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      };

      checks = forAll (pkgs:
        let
          system = pkgs.stdenv.hostPlatform.system;
          examples = {
            asus-x570-nct6798 = ./examples/asus-x570-nct6798.nix;
            framework-desktop = ./examples/framework-desktop.nix;
            supermicro-h12-ipmi = ./examples/supermicro-h12-ipmi.nix;
            amdgpu = ./examples/amdgpu-sensors.nix;
          };
          evaluated = builtins.mapAttrs (_: e: evalExample system e) examples;
          failed = lib: c: map (x: x.message) (lib.filter (x: !x.assertion) c.assertions);
          unit = name: evaluated.${name}.systemd.services.fan-controller;
          expect = cond: msg: if cond then true else throw "fan-controller check: ${msg}";
          # Facts about the rendered units that are easy to get wrong.
          unitFacts = [
            (expect (builtins.elem "char-nvidia rw" (unit "asus-x570-nct6798").serviceConfig.DeviceAllow)
              "asus-x570-nct6798 must allow the whole nvidia device group")
            (expect ((unit "supermicro-h12-ipmi").serviceConfig.DeviceAllow == [ "char-ipmidev rw" ])
              "supermicro-h12-ipmi (ipmi) must allow char-ipmidev")
            (expect (builtins.elem "modprobe@ipmi_devintf.service" (unit "supermicro-h12-ipmi").after)
              "supermicro-h12-ipmi must load ipmi_devintf before starting")
            (expect (builtins.elem "modprobe@cros_ec_chardev.service" (unit "framework-desktop").wants)
              "framework-desktop must load cros_ec_chardev before starting")
            (expect ((unit "asus-x570-nct6798").serviceConfig.ReadWritePaths == [ "-/var/lib/node_exporter/textfile" ])
              "the textfile dir must be an optional ReadWritePaths entry")
            (expect (evaluated.asus-x570-nct6798.systemd.units ? "modprobe@.service")
              "systemd's modprobe@.service template must be installed")
          ];
        in
        {
          # cargo test runs in the package's checkPhase.
          package = self.packages.${system}.default;

          # Each example renders, passes the module's assertions and the
          # controller's own `check-config` (the configFile derivation runs it).
          examples = pkgs.runCommand "fan-controller-examples"
            {
              configs = builtins.attrValues (builtins.mapAttrs (_: c: c.services.fanControllerHomelab.configFile) evaluated);
              units = builtins.toJSON (builtins.mapAttrs (_: c: c.systemd.services.fan-controller.serviceConfig) evaluated);
              assertionFailures = builtins.toJSON (builtins.mapAttrs (_: c: failed pkgs.lib c) evaluated);
              unitFacts = builtins.toJSON unitFacts;
            } ''
            echo "$assertionFailures"
            [ "$assertionFailures" = '{"amdgpu":[],"asus-x570-nct6798":[],"framework-desktop":[],"supermicro-h12-ipmi":[]}' ]
            for c in $configs; do echo "== $c"; cat "$c"; done > $out
            echo "$units" >> $out
          '';

          # clippy over all targets with warnings denied, on the vendored deps.
          clippy = self.packages.${system}.default.overrideAttrs (o: {
            pname = "fan-controller-clippy";
            nativeBuildInputs = (o.nativeBuildInputs or [ ]) ++ [ pkgs.clippy ];
            buildPhase = "cargo clippy --offline --all-targets -- -D warnings";
            doCheck = false;
            installPhase = "touch $out";
          });

          fmt = pkgs.runCommand "fan-controller-fmt" { nativeBuildInputs = [ pkgs.cargo pkgs.rustfmt ]; } ''
            cp -r ${./.}/. src-tree && chmod -R u+w src-tree
            cargo fmt --manifest-path src-tree/Cargo.toml --check
            touch $out
          '';
        } // nixpkgs.lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "x86_64-linux") {
          # A cross build (aarch64 target built on x86_64) must run
          # check-config with a build-platform binary. Evaluation only.
          cross-check-config = let
            cross = (nixpkgs.lib.nixosSystem {
              modules = [
                self.nixosModules.default
                ./examples/framework-desktop.nix
                {
                  boot.isContainer = true;
                  system.stateVersion = "26.05";
                  nixpkgs.buildPlatform = "x86_64-linux";
                  nixpkgs.hostPlatform = "aarch64-linux";
                }
              ];
            }).config.services.fanControllerHomelab;
            checker = cross.checkPackage.stdenv.hostPlatform.system;
            target = cross.package.stdenv.hostPlatform.system;
          in
          assert expect (checker == "x86_64-linux" && target == "aarch64-linux")
            "cross: check-config runs on ${checker}, package for ${target}";
          pkgs.runCommand "fan-controller-cross-check-config" { } "touch $out";
        });

      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.rustfmt
            pkgs.rust-analyzer
            pkgs.lm_sensors
          ];
        };
      });
    };
}
