{
  lib,
  cosmic-greeter,
}:

# Reuse the nixpkgs cosmic-greeter recipe (dependencies, feature flags, PAM,
# libcosmic wrapper, etc.) but build this fork. Keeping the same Cargo.lock
# means `cargoHash` from nixpkgs remains valid.
cosmic-greeter.overrideAttrs (old: {
  pname = "cosmic-greeter-switch-user";
  version = "1.11.0";

  src = ../.;

  # The upstream recipe derives this from the fetched git tag, which a local
  # path source does not have.
  env = (old.env or { }) // {
    VERGEN_GIT_SHA = "switch-user";
  };

  meta = (old.meta or { }) // {
    description = "COSMIC greeter with lock-screen user switching";
    mainProgram = "cosmic-greeter";
  };
})
