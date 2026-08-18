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

        # A container image for web/server.py: a small form in front of the
        # real `flake2buck` -> `buck2 build` pipeline. Built entirely by nix
        # (`nix build .#webImage`, which prints a script that streams a
        # docker-archive image to stdout) rather than by installing packages
        # inside a Dockerfile -- see web/README.md for why, and for the
        # threat model this container operates under.
        packages.webImage =
          let
            webApp = pkgs.runCommand "flake2buck-web-app" { } ''
              mkdir -p $out
              cp ${./web/server.py} $out/server.py
              mkdir -p $out/templates
              cp ${./web/templates/index.html} $out/templates/index.html
            '';

            entrypoint = pkgs.writeShellScriptBin "flake2buck-web-entrypoint" ''
              exec ${pkgs.python3}/bin/python3 -u ${webApp}/server.py
            '';

            contents = [
              pkgs.buck2
              pkgs.nix
              pkgs.patchelf
              pkgs.cacert
              pkgs.bashInteractive
              pkgs.coreutils
              pkgs.dockerTools.fakeNss
              self.packages.${system}.default
              entrypoint
            ];
          in
          pkgs.dockerTools.streamLayeredImage {
            name = "flake2buck-web";
            tag = "latest";
            inherit contents;

            # Registers this image's own store paths into a nix database
            # baked into the image, and roots them against GC, so the `nix`
            # binary running *inside* the container (building whatever flake
            # a visitor submits) knows they're already valid rather than
            # trying to re-fetch or rebuild them.
            includeNixDB = true;

            extraCommands = ''
              mkdir -p etc/nix root tmp
              printf 'experimental-features = nix-command flakes\nsandbox = false\n' > etc/nix/nix.conf
            '';

            config = {
              Cmd = [ "${entrypoint}/bin/flake2buck-web-entrypoint" ];
              WorkingDir = "/root";
              Env = [
                "HOME=/root"
                "USER=root"
                "PATH=${pkgs.lib.makeBinPath contents}"
                "NIX_CONFIG=experimental-features = nix-command flakes\nsandbox = false"
                "SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
                "NIX_SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
              ];
              ExposedPorts = {
                "8080/tcp" = { };
              };
            };
          };
      });
}
