# services.fedlink-bridge. Put a TLS reverse proxy in front of `settings.bind`,
# and run a Freenet node the bridge reaches at `settings.node`.
{ config, lib, pkgs, ... }:
let
  cfg = config.services.fedlink-bridge;
  toml = pkgs.formats.toml { };
in
{
  options.services.fedlink-bridge = {
    enable = lib.mkEnableOption "the fedlink Freenet to ActivityPub bridge";
    package = lib.mkOption {
      type = lib.types.package;
      description = "The fedlink-bridge package.";
    };
    settings = lib.mkOption {
      type = toml.type;
      default = { };
      description = "fedlink.toml (see the README). `domain` is required.";
    };
  };

  config = lib.mkIf cfg.enable {
    services.fedlink-bridge.settings.database =
      lib.mkDefault "sqlite:///var/lib/fedlink-bridge/fedlink.sqlite?mode=rwc";

    systemd.services.fedlink-bridge = {
      description = "fedlink bridge";
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-online.target" ];
      after = [ "network-online.target" ];
      serviceConfig = {
        ExecStart = "${lib.getExe cfg.package} -c ${toml.generate "fedlink.toml" cfg.settings}";
        DynamicUser = true;
        StateDirectory = "fedlink-bridge";
        Restart = "on-failure";
      };
    };
  };
}
