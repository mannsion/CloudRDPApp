#!/usr/bin/env bash
# Build and install CloudRDPApp's patched FreeRDP 3 toolchain into an isolated
# user prefix (~/.local/lib/cloudrdpapp/freerdp) without touching system packages.
set -euo pipefail

FREERDP_TAG="${FREERDP_TAG:-3.33.1}"
FREERDP_REPO="${FREERDP_REPO:-https://github.com/FreeRDP/FreeRDP.git}"
PREFIX="${HOME}/.local/lib/cloudrdpapp/freerdp"
CACHE_DIR="${XDG_CACHE_HOME:-${HOME}/.cache}/cloudrdpapp/freerdp-build"
CLEAN=0
RUN_TESTS=0
# Target ISA for the codec hot paths (RemoteFX/progressive/ClearCodec, primitives).
# Override with CLOUDRDP_MARCH=<arch>; set it empty to build without -march.
CLOUDRDP_MARCH="${CLOUDRDP_MARCH-x86-64-v3}"

usage() {
    cat <<'EOF'
Usage: scripts/build-freerdp.sh [OPTIONS]

Build and install CloudRDPApp's patched FreeRDP 3 toolchain (multithreaded H.264
slice decode, coalesced SDL3 frame presents, direct texture present, Azure GFX
capsets, Opus/AAC audio, RDPEUDP, and FFmpeg HWACCEL support).

Options:
  --prefix <dir>     Install prefix (default: ~/.local/lib/cloudrdpapp/freerdp)
  --clean            Wipe the cached build directory before configuring
  --test             Configure with BUILD_TESTING=ON and run TestFreeRDPCodecProgressive
                     via ctest after the build (default: tests off)
  -h, --help         Show this help and exit

Environment:
  CLOUDRDP_MARCH     -march value for C/C++ (default: x86-64-v3; empty disables it).
                     Appended to any CFLAGS/CXXFLAGS already in the environment.
  FREERDP_TAG        FreeRDP release tag to build (default: 3.33.1)
  FREERDP_REPO       FreeRDP git repository URL

The WinPR thread pool default max is raised to 32 threads
(WINPR_THREADPOOL_DEFAULT_MAX_COUNT) for parallel tile decoding.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --prefix)
            [[ $# -ge 2 ]] || { echo "Error: --prefix requires an argument." >&2; exit 2; }
            PREFIX="$2"
            shift 2
            ;;
        --prefix=*)
            PREFIX="${1#--prefix=}"
            shift
            ;;
        --clean)
            CLEAN=1
            shift
            ;;
        --test)
            RUN_TESTS=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Error: unknown option '$1'" >&2
            usage >&2
            exit 2
            ;;
    esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
PATCH_DIR="${REPO_ROOT}/patches/freerdp"
SRC_DIR="${CACHE_DIR}/src"
BUILD_DIR="${CACHE_DIR}/build"

for tool in git cmake pkg-config; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "Error: required build tool '$tool' not found." >&2
        exit 1
    fi
done

GENERATOR="Unix Makefiles"
if command -v ninja >/dev/null 2>&1; then
    GENERATOR="Ninja"
fi

mkdir -p "$CACHE_DIR"

if [[ ! -d "${SRC_DIR}/.git" ]]; then
    echo "Cloning FreeRDP ${FREERDP_TAG}..."
    git clone --depth 1 --branch "${FREERDP_TAG}" "${FREERDP_REPO}" "${SRC_DIR}"
else
    echo "Resetting cached FreeRDP source to ${FREERDP_TAG}..."
    git -C "${SRC_DIR}" fetch --depth 1 origin "refs/tags/${FREERDP_TAG}:refs/tags/${FREERDP_TAG}" >/dev/null 2>&1 || true
    git -C "${SRC_DIR}" checkout --force "refs/tags/${FREERDP_TAG}" >/dev/null 2>&1 || \
        git -C "${SRC_DIR}" checkout --force HEAD >/dev/null
    git -C "${SRC_DIR}" clean -fdx >/dev/null
fi

if [[ -d "$PATCH_DIR" ]]; then
    for patch in "${PATCH_DIR}"/*.patch; do
        [[ -f "$patch" ]] || continue
        echo "Applying $(basename "$patch")..."
        git -C "${SRC_DIR}" apply --check "$patch"
        git -C "${SRC_DIR}" apply "$patch"
    done
fi

if (( CLEAN )); then
    rm -rf "${BUILD_DIR}"
fi

# Auto-detect optional codec libraries so the script works across distros.
cmake_bool() {
    if pkg-config --exists "$1" 2>/dev/null; then echo "ON"; else echo "OFF"; fi
}

OPT_OPUS="$(cmake_bool opus)"
OPT_FDK_AAC="$(cmake_bool fdk-aac)"
OPT_SOXR="$(cmake_bool soxr)"
OPT_JPEG="$(cmake_bool libjpeg)"
OPT_GST="$(cmake_bool gstreamer-1.0)"
OPT_PULSE="$(cmake_bool libpulse)"
OPT_FUSE="$(cmake_bool fuse3)"
OPT_PCSC="$(cmake_bool libpcsclite)"
OPT_AOM="$(cmake_bool aom)"
OPT_DAV1D="$(cmake_bool dav1d)"
OPT_RDPEWA="OFF"
if pkg-config --exists libfido2 libcbor 2>/dev/null; then
    OPT_RDPEWA="ON"
fi
OPT_AV1="OFF"
if [[ "$OPT_DAV1D" == "ON" || "$OPT_AOM" == "ON" ]]; then
    OPT_AV1="ON"
fi

BUILD_TESTING="OFF"
if (( RUN_TESTS )); then
    BUILD_TESTING="ON"
fi

C_FLAGS="${CFLAGS:-}"
CXX_FLAGS="${CXXFLAGS:-}"
if [[ -n "${CLOUDRDP_MARCH}" ]]; then
    C_FLAGS="${C_FLAGS:+${C_FLAGS} }-march=${CLOUDRDP_MARCH}"
    CXX_FLAGS="${CXX_FLAGS:+${CXX_FLAGS} }-march=${CLOUDRDP_MARCH}"
fi

echo "Configuring FreeRDP ${FREERDP_TAG} (Generator: ${GENERATOR}, Prefix: ${PREFIX})..."
echo "  Features: GFX_AZURE=OFF RDPEUDP=ON FFMPEG_HWACCEL=ON OPUS=${OPT_OPUS} FDK_AAC=${OPT_FDK_AAC} SOXR=${OPT_SOXR} AV1=${OPT_AV1} RDPECAM=ON RDPEWA=${OPT_RDPEWA}"
echo "  Tuning: MARCH=${CLOUDRDP_MARCH:-<none>} THREADPOOL_MAX=32 BUILD_TESTING=${BUILD_TESTING}"

cmake -S "${SRC_DIR}" -B "${BUILD_DIR}" -G "${GENERATOR}" \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_INSTALL_PREFIX="${PREFIX}" \
    -DCMAKE_INSTALL_LIBDIR=lib \
    -DCMAKE_INSTALL_RPATH='$ORIGIN/../lib' \
    -DCMAKE_BUILD_WITH_INSTALL_RPATH=OFF \
    -DCMAKE_INSTALL_RPATH_USE_LINK_PATH=TRUE \
    -DBUILD_TESTING="${BUILD_TESTING}" \
    -DCMAKE_C_FLAGS="${C_FLAGS}" \
    -DCMAKE_CXX_FLAGS="${CXX_FLAGS}" \
    -DWINPR_THREADPOOL_DEFAULT_MAX_COUNT=32 \
    -DWITH_BINARY_VERSIONING=ON \
    -DWITH_CLIENT=ON \
    -DWITH_CLIENT_SDL=ON \
    -DWITH_CLIENT_SDL3=ON \
    -DWITH_CLIENT_SDL2=OFF \
    -DWITH_CLIENT_SDL_VERSIONED=OFF \
    -DWITH_X11=ON \
    -DWITH_WAYLAND=ON \
    -DWITH_SERVER=OFF \
    -DWITH_SHADOW=OFF \
    -DWITH_PROXY=OFF \
    -DWITH_SAMPLE=OFF \
    -DWITH_MANPAGES=OFF \
    -DWITH_AAD=ON \
    -DWITH_GFX_AZURE=OFF \
    -DWITH_RDPEUDP=ON \
    -DWITH_FFMPEG=ON \
    -DWITH_FFMPEG_HWACCEL=ON \
    -DWITH_DSP_FFMPEG=ON \
    -DWITH_VIDEO_FFMPEG=ON \
    -DWITH_SWSCALE=ON \
    -DWITH_OPUS="${OPT_OPUS}" \
    -DWITH_FDK_AAC="${OPT_FDK_AAC}" \
    -DWITH_SOXR="${OPT_SOXR}" \
    -DWITH_JPEG="${OPT_JPEG}" \
    -DWITH_VERBOSE_WINPR_ASSERT=OFF \
    -DWITH_GFX_AV1="${OPT_AV1}" \
    -DWITH_DAV1D="${OPT_DAV1D}" \
    -DWITH_AOM="${OPT_AOM}" \
    -DWITH_PULSE="${OPT_PULSE}" \
    -DWITH_FUSE="${OPT_FUSE}" \
    -DWITH_PCSC="${OPT_PCSC}" \
    -DCHANNEL_RDPECAM=ON \
    -DCHANNEL_RDPECAM_CLIENT=ON \
    -DWITH_RDPECAM_GSTREAMER="${OPT_GST}" \
    -DCHANNEL_RDPEWA="${OPT_RDPEWA}" \
    -DCHANNEL_RDPEWA_CLIENT="${OPT_RDPEWA}" \
    -DWITH_SDL_IMAGE_DIALOGS=OFF \
    -DWITH_ABSOLUTE_PLUGIN_LOAD_PATHS=ON \
    -DWITH_ADD_PLUGIN_TO_RPATH=ON

echo "Building FreeRDP..."
cmake --build "${BUILD_DIR}" --parallel

if (( RUN_TESTS )); then
    echo "Running TestFreeRDPCodecProgressive..."
    ctest --test-dir "${BUILD_DIR}" --output-on-failure -R '^TestFreeRDPCodecProgressive$'
fi

echo "Installing patched FreeRDP to ${PREFIX}..."
rm -f "${PREFIX}/bin/sdl-freerdp" "${PREFIX}/bin/xfreerdp" "${PREFIX}/bin/wlfreerdp"
cmake --install "${BUILD_DIR}"

install -Dm644 "${SRC_DIR}/LICENSE" "${PREFIX}/share/licenses/freerdp/LICENSE"

echo ""
echo "Installed patched FreeRDP to ${PREFIX}/bin/sdl-freerdp3"
"${PREFIX}/bin/sdl-freerdp3" --version
