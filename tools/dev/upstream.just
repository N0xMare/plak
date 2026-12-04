set working-directory := '../..'
set positional-arguments

[doc("look up upstream stable releases; optionally compare native request shapes")]
check *ARGS:
    python3 tools/dev/upstream_currency.py check "$@"

[doc("verify the recorded upstream snapshot without accessing the network")]
verify:
    python3 tools/dev/upstream_currency.py verify
