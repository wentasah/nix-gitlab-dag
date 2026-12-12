{ lib, rustPlatform }:
rustPlatform.buildRustPackage {
  pname = "nix-gitlab-dag";
  version = (lib.importTOML ./Cargo.toml).package.version;
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
    ];
  };
  cargoLock.lockFile = ./Cargo.lock;
  meta = {
    description = "Generate a GitLab CI child pipeline from nix-eval-jobs output";
    license = lib.licenses.mit;
    mainProgram = "nix-gitlab-dag";
  };
}
