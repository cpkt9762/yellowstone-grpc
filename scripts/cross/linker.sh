#!/usr/bin/env bash
set -euo pipefail

if [[ -z "${LSB_CROSS_SYSROOT:-}" || ! -d "${LSB_CROSS_SYSROOT}" ]]; then
  echo "error: LSB_CROSS_SYSROOT must point to an existing x86_64 Linux sysroot directory" >&2
  exit 1
fi
if [[ -z "${LSB_CROSS_CLANG:-}" || ! -x "${LSB_CROSS_CLANG}" ]]; then
  echo "error: LSB_CROSS_CLANG must point to an executable LLVM clang binary" >&2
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

is_shared=0
for arg in "$@"; do
  case "$arg" in
    -shared)
      is_shared=1
      ;;
    -L/usr/lib*|-L/Library/*|-L/System/*|-L/opt/homebrew/*|/usr/lib/*|/System/Library/*)
      echo "error: refusing host macOS library path in cross-linker arguments: $arg" >&2
      exit 1
      ;;
  esac
done

link_args=(
  --no-default-config
  --target=x86_64-unknown-linux-gnu
  "--sysroot=${LSB_CROSS_SYSROOT}"
  "-fuse-ld=${LSB_CROSS_LD_LLD}"
  "-B${LSB_CROSS_SHIM_DIR}"
  "-B${LSB_CROSS_SYSROOT}/usr/lib/x86_64-linux-gnu"
  "-L${LSB_CROSS_SHIM_DIR}"
  "-L${LSB_CROSS_SYSROOT}/usr/lib/x86_64-linux-gnu"
  "-L${LSB_CROSS_SYSROOT}/lib/x86_64-linux-gnu"
  -Wl,--fatal-warnings
  -Wl,--build-id=sha1
)

# If the sysroot has no GCC crtbeginS.o/crtendS.o directory, link strictly with
# the sysroot's glibc CRT objects and rustc-supplied target libraries (never host libs).
has_gcc_crt=0
if compgen -G "${LSB_CROSS_SYSROOT}/usr/lib/gcc/x86_64-linux-gnu/*/crtbeginS.o" >/dev/null 2>&1; then
  has_gcc_crt=1
fi

if [[ "$has_gcc_crt" -eq 0 ]]; then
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
  exec "${LSB_CROSS_CLANG}" "${link_args[@]}" \
    -nostartfiles -nodefaultlibs \
    "${start_objs[@]}" "$@" "${end_objs[@]}"
fi

exec "${LSB_CROSS_CLANG}" "${link_args[@]}" "$@"
