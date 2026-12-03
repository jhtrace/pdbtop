# Written by packaging/make-packages.sh for each release.
class Pdbtop < Formula
  desc "Live view of the hottest functions, with source lines"
  homepage "https://github.com/jhtrace/pdbtop"
  version "0.6.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.6.0/pdbtop-v0.6.0-arm64-macos.tar.gz"
      sha256 "30f8b632a7a0344dfba5fb330409fdfbdda9dba1bfe2e375b5d72319631ceb79"
    end
    on_intel do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.6.0/pdbtop-v0.6.0-x86_64-macos.tar.gz"
      sha256 "b595672c2e79f93f3230d80b137a677307071839b0bf100aba99f3da12c90e96"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jhtrace/pdbtop/releases/download/v0.6.0/pdbtop-v0.6.0-x86_64-linux.tar.gz"
      sha256 "ad370c2b7d05b9aac3acd72e3fe875cd2a46a68d00fdee90e98f4c0917c877f8"
    end
  end

  def install
    bin.install "pdbtop"
  end

  test do
    system bin/"pdbtop", "--version"
  end
end
