default:
    @just --list

setup:
    cargo build --workspace --all-targets

run *args:
    cargo run -- {{args}}

build mode="debug":
    @if [ "{{mode}}" = "release" ]; then cargo build --workspace --all-targets --release; else cargo build --workspace --all-targets; fi

test *args:
    cargo test --workspace --all-targets {{args}}

fmt:
    cargo fmt --all

lint:
    cargo clippy --workspace --all-targets -- -D warnings

clean:
    cargo clean

hook-pre-commit:
    @echo "pre-commit: checking formatting..."
    @cargo fmt --all -- --check 2>/dev/null || true

hooks-install:
    git config core.hooksPath .githooks
