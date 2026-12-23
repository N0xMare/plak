{ pkgs }:

let
  inherit (pkgs) lib stdenv;
  isLinux = stdenv.hostPlatform.isLinux;

  # Read the pinned Rust channel directly from ./rust-toolchain.toml (zero pin drift).
  # Exact tool pins for workerd, ruff, cargo-nextest, cargo-deny, wasm-bindgen-cli,
  # and wasm-opt stay solely in tools/gate/dev-tools.pins (`just dev-tools install`).
  rustToolchain = (pkgs.rust-bin.fromRustupToolchainFile ../rust-toolchain.toml).override {
    extensions = [
      "clippy"
      "rustfmt"
      "llvm-tools-preview"
    ];
    targets = [
      "wasm32-unknown-unknown"
    ]
    ++ lib.optionals isLinux [
      "x86_64-unknown-linux-musl"
    ];
  };
in
pkgs.mkShell {
  name = "plak-dev";

  packages = [
    rustToolchain
    pkgs.just
    pkgs.jujutsu
    pkgs.python3
    pkgs.nodejs
    pkgs.pkg-config
    pkgs.git
    pkgs.llvmPackages.clang
  ]
  ++ lib.optionals isLinux [
    pkgs.pkgsStatic.stdenv.cc
  ];

  # Export unwrapped Clang and llvm-ar directly by store path (not on PATH, so host
  # `clang` stays Nix-wrapped) for wasm32-unknown-unknown so `ring` compiles cleanly
  # without Nix's glibc wrapper headers (matches tools/gate/wasm-clang.sh).
  CC_wasm32_unknown_unknown = "${pkgs.llvmPackages.clang-unwrapped}/bin/clang";
  AR_wasm32_unknown_unknown = "${pkgs.llvmPackages.bintools-unwrapped}/bin/llvm-ar";

  # Export musl cross-C compiler and rust-lld linker on Linux (matches tools/musl/musl-toolchain.sh).
  CC_x86_64_unknown_linux_musl = lib.optionalString isLinux "${pkgs.pkgsStatic.stdenv.cc}/bin/${pkgs.pkgsStatic.stdenv.cc.targetPrefix}cc";
  AR_x86_64_unknown_linux_musl = lib.optionalString isLinux "${pkgs.pkgsStatic.stdenv.cc.bintools.bintools}/bin/${pkgs.pkgsStatic.stdenv.cc.targetPrefix}ar";
  CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = lib.optionalString isLinux "rust-lld";
}
