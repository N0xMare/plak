# Sourced by the host build and gates. Nix's native Clang wrapper injects
# glibc headers even for wasm. Use its own compiler, not a store-wide search.
plak_wasm_clang() {
    [ -z "${CC_wasm32_unknown_unknown+x}" ] || return 0
    [ "$(uname -s)" = Linux ] || return 0
    local _plak_wasm_clang_path _plak_wasm_orig_cc _plak_wasm_compiler
    _plak_wasm_clang_path=$(command -v clang) || return 0
    _plak_wasm_clang_path=$(readlink -f "$_plak_wasm_clang_path") || return 0
    case "$_plak_wasm_clang_path" in
        */nix/store/*-clang-wrapper-*/bin/clang*)
            _plak_wasm_orig_cc=${_plak_wasm_clang_path%/bin/*}/nix-support/orig-cc
            [ -r "$_plak_wasm_orig_cc" ] || return 0
            _plak_wasm_compiler=$(cat "$_plak_wasm_orig_cc")/bin/clang || return 0
            [ -x "$_plak_wasm_compiler" ] || return 0
            export CC_wasm32_unknown_unknown="$_plak_wasm_compiler"
            ;;
    esac
}
