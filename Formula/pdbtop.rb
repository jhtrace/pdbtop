# Written by packaging/make-packages.sh for each release.
class Pdbtop < Formula
  desc "Live view of the hottest functions, with source lines"
  homepage "https://github.com/jhtrace/pdbtop"
  version "0.5.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.5.0/pdbtop-v0.5.0-arm64-macos.tar.gz"
      sha256 "f742481f3e02027117adf3b554fbc6bd871cf590c5c10ec285b97ad95e902318"
    end
    on_intel do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.5.0/pdbtop-v0.5.0-x86_64-macos.tar.gz"
      sha256 "e44f61ee83c191c1e685ee555102d0538a87033fb7cf4bbbae543e4687503f9d"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.5.0/pdbtop-v0.5.0-x86_64-linux.tar.gz"
      sha256 "467d8bd1d24020f1624b668ef3e08802b0bb9ebe152034c5d923b13697522951"
    end
  end

  def install
    bin.install "pdbtop"
  end

  test do
    system bin/"pdbtop", "--version"
  end
end
