{
  description = "COSMIC greeter with lock-screen user switching";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    {
      self,
      nixpkgs,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];

      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f (import nixpkgs { inherit system; }));
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          package = pkgs.callPackage ./nix/package.nix { };
        in
        {
          cosmic-greeter = package;
          default = package;
        }
      );

      # Import this in a NixOS configuration together with the COSMIC desktop
      # module. It overlays pkgs.cosmic-greeter so the session locker and the
      # system daemon are both this fork.
      nixosModules.default =
        { ... }:
        {
          imports = [ ./nix/module.nix ];
          nixpkgs.overlays = [
            (final: prev: {
              cosmic-greeter = final.callPackage ./nix/package.nix {
                cosmic-greeter = prev.cosmic-greeter;
              };
            })
          ];
        };

      devShells = forAllSystems (
        pkgs:
        let
          package = pkgs.callPackage ./nix/package.nix { };
        in
        {
          default = pkgs.mkShell {
            inputsFrom = [ package ];
            nativeBuildInputs = [
              pkgs.rustc
              pkgs.cargo
              pkgs.clippy
              pkgs.rustfmt
              pkgs.rust-analyzer
              pkgs.pkg-config
            ];
            RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
          };
        }
      );

      checks = forAllSystems (pkgs: {
        cosmic-greeter = pkgs.callPackage ./nix/package.nix { };

        switch-user = pkgs.testers.nixosTest {
          name = "cosmic-switch-user";

          nodes.machine =
            { ... }:
            {
              imports = [
                self.nixosModules.default
                (nixpkgs + "/nixos/tests/common/user-account.nix")
              ];

              services.displayManager.cosmic-greeter.enable = true;
              services.desktopManager.cosmic.enable = true;
              services.displayManager.autoLogin = {
                enable = true;
                user = "alice";
              };

              environment.systemPackages = [ pkgs.dbus ];
              virtualisation.memorySize = 4096;
              virtualisation.cores = 2;
              # The default bochs VGA does not reliably hand DRM master
              # between two VTs. virtio-gpu supports the libseat/libdrm VT
              # transitions that two concurrent compositors need.
              virtualisation.qemu.options = [
                "-vga"
                "none"
                "-device"
                "virtio-vga"
              ];
            };

          # The default headless test VM cannot hand DRM master between two
          # VTs: even a plain `Seat.SwitchTo` makes the guest's cosmic-comp
          # lose /dev/dri access. This check therefore exercises the parts that
          # do not need a working second compositor: the D-Bus API, account
          # filtering, greetd config generation, VT allocation and the fact
          # that alice's session is not terminated. Test the actual graphical
          # login on hardware (or a VM with a VT-capable GPU).
          testScript = ''
            machine.wait_for_unit("graphical.target", timeout=180)
            machine.wait_until_succeeds("pgrep -u alice -x cosmic-session", timeout=120)

            bob_uid = machine.succeed("id -u bob").strip()

            with subtest("the daemon exposes the account list to the locker user"):
                user_list = machine.succeed(
                    "runuser -u alice -- dbus-send --system --print-reply "
                    "--dest=com.system76.CosmicGreeter "
                    "/com/system76/CosmicGreeter "
                    "com.system76.CosmicGreeter.GetUserList",
                    timeout=60,
                )
                assert "alice" in user_list and "bob" in user_list, user_list

            with subtest("switching to bob prepares a new session without ending alice's"):
                machine.succeed(
                    "runuser -u alice -- dbus-send --system --print-reply "
                    "--dest=com.system76.CosmicGreeter "
                    "/com/system76/CosmicGreeter "
                    "com.system76.CosmicGreeter.SwitchUser string:bob",
                    timeout=60,
                )
                machine.wait_until_succeeds(
                    f"test -s /run/cosmic-greeter-switch/switch-{bob_uid}.vt",
                    timeout=30,
                )
                switch_vt = machine.succeed(
                    f"cat /run/cosmic-greeter-switch/switch-{bob_uid}.vt"
                ).strip()
                config = machine.succeed(
                    f"cat /run/cosmic-greeter-switch/switch-{bob_uid}.toml"
                )
                assert f"vt = {switch_vt}" in config, config
                assert "COSMIC_GREETER_PRESELECT_USER=bob" in config, config
                machine.wait_until_succeeds(
                    f"test \"$(cat /sys/class/tty/tty0/active)\" = tty{switch_vt}",
                    timeout=60,
                )
                # The text getty must not steal the VT from the greeter.
                machine.succeed(
                    f"systemctl is-enabled getty@tty{switch_vt}.service 2>&1 | grep -q masked"
                )
                machine.succeed(
                    f"systemctl is-enabled autovt@tty{switch_vt}.service 2>&1 | grep -q masked"
                )
                machine.wait_until_succeeds(
                    f"test \"$(systemctl is-active getty@tty{switch_vt}.service || true)\" != active",
                    timeout=30,
                )
                machine.succeed("pgrep -u alice -x cosmic-session")
          '';
        };
      });

      formatter = forAllSystems (
        pkgs:
        pkgs.writeShellApplication {
          name = "nix-fmt";
          runtimeInputs = [
            pkgs.nixfmt
            pkgs.fd
          ];
          text = ''
            fd "$@" -t f -e nix -x nixfmt -q '{}'
          '';
        }
      );
    };
}
