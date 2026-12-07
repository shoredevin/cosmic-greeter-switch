# Wiring this fork into `/home/dshore/Documents/nix_config`

This is the exact integration for the machine in this workspace. It only edits
the flake configuration; the actual `nixos-rebuild switch` must be run by you
(it needs root).

## 1. Add the input

In `/home/dshore/Documents/nix_config/flake.nix`, add to `inputs`:

```nix
cosmic-greeter-switch = {
  url = "path:/home/dshore/Documents/projects/login";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

## 2. Import the module

In the same file, add the module to `shared-modules`:

```nix
shared-modules = [
  # ... existing modules ...
  inputs.cosmic-greeter-switch.nixosModules.default
];
```

`shared-modules` is inside the `outputs` `let`, which has `inputs` in scope.
If your `outputs` arguments are explicit, add `cosmic-greeter-switch` to the
argument list too.

## 3. Update the lock and build

```sh
cd /home/dshore/Documents/nix_config
nix flake lock
sudo nixos-rebuild switch --flake .#office
```

The module is enabled automatically because
`services.displayManager.cosmic-greeter.enable` is already `true` in
`modules/core/desktop.nix`.

To build without activating:

```sh
nixos-rebuild build --flake .#office
```

## Updating after a fork change

Because this repository is a `path:` flake input, its contents are pinned by a
narHash in `/home/dshore/Documents/nix_config/flake.lock`. After pulling a
change to the fork (the D-Bus policy fix and the getty/VT fixes), refresh the
input before rebuilding:

```sh
cd /home/dshore/Documents/nix_config
nix flake update cosmic-greeter-switch
sudo nixos-rebuild switch --flake .#office
```

If you previously saw:

```
org.freedesktop.DBus.Error.AccessDenied: Sender is not authorized to send message
```

the installed policy was still the upstream one, which only permits the
`cosmic-greeter` group. The fork's
`dbus/com.system76.CosmicGreeter.conf` now also allows normal users to call
`GetUserList` and `SwitchUser` (but not `GetUserData`). A rebuild reinstalls the
policy and NixOS reloads `dbus-broker`; if the error persists until a reboot,
restart `dbus-broker.service` explicitly.

## 4. Verify after rebuilding

```sh
# The daemon should now advertise the new methods:
busctl introspect com.system76.CosmicGreeter /com/system76/CosmicGreeter \
  | grep -E 'GetUserList|SwitchUser'

# The locker and daemon should come from the fork:
readlink -f /run/current-system/sw/bin/cosmic-greeter
readlink -f /run/current-system/sw/bin/cosmic-greeter-daemon
```

Then lock the screen, click the users icon (or the avatar), and pick another
account. The other account gets a login screen on a free VT; the current
session stays locked on its VT. Use Ctrl+Alt+F1/F2/... to move between them.

## Notes

* The running system currently only has `dshore` in `/etc/passwd`; `miya` and
  `senna` are defined in the config and will appear after the rebuild.
* If you update nixpkgs past `epoch-1.11.0`, rebase the `switch-user` branch in
  this repository first. The fork's `nix/package.nix` deliberately reuses
  nixpkgs' dependency/feature recipe but builds this source tree.
* The automated NixOS check only validates the privileged plumbing. The
  headless test VM cannot hand DRM master between VTs, so a graphical second
  session must be verified on this machine (NVIDIA) or a VT-capable VM.
