{
  lib,
  rustPlatform,
  pkg-config,
  aws-lc,
}:
rustPlatform.buildRustPackage {
  pname = "plainly";
  # release-please bumps the version in Cargo.toml.
  version = (lib.importTOML ./Cargo.toml).package.version;

  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      # A test checks that the README's settings examples parse.
      ./README.md
      ./rustfmt.toml
      ./src
    ];
  };

  cargoLock.lockFile = ./Cargo.lock;

  # nixpkgs sets AWS_LC_SYS_USE_SYSTEM, so aws-lc-sys links AWS-LC, found through pkg-config.
  nativeBuildInputs = [ pkg-config ];
  buildInputs = [ aws-lc ];

  meta = {
    description = "Language server that checks prose against plain-language rules";
    mainProgram = "plainly";
    license = lib.licenses.mit;
  };
}
