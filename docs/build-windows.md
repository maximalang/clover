# Building Clover on Windows

From the repository root, install the Rust toolchain, LLVM (including `libclang`), CMake, and NASM. Then configure the native tools and build the portable desktop app:

```sh
export PATH="$LLVM_BIN:$PATH"
export LIBCLANG_PATH="$LLVM_BIN"
export CMAKE_TOOLCHAIN_FILE="$(cygpath -m "$PWD/toolchains/boringssl-noasm.cmake")"
cargo build --locked --release -p clover-ui
```

Set `LLVM_BIN` to the `bin` directory of your LLVM installation. On Windows, use the equivalent environment-variable syntax for your shell (for example, `%USERPROFILE%` and `%LOCALAPPDATA%` in Command Prompt or `$HOME` in a POSIX-compatible shell).

The toolchain file disables BoringSSL assembly because some CMake/NASM combinations fail while configuring the `btls-sys` build with `MSVC_RUNTIME_LIBRARY`. It also selects the static C runtime. If the `btls-sys` build directory was created with different settings, remove that crate's generated build directory under `target/release/build/` before rebuilding.

The GitHub Actions workflow is the canonical Windows CI path: it installs NASM, runs `cargo xtask ci`, and builds the `clover-ui` release package.
