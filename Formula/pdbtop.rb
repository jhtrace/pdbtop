# Written by packaging/make-packages.sh for each release.
class Pdbtop < Formula
  desc "Find the functions that use CPU, leak memory and wait, with source lines"
  homepage "https://github.com/jhtrace/pdbtop"
  version "0.7.1"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.7.1/pdbtop-v0.7.1-arm64-macos.tar.gz"
      sha256 "25ebf34813ba7946f02a4ea39fc94ef4f33f72b432352148a459a535fc23878e"
    end
    on_intel do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.7.1/pdbtop-v0.7.1-x86_64-macos.tar.gz"
      sha256 "1e50be41e3974fee7e8055608c912583c70c3347edea9873d33b1007da244544"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.7.1/pdbtop-v0.7.1-x86_64-linux.tar.gz"
      sha256 "a2c1049afbe700f9d2ea42521a7a6d7b5a4a076c57680eb774dc306e8d4ad07e"
    end
  end

  def install
    bin.install "pdbtop"
  end

  test do
    system bin/"pdbtop", "--version"
  end
end
