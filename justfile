# List tasks
default:
    @just --list --unsorted

# Type-check, lint and test
check:
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test

# Run ralph against the current directory (pass flags after `--`)
run *ARGS:
    cargo run -- {{ARGS}}

# Re-run `cargo check` + tests on every save
watch:
    cargo watch -x check -x test

# Build the Nix package exactly as tome will
nix-build:
    nix build .#default
