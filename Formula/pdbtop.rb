# Written by packaging/make-packages.sh for each release.
class Pdbtop < Formula
  desc "Find the functions that use CPU, leak memory and wait, with source lines"
  homepage "https://github.com/jhtrace/pdbtop"
  version "0.7.3"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.7.3/pdbtop-v0.7.3-arm64-macos.tar.gz"
      sha256 "cd01169a505329a6e8a0a91df520ac811d90a0dde0d1e3d91657c8c0c4bb3b98"
    end
    on_intel do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.7.3/pdbtop-v0.7.3-x86_64-macos.tar.gz"
      sha256 "0066c10cbc5d08f55ecab592b073a8cab203fdd3b8b431f2cc0eea3b2ddd16b2"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.7.3/pdbtop-v0.7.3-x86_64-linux.tar.gz"
      sha256 "473fced0a97e11f84e92e76802f04c20f3196e4a80d8d9e7b4c087082203cd7b"
    end
  end

  def install
    bin.install "pdbtop"
  end

  test do
    system bin/"pdbtop", "--version"
  end
end
