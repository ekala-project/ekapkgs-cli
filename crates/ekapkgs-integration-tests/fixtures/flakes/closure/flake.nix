# Test fixture for the ekapkgs integration tests (see src/fresh_env.rs).
#
# A two-path closure: `default` puts `bin/ekapkgs-fixture` on PATH and refers
# to `dep` at run time. Neither derivation can be built: their builder
# fails on purpose. The test harness writes their outputs straight into a
# signed `file://` binary cache, so every run proves the outputs were
# substituted from that cache and never built.
#
# `salt` goes into every derivation name. The harness writes a fresh one
# for each environment so the out-paths are new every run; the checked-in
# value pins the out-paths for the parity tests.
{
  description = "ekapkgs test fixture: a closure that must be substituted";

  outputs =
    { self }:
    let
      salt = builtins.replaceStrings [ "\n" ] [ "" ] (builtins.readFile ./salt);

      unbuildable =
        system: name: attrs:
        derivation (
          {
            inherit name system;
            builder = "/bin/sh";
            args = [
              "-c"
              "echo 'ekapkgs fixture ${name}: must be substituted from the test cache, never built' >&2; exit 1"
            ];
          }
          // attrs
        );

      forSystem = system: rec {
        dep = unbuildable system "ekapkgs-fixture-dep-${salt}" { };
        default = unbuildable system "ekapkgs-fixture-${salt}" {
          # `nix run` looks for bin/$pname.
          pname = "ekapkgs-fixture";
          inherit dep;
        };
      };

      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
    in
    {
      packages = builtins.listToAttrs (
        map (system: {
          name = system;
          value = forSystem system;
        }) systems
      );
    };
}
