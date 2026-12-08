# COSMIC lock-screen user switching

This repository is a fork of
[`cosmic-greeter`](https://github.com/pop-os/cosmic-greeter) at tag
`epoch-1.11.0`. It adds a **Switch user** action to the COSMIC lock screen.

The lock screen in COSMIC is provided by `cosmic-greeter`, not by
`cosmic-session` or `cosmic-comp`. The running `cosmic-greeter` process is the
screen locker (`src/locker.rs`); the same binary is the login greeter when it is
started by `greetd` as the `cosmic-greeter` user.

## What the feature does

When the session is locked:

* A **users** icon appears in the lock screen action row (next to the keyboard
  and suspend controls).
* Clicking it opens a list of normal user accounts, with avatars and a
  "Signed in" marker for accounts that already have a session.
* Choosing the current account just closes the menu.
* Choosing another account that **already has a session** activates that
  session through `logind` (same as Ctrl+Alt+F<n>). The login greeter performs
  the same check before starting a new session, so selecting a user who is
  already logged in resumes their session instead of creating a second one.
  (Two sessions for the same user would collide on the per-user
  `com.system76.CosmicSession` D-Bus name and break things like logout.)
* Choosing another account that is **not logged in** starts a normal COSMIC
  login screen for that account on a **free virtual terminal**. The user is
  preselected, enters their password, and gets their own session.
* The original session is never stopped, killed, or logged out. It stays
  running and locked on its own VT. Use Ctrl+Alt+F<n> (or the same menu) to
  move between sessions.

This implements the multi-session behaviour requested in
[cosmic-greeter#465](https://github.com/pop-os/cosmic-greeter/issues/465).

## Why a second greetd instance?

`greetd` does not support multiple concurrent sessions or user switching
([greetd#48](https://todo.sr.ht/~kennylevinsen/greetd/48)). The standard
display-manager approach is to start another login screen on a new VT:

```
VT 1: cosmic-comp + cosmic-greeter (alice, locked)   <-- stays alive
VT 2: greetd + cosmic-comp + cosmic-greeter (bob)   <-- new login screen
          |
          +--> bob authenticates -> cosmic-session (bob) on VT 2
```

The privileged work is done by the existing root
`cosmic-greeter-daemon` on the system bus:

1. `GetUserList()` returns the account list and which accounts have sessions.
2. `SwitchUser(username)`:
   * validates the account with the same `UserFilter` as the login screen;
   * calls `logind`'s `Seat.ActivateSession()` if the user is already logged in;
   * otherwise allocates a free VT with `VT_OPENQRY`, writes a per-launch
     `greetd` config, starts a transient systemd unit:
     `cosmic-greeter-switch-<uid>.service`, then activates the VT itself.
     The config uses `switch = false`, so `greetd` waits for the VT to become
     active before creating the greeter session. This ordering ensures logind
     grants the new session device access on an already-active VT.
3. The second `greetd` starts the normal COSMIC greeter on the new VT, with
   `COSMIC_GREETER_PRESELECT_USER=<username>`. The greeter uses that env var to
   preselect the requested account.

The lock screen itself never authenticates another user. It only asks the root
daemon to start a login screen; PAM authentication still happens inside
`greetd`, exactly as it does at boot.

## NixOS installation

The flake exposes:

* `packages.<system>.cosmic-greeter` – the forked package;
* `nixosModules.default` – an overlay plus the daemon/greetd integration.

Add the flake as an input to your NixOS configuration:

```nix
{
  inputs.cosmic-greeter-switch = {
    url = "path:/home/dshore/Documents/projects/login";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs = { self, nixpkgs, cosmic-greeter-switch, ... }: {
    nixosConfigurations.office = nixpkgs.lib.nixosSystem {
      modules = [
        ./hosts/office/default.nix
        cosmic-greeter-switch.nixosModules.default
      ];
    };
  };
}
```

Because the flake input is a `path:` input, refresh it after pulling changes to
the fork, then rebuild:

```sh
nix flake update cosmic-greeter-switch
sudo nixos-rebuild switch --flake .#office
```

The fork ships a D-Bus policy that permits the logged-in user's locker to call
`GetUserList` and `SwitchUser` on `com.system76.CosmicGreeter`. If you see
`org.freedesktop.DBus.Error.AccessDenied: Sender is not authorized to send
message`, the old upstream policy is still installed; update the flake input
and rebuild.

The module:

* overlays `pkgs.cosmic-greeter`, so the session's locker **and** the root
  daemon are both this fork;
* writes `/etc/cosmic-greeter/switch-greetd.toml` (absolute Nix store paths for
  `greetd`, `env`, and `cosmic-greeter-start`);
* sets `COSMIC_GREETER_*` environment variables on
  `cosmic-greeter-daemon.service`.

It is enabled automatically when `services.displayManager.cosmic-greeter.enable`
is true. To disable it:

```nix
services.cosmicGreeterSwitchUser.enable = false;
```

### Building just the package

```sh
nix build .#cosmic-greeter
```

### Running the VM test

```sh
nix build .#checks.x86_64-linux.switch-user
```

The test boots a COSMIC VM with alice auto-logged in, calls the D-Bus
`GetUserList`/`SwitchUser("bob")` methods, and verifies that a greetd config
was generated for bob, a free VT was assigned, the VT was activated, and
alice's `cosmic-session` was not terminated.

It deliberately stops before the graphical login. The default headless NixOS
test VM cannot hand DRM master between VTs: a plain `Seat.SwitchTo(2)` makes
the guest's `cosmic-comp` lose `/dev/dri` access and exit, with or without this
fork. The full graphical flow (bob sees the login screen and starts a second
session) must be tested on real hardware or a VM with a VT-capable GPU.

## Usage

1. Lock the screen (Super+Escape by default, or wait for the idle timeout).
2. Click the **users** icon in the bottom action row.
3. Pick another account.
4. If they are already logged in, you are switched to their session. If not,
   you get a login screen for them on a new VT.
5. Ctrl+Alt+F1, Ctrl+Alt+F2, … moves between the sessions. The original user's
   session remains locked.

## Configuration

The daemon reads these environment variables (the NixOS module sets them):

| Variable | Default | Meaning |
| --- | --- | --- |
| `COSMIC_GREETER_SEAT` | `seat0` | logind seat to query/activate |
| `COSMIC_GREETER_RUN_DIR` | `/run/cosmic-greeter-switch` | root-owned generated configs and VT map |
| `COSMIC_GREETER_GREETD_TEMPLATE` | `/etc/cosmic-greeter/switch-greetd.toml` | greetd config template; `@VT@` and `@USERNAME@` are substituted |
| `COSMIC_GREETER_GREETD` | `greetd` on `PATH` | greetd executable |
| `COSMIC_GREETER_SYSTEMD_RUN` | `systemd-run` on `PATH` | starts the transient greetd unit |
| `COSMIC_GREETER_DISABLE_SWITCH` | unset | if set, refuse switch requests |

Generated files are root-owned (`0600`) in the root-owned `0700` directory
`/run/cosmic-greeter-switch`:

* `switch-<uid>.toml` – per-launch greetd config;
* `switch-<uid>.vt` – VT assigned to that user's switch greeter.

The directory is deliberately a root-owned **top-level** directory under
`/run`, not a subdirectory of the greeter-owned `/run/cosmic-greeter`. The
greeter user can rename entries in its own directory, so a subdirectory there
could be replaced with a symlink and redirect root-owned writes. Generated
files are also opened with `O_NOFOLLOW`.

## Security notes

* The switcher cannot log anyone in. It only launches the standard PAM-backed
  login greeter.
* Usernames are validated against the portable username character set and must
  exist in `/etc/passwd` and pass `UserFilter` before being written into the
  generated config.
* The lock screen daemon runs as root. As with a display manager, any local
  user can ask it to switch sessions or launch a login screen. That does not
  grant access to another account; it only exposes sessions that are already
  logged in, which is the same behaviour as logind's VT switching.
* `systemd-run` is used so the extra `greetd` and the session it supervises are
  not killed if `cosmic-greeter-daemon` restarts. On systems without systemd,
  the daemon falls back to spawning a detached `greetd`, but that process
  shares the daemon's cgroup.

## Limitations / notes for upstream

* `greetd` was not changed. User switching is implemented on top of its
  per-VT instance support (`greetd --vt`, `terminal.vt`).
* The fork targets COSMIC 1.11.0. Rebase the `switch-user` branch onto newer
  `epoch-*` tags when updating; the Nix package reuses nixpkgs' dependency and
  feature setup but builds this source tree.
* Two greeters can coexist while a user is logged out (for example, the main
  greeter on VT1 and a switch greeter on VT2). cosmic-comp picks a free
  `wayland-N` socket automatically, and the greeter's per-user state is shared,
  so this is supported but worth keeping in mind.
* Automatic "return to the previous session" is left to logind's VT shortcuts
  (Ctrl+Alt+F1 …); the lock screen does not invent a second keyboard shortcut.

## On-device verification

The graphical part cannot be validated by the headless NixOS test VM (see
above). On the real machine:

```sh
# after rebuilding
loginctl list-sessions

# lock the screen, click the users icon/avatar, select another account
# the new login screen should appear on a free VT

# while the second account is logged in:
loginctl list-sessions           # both users should be present
ps -u dshore -o pid,cmd | grep cosmic-session
ps -u miya   -o pid,cmd | grep cosmic-session

# switch back
# Ctrl+Alt+F1 (or whichever VT holds the first session)
```

Useful logs:

```sh
journalctl -b -u cosmic-greeter-daemon -f
journalctl -b -u cosmic-greeter-switch-$(id -u miya) -f
```

### If the switch VT shows a text console instead of the greeter

`systemd-logind` normally starts `getty@ttyN` as soon as a VT becomes active.
The daemon runtime-masks `getty@ttyN` and `autovt@ttyN` and stops any existing
getty before starting the switch greeter, so the greeter should own the VT. It
also switches back to the previous session after 10 seconds if the transient
greetd unit exits without starting a greeter.

If you still see a tty, the greeter itself failed. Check:

```sh
journalctl -b -u cosmic-greeter-daemon --no-pager | tail -80
journalctl -b -u 'cosmic-greeter-switch-*' --no-pager | tail -120
loginctl list-sessions
```

The generated config and VT are in `/run/cosmic-greeter-switch/`. To undo a
runtime getty mask for a VT (for example after testing):

```sh
sudo systemctl unmask --runtime getty@tty2.service autovt@tty2.service
```

## Development

```sh
nix develop
cargo fmt --all
cargo clippy --workspace --all-targets --all-features
cargo test -p cosmic-greeter-daemon
```

The main code changes are in:

* `src/locker.rs` – lock-screen users button, account menu, async switch call;
* `daemon/src/switch.rs` – session lookup, VT allocation, greetd launching;
* `daemon/src/main.rs` – `GetUserList` and `SwitchUser` D-Bus methods;
* `src/greeter.rs` – `COSMIC_GREETER_PRESELECT_USER` support;
* `nix/` and `flake.nix` – packaging and NixOS integration.
