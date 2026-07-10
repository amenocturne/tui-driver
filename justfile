default:
    @just --list

setup:
    cargo build

run *args:
    cargo run -- {{args}}

build mode="debug":
    @if [ "{{mode}}" = "release" ]; then cargo build --release; else cargo build; fi

test *args:
    cargo test --workspace {{args}}

fmt:
    cargo fmt

lint:
    cargo clippy --workspace -- -D warnings

clean:
    cargo clean

hook-pre-commit:
    @echo "pre-commit: checking formatting..."
    @cargo fmt --check 2>/dev/null || true

hooks-install:
    git config core.hooksPath .githooks
