{
  description = "Elma, a terminal-based email client";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
    in
    {
      packages = forAllSystems (pkgs: {
        elma = pkgs.rustPlatform.buildRustPackage {
          pname = "elma";
          inherit (cargoToml.package) version;

          # Only what the build reads: the logs a debug build leaves in the
          # working directory, and the README's pictures, stay out of the store.
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./src
              ./examples
              ./themes
            ];
          };

          cargoLock = {
            lockFile = ./Cargo.lock;
            # For dependencies that are not from crates.io.
            allowBuiltinFetchGit = true;
          };

          postInstall = ''
            install -Dm644 themes/*.toml -t $out/share/elma/themes
          '';

          meta = {
            inherit (cargoToml.package) description;
            homepage = cargoToml.package.repository;
            license = pkgs.lib.licenses.mit;
            mainProgram = "elma";
            platforms = systems;
          };
        };

        default = self.packages.${pkgs.stdenv.hostPlatform.system}.elma;
      });

      apps = forAllSystems (pkgs: {
        default = {
          type = "app";
          program = pkgs.lib.getExe self.packages.${pkgs.stdenv.hostPlatform.system}.elma;
        };
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.elma ];
          packages = with pkgs; [
            cargo-insta
            clippy
            rust-analyzer
            rustfmt
          ];
          env.RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
