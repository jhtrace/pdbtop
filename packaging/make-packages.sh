#!/usr/bin/env bash
# Writes the Scoop, Homebrew, winget, Chocolatey and npm packages for one
# release, from the four archives the release workflow attaches.
#
#   packaging/make-packages.sh v0.6.0 release-files out
#
# Run it from the top of the repository.
set -euo pipefail

tag=$1
files=$2
out=$3

if [[ ! $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "the tag must look like v1.2.3, got: $tag" >&2
    exit 1
fi

version=${tag#v}
repo=https://github.com/jhtrace/pdbtop
download=$repo/releases/download/$tag
description=$(grep -m1 '^description' Cargo.toml | cut -d'"' -f2)

windows=pdbtop-$tag-x86_64-windows.zip
linux=pdbtop-$tag-x86_64-linux.tar.gz
mac_arm=pdbtop-$tag-arm64-macos.tar.gz
mac_intel=pdbtop-$tag-x86_64-macos.tar.gz

sha256() {
    sha256sum "$files/$1" | cut -d' ' -f1
}

windows_sha=$(sha256 "$windows")
linux_sha=$(sha256 "$linux")
mac_arm_sha=$(sha256 "$mac_arm")
mac_intel_sha=$(sha256 "$mac_intel")

rm -rf "$out"
mkdir -p "$out"/{bucket,Formula,winget,chocolatey/tools,npm}

# Scoop: scoop bucket add pdbtop https://github.com/jhtrace/pdbtop
cat > "$out/bucket/pdbtop.json" <<JSON
{
    "version": "$version",
    "description": "$description",
    "homepage": "$repo",
    "license": "MIT",
    "architecture": {
        "64bit": {
            "url": "$download/$windows",
            "hash": "$windows_sha"
        }
    },
    "bin": "pdbtop.exe"
}
JSON

# Homebrew: brew tap jhtrace/pdbtop https://github.com/jhtrace/pdbtop
cat > "$out/Formula/pdbtop.rb" <<RUBY
# Written by packaging/make-packages.sh for each release.
class Pdbtop < Formula
  desc "Find the functions that use CPU, leak memory and wait, with source lines"
  homepage "$repo"
  version "$version"
  license "MIT"

  on_macos do
    on_arm do
      url "$download/$mac_arm"
      sha256 "$mac_arm_sha"
    end
    on_intel do
      url "$download/$mac_intel"
      sha256 "$mac_intel_sha"
    end
  end

  on_linux do
    on_intel do
      url "$download/$linux"
      sha256 "$linux_sha"
    end
  end

  def install
    bin.install "pdbtop"
  end

  test do
    system bin/"pdbtop", "--version"
  end
end
RUBY

# winget: the three manifests that go to microsoft/winget-pkgs.
cat > "$out/winget/jhtrace.pdbtop.yaml" <<YAML
PackageIdentifier: jhtrace.pdbtop
PackageVersion: $version
DefaultLocale: en-US
ManifestType: version
ManifestVersion: 1.10.0
YAML

cat > "$out/winget/jhtrace.pdbtop.installer.yaml" <<YAML
PackageIdentifier: jhtrace.pdbtop
PackageVersion: $version
InstallerType: zip
NestedInstallerType: portable
NestedInstallerFiles:
- RelativeFilePath: pdbtop.exe
  PortableCommandAlias: pdbtop
Installers:
- Architecture: x64
  InstallerUrl: $download/$windows
  InstallerSha256: ${windows_sha^^}
ManifestType: installer
ManifestVersion: 1.10.0
YAML

cat > "$out/winget/jhtrace.pdbtop.locale.en-US.yaml" <<YAML
PackageIdentifier: jhtrace.pdbtop
PackageVersion: $version
PackageLocale: en-US
Publisher: jhtrace
PublisherUrl: https://github.com/jhtrace
PackageName: pdbtop
PackageUrl: $repo
License: MIT
LicenseUrl: $repo/blob/main/LICENSE
ShortDescription: $description
Moniker: pdbtop
Tags:
- profiler
- performance
- etw
- pdb
ReleaseNotesUrl: $repo/releases/tag/$tag
ManifestType: defaultLocale
ManifestVersion: 1.10.0
YAML

# Chocolatey: the package downloads the release zip and checks its hash.
cat > "$out/chocolatey/pdbtop.nuspec" <<XML
<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://schemas.microsoft.com/packaging/2015/06/nuspec.xsd">
  <metadata>
    <id>pdbtop</id>
    <version>$version</version>
    <title>pdbtop</title>
    <authors>jhtrace</authors>
    <projectUrl>$repo</projectUrl>
    <projectSourceUrl>$repo</projectSourceUrl>
    <packageSourceUrl>$repo/tree/main/packaging</packageSourceUrl>
    <docsUrl>$repo#readme</docsUrl>
    <bugTrackerUrl>$repo/issues</bugTrackerUrl>
    <licenseUrl>$repo/blob/main/LICENSE</licenseUrl>
    <requireLicenseAcceptance>false</requireLicenseAcceptance>
    <iconUrl>https://raw.githubusercontent.com/jhtrace/pdbtop/main/assets/icon.png</iconUrl>
    <tags>profiler performance etw pdb windows</tags>
    <summary>$description</summary>
    <description>$description. Samples with ETW and shows CPU, memory that keeps growing by call stack, waits and threads in one window. Run pdbtop and pick a process.</description>
    <releaseNotes>$repo/releases/tag/$tag</releaseNotes>
  </metadata>
  <files>
    <file src="tools\**" target="tools" />
  </files>
</package>
XML

cat > "$out/chocolatey/tools/chocolateyinstall.ps1" <<PS1
\$ErrorActionPreference = 'Stop'
\$toolsDir = Split-Path -Parent \$MyInvocation.MyCommand.Definition

Install-ChocolateyZipPackage -PackageName 'pdbtop' \`
    -Url64bit '$download/$windows' \`
    -Checksum64 '$windows_sha' -ChecksumType64 'sha256' \`
    -UnzipLocation \$toolsDir
PS1

# npm: one small package per system holding the binary, and the pdbtop
# package that depends on all of them. npm installs only the one that
# matches the system, and pdbtop.js runs it.
npm_package() {
    local name=$1 os=$2 cpu=$3
    mkdir -p "$out/npm/$name"
    cat > "$out/npm/$name/package.json" <<JSON
{
  "name": "$name",
  "version": "$version",
  "description": "The pdbtop binary for $os $cpu. Install pdbtop instead.",
  "license": "MIT",
  "repository": { "type": "git", "url": "git+$repo.git" },
  "os": ["$os"],
  "cpu": ["$cpu"]
}
JSON
}

npm_package pdbtop-win32-x64 win32 x64
npm_package pdbtop-linux-x64 linux x64
npm_package pdbtop-darwin-arm64 darwin arm64
npm_package pdbtop-darwin-x64 darwin x64

unzip -q -j "$files/$windows" pdbtop.exe -d "$out/npm/pdbtop-win32-x64"
tar xzf "$files/$linux" -C "$out/npm/pdbtop-linux-x64" --strip-components=1 "${linux%.tar.gz}/pdbtop"
tar xzf "$files/$mac_arm" -C "$out/npm/pdbtop-darwin-arm64" --strip-components=1 "${mac_arm%.tar.gz}/pdbtop"
tar xzf "$files/$mac_intel" -C "$out/npm/pdbtop-darwin-x64" --strip-components=1 "${mac_intel%.tar.gz}/pdbtop"

mkdir -p "$out/npm/pdbtop"
cp packaging/npm/pdbtop.js README.md LICENSE "$out/npm/pdbtop/"
cat > "$out/npm/pdbtop/package.json" <<JSON
{
  "name": "pdbtop",
  "version": "$version",
  "description": "$description",
  "license": "MIT",
  "homepage": "$repo",
  "repository": { "type": "git", "url": "git+$repo.git" },
  "keywords": ["profiler", "windows", "etw", "pdb", "performance"],
  "bin": { "pdbtop": "pdbtop.js" },
  "optionalDependencies": {
    "pdbtop-win32-x64": "$version",
    "pdbtop-linux-x64": "$version",
    "pdbtop-darwin-arm64": "$version",
    "pdbtop-darwin-x64": "$version"
  }
}
JSON

echo "wrote the packages for $tag to $out"
