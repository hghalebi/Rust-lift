# Default recipe running all checks
default: ci

# Run all CI checks locally
ci: fmt-check clippy test doc

# Format code
fmt:
    cargo fmt

# Check formatting (CI mode)
fmt-check:
    cargo fmt --all -- --check

# Run Clippy with strict warnings
clippy:
    cargo clippy --all-targets --all-features -- -D warnings

# Run all tests
test:
    cargo test --all-features

# Build documentation
doc:
    cargo doc --no-deps --all-features

# Run ALL GitHub Actions locally using act
act:
    act --container-architecture linux/amd64

# Run specific workflows
act-ci:
    act -j checks --container-architecture linux/amd64

act-docs:
    act -j build --container-architecture linux/amd64

act-release:
    act -j release-plz --container-architecture linux/amd64
