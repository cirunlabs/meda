# Continuous Integration (CI) Setup

This document describes the CI/CD pipeline setup for the Meda project using GitHub Actions.

## Workflows

### 1. CI (`ci.yml`)

Runs on every push and pull request to `main`. All jobs run in parallel.

- **Lint and Format**: `rustfmt`, Clippy (`-D warnings`), docs build, trailing whitespace, LF line endings.
- **Unit Tests**: `cargo test --bins`.
- **Integration (matrix)**: the integration tests split into groups (`basic`, `vm-create`, `vm-create-image`, `vm-image-workflow`, `vm-ssh`, `vm-ssh-port-forward`, `vm-ssh-userdata`, `vm-run-image`, `vm-image-resources`, `vm-memory`), one runner each, with KVM.
  A bootstrapped asset dir (Ubuntu base image, cloud-hypervisor, firmware, ORAS) is cached in `/dev/shm` and hardlinked into each test's asset dir through `MEDA_TEST_SEED_ASSETS`, so tests do not re-download the base image. VM dirs stay on disk (cloud-hypervisor snapshots fail on tmpfs).
  `vm-memory` runs `tests/integration/memory.sh` instead of cargo tests: it checks that idle cold-booted and restored VMs hold on the host only what their guest uses, that memory a guest frees goes back to the host, and that restoring from a snapshot with zero pages punched out reaches a running VM no more than 100 ms later than from the same snapshot without holes. Its VM dirs live on a dedicated tmpfs mount (writes to `/dev/shm` fail with EDQUOT).
  SSH tests fail when SSH fails, and `vm-ssh` prints the guest boot journal so boot-time regressions show up in the log.
- **Advisories and Spelling**: `cargo audit`, `cargo machete`, secret grep, aspell. Informational, never fails.

### 2. goreleaser (`release.yml`)

Real release on tag pushes. Snapshot cross-compile (x86_64 + aarch64) on branch pushes and PRs only when release or build configuration changes.

## Configuration

### Required Secrets (Optional)
- `CODECOV_TOKEN`: For code coverage reporting to Codecov

### Cache Strategy
`.github/actions/rust` restores the pinned toolchain, the cargo registry and the target dir (including incremental state) from the newest cache of its kind (`test` or `lint`), then installs the toolchain if it was missing. `.github/actions/rust-save` drops the workspace's own binaries and saves a fresh cache per commit from the Unit Tests and Lint jobs on pushes to `main`.

The target dir lives in `/dev/shm` (`CARGO_TARGET_DIR`) and CI builds without debug info (`CARGO_PROFILE_DEV_DEBUG=0`): unpacking to disk and linking 85 MB debug binaries were the slowest parts of a warm job.

## Code Quality Standards

### Mandatory Checks (Will Fail PR)
- All Clippy warnings must be resolved
- Code must be properly formatted with `rustfmt`
- No trailing whitespace allowed
- Files must have consistent UTF-8 encoding

### Advisory Checks (Will Warn)
- Spelling issues in comments and documentation
- Security vulnerabilities in dependencies
- Potential hardcoded secrets
- Code coverage metrics

## Local Development

To run the same checks locally before pushing:

```bash
# Format code
cargo fmt

# Check formatting
cargo fmt --check

# Run Clippy with same settings as CI
cargo clippy --all-targets --all-features -- -D warnings

# Run security audit
cargo install cargo-audit
cargo audit

# Check for unused dependencies
cargo install cargo-machete
cargo machete

# Generate code coverage
cargo install cargo-tarpaulin
cargo tarpaulin --out html --output-dir ./coverage
```

## Best Practices

1. **Pre-commit**: Run `cargo fmt` and `cargo clippy` before committing
2. **Documentation**: Ensure all public functions have proper documentation
3. **Testing**: Write tests for new functionality
4. **Security**: Regularly update dependencies and review audit reports
5. **Comments**: Write clear, well-spelled comments for complex logic

## Troubleshooting

### Common CI Failures

1. **Clippy warnings**: Fix all warnings or use `#[allow(...)]` for intentional cases
2. **Format issues**: Run `cargo fmt` locally
3. **Line ending issues**:
   - Convert Windows line endings: `dos2unix src/*.rs`
   - Check encoding: `file src/*.rs` (should show ASCII or UTF-8 text)
   - Files detected as "C source, ASCII text" are acceptable for Rust files
4. **Unit test failures**:
   - For binary crates: use `cargo test --bins` instead of `cargo test --lib`
   - Check locally: `cargo test --bins` (unit tests) or `cargo test` (all tests)
5. **Test failures**: Ensure tests pass locally with system dependencies installed
6. **Cache issues**: Clear cache by updating `Cargo.lock` or changing cache keys

### Performance

- First run after dependency changes may be slow due to cache misses
- Subsequent runs should be faster due to aggressive caching
- Parallel job execution minimizes total CI time

## Monitoring

The CI setup provides comprehensive monitoring through:
- GitHub Actions status checks on PRs
- Step summaries with quality metrics
- Optional integration with external services (Codecov)
- Detailed logs for debugging failures