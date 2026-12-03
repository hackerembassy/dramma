{ pkgs ? import <nixpkgs> {} }:

pkgs.mkShell {
  buildInputs = with pkgs; [
    rustc
    cargo
    clippy
    rustfmt
    pkg-config
    patchelf

    # Libraries needed for slint and serialport
    fontconfig.dev
    systemd.dev
    wayland
    libxkbcommon
    libGL
    libX11
    libXcursor
    libXrandr
    libXi
    openssl
    alsa-lib
    python3
  ];

  shellHook = ''
    export LD_LIBRARY_PATH=${pkgs.lib.makeLibraryPath [
      pkgs.wayland
      pkgs.libxkbcommon
      pkgs.libGL
      pkgs.libX11
      pkgs.libXcursor
      pkgs.libXrandr
      pkgs.libXi
      pkgs.alsa-lib
    ]}
    echo "Rust development environment"
    echo "Rust version: $(rustc --version)"
    echo "Cargo version: $(cargo --version)"
  '';
}
