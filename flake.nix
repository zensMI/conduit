{
  description = "Conduit: lazy-loading MCP hub, skill router, and process supervisor";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = f:
        nixpkgs.lib.genAttrs systems (system:
          f (import nixpkgs { inherit system; }));
    in
    {
      packages = forAllSystems (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "conduit";
          version = "0.5.0";
          src = ./.;

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          nativeCheckInputs = [ pkgs.python3 ];

          meta = with pkgs.lib; {
            description = "Global Meta-MCP Router in Rust with FTS5/fuzzy skill & tool search, lazy-spawning, and TTL auto-shutdown";
            homepage = "https://github.com/zensMI/conduit";
            license = licenses.mit;
            mainProgram = "conduit";
          };
        };
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          buildInputs = with pkgs; [
            cargo
            rustc
            rustfmt
            clippy
            python3
          ];
        };
      });
    };
}
