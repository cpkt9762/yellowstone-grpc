#!/usr/bin/env bash
set -euo pipefail

# Offline cross-build entry for the LS-B Yellowstone Geyser plugin (.so) targeting
# x86_64-unknown-linux-gnu (TSW Ubuntu 24.04, glibc <= 2.39).
#
# Never contacts TSW or the network. Produces the plugin ELF, SHA256SUMS, and a
# provenance build-manifest.json in --out.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
Y_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
A_ROOT="$(cd "${Y_ROOT}/../.." && pwd)"

DEFAULT_SYSROOT="${A_ROOT}/.cross/x86_64-linux-gnu-sysroot"
DEFAULT_OUT="${Y_ROOT}/target/lsb-tsw-release"

SYSROOT="${DEFAULT_SYSROOT}"
OUT_DIR=""
OUT_EXPLICIT=0
JOBS=6
MAX_GLIBC="2.39"
TOOLCHAIN="+1.98.1"
TARGET="x86_64-unknown-linux-gnu"
CARGO_TIMEOUT_SECS=1200

usage() {
  cat <<'EOF'
Usage: scripts/build-lsb-tsw.sh [--sysroot <abs-dir>] [--out <dir>] [--jobs <N>] [--max-glibc <X.Y>]

Defaults:
  --sysroot    <A-LS>/.cross/x86_64-linux-gnu-sysroot
  --out        <Y-LS>/target/lsb-tsw-release
  --jobs       6
  --max-glibc  2.39
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --sysroot)
      [[ $# -ge 2 ]] || { echo "error: --sysroot requires an argument" >&2; exit 2; }
      SYSROOT="$2"
      shift 2
      ;;
    --out)
      [[ $# -ge 2 ]] || { echo "error: --out requires an argument" >&2; exit 2; }
      OUT_DIR="$2"
      OUT_EXPLICIT=1
      shift 2
      ;;
    --jobs)
      [[ $# -ge 2 ]] || { echo "error: --jobs requires an argument" >&2; exit 2; }
      JOBS="$2"
      shift 2
      ;;
    --max-glibc)
      [[ $# -ge 2 ]] || { echo "error: --max-glibc requires an argument" >&2; exit 2; }
      MAX_GLIBC="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ "$OUT_EXPLICIT" -eq 0 ]]; then
  OUT_DIR="${DEFAULT_OUT}"
fi

# Validate absolute sysroot path and required Linux files.
if [[ "${SYSROOT}" != /* ]]; then
  echo "error: --sysroot must be an absolute directory path: ${SYSROOT}" >&2
  exit 1
fi
if [[ ! -d "${SYSROOT}" ]]; then
  echo "error: sysroot directory does not exist: ${SYSROOT}" >&2
  exit 1
fi
if [[ ! -d "${SYSROOT}/usr/include" ]]; then
  echo "error: sysroot missing usr/include: ${SYSROOT}" >&2
  exit 1
fi
if [[ ! -f "${SYSROOT}/lib/x86_64-linux-gnu/libc.so.6" ]]; then
  echo "error: sysroot missing lib/x86_64-linux-gnu/libc.so.6: ${SYSROOT}" >&2
  exit 1
fi

# Reject non-empty explicit --out to prevent clobbering audited release directories (§5.1).
if [[ "$OUT_EXPLICIT" -eq 1 && -e "${OUT_DIR}" ]]; then
  if [[ ! -d "${OUT_DIR}" ]]; then
    echo "error: --out exists and is not a directory: ${OUT_DIR}" >&2
    exit 1
  fi
  if [[ -n "$(ls -A "${OUT_DIR}")" ]]; then
    echo "error: explicit --out directory must be empty: ${OUT_DIR}" >&2
    exit 1
  fi
fi

# Verify toolchain + target stdlib.
if ! command -v rustc >/dev/null 2>&1 || ! command -v cargo >/dev/null 2>&1; then
  echo "error: rustc/cargo not found in PATH" >&2
  exit 1
fi
RUSTC_VERSION="$(rustc "${TOOLCHAIN}" --version)"
CARGO_VERSION="$(cargo "${TOOLCHAIN}" --version)"
RUST_SYSROOT="$(rustc "${TOOLCHAIN}" --print sysroot)"
if [[ ! -d "${RUST_SYSROOT}/lib/rustlib/${TARGET}" ]]; then
  echo "error: rust stdlib for ${TARGET} not installed in ${RUST_SYSROOT}" >&2
  exit 1
fi

# Locate host LLVM cross tools (never fall back to Apple Xcode clang for Linux ELF linking).
find_llvm_tool() {
  local name="$1"
  for candidate in \
    "/opt/homebrew/opt/llvm@20/bin/${name}" \
    "/opt/homebrew/opt/llvm@18/bin/${name}" \
    "/opt/homebrew/opt/llvm/bin/${name}" \
    "/usr/local/opt/llvm/bin/${name}"
  do
    if [[ -x "${candidate}" ]]; then
      echo "${candidate}"
      return 0
    fi
  done
  return 1
}

CLANG_BIN="${LSB_CROSS_CLANG:-$(find_llvm_tool clang || true)}"
CLANGXX_BIN="${LSB_CROSS_CLANGXX:-$(find_llvm_tool clang++ || true)}"
LLVM_AR_BIN="${LSB_CROSS_AR:-$(find_llvm_tool llvm-ar || true)}"
LLVM_RANLIB_BIN="${LSB_CROSS_RANLIB:-$(find_llvm_tool llvm-ranlib || true)}"
LLVM_READELF_BIN="${LSB_CROSS_READELF:-$(find_llvm_tool llvm-readelf || command -v llvm-readelf || true)}"
LLVM_STRINGS_BIN="${LSB_CROSS_STRINGS:-$(find_llvm_tool llvm-strings || command -v llvm-strings || true)}"

LD_LLD_BIN="${LSB_CROSS_LD_LLD:-}"
if [[ -z "${LD_LLD_BIN}" ]]; then
  for candidate in \
    "/opt/homebrew/opt/lld/bin/ld.lld" \
    "/usr/local/opt/lld/bin/ld.lld" \
    "$(find_llvm_tool ld.lld || true)" \
    "$(command -v ld.lld || true)"
  do
    if [[ -n "${candidate}" && -x "${candidate}" ]]; then
      LD_LLD_BIN="${candidate}"
      break
    fi
  done
fi

for req_var in CLANG_BIN CLANGXX_BIN LLVM_AR_BIN LLVM_RANLIB_BIN LLVM_READELF_BIN LLVM_STRINGS_BIN LD_LLD_BIN; do
  if [[ -z "${!req_var}" || ! -x "${!req_var}" ]]; then
    echo "error: required cross-build tool ${req_var} not found or not executable" >&2
    exit 1
  fi
done

TIMEOUT_BIN="$(command -v timeout || command -v gtimeout || true)"
if [[ -z "${TIMEOUT_BIN}" ]]; then
  echo "error: timeout binary not found in PATH" >&2
  exit 1
fi

# Dedicated cross target dir inside ignored target/ so git status stays clean.
CROSS_TARGET_DIR="${Y_ROOT}/target/linux-cross"
TMP_BUILD_DIR="${Y_ROOT}/target/test-data/publication-v2"
SHIM_DIR="${CROSS_TARGET_DIR}/cross-link-shims"
mkdir -p "${CROSS_TARGET_DIR}" "${TMP_BUILD_DIR}" "${OUT_DIR}"
if [[ "$OUT_EXPLICIT" -eq 0 ]]; then
  rm -f "${OUT_DIR}"/libyellowstone_grpc_geyser-lsb-*.so "${OUT_DIR}/SHA256SUMS" "${OUT_DIR}/build-manifest.json"
fi
rm -rf "${SHIM_DIR}"
mkdir -p "${SHIM_DIR}"

# Generate sysroot-internal unversioned .so shims ONLY for versioned .so.* that exist
# inside SYSROOT (never referencing any host library).
if [[ ! -e "${SYSROOT}/usr/lib/x86_64-linux-gnu/libc.so" ]]; then
  cat >"${SHIM_DIR}/libc.so" <<EOF
/* GNU ld script generated strictly from --sysroot */
OUTPUT_FORMAT(elf64-x86-64)
GROUP ( ${SYSROOT}/lib/x86_64-linux-gnu/libc.so.6 ${SYSROOT}/usr/lib/x86_64-linux-gnu/libc_nonshared.a AS_NEEDED ( ${SYSROOT}/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2 ) )
EOF
fi

link_sysroot_so() {
  local unversioned="$1"
  local versioned="$2"
  if [[ -e "${SYSROOT}/usr/lib/x86_64-linux-gnu/${unversioned}" || -e "${SYSROOT}/lib/x86_64-linux-gnu/${unversioned}" ]]; then
    return 0
  fi
  if [[ -e "${SYSROOT}/lib/x86_64-linux-gnu/${versioned}" ]]; then
    ln -sfn "${SYSROOT}/lib/x86_64-linux-gnu/${versioned}" "${SHIM_DIR}/${unversioned}"
  elif [[ -e "${SYSROOT}/usr/lib/x86_64-linux-gnu/${versioned}" ]]; then
    ln -sfn "${SYSROOT}/usr/lib/x86_64-linux-gnu/${versioned}" "${SHIM_DIR}/${unversioned}"
  fi
}

link_sysroot_so libm.so libm.so.6
link_sysroot_so libdl.so libdl.so.2
link_sysroot_so libpthread.so libpthread.so.0
link_sysroot_so librt.so librt.so.1
link_sysroot_so libgcc_s.so libgcc_s.so.1
link_sysroot_so libutil.so libutil.so.1
link_sysroot_so libz.so libz.so.1
link_sysroot_so libzstd.so libzstd.so.1
link_sysroot_so libbz2.so libbz2.so.1
link_sysroot_so liblz4.so liblz4.so.1
link_sysroot_so libstdc++.so libstdc++.so.6
link_sysroot_so libssl.so libssl.so.3
link_sysroot_so libcrypto.so libcrypto.so.3

# Clean host contamination environment variables.
unset CPATH C_INCLUDE_PATH CPLUS_INCLUDE_PATH OBJC_INCLUDE_PATH LIBRARY_PATH \
  DYLD_LIBRARY_PATH LD_LIBRARY_PATH PKG_CONFIG_PATH MACOSX_DEPLOYMENT_TARGET \
  SDKROOT CFLAGS CXXFLAGS LDFLAGS

export LSB_CROSS_SYSROOT="${SYSROOT}"
export LSB_CROSS_CLANG="${CLANG_BIN}"
export LSB_CROSS_CLANGXX="${CLANGXX_BIN}"
export LSB_CROSS_LD_LLD="${LD_LLD_BIN}"
export LSB_CROSS_SHIM_DIR="${SHIM_DIR}"

export CARGO_TARGET_DIR="${CROSS_TARGET_DIR}"
export TMPDIR="${TMP_BUILD_DIR}"
export NO_PROXY="127.0.0.1,localhost"
export no_proxy="127.0.0.1,localhost"

export CC_x86_64_unknown_linux_gnu="${SCRIPT_DIR}/cross/cc.sh"
export CXX_x86_64_unknown_linux_gnu="${SCRIPT_DIR}/cross/cxx.sh"
export AR_x86_64_unknown_linux_gnu="${LLVM_AR_BIN}"
export RANLIB_x86_64_unknown_linux_gnu="${LLVM_RANLIB_BIN}"
export CFLAGS_x86_64_unknown_linux_gnu="-ffile-prefix-map=${SYSROOT}=/lsb-sysroot -ffile-prefix-map=${HOME}=/lsb-home"
export CXXFLAGS_x86_64_unknown_linux_gnu="-ffile-prefix-map=${SYSROOT}=/lsb-sysroot -ffile-prefix-map=${HOME}=/lsb-home"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="${SCRIPT_DIR}/cross/linker.sh"

export PKG_CONFIG_ALLOW_CROSS=1
export PKG_CONFIG_SYSROOT_DIR="${SYSROOT}"
export PKG_CONFIG_LIBDIR="${SYSROOT}/usr/lib/x86_64-linux-gnu/pkgconfig:${SYSROOT}/usr/lib/pkgconfig:${SYSROOT}/usr/share/pkgconfig"

export CARGO_PROFILE_RELEASE_LTO="thin"
export CARGO_PROFILE_RELEASE_CODEGEN_UNITS="1"
export CARGO_PROFILE_RELEASE_STRIP="none"

# Remap workspace, agave parent, cargo home, and rustc sysroot paths out of ELF strings.
CARGO_HOME_DIR="${CARGO_HOME:-${HOME}/.cargo}"
REMAP_FLAGS=(
  "--remap-path-prefix=${Y_ROOT}=/lsb-src/yellowstone-grpc-lsb"
  "--remap-path-prefix=${A_ROOT}=/lsb-src/agave"
  "--remap-path-prefix=${CARGO_HOME_DIR}=/lsb-cargo"
  "--remap-path-prefix=${RUST_SYSROOT}=/lsb-rustc"
  "--remap-path-prefix=${HOME}=/lsb-home"
)
export RUSTFLAGS="${REMAP_FLAGS[*]}"

# Record git provenance before building.
cd "${Y_ROOT}"
GIT_SHA="$(git rev-parse HEAD)"
GIT_DIRTY="false"
if [[ -n "$(git status --porcelain)" ]]; then
  GIT_DIRTY="true"
fi
EXPECTED_GIT_VERSION="$(git describe --always --dirty=-modified)"
LOCK_SHA256="$(shasum -a 256 "${Y_ROOT}/Cargo.lock" | awk '{print $1}')"

BUILD_CMD=(
  "${TIMEOUT_BIN}" "${CARGO_TIMEOUT_SECS}s"
  cargo "${TOOLCHAIN}" build
  --release
  --locked
  --offline
  --jobs "${JOBS}"
  --target "${TARGET}"
  -p yellowstone-grpc-geyser
  --lib
)

echo "[lsb-build] building yellowstone-grpc-geyser for ${TARGET} (sysroot=${SYSROOT}, jobs=${JOBS})"
"${BUILD_CMD[@]}"

RAW_SO="${CROSS_TARGET_DIR}/${TARGET}/release/libyellowstone_grpc_geyser.so"
if [[ ! -f "${RAW_SO}" ]]; then
  echo "error: expected built shared library not found: ${RAW_SO}" >&2
  exit 1
fi

OUT_SO_NAME="libyellowstone_grpc_geyser-lsb-${GIT_SHA}.so"
OUT_SO="${OUT_DIR}/${OUT_SO_NAME}"
cp -p "${RAW_SO}" "${OUT_SO}"
SO_SHA256="$(shasum -a 256 "${OUT_SO}" | awk '{print $1}')"
SO_BYTES="$(wc -c < "${OUT_SO}" | tr -d ' ')"

# --- ABI & ELF verification (do not rely on `file` alone; §5.1) ---
ELF_HDR="$("${LLVM_READELF_BIN}" -h "${OUT_SO}")"
echo "${ELF_HDR}" | grep -q "Class:[[:space:]]*ELF64" || { echo "error: not ELF64" >&2; exit 1; }
echo "${ELF_HDR}" | grep -q "Machine:[[:space:]]*Advanced Micro Devices X86-64" || { echo "error: not x86-64" >&2; exit 1; }
echo "${ELF_HDR}" | grep -q "Type:[[:space:]]*DYN" || { echo "error: not DYN shared object" >&2; exit 1; }

# Verify Agave Geyser plugin entry symbol exists.
"${LLVM_READELF_BIN}" --dyn-syms "${OUT_SO}" | grep -q "_create_plugin" || {
  echo "error: missing required _create_plugin exported symbol" >&2
  exit 1
}

# Verify NEEDED entries have no host macOS libraries or absolute paths.
NEEDED_LIST="$("${LLVM_READELF_BIN}" -d "${OUT_SO}" | sed -n 's/.*Shared library: \[\(.*\)\]/\1/p' | sort -u)"
while IFS= read -r lib; do
  [[ -z "$lib" ]] && continue
  if [[ "$lib" == /* || "$lib" == *.dylib* || "$lib" == *libSystem* ]]; then
    echo "error: forbidden host NEEDED library in ELF: ${lib}" >&2
    exit 1
  fi
done <<< "${NEEDED_LIST}"

# Verify all GLIBC_* version requirements are <= MAX_GLIBC.
GLIBC_VERS="$("${LLVM_READELF_BIN}" --version-info "${OUT_SO}" | grep -oE 'GLIBC_[0-9]+\.[0-9]+(\.[0-9]+)?' | sort -u -V || true)"
HIGHEST_GLIBC="none"
if [[ -n "${GLIBC_VERS}" ]]; then
  HIGHEST_GLIBC="$(echo "${GLIBC_VERS}" | tail -n 1 | sed 's/^GLIBC_//')"
  python3 - "${HIGHEST_GLIBC}" "${MAX_GLIBC}" <<'PY'
import sys
def parse(v): return tuple(int(x) for x in v.split("."))
got, cap = parse(sys.argv[1]), parse(sys.argv[2])
if got > cap:
    sys.stderr.write(f"error: ELF requires GLIBC_{sys.argv[1]} > allowed GLIBC_{sys.argv[2]}\n")
    sys.exit(1)
PY
fi

# Extract embedded GetVersion git string & full ORDER_GIT_SHA from the built .so.
SO_STRINGS_FILE="${CROSS_TARGET_DIR}/last-so-strings.txt"
"${LLVM_STRINGS_BIN}" "${OUT_SO}" > "${SO_STRINGS_FILE}"

EMBEDDED_GIT_VERSION=""
if grep -Fq "${EXPECTED_GIT_VERSION}" "${SO_STRINGS_FILE}"; then
  EMBEDDED_GIT_VERSION="${EXPECTED_GIT_VERSION}"
else
  echo "error: expected GIT_VERSION '${EXPECTED_GIT_VERSION}' not found embedded in ${OUT_SO}" >&2
  exit 1
fi
if ! grep -Fq "${GIT_SHA}" "${SO_STRINGS_FILE}"; then
  echo "error: expected 40-char ORDER_GIT_SHA '${GIT_SHA}' not found embedded in ${OUT_SO}" >&2
  exit 1
fi

# Scan for accidental host path or secret leaks in the produced .so.
LEAK_HITS="$(grep -En '(/Users/[^/]+/|BEGIN (RSA |EC |OPENSSH )?PRIVATE KEY|AWS_SECRET_ACCESS_KEY)' "${SO_STRINGS_FILE}" || true)"
if [[ -n "${LEAK_HITS}" ]]; then
  echo "error: potential host path or secret leak detected in ${OUT_SO}:" >&2
  echo "${LEAK_HITS}" | head -n 20 >&2
  exit 1
fi
rm -f "${SO_STRINGS_FILE}"

# Write SHA256SUMS and build-manifest.json.
(cd "${OUT_DIR}" && shasum -a 256 "${OUT_SO_NAME}" > SHA256SUMS)

CLANG_VERSION="$("${CLANG_BIN}" --version | head -n 1)"
LLD_VERSION="$("${LD_LLD_BIN}" --version | head -n 1)"

python3 - "${OUT_DIR}/build-manifest.json" \
  "${OUT_SO}" "${SO_SHA256}" "${SO_BYTES}" \
  "${GIT_SHA}" "${GIT_DIRTY}" "${EMBEDDED_GIT_VERSION}" \
  "${LOCK_SHA256}" "${SYSROOT}" "${TARGET}" "${JOBS}" \
  "${RUSTC_VERSION}" "${CARGO_VERSION}" "${CLANG_VERSION}" "${LLD_VERSION}" \
  "${HIGHEST_GLIBC}" "${MAX_GLIBC}" "${NEEDED_LIST}" "${BUILD_CMD[*]}" <<'PY'
import json, sys, datetime
(
  out_path, so_path, so_sha, so_bytes,
  git_sha, git_dirty, embedded_git,
  lock_sha, sysroot, target, jobs,
  rustc_v, cargo_v, clang_v, lld_v,
  highest_glibc, max_glibc, needed_raw, build_cmd
) = sys.argv[1:]
manifest = {
  "schema": "lsb-u2-build-manifest-v1",
  "built_at_utc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
  "artifact_path": so_path,
  "artifact_sha256": so_sha,
  "artifact_bytes": int(so_bytes),
  "git_sha": git_sha,
  "git_dirty": (git_dirty == "true"),
  "embedded_git_version": embedded_git,
  "cargo_lock_sha256": lock_sha,
  "sysroot": sysroot,
  "target": target,
  "jobs": int(jobs),
  "command": build_cmd,
  "tools": {
    "rustc": rustc_v,
    "cargo": cargo_v,
    "clang": clang_v,
    "ld_lld": lld_v,
  },
  "abi": {
    "elf_class": "ELF64",
    "machine": "x86-64",
    "type": "DYN",
    "exported_entry": "_create_plugin",
    "highest_glibc": highest_glibc,
    "max_allowed_glibc": max_glibc,
    "needed": [x for x in needed_raw.splitlines() if x],
  },
  "env": {
    "CARGO_PROFILE_RELEASE_LTO": "thin",
    "CARGO_PROFILE_RELEASE_CODEGEN_UNITS": "1",
    "PKG_CONFIG_ALLOW_CROSS": "1",
    "NO_PROXY": "127.0.0.1,localhost",
  },
}
with open(out_path, "w", encoding="utf-8") as f:
    json.dump(manifest, f, indent=2, sort_keys=True)
    f.write("\n")
PY

echo "[lsb-build] OK"
echo "  artifact: ${OUT_SO}"
echo "  sha256:   ${SO_SHA256}"
echo "  bytes:    ${SO_BYTES}"
echo "  git:      ${EMBEDDED_GIT_VERSION}"
echo "  glibc:    <= ${HIGHEST_GLIBC} (cap ${MAX_GLIBC})"
echo "  manifest: ${OUT_DIR}/build-manifest.json"
