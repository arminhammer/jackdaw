#!/usr/bin/env bash
# Print the Homebrew formula for a release: homebrew-formula.sh <version> <checksums.txt>
set -euo pipefail
version=$1
checksums=$2
base="https://github.com/arminhammer/jackdaw/releases/download/v$version"

artifact() {
    local file="jackdaw-$version-$1.tar.gz" sum
    sum=$(awk -v f="$file" '$2 == f { print $1 }' "$checksums")
    [ -n "$sum" ] || { echo "no checksum for $file" >&2; return 1; }
    printf '      url "%s/%s"\n      sha256 "%s"\n' "$base" "$file" "$sum"
}

# Assigned first, so that a missing checksum stops the script.
macos_arm=$(artifact macos-arm64)
macos_intel=$(artifact macos-amd64)
linux_arm=$(artifact linux-arm64)
linux_intel=$(artifact linux-amd64)

cat <<FORMULA
class Jackdaw < Formula
  desc "Durable workflow engine"
  homepage "https://github.com/arminhammer/jackdaw"
  version "$version"
  license "Apache-2.0"

  on_macos do
    on_arm do
$macos_arm
    end
    on_intel do
$macos_intel
    end
  end

  on_linux do
    on_arm do
$linux_arm
    end
    on_intel do
$linux_intel
    end
  end

  def install
    bin.install "jackdaw"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/jackdaw --version")
  end
end
FORMULA
