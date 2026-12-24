#!/usr/bin/env bash
set -euo pipefail

if [[ -z "${LSB_CROSS_SYSROOT:-}" || ! -d "${LSB_CROSS_SYSROOT}" ]]; then
  echo "error: LSB_CROSS_SYSROOT must point to an existing x86_64 Linux sysroot directory" >&2
  exit 1
fi
if [[ -z "${LSB_CROSS_CLANGXX:-}" || ! -x "${LSB_CROSS_CLANGXX}" ]]; then
  echo "error: LSB_CROSS_CLANGXX must point to an executable LLVM clang++ binary" >&2
  exit 1
fi
if [[ -z "${LSB_CROSS_LD_LLD:-}" || ! -x "${LSB_CROSS_LD_LLD}" ]]; then
  echo "error: LSB_CROSS_LD_LLD must point to an executable ld.lld binary" >&2
  exit 1
fi
if [[ -z "${LSB_CROSS_SHIM_DIR:-}" || ! -d "${LSB_CROSS_SHIM_DIR}" ]]; then
  echo "error: LSB_CROSS_SHIM_DIR must point to the generated sysroot link-shim directory" >&2
  exit 1
fi

for arg in "$@"; do
  case "$arg" in
    -L/usr/lib*|-L/Library/*|-L/System/*|-L/opt/homebrew/*|-I/usr/include*|-I/Library/*|-I/System/*|-I/opt/homebrew/include*)
      echo "error: refusing host macOS path in cross-compile arguments: $arg" >&2
      exit 1
      ;;
  esac
done

compile_only=0
is_shared=0
for arg in "$@"; do
  case "$arg" in
    -c|-E|-S|-M|-MM|-fsyntax-only|--version|-v|-dumpmachine|-dumpversion)
      compile_only=1
      ;;
    -shared)
      is_shared=1
      ;;
  esac
done

cxx_include_args=(-nostdinc++)
if [[ -d "${LSB_CROSS_SYSROOT}/usr/include/c++" ]]; then
  cxx_ver="$(ls -1 "${LSB_CROSS_SYSROOT}/usr/include/c++" | sort -V | tail -n 1 || true)"
  if [[ -n "$cxx_ver" && -d "${LSB_CROSS_SYSROOT}/usr/include/c++/${cxx_ver}" ]]; then
    cxx_include_args+=(-isystem "${LSB_CROSS_SYSROOT}/usr/include/c++/${cxx_ver}")
    if [[ -d "${LSB_CROSS_SYSROOT}/usr/include/x86_64-linux-gnu/c++/${cxx_ver}" ]]; then
      cxx_include_args+=(-isystem "${LSB_CROSS_SYSROOT}/usr/include/x86_64-linux-gnu/c++/${cxx_ver}")
    fi
    if [[ -d "${LSB_CROSS_SYSROOT}/usr/include/c++/${cxx_ver}/backward" ]]; then
      cxx_include_args+=(-isystem "${LSB_CROSS_SYSROOT}/usr/include/c++/${cxx_ver}/backward")
    fi
  fi
fi

common_args=(
  --no-default-config
  --target=x86_64-unknown-linux-gnu
  "--sysroot=${LSB_CROSS_SYSROOT}"
  "-ffile-prefix-map=${LSB_CROSS_SYSROOT}=/lsb-sysroot"
  "-ffile-prefix-map=${HOME}=/lsb-home"
  "${cxx_include_args[@]}"
  -isystem "${LSB_CROSS_SYSROOT}/usr/include/x86_64-linux-gnu"
  -isystem "${LSB_CROSS_SYSROOT}/usr/include"
)

if [[ "$compile_only" -eq 1 ]]; then
  exec "${LSB_CROSS_CLANGXX}" "${common_args[@]}" "$@"
fi

link_args=(
  "-fuse-ld=${LSB_CROSS_LD_LLD}"
  "-B${LSB_CROSS_SHIM_DIR}"
  "-B${LSB_CROSS_SYSROOT}/usr/lib/x86_64-linux-gnu"
  "-L${LSB_CROSS_SHIM_DIR}"
  "-L${LSB_CROSS_SYSROOT}/usr/lib/x86_64-linux-gnu"
  "-L${LSB_CROSS_SYSROOT}/lib/x86_64-linux-gnu"
)

if [[ ! -f "${LSB_CROSS_SYSROOT}/usr/lib/gcc/x86_64-linux-gnu/crtbeginS.o" ]]; then
  start_objs=()
  if [[ "$is_shared" -eq 0 && -f "${LSB_CROSS_SYSROOT}/usr/lib/x86_64-linux-gnu/Scrt1.o" ]]; then
    start_objs+=("${LSB_CROSS_SYSROOT}/usr/lib/x86_64-linux-gnu/Scrt1.o")
  fi
  if [[ -f "${LSB_CROSS_SYSROOT}/usr/lib/x86_64-linux-gnu/crti.o" ]]; then
    start_objs+=("${LSB_CROSS_SYSROOT}/usr/lib/x86_64-linux-gnu/crti.o")
  fi
  end_objs=()
  if [[ -f "${LSB_CROSS_SYSROOT}/usr/lib/x86_64-linux-gnu/crtn.o" ]]; then
    end_objs+=("${LSB_CROSS_SYSROOT}/usr/lib/x86_64-linux-gnu/crtn.o")
  fi
  exec "${LSB_CROSS_CLANGXX}" "${common_args[@]}" "${link_args[@]}" \
    -nostartfiles -nodefaultlibs \
    "${start_objs[@]}" "$@" -lstdc++ -lm -lc -lgcc_s "${end_objs[@]}"
fi

exec "${LSB_CROSS_CLANGXX}" "${common_args[@]}" "${link_args[@]}" "$@"
