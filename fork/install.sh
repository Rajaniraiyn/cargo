#!/bin/sh
# Installs this fork of Cargo for the current user, on Linux and macOS.
#
#   curl -fsSL https://github.com/Rajaniraiyn/cargo/releases/latest/download/install.sh | sh
#   ... | sh -s -- --uninstall
#
# Everything is in the directory `$CARGO_HOME/fork`, which goes first on PATH. What rustup installed
# isn't changed.
set -eu

releases="${CARGO_FORK_RELEASES:-https://github.com/Rajaniraiyn/cargo/releases}"
home="${CARGO_HOME:-$HOME/.cargo}"
dir="$home/fork"
version= path=1 update=1 uninstall=
marker='# Rajaniraiyn/cargo'

usage() {
  cat <<USAGE
Usage: install.sh [OPTIONS]
  --version VERSION   Install this version, and don't update it automatically
  --no-auto-update    Only update with \`cargo self-update\`
  --no-modify-path    Don't change the startup files of the shell
  --uninstall         Remove everything that this script added
USAGE
}
die() { echo "error: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --version) [ $# -ge 2 ] || die '--version needs a value'; version="${2#v}"; update=; shift ;;
    --no-auto-update) update= ;;
    --no-modify-path) path= ;;
    --uninstall) uninstall=1 ;;
    -h|--help) usage; exit ;;
    *) usage >&2; exit 2 ;;
  esac
  shift
done

# The files that rustup changes as well. Ours has to come later, so that it is first on PATH.
startup_files() {
  for file in "$HOME/.profile" "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.bashrc" \
    "${ZDOTDIR:-$HOME}/.zshenv" "${ZDOTDIR:-$HOME}/.zprofile"; do
    if [ -f "$file" ]; then echo "$file"; fi
  done
}
fish="${XDG_CONFIG_HOME:-$HOME/.config}/fish/conf.d"

if [ -n "$uninstall" ]; then
  startup_files | while IFS= read -r file; do
    if grep -qF "$marker" "$file"; then
      # Writes to the same file, which can be a link into a repository of dotfiles.
      contents="$(grep -vF "$marker" "$file" || true; echo x)"
      printf '%s' "${contents%x}" > "$file"
      echo "Removed the PATH entry from $file"
    fi
  done
  rm -f "$fish/zz-cargo-fork.fish"
  rm -rf "$dir"
  echo "Removed $dir. Compiled dependencies are still in $home/storage, which can be deleted."
  exit
fi

case "$(uname -s)" in
  Linux) os=unknown-linux-gnu ;;
  Darwin) os=apple-darwin ;;
  *) die 'this script is for Linux and macOS, use install.ps1 on Windows' ;;
esac
case "$(uname -m)" in
  x86_64|amd64) arch=x86_64 ;;
  arm64|aarch64) arch=aarch64 ;;
  *) die "there are no releases for $(uname -m)" ;;
esac
# A shell can be translated by Rosetta.
if [ "$os" = apple-darwin ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ]; then arch=aarch64; fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
download() { curl --proto-redir '=https' --tlsv1.2 -fsSL --retry 3 "$1" -o "$2" || die "could not download $1"; }

if [ -n "$version" ]; then from="$releases/download/v$version"; else from="$releases/latest/download"; fi
download "$from/SHA256SUMS" "$work/SHA256SUMS"
archive="$(sed -n "s/^[0-9a-f]*  \(cargo-.*-$arch-$os\.tar\.gz\)\$/\1/p" "$work/SHA256SUMS")"
[ -n "$archive" ] || die "this release doesn't support $arch-$os"
version="${archive#cargo-}"; version="${version%-"$arch-$os.tar.gz"}"

echo "Downloading Cargo $version"
download "$releases/download/v$version/$archive" "$work/$archive"
grep -F "  $archive" "$work/SHA256SUMS" > "$work/expected"
(cd "$work" && if command -v sha256sum >/dev/null; then sha256sum -c expected; else shasum -a 256 -c expected; fi) \
  >/dev/null || die 'the checksum is wrong, nothing was installed'
mkdir -p "$dir/bin"
tar -xzf "$work/$archive" -C "$work" cargo
"$work/cargo" --version >/dev/null || die "this build of Cargo doesn't run on this system (on Linux it needs glibc 2.35 or later), nothing was installed"
# Moved into place, so that a running Cargo isn't disturbed.
cp "$work/cargo" "$dir/bin/.new-$$"
chmod 755 "$dir/bin/.new-$$"
mv -f "$dir/bin/.new-$$" "$dir/bin/cargo"
if [ -n "$update" ]; then touch "$dir/auto-update"; else rm -f "$dir/auto-update"; fi
echo "Installed $dir/bin/cargo"

# In GitHub Actions, for the following steps.
if [ -n "${GITHUB_PATH:-}" ]; then
  echo "$dir/bin" >> "$GITHUB_PATH"
elif [ -n "$path" ]; then
  # zsh doesn't read the files of other shells.
  case "${SHELL:-}" in
    */zsh) startup_files | grep -q '/\.z[a-z]*$' || touch "${ZDOTDIR:-$HOME}/.zshenv" ;;
    *) [ -n "$(startup_files)" ] || touch "$HOME/.profile" ;;
  esac
  startup_files | while IFS= read -r file; do
    if ! grep -qF "$marker" "$file"; then
      if [ -n "$(tail -c 1 "$file")" ]; then echo >> "$file"; fi
      printf 'export PATH="%s/bin:$PATH" %s\n' "$dir" "$marker" >> "$file"
      echo "Added $dir/bin to PATH in $file"
    fi
  done
  if [ -d "$fish" ]; then echo "set -gx PATH '$dir/bin' \$PATH" > "$fish/zz-cargo-fork.fish"; fi
  echo 'Open a new terminal, then `cargo -V` shows this version.'
else
  echo "Put $dir/bin first on PATH to use it."
fi
