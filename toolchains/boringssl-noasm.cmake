# WinLibs rebuild fallback: skip NASM assembly in BoringSSL (no ASM_NASM language,
# so MSVC_RUNTIME_LIBRARY is only applied to C/CXX).
set(OPENSSL_NO_ASM YES CACHE BOOL "no asm" FORCE)
set(CMAKE_MSVC_RUNTIME_LIBRARY "MultiThreaded" CACHE STRING "static crt" FORCE)
