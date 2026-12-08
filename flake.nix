{
  description = "y3m: voice hub for tmux sessions";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
      ...
    }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      inherit (pkgs) lib;
      craneLib = crane.mkLib pkgs;
      # gpui-libghostty builds Ghostty from source, which needs Zig 0.17.x. zig-overlay's
      # binaries detect musl as the native libc inside the build sandbox, so use nixpkgs'.
      zig = pkgs.zig_0_17;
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
      runtimePrograms = with pkgs; [
        curl
        libnotify
        tmux
        wtype
      ];
      # whisper.cpp only auto-detects SIMD through -march=native, which Nix strips, and
      # without SIMD inference is ~20x slower. These are forwarded to its CMake build.
      ggmlFlags = {
        GGML_NATIVE = "OFF";
        GGML_SSE42 = "ON";
        GGML_AVX = "ON";
        GGML_AVX2 = "ON";
        GGML_BMI2 = "ON";
        GGML_FMA = "ON";
        GGML_F16C = "ON";
      };
      ghosttyZigDeps = pkgs.callPackage ./nix/ghostty-zig-deps.nix { };

      src = craneLib.cleanCargoSource ./.;
      cargoVendorDir = craneLib.vendorCargoDeps {
        inherit src;
        # gpui-libghostty copies its bundled Ghostty source with fs::copy, which keeps the
        # store's read-only modes, and then fails to write its patches over the copies.
        overrideVendorCargoPackage =
          p: drv:
          if p.name == "gpui-libghostty" then
            drv.overrideAttrs (_: {
              postPatch = ''
                substituteInPlace build_support/ghostty.rs --replace-fail \
                  'fs::copy(upstream.join(name), output)?;' \
                  'fs::copy(upstream.join(name), &output)?;
                  use std::os::unix::fs::PermissionsExt;
                  let mode = fs::metadata(&output)?.permissions().mode();
                  fs::set_permissions(&output, fs::Permissions::from_mode(mode | 0o200))?;'
              '';
            })
          else
            drv;
      };

      commonArgs = ggmlFlags // {
        inherit src cargoVendorDir;
        strictDeps = true;
        nativeBuildInputs = [
          pkgs.cmake
          pkgs.pkg-config
          pkgs.rustPlatform.bindgenHook
          zig
        ];
        buildInputs = runtimeLibraries;
        # cmake is only here for whisper-rs-sys's build script.
        dontUseCmakeConfigure = true;
        # The sandbox has no network, so Zig finds Ghostty's packages already in its package
        # cache. GHOSTTY_ZIG_SYSTEM_PACKAGE_DIR would pass --system, which also switches
        # Ghostty to system harfbuzz, oniguruma and the rest instead of its bundled ones.
        GHOSTTY_ZIG_PACKAGE_CACHE_DIR = "${ghosttyZigDeps}";
      };
      cargoArtifacts = craneLib.buildDepsOnly commonArgs;
      y3m = craneLib.buildPackage (
        commonArgs
        // {
          inherit cargoArtifacts;
          nativeBuildInputs = commonArgs.nativeBuildInputs ++ [ pkgs.makeWrapper ];
          # gpui dlopens most of these, so they go on the rpath after fixup shrinks it.
          # Programs go last on PATH so the user's tmux, whose server must match the client, wins.
          postFixup = ''
            patchelf --add-rpath ${lib.makeLibraryPath runtimeLibraries} $out/bin/y3m
            wrapProgram $out/bin/y3m --suffix PATH : ${lib.makeBinPath runtimePrograms}
          '';
          meta.mainProgram = "y3m";
        }
      );
    in
    {
      packages.${system} = {
        default = y3m;
        inherit y3m;
        ghostty-zig-deps = ghosttyZigDeps;
      };

      overlays.default = _final: _prev: { y3m = self.packages.${system}.y3m; };

      checks.${system} = {
        inherit y3m;
        clippy = craneLib.cargoClippy (commonArgs // { inherit cargoArtifacts; });
      };

      devShells.${system}.default = pkgs.mkShell (
        ggmlFlags
        // {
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
          shellHook = ''
            export LD_LIBRARY_PATH="${lib.makeLibraryPath runtimeLibraries}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
          '';
        }
      );
    };
}
