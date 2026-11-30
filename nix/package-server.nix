{
  lib,
  rustPlatform,
  protobuf,
  pkg-config,
  aws-lc,
  sqlite,
  zstd,
  rust-jemalloc-sys,
  nix,
  makeWrapper,
}:

rustPlatform.buildRustPackage {
  pname = "ekapkgs-serve";
  version =
    let
      cargo_toml = builtins.readFile ../Cargo.toml;
      cargo_info = builtins.fromTOML cargo_toml;
    in
    cargo_info.workspace.package.version;

  cargoLock.lockFile = ../Cargo.lock;
  src = ../.;

  cargoBuildFlags = [
    "-p"
    "ekapkgs-serve"
  ];
  cargoTestFlags = [
    "-p"
    "ekapkgs-serve"
  ];

  nativeBuildInputs = [
    protobuf
    pkg-config
    makeWrapper
  ];

  buildInputs = [
    aws-lc
    sqlite
    zstd
    # Link the system jemalloc instead of building the vendored copy. Its
    # setup hook sets JEMALLOC_OVERRIDE, which nixpkgs' cargo setup hook
    # otherwise points at a sentinel path that fails the build. Unprefixed
    # to match tikv-jemallocator's unprefixed_malloc_on_supported_platforms.
    (rust-jemalloc-sys.override { unprefixed = true; })
  ];

  doCheck = false;

  postFixup = ''
    wrapProgram $out/bin/ekapkgs-serve \
      --prefix PATH : ${lib.makeBinPath [ nix ]}
  '';

  meta = with lib; {
    description = "ekapkgs binary cache server with negotiation protocol";
    mainProgram = "ekapkgs-serve";
  };
}
