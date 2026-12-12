{
  description = "blaze: source-built compiler, distributed helpers, Nix unit graphs and process controls for the merged fork";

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
        # The pinned LLVM used by the fork's active `blaze-cli/llvm` release-export path and
        # `crates/blaze-llvm-abi`. pins/llvm.json supplies archive identities; pin.rs accepts
        # only the matching LLVM_SYS_231_PREFIX. Upstream's newer non-LLVM direction is not
        # substituted while the fork release workflow and smoke controls still require this path.
        llvmPin = builtins.fromJSON (builtins.readFile ./pins/llvm.json);
        triple = {
          x86_64-linux = "x86_64-unknown-linux-gnu";
          aarch64-linux = "aarch64-unknown-linux-gnu";
          aarch64-darwin = "aarch64-apple-darwin";
        }.${system};
        llvm =
          let pin = llvmPin.targets.${triple} or (throw "pins/llvm.json has no LLVM for ${triple}: run the llvm workflow");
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
        llvmEnv = { LLVM_SYS_231_PREFIX = "${llvm}"; };
        scripts = {
          packages = [ pkgs.uv pkgs.python313 pkgs.nodejs ];
          UV_PYTHON = "${pkgs.python313}/bin/python3";
          UV_PYTHON_DOWNLOADS = "never";
        };
        bench = llvmEnv // {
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
        rustPlatform = pkgs.makeRustPlatform {
          cargo = rust;
          rustc = rust;
        };
        src = self;
        version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
        dist = rustPlatform.buildRustPackage {
          pname = "blaze-dist";
          inherit version src;
          BLAZE_GIT_SHA = self.shortRev or self.dirtyShortRev or "";
          cargoLock.lockFile = ./Cargo.lock;
          doCheck = false;
          LLVM_SYS_231_PREFIX = "${llvm}";
          auditable = false;
          buildPhase = ''
            runHook preBuild
            cargo build --release --locked --offline --target ${triple} --features blaze-cli/llvm --bins -p blaze-cli -p blaze-launcher -p blaze-fact-shim -p blaze-dist-local -p blaze-serve
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            mkdir -p $out/bin $out/share/blaze
            for binary in blaze blaze-launcher blaze-fact-shim blaze-dist-local blaze-serve; do
              install -m 755 target/${triple}/release/$binary $out/bin/$binary
            done
            cp -r library $out/share/blaze/library
            runHook postInstall
          '';
        };
        duckdb =
          assert pkgs.duckdb.version == "1.5.5";
          pkgs.duckdb;
        daemon = pkgs.runCommand "blaze-${version}" {
          nativeBuildInputs = [ pkgs.makeWrapper ];
          meta.mainProgram = "blaze";
        } ''
          mkdir -p $out/bin
          for bin in ${dist}/bin/*; do
            makeWrapper $bin $out/bin/$(basename $bin) --prefix PATH : ${rust}/bin \
              --set BLAZE_DUCKDB ${duckdb}/bin/duckdb
          done
        '';
        run = pkgs.writeShellScriptBin "blaze" ''
          export PATH=${daemon}/bin:${rust}/bin:$PATH
          exec ${daemon}/bin/blaze "$@"
        '';

        guiLibs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux (with pkgs; [
          libGL
          libxkbcommon
          wayland
          libx11
          libxcursor
          libxi
          libxrandr
          libxcb
        ]);
        libPath = pkgs.lib.makeLibraryPath guiLibs;

        # tools/nix/units.nix and tools/nix/units/*.json provide per-cargo-unit Nix graphs.
        # The gate's Nix graph/process controls exercise refresh_nix_graphs.py and these graphs.
        units = json: import ./tools/nix/units.nix {
          inherit pkgs rust guiLibs json;
          repo = ./.;
          gitSha = self.shortRev or self.dirtyShortRev or "";
        };
        lifeUnits =
          if builtins.pathExists ./crates/blaze-api/Cargo.toml
          then units ./tools/nix/units/life.json
          else throw "the retained Nix life demo requires the removed blaze-api/live protocol; port its source CLI bridge before claiming live-demo acceptance";
        life-bin = pkgs.runCommand "blaze-life-bin" { nativeBuildInputs = [ pkgs.makeWrapper ]; } ''
          mkdir -p $out/bin
          makeWrapper ${builtins.head lifeUnits.roots}/bin/life $out/bin/life \
            --prefix LD_LIBRARY_PATH : ${libPath}
        '';
        # The deleted crates/blaze-graph path is intentionally absent from this fileset. Its
        # scheduler mechanisms have moved into surviving blaze-core/blaze-spin/blaze-mem homes;
        # the Nix graph generator must be regenerated after code resolution if a unit still names it.
        lifeSource = if builtins.pathExists ./crates/blaze-api/Cargo.toml then pkgs.lib.fileset.toSource {
          root = ./.;
          fileset = pkgs.lib.fileset.unions [
            ./Cargo.toml
            ./apps/Cargo.toml
            ./Cargo.lock
            ./apps/Cargo.lock
            ./demo/life
            ./crates/blaze-api
            ./crates/blaze-bytes
            ./crates/blaze-check
            ./crates/blaze-core
            ./crates/blaze-format
            ./crates/blaze-ids
            ./crates/blaze-inproc
            ./crates/blaze-inproc-rt
            ./library/blaze_inproc_rt
            ./crates/blaze-live
            ./crates/blaze-mem
            ./crates/blaze-phf
            ./crates/blaze-protocol
            ./crates/blaze-query
            ./crates/blaze-query-macros
            ./crates/blaze-radix
            ./crates/blaze-reclaim
            ./crates/blaze-rng
            ./crates/blaze-sha256
            ./crates/intern
            ./crates/stdx
            ./vendor/blake3-servil
          ];
        } else throw "the retained Nix life source needs its removed blaze-api/live dependencies and a current source CLI bridge";
        lifeVendor = pkgs.rustPlatform.importCargoLock { lockFile = ./demo/life/Cargo.lock; };
        life = pkgs.writeShellScriptBin "blaze-life" ''
          export BLAZE_LIFE_SOURCE=${lifeSource} BLAZE_LIFE_VENDOR=${lifeVendor}
          export BLAZE_LIFE_DAEMON_BINS=${dist}/bin BLAZE_LIFE_PREBUILT=${life-bin}/bin/life
          export BLAZE_LIFE_PATH=${rust}/bin${pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ":${pkgs.stdenv.cc}/bin"}
          export BLAZE_LIFE_LIBS=${libPath}
          exec ${pkgs.python3}/bin/python3 -I ${./tools/nix/life_launch.py} "$@"
        '';
      in {
        packages = {
          default = daemon;
          blaze = daemon;
          inherit dist daemon run life life-bin duckdb;
          inherit llvm;
        };
        apps.default = {
          type = "app";
          program = "${run}/bin/blaze";
        };
        apps.life = {
          type = "app";
          program = "${life}/bin/blaze-life";
        };
        apps.blaze = {
          type = "app";
          program = "${run}/bin/blaze";
        };
        apps.duckdb = {
          type = "app";
          program = "${duckdb}/bin/duckdb";
        };
        devShells.default = pkgs.mkShell (llvmEnv // {
          packages = scripts.packages ++ [ pkgs.rustup llvm pkgs.unixtools.ps ];
          inherit (scripts) UV_PYTHON UV_PYTHON_DOWNLOADS;
          RUSTUP_TOOLCHAIN = pkgs.lib.fileContents ./pins/toolchain;
          BLAZE_DUCKDB = "${duckdb}/bin/duckdb";
          hardeningDisable = [ "all" ];
        } // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-Clinker-features=-lld";
        });
        devShells.wasm = pkgs.mkShell (llvmEnv // {
          packages = scripts.packages ++ [ pkgs.rustup llvm pkgs.wasmtime pkgs.wasm-tools pkgs.wasm-bindgen-cli ];
          inherit (scripts) UV_PYTHON UV_PYTHON_DOWNLOADS;
          RUSTUP_TOOLCHAIN = pkgs.lib.fileContents ./pins/toolchain;
          hardeningDisable = [ "all" ];
        });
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
