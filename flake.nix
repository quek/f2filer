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

      # eframe/winit load these with dlopen() at runtime instead of linking them,
      # so they never show up in the binary's NEEDED entries and must be added
      # to its RUNPATH (package) or LD_LIBRARY_PATH (dev shell) explicitly.
      runtimeLibs =
        pkgs: with pkgs; [
          libGL
          libxkbcommon
          wayland
          libx11
          libxcursor
          libxrandr
          libxi
        ];
    in
    {
      packages = forAllSystems (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "f2filer";
          version = "0.1.0";
          src = self;
          cargoLock.lockFile = ./Cargo.lock;

          nativeBuildInputs = [ pkgs.pkg-config ];
          # zstd: nixpkgs' Rust build links zstd-sys (zip's zstd codec) against
          # the system library instead of compiling the bundled copy
          buildInputs = [
            pkgs.alsa-lib
            pkgs.zstd
          ];

          # Menu entry and icon; the desktop file's name matches the app_id the
          # window reports, so docks and task switchers find the icon too
          postInstall = ''
            install -Dm644 assets/f2filer.desktop $out/share/applications/f2filer.desktop
            install -Dm644 assets/icon.png $out/share/icons/hicolor/256x256/apps/f2filer.png
          '';

          # RUNPATH rather than an LD_LIBRARY_PATH wrapper: a wrapper's variable
          # would leak into every program f2filer launches (xdg-open, editors…)
          postFixup = ''
            patchelf --add-rpath ${pkgs.lib.makeLibraryPath (runtimeLibs pkgs)} $out/bin/f2filer
          '';

          meta = {
            description = "Dual-pane file manager with vim-like key bindings";
            license = pkgs.lib.licenses.mit;
            mainProgram = "f2filer";
            platforms = pkgs.lib.platforms.linux;
          };
        };
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.default ];
          packages = with pkgs; [
            clippy
            rustfmt
            rust-analyzer
            ffmpeg # video preview (ffmpeg/ffprobe must be on PATH)
          ];
          LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (runtimeLibs pkgs);
        };
      });
    };
}
