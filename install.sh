#!/bin/sh
# roj installer: https://github.com/cufelix/roj
#   curl -fsSL https://raw.githubusercontent.com/cufelix/roj/main/install.sh | sh
#   ... | sh -s -- TICKET          set up and join another machine
#   ... | sh -s -- --name gpu      options are those of `roj setup`
# ROJ_BIN_DIR changes where the binary goes, ROJ_NO_SETUP=1 only installs it.
set -eu

main() {
    os=$(uname -s) arch=$(uname -m)
    case "$os" in
        Linux) os=linux ;;
        Darwin) os=macos ;;
        *) die "no build for $os. With Rust: cargo install --git https://github.com/cufelix/roj" ;;
    esac
    case "$arch" in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) die "no build for $arch. With Rust: cargo install --git https://github.com/cufelix/roj" ;;
    esac
    file=roj-$os-$arch
    url=${ROJ_URL:-https://github.com/cufelix/roj/releases/latest/download}

    if [ -n "${ROJ_BIN_DIR:-}" ]; then dir=$ROJ_BIN_DIR
    elif [ "$(id -u)" = 0 ]; then dir=/usr/local/bin
    else dir=$HOME/.local/bin; fi
    mkdir -p "$dir"

    # Next to the target, because replacing a running binary has to be a rename.
    new=$dir/.roj.new sums=$dir/.roj.sums
    trap 'rm -f "$new" "$sums"' EXIT
    echo "Downloading $file" >&2
    get "$url/$file" "$new"
    get "$url/SHA256SUMS" "$sums"
    want=$(awk -v f="$file" '$2 == f { print $1 }' "$sums")
    if command -v sha256sum >/dev/null; then have=$(sha256sum "$new"); else have=$(shasum -a 256 "$new"); fi
    [ -n "$want" ] && [ "$want" = "${have%% *}" ] || die "checksum of $file does not match, nothing was installed"
    chmod 755 "$new"
    mv -f "$new" "$dir/roj"
    echo "✓ $("$dir/roj" --version) in $dir" >&2

    case ":$PATH:" in
        *":$dir:"*) ;;
        *)
            case "${SHELL:-}" in */zsh) rc=$HOME/.zshrc ;; */bash) rc=$HOME/.bashrc ;; *) rc=$HOME/.profile ;; esac
            line="export PATH=\"$dir:\$PATH\""
            grep -qsF "$line" "$rc" || printf '\n%s\n' "$line" >>"$rc"
            echo "✓ added $dir to PATH in $rc, open a new terminal to use it" >&2
            ;;
    esac
    [ -n "${ROJ_NO_SETUP:-}" ] || "$dir/roj" setup "$@"
}

get() {
    if command -v curl >/dev/null; then curl -fsSL --connect-timeout 15 --retry 3 -o "$2" "$1"
    elif command -v wget >/dev/null; then wget -q -T 15 -O "$2" "$1"
    else die "curl or wget is needed"; fi || die "download failed: $1"
}

die() { echo "roj: $*" >&2; exit 1; }

# Last line, so that a half downloaded script does nothing.
main "$@"
