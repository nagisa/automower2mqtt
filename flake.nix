{
    inputs = {
        nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
        flake-utils.url = "github:numtide/flake-utils";
    };
    outputs = { self, nixpkgs, flake-utils }: let
        cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
        package = pkgs: pkgs.rustPlatform.buildRustPackage {
            inherit (cargoToml.package) name version;
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.aws-lc ];
            doCheck = false;
        };
        flakeForSystem = system: let
            pkgs = nixpkgs.legacyPackages.${system};
        in {
            devShell = with pkgs; mkShell {
                RUSTFLAGS = "-Clink-arg=-fuse-ld=mold";
                packages = [
                    git
                    mold-wrapped
                    rustup
                ];
            };
            packages.default = package pkgs;
        };
    in (flake-utils.lib.eachDefaultSystem (system: flakeForSystem system)) // rec {
        overlay = final: prev: { automower2mqtt = package final; };
        nixosModules.default = { config, lib, pkgs, utils, ... }:
        let
            cfg = config.services.automower2mqtt;
        in with lib; {
            options.services.automower2mqtt = {
                enable = mkEnableOption "Enable the automower2mqtt proxy service.";
                package = mkOption {
                    description = "The automower2mqtt package to use";
                    type = types.package;
                    default = pkgs.automower2mqtt;
                };
                flags = mkOption {
                    description = ''automower2mqtt CLI flags to pass into the service.'';
                    default = { };
                    type = types.listOf types.str;
                };
                appKeyFile = mkOption {
                    description = ''A file with the Husqvarna application key, passed in as AUTOMOWER_APP_KEY.'';
                    type = types.nullOr (types.pathWith { inStore = false; absolute = true; });
                    default = null;
                };
                appSecretFile = mkOption {
                    description = ''A file with the Husqvarna application secret, passed in as AUTOMOWER_APP_SECRET.'';
                    type = types.nullOr (types.pathWith { inStore = false; absolute = true; });
                    default = null;
                };
                logFilter = mkOption {
                    description = ''Logging filter for thermia2mqtt service'';
                    type = types.str;
                    default = "warn";
                };
            };

            config = mkIf cfg.enable {
                nixpkgs.overlays = [ overlay ];
                systemd.services.automower2mqtt = {
                    description = "automower2mqtt proxy";
                    wants = [ "network.target" ];
                    wantedBy = [ "multi-user.target" ];
                    unitConfig.StartLimitIntervalSec = "0s";
                    environment = {
                        AUTOMOWER2MQTT_LOG = cfg.logFilter;
                    };
                    serviceConfig = {
                        Restart = "always";
                        RestartSec = 5;
                        LoadCredential =
                            optional (cfg.appKeyFile != null) "app-key:${cfg.appKeyFile}"
                            ++ optional (cfg.appSecretFile != null) "app-secret:${cfg.appSecretFile}";
                        ExecStart = utils.escapeSystemdExecArgs ([
                            (pkgs.writeShellScript "automower2mqtt-start" ''
                                ${optionalString (cfg.appKeyFile != null) ''
                                    export AUTOMOWER_APP_KEY="$(< "$CREDENTIALS_DIRECTORY/app-key")"
                                ''}
                                ${optionalString (cfg.appSecretFile != null) ''
                                    export AUTOMOWER_APP_SECRET="$(< "$CREDENTIALS_DIRECTORY/app-secret")"
                                ''}
                                exec ${cfg.package}/bin/automower2mqtt "$@"
                            '')
                        ] ++ cfg.flags);
                        DynamicUser = true;
                        UMask = "0077";
                        CapabilityBoundingSet = "";
                        AmbientCapabilities = "";
                        NoNewPrivileges = true;
                        ProtectSystem = "strict";
                        ProtectHome = true;
                        PrivateTmp = true;
                        PrivateDevices = true;
                        PrivateUsers = true;
                        ProtectHostname = true;
                        ProtectClock = true;
                        ProtectKernelTunables = true;
                        ProtectKernelModules = true;
                        ProtectKernelLogs = true;
                        ProtectControlGroups = true;
                        ProtectProc = "invisible";
                        ProcSubset = "pid";
                        RestrictAddressFamilies = [ "AF_UNIX" "AF_INET" "AF_INET6" ];
                        RestrictNamespaces = true;
                        RestrictRealtime = true;
                        RestrictSUIDSGID = true;
                        LockPersonality = true;
                        MemoryDenyWriteExecute = true;
                        RemoveIPC = true;
                        SystemCallArchitectures = "native";
                        SystemCallFilter = [ "@system-service" "~@privileged" "~@resources" ];
                        SystemCallErrorNumber = "EPERM";
                    };
                };
            };
        };

    };
}
