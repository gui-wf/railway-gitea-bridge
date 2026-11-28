{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, flake-utils, rust-overlay, ... }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };
        rust = pkgs.rust-bin.stable.latest.default;
        lib = pkgs.lib;
      in {
        packages.rgb = let
          cliSrc = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [ ./cli ];
          };
        in pkgs.stdenvNoCC.mkDerivation {
          name = "rgb";
          src = cliSrc;
          nativeBuildInputs = [ pkgs.makeWrapper ];
          installPhase = ''
            install -Dm755 cli/rgb $out/bin/rgb
            wrapProgram $out/bin/rgb --prefix PATH : ${lib.makeBinPath [
              pkgs.curl pkgs.gnugrep pkgs.gnused pkgs.coreutils pkgs.openssh pkgs.jq pkgs.xdg-utils
            ]}
            install -Dm644 cli/completions/rgb.fish $out/share/fish/vendor_completions.d/rgb.fish
            install -Dm644 cli/completions/rgb.bash $out/share/bash-completion/completions/rgb
            install -Dm644 cli/completions/rgb.zsh $out/share/zsh/site-functions/_rgb
          '';
        };

        packages.default = self.packages.${system}.rgb;

        devShells.default = pkgs.mkShell {
          buildInputs = [
            rust
            pkgs.railway
            pkgs.pkg-config
            pkgs.openssl
            self.packages.${system}.rgb
          ];

          RUST_LOG = "railway_gitea_bridge=debug";
          RGB_BRIDGE_URL = "https://railway-gitea-bridge-production.up.railway.app";
        };
      });
}
