# netsim - a network simulation tool for multi-device use cases.

Netsim simulates wireless radios (Bluetooth, Wi-Fi, UWB, NFC, and cellular) for Android virtual devices and host testing. The GitHub repository at <https://github.com/google/betosim> is a one-way mirror of `platform/tools/netsim` (`main`) in the Android source tree. See [CONTRIBUTING.md](CONTRIBUTING.md) before submitting patches.

## Standalone Build (GitHub / Outside Android)

Default `.bazelrc` settings target an in-tree Android checkout. In a standalone clone outside Android, pass a standalone `--config` flag so Bazel uses host C++ toolchains and fetches external dependencies directly.

### Prerequisites

- Bazelisk or a Bazel release matching `.bazelversion`.
- Python 3 (`python3` on Linux and macOS, `python` on Windows) for `scripts/version_stamp.py`.
- Linux and macOS: a host C++20 compiler toolchain (such as Clang).
- Windows (x64 and ARM64):
  - Visual Studio or Visual Studio Build Tools with the C++ desktop workload and Windows SDK.
  - LLVM 22 (`clang-cl` at `C:/Program Files/LLVM`, matching `BAZEL_LLVM` in `.bazelrc`; e.g., `choco install llvm --version=22.1.8 -y --force`).
  - Git Bash at `C:/Program Files/Git/bin/bash.exe`.
  - Windows Developer Mode or symlink permissions for `--windows_enable_symlinks`.

### Bazel Build and Test

Build and test all targets (CI-verified on Linux x64):

```bash
bazel build --config=standalone //...
bazel test --config=standalone --test_output=errors //...
```

Build stripped release binaries (`netsim` CLI and `netsimd` daemon):

```bash
# Linux and macOS
bazel build --config=standalone --config=release //:netsim_stripped //:netsimd_stripped

# Windows x64
bazel build --config=standalone_windows_x64 --config=release //:netsim_stripped //:netsimd_stripped

# Windows ARM64
bazel build --config=standalone_windows_arm64 --config=release //:netsim_stripped //:netsimd_stripped
```

On Windows, run the Bazel commands above from PowerShell or `cmd.exe`, or set `MSYS_NO_PATHCONV=1` and `MSYS2_ARG_CONV_EXCL="*"` in Git Bash so MSYS does not rewrite `//:target` labels.

You can also invoke builds through the Python task helper from the repository root (`python3 scripts/build_tools.py --task Build` or `--task Test`; use `python` on Windows; standalone test runs are CI-verified on Linux). Outside an Android tree, the helper locates `bazel` or `bazelisk` on `PATH`, selects the native host standalone config (`standalone`, `standalone_windows_x64`, or `standalone_windows_arm64`), and supports native host targets only.

### Cargo Build and Test (Linux)

To build and test the Rust workspace directly with Cargo on Debian/Ubuntu, install `build-essential`, `cmake`, `pkg-config`, `libpcap-dev`, `protobuf-compiler`, `libprotobuf-dev`, and Rust (CI pins `1.94.1` with `clippy` and `nightly-2026-01-18` with `rustfmt` in `.github/workflows/build_and_test.yml`), then run from `src/`:

```bash
cd src
cargo build
cargo test
RUSTFLAGS='--check-cfg cfg(feature,values("serde"))' cargo clippy --no-deps -- --deny warnings
cargo +nightly-2026-01-18 fmt --check --quiet
```

## Development Setup

To ensure consistent code style and quality, this project uses a pre-commit hook to automatically format code. Please follow these steps once to set it up:

1.  **Install pipx (if you don't have it):**

    **On Linux:**
    ```bash
    sudo apt update
    sudo apt install pipx
    ```

    **On Mac:**
    ```bash
    brew install pipx
    ```
    Homebrew install instructions: https://brew.sh

2.  **Add pipx to your PATH:**
    ```bash
    pipx ensurepath # You may need to restart your shell after this.
    ```

3.  **Install pre-commit using pipx:**
    ```bash
    pipx install pre-commit
    ```

4.  **Install the Git hooks for this repository:**
    ```bash
    pre-commit install
    ```

After this one-time setup, the formatting script will run automatically before each commit.

## Lockfile Maintenance

`MODULE.bazel.lock` pins resolved external dependencies and extension evaluations to ensure reproducible, hermetic builds across platforms and CI environments without re-resolving against external registries. `--config=standalone` sets `--lockfile_mode=off`, so lockfile updates apply to Android in-tree builds. When modifying dependencies in `MODULE.bazel`, update the lockfile and verify builds across Linux, macOS, and Windows.

## Additional Documentation

- AOSP Soong builds and CLI usage: see [src/README.md](src/README.md).
- TAP networking: see [TAP-README.md](TAP-README.md).
- Contributing: see [CONTRIBUTING.md](CONTRIBUTING.md).
