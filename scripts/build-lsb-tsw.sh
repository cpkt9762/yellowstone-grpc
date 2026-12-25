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
TOOLCHAIN="+1.99.1"
TARGET="x86_64-unknown-linux-gnu"
CARGO_TIMEOUT_SECS=1200

usage() {
  cat <<'EOF'
Usage: scripts/build-lsb-tsw.sh [--sysroot <abs-dir>] [--out <dir>] [--jobs <N>] [--max-glibc <X.Y>] [--self-test]

Defaults:
  --sysroot    <A-LS>/.cross/x86_64-linux-gnu-sysroot
  --out        <Y-LS>/target/lsb-tsw-release
  --jobs       6
  --max-glibc  2.39
  --self-test  Run offline ABI/symbol/GLIBC verifier self-tests (positive + negative) and exit
EOF
}

# Verify Agave Geyser plugin `_create_plugin` export strictly from `llvm-readelf --wide --dyn-syms`:
# exact symbol name `_create_plugin`, defined section index (not UND), GLOBAL bind, DEFAULT visibility,
# and FUNC type (P2-04).
verify_create_plugin_dyn_sym() {
  local dyn_syms_out="$1"
  python3 - "${dyn_syms_out}" <<'PY'
import re, sys

dyn_syms = sys.argv[1]
row_re = re.compile(
    r"^\s*(?:\d+:\s+)?[0-9a-fA-F]+\s+(?:0x[0-9a-fA-F]+|\d+)\s+(\S+)\s+(\S+)\s+(\S+)\s+(\S+)\s+(\S+)(?:\s+.*)?$"
)
matches = []
for line in dyn_syms.splitlines():
    m = row_re.match(line)
    if not m:
        continue
    sym_type, sym_bind, sym_vis, sym_ndx, sym_name = m.groups()
    if sym_name != "_create_plugin":
        continue
    if (
        sym_type == "FUNC"
        and sym_bind == "GLOBAL"
        and sym_vis == "DEFAULT"
        and sym_ndx != "UND"
        and sym_ndx.isdigit()
    ):
        matches.append((sym_type, sym_bind, sym_vis, sym_ndx, sym_name))

if len(matches) != 1:
    sys.stderr.write(
        "error: missing required exact exported dynamic symbol _create_plugin "
        "(expected exactly 1 defined FUNC GLOBAL DEFAULT entry, "
        f"found {len(matches)})\n"
    )
    sys.exit(1)
PY
}

# Verify all GLIBC_* symbol-version requirements are readable and <= MAX_GLIBC (no `|| true`, P2-05).
verify_glibc_versions() {
  local version_info_out="$1"
  local needed_list="$2"
  local max_glibc="$3"
  local out_json="$4"
  python3 - "${version_info_out}" "${needed_list}" "${max_glibc}" "${out_json}" <<'PY'
import json, re, sys

version_info, needed_raw, max_glibc, out_json = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4]
needed = [line.strip() for line in needed_raw.splitlines() if line.strip()]
raw_matches = set(re.findall(r"GLIBC_([0-9]+\.[0-9]+(?:\.[0-9]+)?)", version_info))

def parse_ver(v):
    return tuple(int(x) for x in v.split("."))

sorted_vers = sorted(raw_matches, key=parse_ver)
needs_libc = any(lib.startswith("libc.so.") for lib in needed)
if needs_libc and not sorted_vers:
    sys.stderr.write("error: ELF links libc.so but no GLIBC_* symbol versions were extracted from --version-info\n")
    sys.exit(1)

highest = sorted_vers[-1] if sorted_vers else "none"
if sorted_vers:
    if parse_ver(highest) > parse_ver(max_glibc):
        sys.stderr.write(f"error: ELF requires GLIBC_{highest} > allowed GLIBC_{max_glibc}\n")
        sys.exit(1)

if out_json:
    with open(out_json, "w", encoding="utf-8") as fp:
        json.dump(
            {
                "highest_glibc": highest,
                "glibc_versions": [f"GLIBC_{v}" for v in sorted_vers],
            },
            fp,
            sort_keys=True,
        )
PY
}

run_self_test() {
  local header="Symbol table '.dynsym' contains 2 entries:
   Num:    Value          Size Type    Bind   Vis      Ndx Name"

  # 1. Positive: exact defined FUNC GLOBAL DEFAULT _create_plugin.
  verify_create_plugin_dyn_sym "${header}
     1: 0000000000123456    42 FUNC    GLOBAL DEFAULT   14 _create_plugin"

  # 2. Negative: undefined (UND) _create_plugin must be rejected.
  if verify_create_plugin_dyn_sym "${header}
     1: 0000000000000000     0 FUNC    GLOBAL DEFAULT  UND _create_plugin" 2>/dev/null; then
    echo "self-test FAILED: UND _create_plugin was accepted" >&2
    exit 1
  fi

  # 3. Negative: near-miss symbol names must be rejected.
  for near_miss in "_create_plugin_extra" "my_create_plugin" "_create_plugin2" "_create_plugin@GLIBC_2.2.5"; do
    if verify_create_plugin_dyn_sym "${header}
     1: 0000000000123456    42 FUNC    GLOBAL DEFAULT   14 ${near_miss}" 2>/dev/null; then
      echo "self-test FAILED: near-miss symbol '${near_miss}' was accepted" >&2
      exit 1
    fi
  done

  # 4. Negative: wrong type/bind/visibility/section must be rejected.
  for bad_row in \
    "1: 0000000000123456    42 OBJECT  GLOBAL DEFAULT   14 _create_plugin" \
    "1: 0000000000123456    42 FUNC    LOCAL  DEFAULT   14 _create_plugin" \
    "1: 0000000000123456    42 FUNC    WEAK   DEFAULT   14 _create_plugin" \
    "1: 0000000000123456    42 FUNC    GLOBAL HIDDEN    14 _create_plugin" \
    "1: 0000000000123456    42 FUNC    GLOBAL PROTECTED 14 _create_plugin" \
    "1: 0000000000123456    42 FUNC    GLOBAL DEFAULT  ABS _create_plugin"; do
    if verify_create_plugin_dyn_sym "${header}
     ${bad_row}" 2>/dev/null; then
      echo "self-test FAILED: invalid dynsym row was accepted: ${bad_row}" >&2
      exit 1
    fi
  done

  # 5. Positive: GLIBC versions within cap (<= 2.39).
  verify_glibc_versions "0x0010: Name: GLIBC_2.2.5
0x0020: Name: GLIBC_2.39" "libc.so.6" "2.39" ""

  # 6. Negative: GLIBC version exceeding cap (> 2.39) must be rejected.
  if verify_glibc_versions "0x0010: Name: GLIBC_2.2.5
0x0020: Name: GLIBC_2.40" "libc.so.6" "2.39" "" 2>/dev/null; then
    echo "self-test FAILED: GLIBC_2.40 > 2.39 was accepted" >&2
    exit 1
  fi

  # 7. Negative: libc.so.6 in NEEDED with no GLIBC_* versions must be rejected.
  if verify_glibc_versions "" "libc.so.6" "2.39" "" 2>/dev/null; then
    echo "self-test FAILED: missing GLIBC versions for libc.so.6 was accepted" >&2
    exit 1
  fi

  echo "[lsb-build] self-test OK (symbol exactness, UND/near-miss/attr rejections, GLIBC cap)"
}

SELF_TEST=0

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
    --self-test)
      SELF_TEST=1
      shift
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

if [[ "$SELF_TEST" -eq 1 ]]; then
  run_self_test
  exit 0
fi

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

# --- Strict provenance & cleanliness gates (P2-05 / §5.1) ---
# Fail immediately if Y-LS, A-LS, or any Agave path dependency is missing or dirty.
if ! git -C "${Y_ROOT}" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  echo "error: Y-LS directory is not a git worktree: ${Y_ROOT}" >&2
  exit 1
fi
if ! git -C "${A_ROOT}" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  echo "error: A-LS parent directory is not a git worktree: ${A_ROOT}" >&2
  exit 1
fi

Y_DIRTY_OUT="$(git -C "${Y_ROOT}" status --porcelain --untracked-files=all)"
if [[ -n "${Y_DIRTY_OUT}" ]]; then
  echo "error: refusing to build from dirty Y-LS tree (${Y_ROOT}):" >&2
  echo "${Y_DIRTY_OUT}" | head -n 30 >&2
  exit 1
fi

Y_REL_FROM_A="$(python3 -c 'import os, sys; print(os.path.relpath(os.path.realpath(sys.argv[1]), os.path.realpath(sys.argv[2])))' "${Y_ROOT}" "${A_ROOT}")"
if [[ -z "${Y_REL_FROM_A}" || "${Y_REL_FROM_A}" == "." || "${Y_REL_FROM_A}" == ..* ]]; then
  echo "error: Y-LS (${Y_ROOT}) must live inside A-LS (${A_ROOT}), got relpath=${Y_REL_FROM_A}" >&2
  exit 1
fi

SHM_DEP_DIR="${Y_ROOT}/../solana-shm-accounts"
IFACE_DEP_DIR="${Y_ROOT}/../../geyser-plugin-interface"
if [[ ! -f "${SHM_DEP_DIR}/Cargo.toml" ]]; then
  echo "error: required path dependency missing: ${SHM_DEP_DIR}/Cargo.toml" >&2
  exit 1
fi
if [[ ! -f "${IFACE_DEP_DIR}/Cargo.toml" ]]; then
  echo "error: required path dependency missing: ${IFACE_DEP_DIR}/Cargo.toml" >&2
  exit 1
fi

A_DIRTY_OUT="$(git -C "${A_ROOT}" status --porcelain --untracked-files=all -- . ":(exclude)${Y_REL_FROM_A}")"
if [[ -n "${A_DIRTY_OUT}" ]]; then
  echo "error: refusing to build with dirty A-LS tree or path dependencies (${A_ROOT}):" >&2
  echo "${A_DIRTY_OUT}" | head -n 30 >&2
  exit 1
fi

DEPS_DIRTY_OUT="$(git -C "${A_ROOT}" status --porcelain --untracked-files=all -- geyser-plugin/solana-shm-accounts geyser-plugin-interface)"
if [[ -n "${DEPS_DIRTY_OUT}" ]]; then
  echo "error: refusing to build with dirty path dependencies:" >&2
  echo "${DEPS_DIRTY_OUT}" | head -n 30 >&2
  exit 1
fi

GIT_SHA="$(git -C "${Y_ROOT}" rev-parse HEAD)"
GIT_DIRTY="false"
EXPECTED_GIT_VERSION="$(git -C "${Y_ROOT}" describe --tags --match "geyser-v*" --always --dirty=-modified)"
if [[ "${EXPECTED_GIT_VERSION}" == *-modified ]]; then
  echo "error: git describe reported dirty Y-LS tree: ${EXPECTED_GIT_VERSION}" >&2
  exit 1
fi

A_GIT_SHA="$(git -C "${A_ROOT}" rev-parse HEAD)"
A_GIT_DIRTY="false"
A_SHM_TREE_SHA="$(git -C "${A_ROOT}" rev-parse HEAD:geyser-plugin/solana-shm-accounts)"
A_IFACE_TREE_SHA="$(git -C "${A_ROOT}" rev-parse HEAD:geyser-plugin-interface)"

mkdir -p "${CROSS_TARGET_DIR}" "${TMP_BUILD_DIR}" "${OUT_DIR}"
if [[ "$OUT_EXPLICIT" -eq 0 ]]; then
  rm -f "${OUT_DIR}"/libyellowstone_grpc_geyser-lsb-*.so \
    "${OUT_DIR}/SHA256SUMS" \
    "${OUT_DIR}/build-manifest.json" \
    "${OUT_DIR}/sysroot-manifest.sha256"
fi
rm -rf "${SHIM_DIR}"
mkdir -p "${SHIM_DIR}"

# Generate deterministic file-level SHA256 digest manifest of --sysroot (§5.1 / P2-05).
SYSROOT_MANIFEST_NAME="sysroot-manifest.sha256"
SYSROOT_MANIFEST_PATH="${OUT_DIR}/${SYSROOT_MANIFEST_NAME}"
SYSROOT_SUMMARY_JSON="${CROSS_TARGET_DIR}/sysroot-summary.json"
python3 - "${SYSROOT}" "${SYSROOT_MANIFEST_PATH}" "${SYSROOT_SUMMARY_JSON}" <<'PY'
import hashlib, json, os, stat, sys

sysroot, out_manifest, out_summary = sys.argv[1], sys.argv[2], sys.argv[3]
sysroot_real = os.path.realpath(sysroot)
if not os.path.isdir(sysroot_real):
    sys.stderr.write(f"error: sysroot is not a directory: {sysroot}\n")
    sys.exit(1)

entries = []
regular_count = 0
symlink_count = 0
regular_total_bytes = 0

for root, dirs, files in os.walk(sysroot_real, topdown=True, followlinks=False):
    dirs.sort()
    files.sort()
    rel_dir = os.path.relpath(root, sysroot_real)
    # Also capture symlinks that point to directories (os.walk puts them in dirs when followlinks=False).
    kept_dirs = []
    for d in dirs:
        full = os.path.join(root, d)
        st = os.lstat(full)
        rel = d if rel_dir == "." else os.path.join(rel_dir, d)
        if stat.S_ISLNK(st.st_mode):
            target = os.readlink(full)
            symlink_count += 1
            entries.append((rel, f"SYMLINK:{target}  {rel}\n"))
        else:
            kept_dirs.append(d)
    dirs[:] = kept_dirs

    for f in files:
        full = os.path.join(root, f)
        st = os.lstat(full)
        rel = f if rel_dir == "." else os.path.join(rel_dir, f)
        if stat.S_ISLNK(st.st_mode):
            target = os.readlink(full)
            symlink_count += 1
            entries.append((rel, f"SYMLINK:{target}  {rel}\n"))
        elif stat.S_ISREG(st.st_mode):
            h = hashlib.sha256()
            size = 0
            with open(full, "rb") as fp:
                while True:
                    chunk = fp.read(65536)
                    if not chunk:
                        break
                    h.update(chunk)
                    size += len(chunk)
            regular_count += 1
            regular_total_bytes += size
            entries.append((rel, f"{h.hexdigest()}  {rel}\n"))
        else:
            sys.stderr.write(f"error: unsupported non-regular entry in sysroot: {rel}\n")
            sys.exit(1)

if regular_count == 0:
    sys.stderr.write(f"error: sysroot contains zero regular files: {sysroot}\n")
    sys.exit(1)

entries.sort(key=lambda item: item[0])
manifest_hasher = hashlib.sha256()
with open(out_manifest, "wb") as fp:
    for _, line in entries:
        data = line.encode("utf-8")
        fp.write(data)
        manifest_hasher.update(data)

summary = {
    "regular_file_count": regular_count,
    "symlink_count": symlink_count,
    "regular_total_bytes": regular_total_bytes,
    "manifest_sha256": manifest_hasher.hexdigest(),
}
with open(out_summary, "w", encoding="utf-8") as fp:
    json.dump(summary, fp, sort_keys=True)
PY

if [[ ! -s "${SYSROOT_MANIFEST_PATH}" ]]; then
  echo "error: sysroot file-level digest manifest is missing or empty: ${SYSROOT_MANIFEST_PATH}" >&2
  exit 1
fi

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
  "--remap-path-prefix=${Y_ROOT}=/lsb-src/yellowstone-grpc-v18"
  "--remap-path-prefix=${A_ROOT}=/lsb-src/agave"
  "--remap-path-prefix=${CARGO_HOME_DIR}=/lsb-cargo"
  "--remap-path-prefix=${RUST_SYSROOT}=/lsb-rustc"
  "--remap-path-prefix=${HOME}=/lsb-home"
)
export RUSTFLAGS="${REMAP_FLAGS[*]}"

# Build in clean Y-LS tree (provenance already verified above).
cd "${Y_ROOT}"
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

# Verify Agave Geyser plugin entry symbol strictly in dynamic symbol table (P2-04):
# exact name `_create_plugin`, defined section (not UND), GLOBAL, DEFAULT visibility, FUNC.
DYN_SYMS_OUT="$("${LLVM_READELF_BIN}" --dyn-syms --wide "${OUT_SO}")"
verify_create_plugin_dyn_sym "${DYN_SYMS_OUT}"

# Verify NEEDED entries have no host macOS libraries or absolute paths.
DYNAMIC_SEC="$("${LLVM_READELF_BIN}" -d "${OUT_SO}")"
NEEDED_LIST="$(printf '%s\n' "${DYNAMIC_SEC}" | sed -n 's/.*Shared library: \[\(.*\)\]/\1/p' | sort -u)"
if [[ -z "${NEEDED_LIST}" ]]; then
  echo "error: failed to read any NEEDED shared library entries from ${OUT_SO}" >&2
  exit 1
fi
while IFS= read -r lib; do
  [[ -z "$lib" ]] && continue
  if [[ "$lib" == /* || "$lib" == *.dylib* || "$lib" == *libSystem* ]]; then
    echo "error: forbidden host NEEDED library in ELF: ${lib}" >&2
    exit 1
  fi
done <<< "${NEEDED_LIST}"

# Verify all GLIBC_* symbol-version requirements are readable and <= MAX_GLIBC (no `|| true`, P2-05).
VERSION_INFO_OUT="$("${LLVM_READELF_BIN}" --version-info "${OUT_SO}")"
GLIBC_INFO_JSON="${CROSS_TARGET_DIR}/glibc-info.json"
verify_glibc_versions "${VERSION_INFO_OUT}" "${NEEDED_LIST}" "${MAX_GLIBC}" "${GLIBC_INFO_JSON}"
HIGHEST_GLIBC="$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["highest_glibc"])' "${GLIBC_INFO_JSON}")"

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

# Write SHA256SUMS and build-manifest.json (with complete frozen build inputs, P2-05).
(cd "${OUT_DIR}" && shasum -a 256 "${OUT_SO_NAME}" "${SYSROOT_MANIFEST_NAME}" > SHA256SUMS)

CLANG_VERSION="$("${CLANG_BIN}" --version | head -n 1)"
CLANGXX_VERSION="$("${CLANGXX_BIN}" --version | head -n 1)"
LLD_VERSION="$("${LD_LLD_BIN}" --version | head -n 1)"
AR_VERSION="$("${LLVM_AR_BIN}" --version | head -n 1)"
RANLIB_VERSION="$("${LLVM_RANLIB_BIN}" --version | head -n 1)"
READELF_VERSION="$("${LLVM_READELF_BIN}" --version | head -n 1)"
STRINGS_VERSION="$("${LLVM_STRINGS_BIN}" --version | head -n 1)"

python3 - "${OUT_DIR}/build-manifest.json" \
  "${OUT_SO}" "${SO_SHA256}" "${SO_BYTES}" \
  "${Y_ROOT}" "${A_ROOT}" \
  "${GIT_SHA}" "${GIT_DIRTY}" "${EMBEDDED_GIT_VERSION}" \
  "${A_GIT_SHA}" "${A_GIT_DIRTY}" "${A_SHM_TREE_SHA}" "${A_IFACE_TREE_SHA}" \
  "${LOCK_SHA256}" "${SYSROOT}" "${SYSROOT_MANIFEST_NAME}" "${SYSROOT_SUMMARY_JSON}" \
  "${TARGET}" "${JOBS}" "${TOOLCHAIN}" \
  "${RUSTC_VERSION}" "${CARGO_VERSION}" "${CLANG_VERSION}" "${CLANGXX_VERSION}" \
  "${LLD_VERSION}" "${AR_VERSION}" "${RANLIB_VERSION}" "${READELF_VERSION}" "${STRINGS_VERSION}" \
  "${GLIBC_INFO_JSON}" "${MAX_GLIBC}" "${NEEDED_LIST}" "${BUILD_CMD[*]}" <<'PY'
import datetime, hashlib, json, os, sys

(
  out_path, so_path, so_sha, so_bytes,
  y_root, a_root,
  git_sha, git_dirty, embedded_git,
  a_git_sha, a_git_dirty, a_shm_tree_sha, a_iface_tree_sha,
  lock_sha, sysroot, sysroot_manifest_name, sysroot_summary_json,
  target, jobs, toolchain,
  rustc_v, cargo_v, clang_v, clangxx_v,
  lld_v, ar_v, ranlib_v, readelf_v, strings_v,
  glibc_info_json, max_glibc, needed_raw, build_cmd
) = sys.argv[1:]

def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as fp:
        while True:
            chunk = fp.read(65536)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()

input_files = {
    "build_script": os.path.join(y_root, "scripts/build-lsb-tsw.sh"),
    "cross_cc_wrapper": os.path.join(y_root, "scripts/cross/cc.sh"),
    "cross_cxx_wrapper": os.path.join(y_root, "scripts/cross/cxx.sh"),
    "cross_linker_wrapper": os.path.join(y_root, "scripts/cross/linker.sh"),
    "workspace_cargo_toml": os.path.join(y_root, "Cargo.toml"),
    "workspace_cargo_lock": os.path.join(y_root, "Cargo.lock"),
    "geyser_cargo_toml": os.path.join(y_root, "yellowstone-grpc-geyser/Cargo.toml"),
    "geyser_build_rs": os.path.join(y_root, "yellowstone-grpc-geyser/build.rs"),
    "rust_toolchain_toml": os.path.join(y_root, "rust-toolchain.toml"),
    "dep_solana_shm_accounts_cargo_toml": os.path.join(y_root, "../solana-shm-accounts/Cargo.toml"),
    "dep_solana_shm_accounts_cargo_lock": os.path.join(y_root, "../solana-shm-accounts/Cargo.lock"),
    "dep_geyser_plugin_interface_cargo_toml": os.path.join(y_root, "../../geyser-plugin-interface/Cargo.toml"),
}
build_input_hashes = {}
for key, path in sorted(input_files.items()):
    if os.path.isfile(path):
        build_input_hashes[key] = sha256_file(path)
    else:
        sys.stderr.write(f"error: required build input file missing for manifest: {key} ({path})\n")
        sys.exit(1)

with open(sysroot_summary_json, "r", encoding="utf-8") as fp:
    sysroot_summary = json.load(fp)
sysroot_manifest_path = os.path.join(os.path.dirname(out_path), sysroot_manifest_name)
if not os.path.isfile(sysroot_manifest_path) or os.path.getsize(sysroot_manifest_path) == 0:
    sys.stderr.write(f"error: sysroot digest manifest missing or empty: {sysroot_manifest_path}\n")
    sys.exit(1)
if sha256_file(sysroot_manifest_path) != sysroot_summary["manifest_sha256"]:
    sys.stderr.write("error: sysroot digest manifest changed during build\n")
    sys.exit(1)
with open(glibc_info_json, "r", encoding="utf-8") as fp:
    glibc_info = json.load(fp)

manifest = {
  "schema": "lsb-u2-build-manifest-v2",
  "built_at_utc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
  "artifact_path": so_path,
  "artifact_sha256": so_sha,
  "artifact_bytes": int(so_bytes),
  "git_sha": git_sha,
  "git_dirty": (git_dirty == "true"),
  "embedded_git_version": embedded_git,
  "agave_git_sha": a_git_sha,
  "agave_git_dirty": (a_git_dirty == "true"),
  "path_dependencies": {
    "solana-shm-accounts": {
      "rel_path": "../solana-shm-accounts",
      "agave_git_sha": a_git_sha,
      "git_tree_sha": a_shm_tree_sha,
      "clean": True,
      "cargo_toml_sha256": build_input_hashes["dep_solana_shm_accounts_cargo_toml"],
      "cargo_lock_sha256": build_input_hashes["dep_solana_shm_accounts_cargo_lock"],
    },
    "agave-geyser-plugin-interface": {
      "rel_path": "../../geyser-plugin-interface",
      "agave_git_sha": a_git_sha,
      "git_tree_sha": a_iface_tree_sha,
      "clean": True,
      "cargo_toml_sha256": build_input_hashes["dep_geyser_plugin_interface_cargo_toml"],
    },
  },
  "cargo_lock_sha256": lock_sha,
  "build_input_sha256": build_input_hashes,
  "sysroot": {
    "path": sysroot,
    "manifest_file": sysroot_manifest_name,
    "manifest_sha256": sysroot_summary["manifest_sha256"],
    "regular_file_count": sysroot_summary["regular_file_count"],
    "symlink_count": sysroot_summary["symlink_count"],
    "regular_total_bytes": sysroot_summary["regular_total_bytes"],
  },
  "target": target,
  "toolchain": toolchain,
  "jobs": int(jobs),
  "command": build_cmd,
  "tools": {
    "rustc": rustc_v,
    "cargo": cargo_v,
    "clang": clang_v,
    "clangxx": clangxx_v,
    "ld_lld": lld_v,
    "llvm_ar": ar_v,
    "llvm_ranlib": ranlib_v,
    "llvm_readelf": readelf_v,
    "llvm_strings": strings_v,
  },
  "abi": {
    "elf_class": "ELF64",
    "machine": "x86-64",
    "type": "DYN",
    "exported_entry": "_create_plugin",
    "highest_glibc": glibc_info["highest_glibc"],
    "glibc_versions": glibc_info["glibc_versions"],
    "max_allowed_glibc": max_glibc,
    "needed": [x for x in needed_raw.splitlines() if x],
  },
  "env": {
    "CARGO_PROFILE_RELEASE_LTO": os.environ.get("CARGO_PROFILE_RELEASE_LTO", ""),
    "CARGO_PROFILE_RELEASE_CODEGEN_UNITS": os.environ.get("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", ""),
    "CARGO_PROFILE_RELEASE_STRIP": os.environ.get("CARGO_PROFILE_RELEASE_STRIP", ""),
    "PKG_CONFIG_ALLOW_CROSS": os.environ.get("PKG_CONFIG_ALLOW_CROSS", ""),
    "PKG_CONFIG_SYSROOT_DIR": os.environ.get("PKG_CONFIG_SYSROOT_DIR", ""),
    "PKG_CONFIG_LIBDIR": os.environ.get("PKG_CONFIG_LIBDIR", ""),
    "NO_PROXY": os.environ.get("NO_PROXY", ""),
    "RUSTFLAGS": os.environ.get("RUSTFLAGS", ""),
    "CFLAGS_x86_64_unknown_linux_gnu": os.environ.get("CFLAGS_x86_64_unknown_linux_gnu", ""),
    "CXXFLAGS_x86_64_unknown_linux_gnu": os.environ.get("CXXFLAGS_x86_64_unknown_linux_gnu", ""),
    "CC_x86_64_unknown_linux_gnu": os.environ.get("CC_x86_64_unknown_linux_gnu", ""),
    "CXX_x86_64_unknown_linux_gnu": os.environ.get("CXX_x86_64_unknown_linux_gnu", ""),
    "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER": os.environ.get("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER", ""),
  },
}
with open(out_path, "w", encoding="utf-8") as f:
    json.dump(manifest, f, indent=2, sort_keys=True)
    f.write("\n")
PY
rm -f "${SYSROOT_SUMMARY_JSON}" "${GLIBC_INFO_JSON}"

echo "[lsb-build] OK"
echo "  artifact: ${OUT_SO}"
echo "  sha256:   ${SO_SHA256}"
echo "  bytes:    ${SO_BYTES}"
echo "  git:      ${EMBEDDED_GIT_VERSION}"
echo "  agave:    ${A_GIT_SHA}"
echo "  glibc:    <= ${HIGHEST_GLIBC} (cap ${MAX_GLIBC})"
echo "  sysroot:  ${OUT_DIR}/${SYSROOT_MANIFEST_NAME}"
echo "  manifest: ${OUT_DIR}/build-manifest.json"
