# SPDX-License-Identifier: MIT
#
# NixOS integration for the lock-screen account switcher in this fork.
#
# Import this module through the flake's `nixosModules.default`, which also
# applies an overlay so that `pkgs.cosmic-greeter` (and therefore the session's
# locker and the greeter daemon) is this fork.
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.cosmicGreeterSwitchUser;
  greeter = config.services.displayManager.cosmic-greeter;

  switchGreetdConfig = ''
    [terminal]
    vt = @VT@
    # The daemon switches VTs after starting greetd, so the greeter session is
    # registered on the already-active VT.
    switch = false

    [general]
    runfile = "/run/cosmic-greeter/switch/switch-greetd.run"
    source_profile = true

    [default_session]
    user = "cosmic-greeter"
    command = '${lib.getExe' pkgs.coreutils "env"} COSMIC_GREETER_PRESELECT_USER=@USERNAME@ ${lib.getExe' greeter.package "cosmic-greeter-start"}'
  '';
in
{
  options.services.cosmicGreeterSwitchUser = {
    enable = lib.mkOption {
      type = lib.types.bool;
      default = greeter.enable;
      defaultText = lib.literalExpression "config.services.displayManager.cosmic-greeter.enable";
      description = ''
        Allow switching users from the COSMIC lock screen. Selecting another
        account either activates an existing session or starts a new login
        session on a separate virtual terminal. The locked session is preserved.
      '';
    };

    seat = lib.mkOption {
      type = lib.types.str;
      default = "seat0";
      description = "logind seat used when looking up and activating sessions.";
    };
  };

  config = lib.mkIf (cfg.enable && greeter.enable) {
    # The daemon reads this template, substitutes the selected username and an
    # unused VT, and starts a second greetd instance on that VT.
    environment.etc."cosmic-greeter/switch-greetd.toml".text = switchGreetdConfig;

    systemd.services.cosmic-greeter-daemon.environment = {
      COSMIC_GREETER_GREETD = lib.getExe config.services.greetd.package;
      COSMIC_GREETER_SYSTEMD_RUN = lib.getExe' pkgs.systemd "systemd-run";
      COSMIC_GREETER_GREETD_TEMPLATE = "/etc/cosmic-greeter/switch-greetd.toml";
      COSMIC_GREETER_RUN_DIR = "/run/cosmic-greeter/switch";
      COSMIC_GREETER_SEAT = cfg.seat;
      # Mask/switch activity is logged at info level; keep it visible for
      # diagnosing account switching.
      RUST_LOG = "cosmic_greeter=info,cosmic_greeter_daemon=info";
    };

    # Root-owned directory for generated greetd configs and the uid -> VT map.
    systemd.tmpfiles.rules = [
      "d /run/cosmic-greeter/switch 0700 root root -"
    ];
    # The upstream cosmic-greeter module already creates /run/cosmic-greeter
    # via tmpfiles; temporary greetd configs and the uid -> VT map live there.
  };
}
