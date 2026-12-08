# Written by packaging/make-packages.sh for each release.
class Pdbtop < Formula
  desc "Find the functions that use CPU, leak memory and wait, with source lines"
  homepage "https://github.com/jhtrace/pdbtop"
  version "0.7.2"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.7.2/pdbtop-v0.7.2-arm64-macos.tar.gz"
      sha256 "6116c2650c92cf0f417f838505045accc6b261d4148338a5f14b0c671ac41774"
    end
    on_intel do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.7.2/pdbtop-v0.7.2-x86_64-macos.tar.gz"
      sha256 "dcf7ca4ba60d453527f1218ceb5cf3d7a0fb1ce009e5f420e2930828b934370c"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.7.2/pdbtop-v0.7.2-x86_64-linux.tar.gz"
      sha256 "ad7c39e1b28ec6f2f8aabef5b86386f1c3414222a81b52b6e58cb9fd3ca219ad"
    end
  end

  def install
    bin.install "pdbtop"
  end

  test do
    system bin/"pdbtop", "--version"
  end
end
