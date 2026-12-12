{
  description = "blaze: source-built compiler, distributed services and development shells";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, rust-overlay, flake-utils }:
    flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ] (system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };
        # The one toolchain blaze is pinned to: the dated nightly in pins/toolchain. The
        # retained bump scripts also move the rust-overlay input when a newer nightly needs it.
        # rust-src is for rust-analyzer in an editor; blaze reads its own library/ shelf.
        pin = pkgs.lib.removePrefix "nightly-" (pkgs.lib.fileContents ./pins/toolchain);
        rust = pkgs.rust-bin.nightly.${pin}.default.override {
          extensions = [ "rust-src" ];
        };
        nightly = pkgs.rust-bin.nightly.${pin}.default.override {
          extensions = [ "rustc-codegen-cranelift-preview" ];
        };
        # Inspection and benchmark tools only. The compiler uses its own emitter.
        llvmPin = builtins.fromJSON (builtins.readFile ./pins/llvm.json);
        triple = {
          x86_64-linux = "x86_64-unknown-linux-gnu";
          aarch64-linux = "aarch64-unknown-linux-gnu";
          aarch64-darwin = "aarch64-apple-darwin";
        }.${system};
        llvm =
          let pin = llvmPin.targets.${triple} or (throw "pins/llvm.json has no LLVM tools for ${triple}");
          in pkgs.stdenv.mkDerivation {
            pname = "blaze-llvm";
            inherit (llvmPin) version;
            src = pkgs.fetchurl { url = "${llvmPin.release}/${pin.name}"; inherit (pin) sha256; };
            nativeBuildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.autoPatchelfHook ];
            buildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.stdenv.cc.cc.lib ];
            dontConfigure = true;
            dontBuild = true;
            dontStrip = true;
            installPhase = "cp -r . $out";
          };
        scripts = {
          packages = [ pkgs.uv pkgs.python313 pkgs.nodejs ];
          UV_PYTHON = "${pkgs.python313}/bin/python3";
          UV_PYTHON_DOWNLOADS = "never";
        };
        bench = {
          packages = [
            rust
            pkgs.python313
            pkgs.uv
            pkgs.nodejs
            pkgs.git
            pkgs.pkg-config
            pkgs.openssl
            llvm
            pkgs.libffi
            pkgs.libxml2
            pkgs.zlib
            pkgs.ncurses
          ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            pkgs.alsa-lib
            pkgs.udev
            pkgs.wayland
            pkgs.libxkbcommon
            pkgs.mold
            pkgs.wild
          ] ++ [
            pkgs.dioxus-cli
          ];
          BLAZE_NIGHTLY = "${nightly}";
          inherit (scripts) UV_PYTHON UV_PYTHON_DOWNLOADS;
          hardeningDisable = [ "all" ];
        };
        dist = import ./tools/nix/dist.nix {
          inherit pkgs triple;
          src = self;
          builder = nixpkgs.legacyPackages.aarch64-linux;
        };
        duckdb =
          assert pkgs.duckdb.version == "1.5.5";
          pkgs.duckdb;
        daemon = pkgs.runCommand "blaze-${dist.version}" {
          nativeBuildInputs = [ pkgs.makeWrapper ];
          meta.mainProgram = "blaze";
        } ''
          mkdir -p "$out/bin"
          for bin in ${dist}/bin/*; do
            makeWrapper "$bin" "$out/bin/$(basename "$bin")" --set BLAZE_DUCKDB ${duckdb}/bin/duckdb
          done
        '';
        run = daemon;
      in {
        packages = {
          default = daemon;
          blaze = daemon;
          inherit dist daemon run duckdb;
          inherit llvm;
        };
        apps.default = {
          type = "app";
          program = "${run}/bin/blaze";
        };
        apps.blaze = {
          type = "app";
          program = "${run}/bin/blaze";
        };
        apps.duckdb = {
          type = "app";
          program = "${duckdb}/bin/duckdb";
        };
        devShells.default = pkgs.mkShell ({
          packages = scripts.packages ++ [ pkgs.rustup llvm pkgs.unixtools.ps ];
          inherit (scripts) UV_PYTHON UV_PYTHON_DOWNLOADS;
          RUSTUP_TOOLCHAIN = pkgs.lib.fileContents ./pins/toolchain;
          BLAZE_DUCKDB = "${duckdb}/bin/duckdb";
          hardeningDisable = [ "all" ];
        } // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-Clinker-features=-lld";
        });
        devShells.wasm = pkgs.mkShell {
          packages = scripts.packages ++ [ pkgs.rustup llvm pkgs.wasmtime pkgs.wasm-tools pkgs.wasm-bindgen-cli ];
          inherit (scripts) UV_PYTHON UV_PYTHON_DOWNLOADS;
          RUSTUP_TOOLCHAIN = pkgs.lib.fileContents ./pins/toolchain;
          hardeningDisable = [ "all" ];
        };
        devShells.bench = pkgs.mkShell bench;
        devShells.scripts = pkgs.mkShell scripts;
        devShells.bench-bun = (pkgs.mkShell.override { stdenv = pkgs.llvmPackages_23.stdenv; }) {
          packages = [
            (pkgs.rust-bin.nightly."2026-09-15".default.override { extensions = [ "rust-src" ]; })
            pkgs.python313
            pkgs.uv
            pkgs.nodejs
            pkgs.git
            pkgs.curl
            pkgs.unzip
            pkgs.xz
            pkgs.pkg-config
            pkgs.cmake
            pkgs.ninja
            pkgs.nasm
            pkgs.go
            pkgs.bun
            pkgs.perl
            pkgs.ruby
            pkgs.libtool
            pkgs.llvmPackages_23.clang
            pkgs.llvmPackages_23.llvm
            pkgs.llvmPackages_23.lld
          ];
          hardeningDisable = [ "all" ];
          inherit (scripts) UV_PYTHON UV_PYTHON_DOWNLOADS;
          shellHook = ''
            export CC=${pkgs.llvmPackages_23.clang}/bin/clang CXX=${pkgs.llvmPackages_23.clang}/bin/clang++
            export AR=${pkgs.llvmPackages_23.llvm}/bin/llvm-ar RANLIB=${pkgs.llvmPackages_23.llvm}/bin/llvm-ranlib
          '' + pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
            export NIX_CFLAGS_LINK="''${NIX_CFLAGS_LINK:+$NIX_CFLAGS_LINK }-fuse-ld=lld"
          '';
        };
        devShells.bench-zed = pkgs.mkShell (bench // {
          packages = bench.packages ++ [ pkgs.cmake pkgs.protobuf ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            pkgs.curl
            pkgs.fontconfig
            pkgs.freetype
            pkgs.libgit2
            pkgs.sqlite
            pkgs.zstd
            pkgs.glib
            pkgs.libva
            pkgs.vulkan-loader
            pkgs.libglvnd
            pkgs.libx11
            pkgs.libxcb
            pkgs.libdrm
            pkgs.libgbm
            pkgs.libxcomposite
            pkgs.libxdamage
            pkgs.libxext
            pkgs.libxfixes
            pkgs.libxrandr
          ];
          PROTOC = "${pkgs.protobuf}/bin/protoc";
        } // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          CXXFLAGS = "-I${pkgs.glib.dev}/include/glib-2.0 -I${pkgs.glib.out}/lib/glib-2.0/include";
          ZSTD_SYS_USE_PKG_CONFIG = "1";
        } // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          LK_CUSTOM_WEBRTC = pkgs.fetchzip {
            url = "https://github.com/zed-industries/livekit-rust-sdks/releases/download/webrtc-0001d84-4/webrtc-linux-x64-release.zip";
            sha256 = "0hlv1p6fi1lgfdyq8q49gghbqbqnq50icrw7i25g2qwqmpf2jyi7";
          };
        });
      });
}
