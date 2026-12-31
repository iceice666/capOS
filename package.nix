{
  lib,
  stdenv,
  makeRustPlatform,
  rust-bin,
  libiconv,
  perl,
}:
let
  rust = rust-bin.stable.latest.minimal;
  rustPlatform = makeRustPlatform {
    cargo = rust;
    rustc = rust;
  };
  workspace = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace;
in
rustPlatform.buildRustPackage {
  pname = "capos";
  inherit (workspace.package) version;

  # The executable's store path is part of each project approval. Keep changes
  # to docs, hooks and project configuration out of the host build inputs.
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.lock
      ./Cargo.toml
      ./LICENSE
      ./crates/host/Cargo.toml
      ./crates/host/src
      ./crates/script/Cargo.toml
      ./crates/script/src
      ./guests
      ./wit
    ];
  };

  cargoLock.lockFile = ./Cargo.lock;
  cargoBuildFlags = [
    "-p"
    "capos"
    "--bin"
    "capos"
  ];
  nativeBuildInputs = [ perl ];
  buildInputs = lib.optional stdenv.hostPlatform.isDarwin libiconv;

  # Integration tests require separate VM, socket or terminal fixtures.
  cargoTestFlags = [
    "-p"
    "capos-script"
    "--lib"
  ];
  postInstall = ''
    mkdir -p "$out/share/licenses/capos"
    install -m 0444 LICENSE "$out/share/licenses/capos/LICENSE"
  '';
  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    echo 'read ws message.txt' > example.capos
    "$out/bin/capos" predict example.capos 2>prediction
    grep -F 'ws: workspace [read]' prediction
    runHook postInstallCheck
  '';

  meta = {
    description = "Capability-based sandbox for AI agents, commands and Wasm components";
    mainProgram = "capos";
  };
}
