# Written by packaging/make-packages.sh for each release.
class Pdbtop < Formula
  desc "Find the functions that use CPU, leak memory and wait, with source lines"
  homepage "https://github.com/jhtrace/pdbtop"
  version "0.7.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.7.0/pdbtop-v0.7.0-arm64-macos.tar.gz"
      sha256 "a1e3a55445989757e254b29178104da1cb77b4f5e266282000a81fc094b3ed04"
    end
    on_intel do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.7.0/pdbtop-v0.7.0-x86_64-macos.tar.gz"
      sha256 "b8932fa18f4c69fe9c8dd9fdffa8a8bfb0e6b20aa3484f2d0c85cbc090d75bc8"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.7.0/pdbtop-v0.7.0-x86_64-linux.tar.gz"
      sha256 "54dc64b59a5a971cd19bedd3dd721e19854dcf9f9ca066f0b22a8ebebae45063"
    end
  end

  def install
    bin.install "pdbtop"
  end

  test do
    system bin/"pdbtop", "--version"
  end
end
