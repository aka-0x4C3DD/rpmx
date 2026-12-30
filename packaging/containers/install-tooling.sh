#!/usr/bin/env bash
# Install pinned Rust toolchains and QA/CI binaries for rpmx dev & qa containers.
set -euo pipefail

MODE="${1:-all}"
ARCH="$(uname -m)"
case "$ARCH" in
    x86_64)
        RUST_TARGET="x86_64-unknown-linux-gnu"
        RUST_MUSL_TARGET="x86_64-unknown-linux-musl"
        GO_ARCH="amd64"
        ;;
    aarch64|arm64)
        RUST_TARGET="aarch64-unknown-linux-gnu"
        RUST_MUSL_TARGET="aarch64-unknown-linux-musl"
        GO_ARCH="arm64"
        ;;
    *)
        echo "Unsupported container architecture: $ARCH" >&2
        exit 1
        ;;
esac

export RUSTUP_HOME="${RUSTUP_HOME:-/usr/local/rustup}"
export CARGO_HOME="${CARGO_HOME:-/usr/local/cargo}"
export PATH="${CARGO_HOME}/bin:${PATH}"

install_rust_toolchains() {
    (
        local tmp_dir
        tmp_dir="$(mktemp -d)"
        trap 'rm -rf "${tmp_dir:-}"' EXIT

        curl -fsSL --proto '=https' --tlsv1.2 --retry 3 "https://static.rust-lang.org/rustup/dist/${RUST_TARGET}/rustup-init" \
            -o "${tmp_dir}/rustup-init"
        chmod +x "${tmp_dir}/rustup-init"
        "${tmp_dir}/rustup-init" -y --no-modify-path --profile minimal \
            --default-toolchain stable -c clippy,rustfmt,llvm-tools-preview
        rustup toolchain install 1.93.0 --profile minimal -c clippy,rustfmt,llvm-tools-preview
        rustup toolchain install nightly --profile minimal
        chmod -R a+rX "${RUSTUP_HOME}" "${CARGO_HOME}"
    )
}

install_from_tarball() {
    local bin_name="$1"
    local url="$2"
    local sha_url="${3:-}"
    (
        local tmp_dir archive
        tmp_dir="$(mktemp -d)"
        trap 'rm -rf "${tmp_dir:-}"' EXIT

        archive="${tmp_dir}/archive.tar.gz"
        curl -fsSL --proto '=https' --tlsv1.2 --retry 3 "$url" -o "$archive"

        if [[ -n "$sha_url" ]]; then
            local expected actual
            expected="$(curl -fsSL --proto '=https' --tlsv1.2 --retry 3 "$sha_url" | awk '{print $1}' | head -n1)"
            actual="$(sha256sum "$archive" | awk '{print $1}')"
            if [[ -z "$expected" ]] || [[ "$expected" != "$actual" ]]; then
                echo "SHA256 mismatch for ${bin_name}: expected '${expected}', got '${actual}'" >&2
                exit 1
            fi
        fi

        tar -xzf "$archive" -C "${tmp_dir}"
        local bin_path
        bin_path="$(find "${tmp_dir}" -type f -name "${bin_name}" | head -n1)"
        if [[ -z "$bin_path" ]]; then
            echo "Binary '${bin_name}' not found inside ${url}" >&2
            exit 1
        fi
        install -m 0755 "$bin_path" "/usr/local/bin/${bin_name}"
    )
}

install_qa_tools() {
    install_from_tarball "cargo-nextest" \
        "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.154/cargo-nextest-0.9.154-${RUST_TARGET}.tar.gz" \
        "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.154/cargo-nextest-0.9.154-${RUST_TARGET}.sha256"

    install_from_tarball "cargo-llvm-cov" \
        "https://github.com/taiki-e/cargo-llvm-cov/releases/download/v0.9.4/cargo-llvm-cov-${RUST_TARGET}.tar.gz"

    install_from_tarball "cargo-deny" \
        "https://github.com/EmbarkStudios/cargo-deny/releases/download/0.22.3/cargo-deny-0.22.3-${RUST_MUSL_TARGET}.tar.gz" \
        "https://github.com/EmbarkStudios/cargo-deny/releases/download/0.22.3/cargo-deny-0.22.3-${RUST_MUSL_TARGET}.tar.gz.sha256"

    install_from_tarball "cargo-audit" \
        "https://github.com/rustsec/rustsec/releases/download/cargo-audit%2Fv0.23.0/cargo-audit-${RUST_TARGET}-v0.23.0.tgz"

    install_from_tarball "cargo-machete" \
        "https://github.com/bnjbvr/cargo-machete/releases/download/v0.10.1/cargo-machete-v0.10.1-${RUST_MUSL_TARGET}.tar.gz" \
        "https://github.com/bnjbvr/cargo-machete/releases/download/v0.10.1/cargo-machete-v0.10.1-${RUST_MUSL_TARGET}.tar.gz.sha256"

    install_from_tarball "cargo-udeps" \
        "https://github.com/est31/cargo-udeps/releases/download/v0.1.61/cargo-udeps-v0.1.61-${RUST_TARGET}.tar.gz"

    if [[ "$ARCH" = "x86_64" ]]; then
        install_from_tarball "cargo-mutants" \
            "https://github.com/sourcefrog/cargo-mutants/releases/download/v27.1.0/cargo-mutants-x86_64-unknown-linux-gnu.tar.gz"
    else
        cargo +stable install --locked --version 27.1.0 cargo-mutants
    fi

    cargo +stable install --locked --version 0.14.0 cargo-geiger
    rm -rf "${CARGO_HOME}/registry/cache" "${CARGO_HOME}/registry/src" "${CARGO_HOME}/git"

    install_from_tarball "actionlint" \
        "https://github.com/rhysd/actionlint/releases/download/v1.7.12/actionlint_1.7.12_linux_${GO_ARCH}.tar.gz"

    install_from_tarball "zizmor" \
        "https://github.com/zizmorcore/zizmor/releases/download/v1.33.1/zizmor-${RUST_TARGET}.tar.gz"

    install_from_tarball "lychee" \
        "https://github.com/lycheeverse/lychee/releases/download/lychee-v0.25.0/lychee-${RUST_TARGET}.tar.gz" \
        "https://github.com/lycheeverse/lychee/releases/download/lychee-v0.25.0/lychee-${RUST_TARGET}.tar.gz.sha256"

    install_from_tarball "typos" \
        "https://github.com/crate-ci/typos/releases/download/v1.53.0/typos-v1.53.0-${RUST_MUSL_TARGET}.tar.gz"

    chmod -R a+rX "${RUSTUP_HOME}" "${CARGO_HOME}"
}

case "$MODE" in
    rust)
        install_rust_toolchains
        ;;
    tools)
        install_qa_tools
        ;;
    all)
        install_rust_toolchains
        install_qa_tools
        ;;
    *)
        echo "Usage: $0 <rust|tools|all>" >&2
        exit 2
        ;;
esac
