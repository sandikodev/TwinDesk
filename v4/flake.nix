{
  description = "TwinDesk v4 — Zero-GC Rust core daemon, CLI, native WebKitGTK UI, and NixOS/Home Manager modules";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in {
      packages = forAllSystems (pkgs: rec {
        twindesk-v4 = pkgs.rustPlatform.buildRustPackage {
          pname = "twindesk-v4";
          version = "4.0.0-alpha.1";
          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = [ pkgs.pkg-config pkgs.makeWrapper ];
          buildInputs = [ pkgs.wayland pkgs.dbus pkgs.gtk3 pkgs.webkitgtk_4_1 ];

          postInstall = ''
            # twindeskd, twindesk, and twindesk-ui remain in $out/bin; privileged helper lives in libexec
            mkdir -p $out/libexec/twindesk \
              $out/lib/systemd/user \
              $out/lib/systemd/system \
              $out/share/dbus-1/system.d \
              $out/share/dbus-1/system-services \
              $out/share/polkit-1/actions \
              $out/share/applications \
              $out/lib/udev/rules.d
            mv $out/bin/twindesk-sysd $out/libexec/twindesk/
            wrapProgram $out/bin/twindesk-ui \
              --prefix LD_LIBRARY_PATH : "${pkgs.lib.makeLibraryPath [ pkgs.gtk3 pkgs.webkitgtk_4_1 pkgs.glib pkgs.wayland ]}"
            substitute packaging/systemd/twindeskd.service $out/lib/systemd/user/twindeskd.service \
              --replace-fail "/usr/bin/twindeskd" "$out/bin/twindeskd"
            substitute packaging/systemd/twindesk-sysd.service $out/lib/systemd/system/twindesk-sysd.service \
              --replace-fail "/usr/libexec/twindesk/twindesk-sysd" "$out/libexec/twindesk/twindesk-sysd"
            substitute packaging/dbus/org.twindesk.System1.service $out/share/dbus-1/system-services/org.twindesk.System1.service \
              --replace-fail "/usr/libexec/twindesk/twindesk-sysd" "$out/libexec/twindesk/twindesk-sysd"
            install -m 644 packaging/dbus/org.twindesk.System1.conf $out/share/dbus-1/system.d/
            substitute packaging/desktop/org.twindesk.TwinDesk.desktop $out/share/applications/org.twindesk.TwinDesk.desktop \
              --replace-fail "/usr/bin/twindesk-ui" "$out/bin/twindesk-ui"
            install -m 644 packaging/polkit/org.twindesk.system.policy $out/share/polkit-1/actions/
            install -m 644 packaging/udev/60-twindesk-uinput.rules $out/lib/udev/rules.d/
          '';
        };
        default = twindesk-v4;
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [ rustc cargo clippy rustfmt pkg-config wayland dbus ];
        };
      });

      nixosModules.twindesk = { config, lib, pkgs, ... }:
        let cfg = config.services.twindesk-v4;
        in {
          options.services.twindesk-v4 = {
            enable = lib.mkEnableOption "TwinDesk v4 system integration (udev + Polkit + optional twindesk-sysd)";
            openFirewall = lib.mkOption { type = lib.types.bool; default = true; };
            package = lib.mkOption {
              type = lib.types.package;
              default = self.packages.${pkgs.stdenv.hostPlatform.system}.twindesk-v4;
            };
          };
          config = lib.mkIf cfg.enable {
            environment.systemPackages = [ cfg.package ];
            services.udev.packages = [ cfg.package ];
            security.polkit.enable = true;
            systemd.packages = [ cfg.package ];
            networking.firewall = lib.mkIf cfg.openFirewall {
              allowedTCPPorts = [ 47800 ];
              allowedUDPPorts = [ 47800 47801 ];
            };
          };
        };

      homeManagerModules.twindesk = { config, lib, pkgs, ... }:
        let cfg = config.services.twindesk-v4;
        in {
          options.services.twindesk-v4 = {
            enable = lib.mkEnableOption "TwinDesk v4 user daemon (twindeskd)";
            package = lib.mkOption {
              type = lib.types.package;
              default = self.packages.${pkgs.stdenv.hostPlatform.system}.twindesk-v4;
            };
          };
          config = lib.mkIf cfg.enable {
            home.packages = [ cfg.package ];
            systemd.user.services.twindeskd = {
              Unit = {
                Description = "TwinDesk v4 Core Daemon (zero-GC Rust)";
                After = [ "graphical-session.target" ];
                PartOf = [ "graphical-session.target" ];
              };
              Service = {
                ExecStart = "${cfg.package}/bin/twindeskd";
                Restart = "on-failure";
                NoNewPrivileges = true;
                PrivateTmp = true;
                ProtectSystem = "strict";
                MemoryDenyWriteExecute = true;
                MemoryMax = "128M";
              };
              Install.WantedBy = [ "graphical-session.target" ];
            };
          };
        };
    };
}
