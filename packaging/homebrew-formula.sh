#!/bin/sh
# Print the Homebrew formula for a release, for the tap
# andlo779/homebrew-tap (Formula/inputoutput.rb).
#
# Usage: packaging/homebrew-formula.sh VERSION DIR
#   VERSION  e.g. 0.2.0 (without the "v")
#   DIR      folder with the release's four .tar.gz.sha256 files
#
# The release workflow runs this after publishing a release. To try it
# by hand:
#   gh release download v0.2.0 --pattern '*.sha256' --dir /tmp/sums
#   packaging/homebrew-formula.sh 0.2.0 /tmp/sums
set -eu

version=$1
dir=$2
repo=https://github.com/andlo779/inputoutput

# The checksum of the archive for one target; fails if it is missing.
sum() {
  file="$dir/inputoutput-v$version-$1.tar.gz.sha256"
  value=$(cut -d ' ' -f 1 "$file")
  case $value in
    *[!0-9a-f]* | "") echo "bad checksum in $file" >&2; exit 1 ;;
  esac
  [ ${#value} -eq 64 ] || { echo "bad checksum in $file" >&2; exit 1; }
  echo "$value"
}

# One url/sha256 pair for a target.
asset() {
  value=$(sum "$1")
  echo "      url \"$repo/releases/download/v$version/inputoutput-v$version-$1.tar.gz\""
  echo "      sha256 \"$value\""
}

mac_arm=$(asset aarch64-apple-darwin)
mac_intel=$(asset x86_64-apple-darwin)
linux_arm=$(asset aarch64-unknown-linux-gnu)
linux_intel=$(asset x86_64-unknown-linux-gnu)

cat <<EOF
class Inputoutput < Formula
  desc "Terminal chat client for OpenAI-compatible AI models"
  homepage "$repo"
  version "$version"
  license "Apache-2.0"

  on_macos do
    on_arm do
$mac_arm
    end
    on_intel do
$mac_intel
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

  # The short name io is also the Io language's command.
  conflicts_with "io", because: "both install an io binary"

  def install
    bin.install "inputoutput"
    bin.install_symlink "inputoutput" => "io"
    generate_completions_from_executable(bin/"inputoutput", "--completions")
    # bash and fish load completions by command name: the same for io.
    bash_completion.install_symlink bash_completion/"inputoutput" => "io"
    fish_completion.install_symlink fish_completion/"inputoutput.fish" => "io.fish"
  end

  test do
    assert_match "inputoutput #{version}", shell_output("#{bin}/inputoutput --version")
    assert_match "inputoutput #{version}", shell_output("#{bin}/io --version")
    assert_match "complete -F _inputoutput", shell_output("#{bin}/inputoutput --completions bash")
  end
end
EOF
