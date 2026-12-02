{
  description = "y3m: voice hub for tmux sessions";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    zig-overlay = {
      url = "github:mitchellh/zig-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    { nixpkgs, zig-overlay, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      # gpui-libghostty builds Ghostty from source and pins this Zig release.
      zig = zig-overlay.packages.${system}."0.17.0";
      runtimeLibraries = with pkgs; [
        fontconfig
        freetype
        libGL
        libxkbcommon
        libxml2
        llvmPackages_22.libcxx
        pipewire
        vulkan-loader
        wayland
      ];
    in
    {
      devShells.${system}.default = pkgs.mkShell {
        packages = with pkgs; [
          cargo
          clippy
          cmake
          curl
          pkg-config
          rust-analyzer
          rustc
          rustfmt
          wtype
          zig
        ];
        nativeBuildInputs = [ pkgs.rustPlatform.bindgenHook ];
        buildInputs = runtimeLibraries;
        # whisper.cpp only auto-detects SIMD through -march=native, which Nix strips, and
        # without SIMD inference is ~20x slower. These are forwarded to its CMake build.
        GGML_NATIVE = "OFF";
        GGML_SSE42 = "ON";
        GGML_AVX = "ON";
        GGML_AVX2 = "ON";
        GGML_BMI2 = "ON";
        GGML_FMA = "ON";
        GGML_F16C = "ON";
        shellHook = ''
          export LD_LIBRARY_PATH="${pkgs.lib.makeLibraryPath runtimeLibraries}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
        '';
      };
    };
}
