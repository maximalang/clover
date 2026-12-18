# Сборка на Windows (как собиралось 2026-12-18)

```
export PATH="/c/Users/max/AppData/Local/Microsoft/WinGet/Packages/BrechtSanders.WinLibs.POSIX.UCRT.LLVM_Microsoft.Winget.Source_8wekyb3d8bbwe/mingw64/bin:$PATH"
export LIBCLANG_PATH="C:/Users/max/AppData/Local/Microsoft/WinGet/Packages/BrechtSanders.WinLibs.POSIX.UCRT.LLVM_Microsoft.Winget.Source_8wekyb3d8bbwe/mingw64/bin"
export CMAKE_TOOLCHAIN_FILE="C:/Users/max/Desktop/all/tools/clover/toolchains/boringssl-noasm.cmake"
cargo build --release -p clover-ui
```

Пакет WinLibs POSIX UCRT LLVM из winget несёт в `mingw64/bin` сразу
libclang (bindgen), cmake и nasm.

`CMAKE_TOOLCHAIN_FILE` нужен, потому что btls-sys (BoringSSL) с CMake 3.31+/4.x
падает на `MSVC_RUNTIME_LIBRARY value 'MultiThreaded' not known for this ASM_NASM
compiler`, а при заданном toolchain-файле его build.rs не выставляет
`CMAKE_MSVC_RUNTIME_LIBRARY` глобально. В `toolchains/boringssl-noasm.cmake`:

```cmake
set(OPENSSL_NO_ASM YES CACHE BOOL "no asm" FORCE)
set(CMAKE_MSVC_RUNTIME_LIBRARY "MultiThreaded" CACHE STRING "static crt" FORCE)
```

(сборка BoringSSL без NASM-ассемблера; если сборочный каталог btls-sys уже
существовал — удалить `target/release/build/btls-sys-*/out` перед пересборкой с
toolchain-файлом, CMake не меняет toolchain в старом кэше).

Cargo registry: `~/.cargo` — symlink на `D:\ZDownloads\fleet-moved\dot-cargo`,
а `registry` внутри него — junction на `C:\Users\max\cargo-registry`
(раньше вёл в `D:\ProgramData\Archive-From-C\caches-20261104\cargo-registry`,
но эту папку снесла чистка диска и её же джанкшн `%LOCALAPPDATA%\Microsoft\WinGet`).
