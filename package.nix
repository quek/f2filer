# The f2filer package. flake.nix builds it with the flake's nixpkgs; a
# channel-based NixOS configuration can build it with the system's own
# nixpkgs, so that f2filer runs against the same Mesa/glibc as the system:
#
#   users.users.<name>.packages = [
#     (pkgs.callPackage /path/to/f2filer/package.nix { })
#   ];
{
  lib,
  rustPlatform,
  pkg-config,
  alsa-lib,
  zstd,
  libGL,
  libxkbcommon,
  wayland,
  libx11,
  libxcursor,
  libxrandr,
  libxi,
}:

let
  # eframe/winit load these with dlopen() at runtime instead of linking them,
  # so they never show up in the binary's NEEDED entries and must be added
  # to its RUNPATH (package) or LD_LIBRARY_PATH (dev shell) explicitly.
  runtimeLibs = [
    libGL
    libxkbcommon
    wayland
    libx11
    libxcursor
    libxrandr
    libxi
  ];
in
rustPlatform.buildRustPackage {
  pname = "f2filer";
  version = (lib.importTOML ./Cargo.toml).package.version;

  # Only what the build reads. Used from a working tree (callPackage on this
  # file), the whole folder would otherwise be copied to the store, target/
  # included.
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./build.rs
      ./src
      ./assets
    ];
  };
  cargoLock.lockFile = ./Cargo.lock;

  nativeBuildInputs = [ pkg-config ];
  # zstd: nixpkgs' Rust build links zstd-sys (zip's zstd codec) against
  # the system library instead of compiling the bundled copy
  buildInputs = [
    alsa-lib
    zstd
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
    patchelf --add-rpath ${lib.makeLibraryPath runtimeLibs} $out/bin/f2filer
  '';

  passthru = { inherit runtimeLibs; };

  meta = {
    description = "Dual-pane file manager with vim-like key bindings";
    license = lib.licenses.mit;
    mainProgram = "f2filer";
    platforms = lib.platforms.linux;
  };
}
