{
  description = "f2filer - dual-pane file manager";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (pkgs: {
        default = pkgs.callPackage ./package.nix { };
      });

      # For a flake-based NixOS configuration: builds f2filer with the
      # system's nixpkgs (nixpkgs.overlays = [ f2filer.overlays.default ])
      overlays.default = final: prev: {
        f2filer = final.callPackage ./package.nix { };
      };

      devShells = forAllSystems (
        pkgs:
        let
          f2filer = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        in
        {
          default = pkgs.mkShell {
            inputsFrom = [ f2filer ];
            packages = with pkgs; [
              clippy
              rustfmt
              rust-analyzer
              ffmpeg # video preview (ffmpeg/ffprobe must be on PATH)
            ];
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath f2filer.runtimeLibs;
          };
        }
      );
    };
}
