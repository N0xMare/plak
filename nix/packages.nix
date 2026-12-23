{
  pkgs,
}:

let
  inherit (pkgs) lib stdenv;
  isLinux = stdenv.hostPlatform.isLinux;

  cargoMeta = (builtins.fromTOML (builtins.readFile ../Cargo.toml)).workspace.package;
  cargoLock = builtins.fromTOML (builtins.readFile ../Cargo.lock);

  # Derive the pinned djs git revision directly from Cargo.lock (zero pin drift).
  # djs-core's build.rs and vm/mod.rs read sibling `../djs-libm/src` and
  # `../../builtins/gen/prelude*.js` relative to its manifest directory, which
  # nixpkgs' flat vendor directory strips unless linked alongside cargo-vendor-dir.
  djsHash = "sha256-iIUuws48A/TOSKLSJRND2Xocaqjm+T+BXQbhV/ara9s=";
  microMontyHash = "sha256-Rzm0eEOog2bwYVvqMXbKR/0fPg7w8oYUmhP27d8ptfI=";
  djsPkg = lib.findFirst (p: p.name == "djs-core") (throw "djs-core missing from Cargo.lock") cargoLock.package;
  djsRev = lib.last (lib.splitString "#" djsPkg.source);
  djsSrc = pkgs.fetchFromGitHub {
    owner = "earendil-works";
    repo = "djs";
    rev = djsRev;
    hash = djsHash;
  };

  # Read the pinned Rust channel directly from ./rust-toolchain.toml (zero pin drift).
  rustToolchain =
    let
      base = pkgs.rust-bin.fromRustupToolchainFile ../rust-toolchain.toml;
    in
    if isLinux then
      base.override {
        targets = [ "x86_64-unknown-linux-musl" ];
      }
    else
      base;

  rustPlatform = pkgs.makeRustPlatform {
    cargo = rustToolchain;
    rustc = rustToolchain;
  };

  cargoDeps = rustPlatform.importCargoLock {
    lockFile = ../Cargo.lock;
    outputHashes = {
      "djs-core-0.0.0" = djsHash;
      "micro-monty-0.0.4" = microMontyHash;
    };
  };

  # Include all workspace members and embedded fixtures while excluding
  # docs/nix files so documentation and module edits do not trigger rebuilds.
  src = lib.cleanSourceWith {
    src = ../.;
    filter =
      path: type:
      let
        rel = lib.removePrefix "${toString ../.}/" (toString path);
        top = builtins.head (lib.splitString "/" rel);
      in
      lib.cleanSourceFilter path type
      && !(builtins.elem top [
        "docs"
        "nix"
        "flake.nix"
        "flake.lock"
        "Justfile"
        ".agents"
        ".dev-tools"
        ".github"
        "target"
      ]);
  };

  muslTarget = "x86_64-unknown-linux-musl";

  mkPlakPackage =
    {
      pname,
      description,
      license ? lib.licenses.mit,
    }:
    stdenv.mkDerivation {
      inherit pname src cargoDeps;
      version = cargoMeta.version;

      nativeBuildInputs = [
        rustToolchain
        rustPlatform.cargoSetupHook
      ]
      ++ lib.optionals isLinux [
        pkgs.pkgsStatic.stdenv.cc
      ];

      # Keep a constant revision marker so commits touching only docs/ or nix/
      # preserve full Nix build cache hits via the filtered `src`.
      PLAK_SOURCE_REVISION = "nix";

      # Spec 06 §7.4: SQLite is bundled and source-ID-checked, never system SQLite.
      # Disable nixpkgs' cargoSetupHook cargoUseSystemLibs hook, which sets
      # LIBSQLITE3_SYS_USE_PKG_CONFIG=1 and forces dynamic -lsqlite3 linking.
      dontCargoUseSystemLibs = true;

      # Expose djs-libm and djs/builtins at the relative paths djs-core expects
      # when compiled from nixpkgs' flat cargo-vendor-dir.
      preBuild = ''
        if [ -d "$NIX_BUILD_TOP/cargo-vendor-dir/djs-libm-0.0.0" ]; then
          ln -sfn "$NIX_BUILD_TOP/cargo-vendor-dir/djs-libm-0.0.0" "$NIX_BUILD_TOP/cargo-vendor-dir/djs-libm"
        fi
        ln -sfn "${djsSrc}/builtins" "$NIX_BUILD_TOP/builtins"
      '';

      # On x86_64-linux, build static-PIE musl binaries matching tools/musl/musl-toolchain.sh:
      # Nix musl-gcc injects a dynamic loader for static PIE, while rust-lld links it natively.
      buildPhase =
        if isLinux then
          ''
            runHook preBuild
            export HOST_CC="${stdenv.cc}/bin/cc"
            export CC_x86_64_unknown_linux_musl="${pkgs.pkgsStatic.stdenv.cc}/bin/${pkgs.pkgsStatic.stdenv.cc.targetPrefix}cc"
            export AR_x86_64_unknown_linux_musl="${pkgs.pkgsStatic.stdenv.cc.bintools.bintools}/bin/${pkgs.pkgsStatic.stdenv.cc.targetPrefix}ar"
            export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="rust-lld"
            cargo build --locked --offline -j "$NIX_BUILD_CORES" \
              --profile release \
              --target ${muslTarget} \
              -p ${pname}
            runHook postBuild
          ''
        else
          ''
            runHook preBuild
            cargo build --locked --offline -j "$NIX_BUILD_CORES" \
              --profile release \
              -p ${pname}
            runHook postBuild
          '';

      installPhase =
        let
          binPath =
            if isLinux then "target/${muslTarget}/release/${pname}" else "target/release/${pname}";
        in
        ''
          runHook preInstall
          install -Dm755 ${binPath} "$out/bin/${pname}"
          runHook postInstall
        '';

      # Static-PIE musl binaries have no dynamic ELF interpreter to patch.
      dontPatchELF = isLinux;
      dontStrip = false;

      meta = {
        inherit description license;
        homepage = cargoMeta.repository;
        mainProgram = pname;
        platforms = [
          "x86_64-linux"
          "aarch64-darwin"
        ];
      };
    };

  plak = mkPlakPackage {
    pname = "plak";
    description = "Plak command-line client";
  };

  plak-host = mkPlakPackage {
    pname = "plak-host";
    description = "Standalone native Plak actor host";
    license = [
      lib.licenses.mit
      lib.licenses.asl20
    ];
  };

  plak-gateway = mkPlakPackage {
    pname = "plak-gateway";
    description = "Standalone Plak credential gateway";
  };

  plak-runner = mkPlakPackage {
    pname = "plak-runner";
    description = "Standalone Plak workspace runner";
  };
in
{
  inherit
    plak
    plak-host
    plak-gateway
    plak-runner
    ;
  default = plak;
}
