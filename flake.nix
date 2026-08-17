{
  description = "Generate a buck2 project whose targets mirror a nix flake's build closure.";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs { inherit system; };
      in
      {
        packages.default = pkgs.rustPlatform.buildRustPackage {
          pname = "flake2buck";
          version = "0.1.0";

          src = self;
          cargoLock.lockFile = ./Cargo.lock;

          # The one test is an integration test that shells out to `buck2`
          # and needs real filesystem/network access to build a flake — it
          # doesn't work inside nix's sandboxed build environment. Run it
          # the normal way (`cargo test`) from a checkout instead.
          doCheck = false;

          # flake2buck shells out to `nix` at runtime (to build flakes and
          # read derivation closures); it needs to actually be on PATH for
          # the tool to work, not just at build time.
          nativeBuildInputs = [ pkgs.makeWrapper ];
          postInstall = ''
            wrapProgram $out/bin/flake2buck --prefix PATH : ${pkgs.lib.makeBinPath [ pkgs.nix ]}
          '';

          meta = {
            description = "Generate a buck2 project whose targets mirror a nix flake's build closure";
            homepage = "https://github.com/codegod100/flake2buck";
            mainProgram = "flake2buck";
          };
        };

        apps.default = flake-utils.lib.mkApp {
          drv = self.packages.${system}.default;
        };

        devShells.default = pkgs.mkShell {
          packages = [ pkgs.cargo pkgs.rustc pkgs.rustfmt pkgs.clippy pkgs.buck2 pkgs.nix ];
        };
      });
}
