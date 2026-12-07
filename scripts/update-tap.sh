#!/usr/bin/env bash
set -euo pipefail

# Generates Formula/makiwm.rb and Casks/makiwm.rb inside a homebrew-tap checkout.
# Usage: scripts/update-tap.sh <version> <tar_sha256> <app_zip_sha256> <tap_dir>

VERSION="$1"
TAR_SHA="$2"
ZIP_SHA="$3"
TAP_DIR="$4"
TAG="v${VERSION}"

mkdir -p "$TAP_DIR/Formula" "$TAP_DIR/Casks"

cat > "$TAP_DIR/Formula/makiwm.rb" <<EOF
# typed: false
# frozen_string_literal: true

class Makiwm < Formula
  desc "Niri-faithful scrollable-tiling window manager for macOS"
  homepage "https://github.com/chauveaul/makiwm"
  version "${VERSION}"
  license "GPL-3.0-or-later"

  depends_on :macos
  depends_on arch: :arm64

  url "https://github.com/chauveaul/makiwm/releases/download/${TAG}/makiwm_${VERSION}_darwin_arm64.tar.gz"
  sha256 "${TAR_SHA}"

  def install
    bin.install "makiwm"
  end

  service do
    run [opt_bin/"makiwm"]
    keep_alive true
    process_type :interactive
    log_path var/"log/makiwm.log"
    error_log_path var/"log/makiwm.err.log"
  end

  def caveats
    <<~EOS
      Run this once to check/grant macOS permissions and create your default config:
        makiwm setup

      Tip: For stable macOS permissions across upgrades, install the Cask instead:
        brew install --cask chauveaul/tap/makiwm
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/makiwm --version")
  end
end
EOF

cat > "$TAP_DIR/Casks/makiwm.rb" <<EOF
cask "makiwm" do
  version "${VERSION}"
  sha256 "${ZIP_SHA}"

  url "https://github.com/chauveaul/makiwm/releases/download/${TAG}/makiwm_${VERSION}_darwin_arm64.app.zip"
  name "makiwm"
  desc "Niri-faithful scrollable-tiling window manager for macOS"
  homepage "https://github.com/chauveaul/makiwm"

  depends_on arch: :arm64
  depends_on macos: ">= :sonoma"

  app "makiwm.app"
  binary "#{appdir}/makiwm.app/Contents/MacOS/makiwm"

  caveats <<~EOS
    Run once to check/grant macOS permissions and create ~/.config/makiwm/config.kdl:
      makiwm setup

    Launch makiwm.app from Spotlight/Applications or run \`makiwm\` in a terminal.
    Because it lives at /Applications/makiwm.app, macOS permissions stay tied to a stable path.
  EOS
end
EOF
