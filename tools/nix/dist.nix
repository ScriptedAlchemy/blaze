# The only bootstrap in the repository is a Linux ARM64 executable. The build
# runs there even for another target. Only that target's Nix tools fix up its
# executables. In particular the Linux builder never patches Mach-O files.
{ pkgs, builder, src, triple }:
let
  inherit (pkgs) lib;
  pin = builtins.fromJSON (builtins.readFile ../../.github/blaze-bootstrap.json);
  host = "aarch64-unknown-linux-gnu";
  archive = pin.targets.${host};
  bootstrap = builder.stdenvNoCC.mkDerivation {
    pname = "blaze-bootstrap";
    inherit (pin) version;
    src = builder.fetchurl {
      url = "${pin.release_base}/v${pin.version}/${archive.asset}";
      inherit (archive) sha256;
    };
    nativeBuildInputs = [ builder.autoPatchelfHook ];
    buildInputs = [ builder.stdenv.cc.cc.lib ];
    dontConfigure = true;
    dontBuild = true;
    dontStrip = true;
    installPhase = ''
      mkdir -p "$out/bin" "$out/share"
      cp blaze blaze-launcher blaze-fact-shim "$out/bin/"
      cp -r toolchain "$out/share/"
    '';
  };

  # Blaze accepts only real files under CARGO_HOME. Both the offline compiler
  # and toolchain_cut verify these archives against the checkout's lock.
  lock = builtins.fromTOML (builtins.readFile ../../Cargo.lock);
  crates = builtins.filter (p: p ? source) lock.package;
  stage = p:
    let
      name = "${p.name}-${p.version}.crate";
      file = builder.fetchurl {
        url = "https://static.crates.io/crates/${p.name}/${name}";
        sha256 = p.checksum;
      };
    in if p.source != "registry+https://github.com/rust-lang/crates.io-index"
       then throw "blaze-dist: unsupported source for ${name}: ${p.source}"
       else ''cp ${file} "$registry"/${lib.escapeShellArg name}'';

  version = lib.fileContents ../../crates/blaze-cli/RELEASE;
  built = builder.stdenvNoCC.mkDerivation {
    pname = "blaze-source-${triple}";
    inherit src version;
    BLAZE_GIT_SHA = src.shortRev or src.dirtyShortRev or "";
    nativeBuildInputs = [ bootstrap builder.jq ];
    dontConfigure = true;
    dontFixup = true;
    buildPhase = ''
      export HOME="$NIX_BUILD_TOP/home"
      export CARGO_HOME="$HOME/.cargo"
      registry="$CARGO_HOME/registry/cache/index.crates.io-1949cf8c6b5b557f"
      mkdir -p "$registry" "$HOME/.blaze"
      cp -r ${bootstrap}/share/toolchain "$HOME/.blaze/"
      chmod u+w "$HOME/.blaze/toolchain"
      ${lib.concatMapStringsSep "\n" stage crates}
      bash ${./build-dist.sh} ${triple} "$registry" "$NIX_BUILD_TOP/dist"
    '';
    installPhase = ''mv "$NIX_BUILD_TOP/dist" "$out"'';
  };
in
pkgs.stdenvNoCC.mkDerivation {
  pname = "blaze-dist";
  inherit version;
  dontUnpack = true;
  dontConfigure = true;
  dontBuild = true;
  dontStrip = true;
  nativeBuildInputs = lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.autoPatchelfHook ];
  buildInputs = lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.stdenv.cc.cc.lib ];
  installPhase = ''
    mkdir -p "$out/bin" "$out/libexec"
    cp -r ${built}/bin "$out/libexec/blaze"
    chmod -R u+w "$out/libexec/blaze"
    cp -r ${built}/share "$out/"
    for program in "$out"/libexec/blaze/*; do
      name=$(basename "$program")
      if [ "$name" != blaze ]; then ln -s "$program" "$out/bin/$name"; fi
    done
    cat > "$out/bin/blaze" <<EOF
    #!${pkgs.runtimeShell}
    set -eu
    PATH=${lib.makeBinPath [ pkgs.coreutils pkgs.diffutils ]} ${pkgs.runtimeShell} ${./install-shelf.sh} "$out/share/blaze/toolchain"
    exec "$out/libexec/blaze/blaze" "\$@"
    EOF
    chmod 755 "$out/bin/blaze"
  '';
  meta.mainProgram = "blaze";
}
